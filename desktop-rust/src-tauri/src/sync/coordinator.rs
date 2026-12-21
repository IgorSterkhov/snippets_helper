//! Shared native sync turn. Call only after the caller's local transaction and
//! DB-lock release. Every admitted request gets its own pass, including force.
use super::{client::SyncClient, holds::Holds, session::Session};
use crate::db::note_recovery::HiddenNotes;
use crate::{agent, db::queries};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Mutex, OnceLock},
};

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Mode {
    PushOnly,
    PushPull,
    FullPull,
    /// Opt-in for clients that understand partial success. Old clients and
    /// strict prerequisites still receive an error, never a false all-clear.
    Report {
        full: bool,
        required: Option<(&'static str, String)>,
    },
}

pub(super) trait Transport {
    fn request(
        &self,
        path: &'static str,
        body: Option<Value>,
    ) -> impl Future<Output = Result<Value, String>> + Send;
}

struct Coordinator {
    gate: tokio::sync::Mutex<()>,
    admission: tokio::sync::Semaphore,
}

impl Coordinator {
    fn new() -> Self {
        Self {
            gate: tokio::sync::Mutex::new(()),
            admission: tokio::sync::Semaphore::new(32),
        }
    }

    #[cfg(test)]
    async fn execute<T: Transport>(
        &self,
        db: &Mutex<Connection>,
        session: Session,
        mode: Mode,
        codec: &SyncClient,
        transport: &T,
    ) -> Result<Value, String> {
        self.execute_observing_pending_pull(db, session, mode, codec, transport, || {}).await
    }

    async fn execute_observing_pending_pull<T: Transport>(
        &self,
        db: &Mutex<Connection>,
        session: Session,
        mode: Mode,
        codec: &SyncClient,
        transport: &T,
        on_pending_pull: impl FnOnce(),
    ) -> Result<Value, String> {
        let _permit = self
            .admission
            .try_acquire()
            .map_err(|_| "Sync queue is full; retry synchronization")?;
        let _turn = self.gate.lock().await;
        let before_auth = transaction(db, |conn| {
            session.check(conn)?;
            super::comparison::epoch(conn, &session)
        })?;
        let identity = transport.request("/v1/auth/me", None).await?;
        let account = identity["user_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s)
            .ok_or("Missing user_id in verified sync identity response")?
            .to_owned();
        let receipt_scope = session.receipt_scope(&account);
        let comparison_scope = super::comparison::scope(&session, &account);
        let epoch = transaction(db, |conn| {
            session.check(conn)?;
            super::comparison::witness(conn, &session, &account, before_auth.as_deref())
        })?;
        let check_verified = |conn: &Connection| -> Result<(), String> {
            session.check(conn)?;
            if super::comparison::epoch(conn, &session)?.as_ref() != Some(&epoch) {
                return Err("Verified sync account context changed; response discarded".into());
            }
            Ok(())
        };
        let (changes, deleted, mut names) = transaction(db, |conn| {
            check_verified(conn)?;
            queries::set_setting(conn, &session.computer_id, "sync_user_id", &account)
                .map_err(|e| e.to_string())?;
            bind_owners(conn, &account)?;
            let mut pending = codec.collect_pending(conn)?;
            let deferred = agent::deferred_sync_tasks(conn)
                .map_err(|error| format!("Sync ownership {}: {}", error.code, error.message))?;
            omit_deferred_tasks(&mut pending.0, &mut pending.1, &mut pending.2, &deferred);
            omit_hidden_notes(
                &mut pending.0,
                &mut pending.1,
                &mut pending.2,
                &HiddenNotes::load(conn).map_err(|e| e.to_string())?,
            );
            verify_owners(conn, &pending.0, &account)?;
            for (table, rows) in &pending.0 {
                for row in rows.as_array().into_iter().flatten() {
                    if row
                        .get("user_id")
                        .and_then(Value::as_str)
                        .is_some_and(|owner| !owner.is_empty() && owner != account)
                    {
                        return Err(format!("Sync account conflict: {table} contains pending content owned by a different account"));
                    }
                }
            }
            let holds = Holds::load(conn, &comparison_scope, &pending.0)?;
            omit_held(&mut pending.0, &mut pending.1, &mut pending.2, &holds);
            for (table, handled) in super::note_receipts::settle(conn, &receipt_scope, &pending.0)?
            {
                filter_rows(
                    &mut pending.0,
                    &mut pending.1,
                    &mut pending.2,
                    &table,
                    |r| !r["uuid"].as_str().is_some_and(|u| handled.contains(u)),
                );
            }
            Ok(pending)
        })?;

        let mut disputed = super::protection::Blocked::new();
        let mut push_conflict = None;
        if !changes.is_empty() {
            let response = transport
                .request("/v1/sync/push", Some(json!({"changes":changes})))
                .await?;
            let ack = super::ack::Ack::parse(&changes, &response)?;
            if response["conflicts"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| {
                    r.get("user_id").is_some_and(|v| {
                        !v.as_str()
                            .is_some_and(|owner| owner.is_empty() || owner == account)
                    })
                })
            {
                return Err("Sync account conflict in push response".into());
            }
            // A rejected row must not roll back valid ACKs for other rows which
            // the server already accepted. Storage/session failure still rolls
            // back every effect; unresolved conflicts are reported after commit.
            let conflict = transaction(db, |conn| {
                check_verified(conn)?;
                // Even a newly *synced* live child must not be lost to a
                // parent's delete cascade. It is absent from raw pending rows,
                // but makes this aggregate unsafe to acknowledge/purge.
                let deferred = agent::deferred_sync_tasks(conn)
                    .map_err(|error| format!("Sync ownership {}: {}", error.code, error.message))?;
                let mut safe = changes.clone();
                omit_hidden_notes(
                    &mut safe,
                    &mut HashMap::new(),
                    &mut HashMap::new(),
                    &HiddenNotes::load(conn).map_err(|e| e.to_string())?,
                );
                omit_deferred_tasks(
                    &mut safe,
                    &mut HashMap::new(),
                    &mut HashMap::new(),
                    &deferred,
                );
                verify_owners(conn, &safe, &account)?;
                let observed = ack
                    .conflicts
                    .iter()
                    .filter(|(t, u)| {
                        safe.get(t).and_then(Value::as_array).is_some_and(|rows| {
                            rows.iter().any(|r| r["uuid"].as_str() == Some(u.as_str()))
                        })
                    })
                    .cloned()
                    .collect();
                if !ack.conflicts.is_empty() {
                    super::comparison::observe(
                        conn,
                        &comparison_scope,
                        &account,
                        &observed,
                        &codec.collect_pending(conn)?.0,
                        None,
                    )?;
                }
                let holds = Holds::load(conn, &comparison_scope, &changes)?;
                for (table, labels) in &mut names {
                    if let Some(rows) = changes.get(table).and_then(Value::as_array) {
                        let mut pairs = rows.iter();
                        labels.retain(|_| {
                            pairs.next().is_some_and(|r| {
                                !holds.blocks(table, r)
                                    && r["uuid"].as_str().is_some_and(|u| ack.accepted(table, u))
                            })
                        });
                    }
                }
                names.retain(|_, labels| !labels.is_empty());
                omit_held(&mut safe, &mut HashMap::new(), &mut HashMap::new(), &holds);
                // Receipt evidence comes from the original POST, including
                // now-hidden rows, but never from a held note/ancestor.
                let receipt_witness: Map<_, _> = super::note_receipts::TABLES
                    .into_iter()
                    .filter_map(|t| {
                        let rows = changes
                            .get(t)?
                            .as_array()?
                            .iter()
                            .filter(|r| r["is_deleted"] == true && !holds.blocks(t, r))
                            .cloned()
                            .collect::<Vec<_>>();
                        (!rows.is_empty()).then(|| (t.to_owned(), Value::Array(rows)))
                    })
                    .collect();
                let conflict = codec.process_push_response_in_transaction(
                    conn,
                    &safe,
                    &deleted,
                    &ack,
                    Some((&receipt_scope, &receipt_witness)),
                )?;
                let known = super::note_receipts::known(conn, &receipt_scope)?;
                if !known.is_empty() {
                    let mut eligible = Map::new();
                    let hidden = HiddenNotes::load(conn).map_err(|e| e.to_string())?;
                    for (table, uuids) in known {
                        let rows = queries::get_pending_rows(conn, &table)
                            .map_err(|e| e.to_string())?
                            .into_iter()
                            .filter(|r| {
                                r["sync_status"] == "deleted"
                                    && r["uuid"].as_str().is_some_and(|u| uuids.contains(u))
                            })
                            .map(|mut r| {
                                r["is_deleted"] = json!(true);
                                r
                            })
                            .filter(|r| {
                                !hidden.contains(&table, r)
                                    && r["user_id"]
                                        .as_str()
                                        .is_some_and(|u| u.is_empty() || u == account)
                            })
                            .collect();
                        eligible.insert(table, Value::Array(rows));
                    }
                    verify_owners(conn, &eligible, &account)?;
                    let holds = Holds::load(conn, &comparison_scope, &eligible)?;
                    omit_held(
                        &mut eligible,
                        &mut HashMap::new(),
                        &mut HashMap::new(),
                        &holds,
                    );
                    super::note_receipts::settle(conn, &receipt_scope, &eligible)?;
                }
                Ok(conflict)
            })?;
            if conflict.is_some() {
                for (table, rows) in &changes {
                    for uuid in rows
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r["uuid"].as_str())
                    {
                        if !ack.accepted(table, uuid) {
                            disputed.insert((table.clone(), uuid.to_owned()));
                        }
                    }
                }
                push_conflict = conflict;
            }
        }
        let push = named_result("pushed", names);
        if mode == Mode::PushOnly {
            if let Some(message) = push_conflict {
                return Err(message);
            }
            transaction(db, |conn| {
                check_verified(conn)?;
                if let Some(message) = deferred_message(conn)? {
                    return Err(message);
                }
                let mut pending = codec.collect_pending(conn)?.0;
                let holds = Holds::load(conn, &comparison_scope, &pending)?;
                omit_held(
                    &mut pending,
                    &mut HashMap::new(),
                    &mut HashMap::new(),
                    &holds,
                );
                if pending
                    .keys()
                    .any(|t| super::protection::protected_table(t))
                {
                    return Err("Sync pending: local content changed while push was in flight; retry synchronization".into());
                }
                if let Some(message) = holds.message() {
                    return Err(message);
                }
                Ok(())
            })?;
            return Ok(push);
        }

        let (cursor, saved_cursor) = transaction(db, |conn| {
            check_verified(conn)?;
            bind_owners(conn, &account)?;
            Ok((
                session.cursor(
                    conn,
                    &account,
                    matches!(mode, Mode::FullPull | Mode::Report { full: true, .. }),
                )?,
                queries::get_setting(conn, &session.computer_id, "last_sync_at")
                    .map_err(|e| e.to_string())?,
            ))
        })?;
        let mut response = transport
            .request("/v1/sync/pull", Some(json!({"last_sync_at":cursor})))
            .await?;
        let (names, skipped, rows_applied, pending, deferred, conflict, paused, proof) =
            transaction(db, |conn| {
                check_verified(conn)?;
                if response
                    .get("server_time")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err("Invalid sync pull response: missing server_time".into());
                }
                // Fences a competing app process without holding SQLite over HTTP.
                let current = queries::get_setting(conn, &session.computer_id, "last_sync_at")
                    .map_err(|e| e.to_string())?;
                if current != saved_cursor {
                    return Err(
                    "Sync cursor changed during pull; response discarded, retry synchronization"
                        .into(),
                );
                }
                // Local tray/other-process rows may have appeared during either
                // await. Witness them before an incoming echo can fill user_id.
                bind_owners(conn, &account)?;
                let incoming = response
                    .get("changes")
                    .and_then(Value::as_object)
                    .ok_or("Invalid sync pull response: missing changes")?;
                super::comparison::validate_page(incoming, &account)?;
                if incoming.values().any(|v| {
                    v.as_array().is_none_or(|rows| {
                        rows.iter()
                            .any(|r| r["uuid"].as_str().is_none_or(str::is_empty))
                    })
                }) {
                    return Err(
                        "Invalid sync pull response: invalid change list or missing UUID".into(),
                    );
                }
                let mut hidden = HiddenNotes::load(conn).map_err(|e| e.to_string())?;
                if let Some(rows) = response["changes"]["note_folders"].as_array() {
                    hidden.include_incoming_folders(rows);
                }
                let mut withheld = false;
                for (table, receipts) in super::note_receipts::known(conn, &receipt_scope)? {
                    withheld |= filter_rows(
                        response["changes"].as_object_mut().unwrap(),
                        &mut HashMap::new(),
                        &mut HashMap::new(),
                        &table,
                        |r| !r["uuid"].as_str().is_some_and(|u| receipts.contains(u)),
                    );
                }
                if !hidden.is_empty() {
                    if let Some(changes) =
                        response.get_mut("changes").and_then(Value::as_object_mut)
                    {
                        withheld |= omit_hidden_notes(
                            changes,
                            &mut HashMap::new(),
                            &mut HashMap::new(),
                            &hidden,
                        );
                    }
                }
                if let Some(changes) = response.get("changes").and_then(Value::as_object) {
                    preflight_pull_owners(conn, changes, &account)?;
                }
                let collisions =
                    super::protection::pull_conflicts(codec, conn, &response, Some(&account))?;
                if !collisions.is_empty() {
                    super::comparison::observe(
                        conn,
                        &comparison_scope,
                        &account,
                        &collisions,
                        &codec.collect_pending(conn)?.0,
                        response["changes"].as_object(),
                    )?;
                }
                super::comparison::fill_missing(
                    conn,
                    &comparison_scope,
                    &account,
                    response["changes"].as_object().unwrap(),
                )?;
                disputed.extend(collisions);
                let changes = response["changes"].as_object_mut().unwrap();
                let holds = Holds::load(conn, &comparison_scope, changes)?;
                // An exact durable fence supersedes blanket family quarantine
                // only for rows it actually handles (including ancestor deletes).
                let mut fenced = super::protection::Blocked::new();
                for (t, rows) in changes.iter() {
                    for r in rows
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|r| holds.blocks(t, r))
                    {
                        fenced.insert((t.clone(), r["uuid"].as_str().unwrap().to_owned()));
                    }
                }
                disputed.retain(|(t, u)| {
                    !holds.direct(t, u) && !fenced.contains(&(t.clone(), u.clone()))
                });
                withheld |= omit_held(changes, &mut HashMap::new(), &mut HashMap::new(), &holds);
                let conflict = push_conflict.or_else(|| {
                    disputed.first().map(|(t, u)| {
                        format!("Sync conflict: {t}/{u} affects pending local changes")
                    })
                });
                if !disputed.is_empty() {
                    omit_disputed_rows(response["changes"].as_object_mut().unwrap(), &disputed);
                }
                withheld |= conflict.is_some();
                if withheld {
                    // Never advance past the versions the user has not reconciled.
                    response.as_object_mut().unwrap().remove("server_time");
                }
                // Observe local work before pull: newly downloaded remote tombstones
                // also use 'deleted', and must not be mislabeled as in-flight edits.
                let mut pending_rows = codec.collect_pending(conn)?.0;
                let pending_holds = Holds::load(conn, &comparison_scope, &pending_rows)?;
                omit_held(
                    &mut pending_rows,
                    &mut HashMap::new(),
                    &mut HashMap::new(),
                    &pending_holds,
                );
                let pending = pending_rows
                    .keys()
                    .any(|t| super::protection::protected_table(t));
                let (names, skipped, rows_applied) = codec.apply_pull_in_transaction(
                    conn,
                    &session.computer_id,
                    &response,
                    Some(&account),
                )?;
                if !withheld {
                    session.save_context(conn, &account)?;
                }
                let proof = if let Mode::Report {
                    required: Some((kind, uuid)),
                    ..
                } = &mode
                {
                    Some(super::publication::proof(conn, &session, kind, uuid))
                } else {
                    None
                };
                Ok((
                    names,
                    skipped,
                    rows_applied,
                    pending,
                    deferred_message(conn)?,
                    conflict.or_else(|| {
                        if matches!(mode, Mode::Report { .. }) {
                            None
                        } else {
                            holds.message()
                        }
                    }),
                    holds.count(),
                    proof,
                ))
            })?;
        if let Some(message) = conflict {
            return Err(message);
        }
        let pending_message = deferred.or_else(|| pending.then(||
            "Sync pending: unrelated remote changes were applied, but in-flight local edits still need synchronization".into()));
        if let Some(message) = pending_message {
            // This transaction has committed and released the DB lock. The
            // caller may refresh views without concluding that its work synced.
            if rows_applied {
                on_pending_pull();
            }
            return Err(message);
        }
        let mut pull = named_result("pulled", names);
        pull["skipped"] = serde_json::to_value(skipped).map_err(|e| e.to_string())?;
        Ok(
            json!({"push":push,"pull":pull,"paused":paused,"publication_guard":proof.transpose()?,"timestamp":chrono::Utc::now().format("%H:%M:%S").to_string()}),
        )
    }
}

