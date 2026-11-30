//! Exact, immutable initial-owner assignments made by trusted native sync.
use super::store::{self, Snapshot};
use super::*;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};

fn bound_account(conn: &Connection, target: &RecordRef) -> Result<Option<String>, AgentError> {
    Ok(conn
        .query_row(
            "SELECT account_id FROM agent_owner_bindings WHERE record_kind=?1 AND record_uuid=?2",
            params![target.kind.name(), target.uuid],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn canonical_owner(
    conn: &Connection,
    target: &RecordRef,
    raw_owner: &str,
) -> Result<String, AgentError> {
    match bound_account(conn, target)? {
        // This equivalence exists only for this exact record and the one
        // authenticated account assigned atomically by bind_initial_owner.
        Some(account) if raw_owner == account => Ok(String::new()),
        Some(_) => Err(AgentError::new(
            "conflict",
            "Record owner differs from its authenticated initial binding",
        )),
        None => Ok(raw_owner.into()),
    }
}

/// Trusted native sync integration only: `authenticated_account_id` MUST come
/// from a verified sync session, never MCP arguments or incoming row user_id.
///
/// Before push/pull, under the application DB lock, enumerate live empty-owner
/// content rows from fixed tables, normalize task children to their
/// task, and capture get_record's revision. Invoke this API before releasing
/// that lock for sync. It rechecks the witnesses in one immediate transaction.
/// Task bindings include every live child in the witnessed aggregate.
///
/// Only first assignment of witnessed empty-owner rows is allowed. Both pending
/// and synced rows qualify: a normal push-only acknowledgement sets synced
/// without filling user_id. Bookkeeping status is not an identity proof; the
/// verified account, exact current revision and immutable binding provide it.
/// Already-owned same-account rows are verified passthrough, never normalized
/// retroactively. Existing bindings cannot change to another account.
/// No content timestamps, semantic snapshots or cached history are rewritten.
pub fn bind_initial_owner(
    conn: &mut Connection,
    authenticated_account_id: &str,
    bindings: &[InitialOwnerBinding],
) -> Result<(), AgentError> {
    validate_account(authenticated_account_id)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    bind_initial_owner_in_transaction(&tx, authenticated_account_id, bindings)?;
    tx.commit()?;
    Ok(())
}

fn validate_account(authenticated_account_id: &str) -> Result<(), AgentError> {
    if authenticated_account_id.is_empty()
        || authenticated_account_id.trim() != authenticated_account_id
    {
        return Err(AgentError::new(
            "invalid",
            "A verified nonempty account identity is required",
        ));
    }
    Ok(())
}

/// Shares the witnessed validation with the public wrapper, but participates
/// in sync's existing IMMEDIATE transaction (payload capture is atomic too).
fn bind_initial_owner_in_transaction(
    tx: &Transaction<'_>,
    authenticated_account_id: &str,
    bindings: &[InitialOwnerBinding],
) -> Result<(), AgentError> {
    validate_account(authenticated_account_id)?;
    let mut witnessed = BTreeMap::<RecordRef, Snapshot>::new();
    for binding in bindings {
        let snapshot = store::read(&tx, &binding.target)?;
        if store::digest(&snapshot)? != binding.expected_revision {
            return Err(AgentError::new(
                "conflict",
                "Record changed before initial ownership assignment",
            ));
        }
        for child in &snapshot.children {
            witnessed.insert(child.target.clone(), child.clone());
        }
        witnessed.insert(snapshot.target.clone(), snapshot);
    }
    let mut assign = Vec::new();
    // Validate every row and relation before assigning the first owner.
    for snapshot in witnessed.values() {
        let (_, status, raw_owner) =
            store::identity(&tx, snapshot.target.kind.table(), &snapshot.target.uuid)?;
        if let Some(account) = bound_account(&tx, &snapshot.target)? {
            if account != authenticated_account_id || raw_owner != account {
                return Err(AgentError::new(
                    "conflict",
                    "Initial ownership binding cannot be changed",
                ));
            }
        } else if raw_owner.is_empty() {
            if !matches!(status.as_str(), "pending" | "synced") {
                return Err(AgentError::new(
                    "conflict",
                    "Only witnessed live rows can receive an initial owner",
                ));
            }
            assign.push(snapshot.target.clone());
        } else if raw_owner != authenticated_account_id {
            return Err(AgentError::new(
                "conflict",
                "Record already belongs to another account",
            ));
        }
        store::validate_relations_as(&tx, snapshot, authenticated_account_id)?;
    }
    for target in assign {
        tx.execute(
            "INSERT INTO agent_owner_bindings(record_kind,record_uuid,account_id,created_at) VALUES(?1,?2,?3,?4)",
            params![target.kind.name(),target.uuid,authenticated_account_id,store::now()]
        )?;
        let changed = tx.execute(
            &format!(
                "UPDATE {} SET user_id=?1 WHERE uuid=?2 AND user_id='' AND sync_status IN ('pending','synced')",
                target.kind.table()
            ),
            params![authenticated_account_id, target.uuid],
        )?;
        if changed != 1 {
            return Err(AgentError::new(
                "conflict",
                "Initial ownership assignment lost its witness",
            ));
        }
    }
    Ok(())
}

const CONTENT_KINDS: [RecordKind; 5] = [
    RecordKind::Note,
    RecordKind::Snippet,
    RecordKind::Task,
    RecordKind::Checkbox,
    RecordKind::TaskLink,
];

/// Called only with the account verified for the current sync session. Select
/// identities first: already-owned databases do not load semantic snapshots.
pub(crate) fn bind_sync_owners(
    tx: &Transaction<'_>,
    authenticated_account_id: &str,
) -> Result<(), AgentError> {
    let deferred = deferred_sync_tasks(tx)?;
    let hidden = crate::db::note_recovery::HiddenNotes::load(tx)?;
    let mut targets = BTreeSet::new();
    for kind in CONTENT_KINDS {
        let mut statement = tx.prepare(&format!(
            "SELECT uuid FROM {} WHERE user_id='' AND sync_status IN ('pending','synced')",
            kind.table()
        ))?;
        let uuids = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for uuid in uuids {
            if kind == RecordKind::Note && hidden.notes.contains(&uuid) {continue;}
            let target = RecordRef { kind, uuid };
            if matches!(kind, RecordKind::Checkbox | RecordKind::TaskLink) {
                // Resolve the child by its unique local identity. Missing or
                // deleted parents fail when the aggregate witness is read.
                let (id, _, _) = store::identity(tx, kind.table(), &target.uuid)?;
                let task_uuid = tx.query_row(
                    &format!(
                        "SELECT t.uuid FROM {} c JOIN tasks t ON t.id=c.task_id WHERE c.id=?1",
                        kind.table()
                    ),
                    [id],
                    |r| r.get(0),
                )?;
                if !deferred.contains(&task_uuid) {
                    targets.insert(RecordRef {
                        kind: RecordKind::Task,
                        uuid: task_uuid,
                    });
                }
            } else {
                if kind != RecordKind::Task || !deferred.contains(&target.uuid) {
                    targets.insert(target);
                }
            }
        }
    }
    let bindings = targets
        .into_iter()
        .map(|target| {
            let expected_revision = store::digest(&store::read(tx, &target)?)?;
            Ok(InitialOwnerBinding {
                target,
                expected_revision,
            })
        })
        .collect::<Result<Vec<_>, AgentError>>()?;
    bind_initial_owner_in_transaction(tx, authenticated_account_id, &bindings)
}

/// Older clients could tombstone just a task (or leave live descendants below
/// a deleted checkbox). There is no durable witness authorizing those hidden
/// live rows' deletion. Defer the whole recovery unit, without assigning it a
/// live owner or uploading it. The raw pending view must remain intact for
/// ACK race detection and for reporting the deferred work to the user.
pub(crate) fn deferred_sync_tasks(conn: &Connection) -> Result<BTreeSet<String>, AgentError> {
    let mut statement = conn.prepare(
        "WITH RECURSIVE hidden(id,task_id) AS (
            SELECT id,task_id FROM task_checkboxes WHERE sync_status='deleted'
            UNION
            SELECT c.id,c.task_id FROM task_checkboxes c JOIN hidden p ON c.parent_id=p.id
        )
        SELECT t.uuid FROM tasks t WHERE
            (t.sync_status='deleted' AND (
                EXISTS(SELECT 1 FROM task_checkboxes c WHERE c.task_id=t.id AND c.sync_status!='deleted') OR
                EXISTS(SELECT 1 FROM task_links c WHERE c.task_id=t.id AND c.sync_status!='deleted')
            )) OR EXISTS(
                SELECT 1 FROM hidden h JOIN task_checkboxes c ON c.id=h.id
                WHERE h.task_id=t.id AND c.sync_status!='deleted'
            )"
    )?;
    let tasks = statement
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(tasks)
}

/// Validate an acted-on sync identity, even when its row is tombstoned or has
/// been purged. A retained binding is authority, never an incoming row owner.
/// This intentionally reads no content/JSON and accepts legacy unbound UUIDs.
pub(crate) fn verify_sync_owner(
    conn: &Connection,
    table: &str,
    uuid: &str,
    authenticated_account_id: &str,
) -> Result<(), AgentError> {
    let Some(kind) = CONTENT_KINDS.into_iter().find(|kind| kind.table() == table) else {
        return Ok(());
    };
    let target = RecordRef {
        kind,
        uuid: uuid.into(),
    };
    if bound_account(conn, &target)?.is_some_and(|account| account != authenticated_account_id) {
        return Err(AgentError::new(
            "conflict",
            "Sync account differs from retained initial ownership binding",
        ));
    }
    let identity = match store::identity(conn, kind.table(), uuid) {
        Ok(identity) => Some(identity),
        Err(error) if error.code == "not_found" => None,
        Err(error) => return Err(error),
    };
    if let Some((_, _, raw_owner)) = identity {
        // Reuse the immutable raw-owner check, including cleared owners.
        canonical_owner(conn, &target, &raw_owner)?;
        if !raw_owner.is_empty() && raw_owner != authenticated_account_id {
            return Err(AgentError::new(
                "conflict",
                "Record belongs to another sync account",
            ));
        }
    }
    Ok(())
}