fn omit_disputed_rows(changes: &mut Map<String, Value>, blocked: &super::protection::Blocked) {
    // A changed membership/metadata row can influence other records in an
    // aggregate. Replay that family together; independent modules can advance.
    let tasks = blocked
        .iter()
        .any(|(t, _)| t == "tasks" || t.starts_with("task_"));
    let finance = blocked.iter().any(|(t, _)| t.starts_with("finance_"));
    let folders = blocked.iter().any(|(t, _)| t == "note_folders");
    let notes = blocked.iter().any(|(t, _)| t == "notes");
    changes.retain(|table, rows| {
        if tasks && (table == "tasks" || table.starts_with("task_"))
            || finance && table.starts_with("finance_")
            || folders && matches!(table.as_str(), "notes" | "note_folders")
        {
            return false;
        }
        let rows = rows.as_array_mut().expect("validated incoming change list");
        rows.retain(|row| {
            !(notes && table == "note_folders" && row["is_deleted"] == true)
                && !blocked.contains(&(
                    table.clone(),
                    row["uuid"].as_str().unwrap_or_default().to_owned(),
                ))
        });
        !rows.is_empty()
    });
}

fn bind_owners(conn: &Transaction<'_>, account: &str) -> Result<(), String> {
    agent::bind_sync_owners(conn, account)
        .map_err(|error| format!("Sync ownership {}: {}", error.code, error.message))
}

fn deferred_message(conn: &Connection) -> Result<Option<String>, String> {
    if !HiddenNotes::load(conn)
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Ok(Some("Sync pending: notes or subfolders beneath a deleted or missing folder were preserved locally. Other records can synchronize; repair the folder before syncing its contents.".into()));
    }
    let count = agent::deferred_sync_tasks(conn)
        .map_err(|error| format!("Sync ownership {}: {}", error.code, error.message))?
        .len();
    Ok((count > 0).then(|| format!(
        "Sync pending: {count} task recovery unit(s) have live descendants under deleted parents and are preserved locally. Other records can still synchronize; explicit repair is required for the deferred units. Retrying alone will not repair them."
    )))
}

fn omit_deferred_tasks(
    changes: &mut Map<String, Value>,
    deleted: &mut HashMap<String, Vec<String>>,
    names: &mut HashMap<String, Vec<String>>,
    deferred: &std::collections::BTreeSet<String>,
) {
    for table in ["tasks", "task_checkboxes", "task_links"] {
        if let Some(rows) = changes.get_mut(table).and_then(Value::as_array_mut) {
            let old_names = names.remove(table).unwrap_or_default();
            let mut kept_names = Vec::new();
            let mut index = 0;
            rows.retain(|row| {
                let task = row[if table == "tasks" {
                    "uuid"
                } else {
                    "task_uuid"
                }]
                .as_str();
                let keep = !task.is_some_and(|uuid| deferred.contains(uuid));
                if keep {
                    if let Some(name) = old_names.get(index) {
                        kept_names.push(name.clone());
                    }
                }
                index += 1;
                keep
            });
            if let Some(uuids) = deleted.get_mut(table) {
                uuids.retain(|uuid| rows.iter().any(|row| row["uuid"].as_str() == Some(uuid)));
            }
            if rows.is_empty() {
                changes.remove(table);
                deleted.remove(table);
            } else {
                names.insert(table.into(), kept_names);
            }
        }
    }
}

fn omit_hidden_notes(
    changes: &mut Map<String, Value>,
    deleted: &mut HashMap<String, Vec<String>>,
    names: &mut HashMap<String, Vec<String>>,
    hidden: &HiddenNotes,
) -> bool {
    if hidden.is_empty() {
        return false;
    }
    let mut omitted = false;
    for table in ["notes", "note_folders"] {
        omitted |= filter_rows(changes, deleted, names, table, |row| {
            !hidden.contains(table, row)
        });
    }
    omitted
}

fn omit_held(
    changes: &mut Map<String, Value>,
    deleted: &mut HashMap<String, Vec<String>>,
    names: &mut HashMap<String, Vec<String>>,
    holds: &Holds,
) -> bool {
    let mut omitted = false;
    for table in ["notes", "shortcuts", "note_folders"] {
        omitted |= filter_rows(changes, deleted, names, table, |r| !holds.blocks(table, r));
    }
    omitted
}

fn filter_rows(
    changes: &mut Map<String, Value>,
    deleted: &mut HashMap<String, Vec<String>>,
    names: &mut HashMap<String, Vec<String>>,
    table: &str,
    keep_row: impl Fn(&Value) -> bool,
) -> bool {
    let mut omitted = false;
    if let Some(rows) = changes.get_mut(table).and_then(Value::as_array_mut) {
        let old_names = names.remove(table);
        let mut kept_names = Vec::new();
        let mut ix = 0;
        rows.retain(|row| {
            let keep = keep_row(row);
            if keep {
                if let Some(name) = old_names.as_ref().and_then(|n| n.get(ix)) {
                    kept_names.push(name.clone());
                }
            } else {
                omitted = true;
            }
            ix += 1;
            keep
        });
        if let Some(ids) = deleted.get_mut(table) {
            ids.retain(|id| rows.iter().any(|r| r["uuid"].as_str() == Some(id.as_str())));
        }
        if rows.is_empty() {
            changes.remove(table);
            deleted.remove(table);
        } else if old_names.is_some() {
            names.insert(table.into(), kept_names);
        }
    }
    omitted
}

fn verify_owners(
    conn: &Connection,
    changes: &Map<String, Value>,
    account: &str,
) -> Result<(), String> {
    verify_affected_owners(conn, affected_content(conn, changes)?, account)
}

fn preflight_pull_owners(
    conn: &Connection,
    changes: &Map<String, Value>,
    account: &str,
) -> Result<(), String> {
    let targets = affected_content(conn, changes)?;
    let deferred = agent::deferred_sync_tasks(conn)
        .map_err(|error| format!("Sync ownership {}: {}", error.code, error.message))?;
    if targets
        .iter()
        .any(|(table, uuid)| table == "tasks" && deferred.contains(uuid))
    {
        // Even an exact synced-empty echo is unsafe: the pull codec fills the
        // verified account on application. These units deliberately have no
        // initial-owner witness, so no direct/indirect pull effect may touch
        // them until repaired. Keep the entire response and cursor atomic.
        return Err("Sync conflict: incoming changes touch a deferred task recovery unit; local content and pull cursor are unchanged. Explicit repair is required before this unit can synchronize.".into());
    }
    verify_affected_owners(conn, targets, account)
}

// One discovery path for prepare, ACK and pull: include metadata effects,
// existing task membership, proposed membership and referenced parent tasks.
fn affected_content(
    conn: &Connection,
    changes: &Map<String, Value>,
) -> Result<std::collections::BTreeSet<(String, String)>, String> {
    let mut targets = std::collections::BTreeSet::new();
    let mut tasks = std::collections::BTreeSet::new();
    for (table, rows) in changes {
        if table == "note_folders" || !super::protection::protected_table(table) {
            // Metadata tombstones alter dependent recovery units even when
            // those synced records are absent from the wire payload. Category
            // and status purge SET NULL; folder deletion invalidates descendants.
            for row in rows.as_array().into_iter().flatten() {
                if row.get("is_deleted").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                let Some(uuid) = row.get("uuid").and_then(Value::as_str) else {
                    continue;
                };
                let sql = match table.as_str() {
                    "task_categories" => "SELECT t.uuid FROM tasks t JOIN task_categories p ON p.id=t.category_id WHERE p.uuid=?1",
                    "task_statuses" => "SELECT t.uuid FROM tasks t JOIN task_statuses p ON p.id=t.status_id WHERE p.uuid=?1",
                    "note_folders" => "WITH RECURSIVE folders(id) AS (SELECT id FROM note_folders WHERE uuid=?1 UNION SELECT f.id FROM note_folders f JOIN folders p ON f.parent_id=p.id) SELECT n.uuid FROM notes n WHERE n.folder_id IN folders",
                    _ => continue,
                };
                let mut statement = conn.prepare(sql).map_err(|e| e.to_string())?;
                let dependents = statement
                    .query_map([uuid], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                for dependent in dependents {
                    let uuid = dependent.map_err(|e| e.to_string())?;
                    if table == "note_folders" {
                        targets.insert(("notes".into(), uuid));
                    } else {
                        tasks.insert(uuid);
                    }
                }
            }
            continue;
        }
        for row in rows.as_array().into_iter().flatten() {
            if let Some(uuid) = row.get("uuid").and_then(Value::as_str) {
                targets.insert((table.clone(), uuid.to_owned()));
                if let Some(task) = super::protection::task_uuid(conn, table, uuid)? {
                    tasks.insert(task);
                }
            }
            if matches!(table.as_str(), "task_checkboxes" | "task_links") {
                if let Some(task) = row.get("task_uuid").and_then(Value::as_str) {
                    tasks.insert(task.to_owned());
                }
                if table == "task_checkboxes" {
                    if let Some(parent) = row.get("parent_uuid").and_then(Value::as_str) {
                        targets.insert(("task_checkboxes".into(), parent.to_owned()));
                        if let Some(task) =
                            super::protection::task_uuid(conn, "task_checkboxes", parent)?
                        {
                            tasks.insert(task);
                        }
                    }
                }
            }
        }
    }
    // A task is one recovery unit. ACK/purge and child reparenting can act on
    // members not explicitly listed in the network payload, including deleted
    // members; check their lightweight identities without reading snapshots.
    for uuid in tasks {
        targets.insert(("tasks".into(), uuid.clone()));
        for table in ["task_checkboxes", "task_links"] {
            let mut statement = conn
                .prepare(&format!(
                    "SELECT c.uuid FROM {table} c JOIN tasks t ON t.id=c.task_id WHERE t.uuid=?1"
                ))
                .map_err(|e| e.to_string())?;
            let children = statement
                .query_map([&uuid], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for child in children {
                targets.insert((table.into(), child.map_err(|e| e.to_string())?));
            }
        }
    }
    Ok(targets)
}

fn verify_affected_owners(
    conn: &Connection,
    targets: std::collections::BTreeSet<(String, String)>,
    account: &str,
) -> Result<(), String> {
    for (table, uuid) in targets {
        agent::verify_sync_owner(conn, &table, &uuid, account).map_err(|error| {
            format!("Sync account conflict in {table}/{uuid}: {}", error.message)
        })?;
    }
    Ok(())
}

fn named_result(key: &str, names: HashMap<String, Vec<String>>) -> Value {
    let total: usize = names.values().map(Vec::len).sum();
    let rows: Map<String, Value> = names
        .into_iter()
        .map(|(table, values)| (table, json!(values)))
        .collect();
    json!({key:rows,"total":total})
}

fn transaction<T>(
    db: &Mutex<Connection>,
    action: impl FnOnce(&Transaction<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let mut conn = db.lock().unwrap_or_else(|e| e.into_inner());
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let result = action(&tx)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(result)
}

pub(crate) async fn request(
    db: &Mutex<Connection>,
    computer_id: &str,
    mode: Mode,
) -> Result<Value, String> {
    request_observing_pending_pull(db, computer_id, mode, || {}).await
}

pub(crate) async fn request_observing_pending_pull(
    db: &Mutex<Connection>,
    computer_id: &str,
    mode: Mode,
    on_pending_pull: impl FnOnce(),
) -> Result<Value, String> {
    static COORDINATOR: OnceLock<Coordinator> = OnceLock::new();
    let session = transaction(db, |conn| Session::capture(conn, computer_id))?;
    let client = SyncClient::from_session(&session)?;
    COORDINATOR
        .get_or_init(Coordinator::new)
        .execute_observing_pending_pull(db, session, mode, &client, &client, on_pending_pull)
        .await
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod tests;
