use super::store::{self, Snapshot};
use super::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MAX_MUTATIONS: usize = 20;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MUTATIONS_PER_MINUTE: i64 = 60;

/// Local user journal summaries; keyset paging remains stable during inserts.
/// Snapshot bodies are loaded separately, never included in summary pages.
pub fn list_history(
    conn: &Connection,
    before: Option<i64>,
    limit: Option<usize>,
) -> Result<HistoryPage, AgentError> {
    let limit = limit.unwrap_or(20).min(50);
    if limit == 0 || before.is_some_and(|v| v <= 0) {
        return Err(AgentError::new("invalid", "Invalid history page"));
    }
    let mut statement = conn.prepare(
        "SELECT o.sequence,o.operation_id,substr(o.label,1,200),o.source,o.created_at,o.mutation_count,
                (SELECT COUNT(*) FROM agent_revisions r WHERE r.operation_id=o.operation_id),
                (SELECT COUNT(*) FROM agent_revisions r WHERE r.operation_id=o.operation_id AND r.undone_by IS NOT NULL)
         FROM agent_operations o WHERE (?1 IS NULL OR o.sequence<?1) ORDER BY o.sequence DESC LIMIT ?2")?;
    let mut entries = statement
        .query_map(params![before, (limit + 1) as i64], |r| {
            Ok(HistoryEntry {
                sequence: r.get(0)?,
                operation_id: r.get(1)?,
                label: r.get(2)?,
                source: r.get(3)?,
                created_at: r.get(4)?,
                mutation_count: r.get(5)?,
                unit_count: r.get(6)?,
                undone_count: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let more = entries.len() > limit;
    entries.truncate(limit);
    let next_before = if more {
        entries.last().map(|e| e.sequence)
    } else {
        None
    };
    Ok(HistoryPage {
        entries,
        next_before,
    })
}

/// Trusted local user detail API; must never be exported as an MCP undo API.
pub fn history_revisions(
    conn: &Connection,
    operation: &str,
) -> Result<Vec<HistoryRevision>, AgentError> {
    let mut statement = conn.prepare("SELECT before_json,after_json,undone_by FROM agent_revisions WHERE operation_id=?1 ORDER BY unit_order")?;
    let rows = statement
        .query_map([operation], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Err(AgentError::new("not_found", "Operation does not exist"));
    }
    rows.into_iter()
        .map(|(before, after, undone_by)| {
            let snapshot: Snapshot = serde_json::from_str(&after)?;
            Ok(HistoryRevision {
                target: snapshot.target,
                before: serde_json::from_str(&before)?,
                after: serde_json::from_str(&after)?,
                undone_by,
            })
        })
        .collect()
}

/// UTF-8 payload bytes retained in the journal (not SQLite page/index size).
pub fn history_storage_bytes(conn: &Connection) -> Result<i64, AgentError> {
    Ok(conn.query_row(
        "SELECT (SELECT COALESCE(SUM(length(CAST(result_json AS BLOB))+length(CAST(label AS BLOB))),0) FROM agent_operations)
                +(SELECT COALESCE(SUM(length(CAST(before_json AS BLOB))+length(CAST(after_json AS BLOB))),0) FROM agent_revisions)",[],|r|r.get(0))?)
}

fn forbidden() -> AgentError {
    AgentError::new("forbidden", "Current policy does not permit this request")
}

fn authorize_modules(policy: &AccessPolicy, request: &WriteGroup) -> Result<(), AgentError> {
    if !policy.enabled || policy.credential_id.is_empty() {
        return Err(forbidden());
    }
    for mutation in &request.mutations {
        if !policy
            .modules
            .iter()
            .any(|m| m == mutation.target.kind.module())
        {
            return Err(forbidden());
        }
    }
    Ok(())
}

fn authorize_folder(
    conn: &Connection,
    policy: &AccessPolicy,
    folder: &str,
) -> Result<(), AgentError> {
    if policy.note_folder_uuids.iter().any(|id| id == folder)
        && matches!(store::identity(conn, "note_folders", folder), Ok((_, ref status, _)) if status != "deleted")
    {
        Ok(())
    } else {
        Err(forbidden())
    }
}

fn authorize_current_note(
    conn: &Connection,
    policy: &AccessPolicy,
    uuid: &str,
) -> Result<bool, AgentError> {
    // Include tombstones when deciding uniqueness. A missing row does not
    // establish scope: preflight must find a matching receipt for an update.
    let mut stmt = conn.prepare(
        "SELECT f.uuid FROM notes n LEFT JOIN note_folders f ON f.id=n.folder_id WHERE n.uuid=?1 LIMIT 2",
    )?;
    let mut rows = stmt.query([uuid])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let folder: Option<String> = row.get(0)?;
    if rows.next()?.is_some() {
        return Err(forbidden());
    }
    authorize_folder(conn, policy, folder.as_deref().ok_or_else(forbidden)?)?;
    Ok(true)
}

fn authorize_current_folders<'a>(
    conn: &Connection,
    policy: &AccessPolicy,
    request: &'a WriteGroup,
) -> Result<BTreeSet<&'a RecordRef>, AgentError> {
    let mut absent_updates = BTreeSet::new();
    for mutation in &request.mutations {
        if mutation.target.kind != RecordKind::Note {
            continue;
        }
        if mutation.create {
            if let Some(folder) = mutation.fields.get("folder_uuid").and_then(|v| v.as_str()) {
                authorize_folder(conn, policy, folder)?;
            }
        }
        let current = authorize_current_note(conn, policy, &mutation.target.uuid)?;
        if !current && !mutation.create {
            absent_updates.insert(&mutation.target);
        }
    }
    Ok(absent_updates)
}

fn unit_target(mutation: &Mutation, current: Option<&Snapshot>) -> Result<RecordRef, AgentError> {
    if matches!(
        mutation.target.kind,
        RecordKind::Checkbox | RecordKind::TaskLink
    ) {
        let fields = current.map(|s| &s.fields).unwrap_or(&mutation.fields);
        let uuid = fields
            .get("task_uuid")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AgentError::new("invalid", "Missing task UUID"))?;
        return Ok(RecordRef {
            kind: RecordKind::Task,
            uuid: uuid.into(),
        });
    }
    Ok(mutation.target.clone())
}

/// Caller supplies a freshly checked app-owned policy while holding DbState.
/// No events, network calls or synchronization occur inside this transaction.
pub fn apply_group(
    conn: &mut Connection,
    policy: &AccessPolicy,
    request: &WriteGroup,
) -> Result<WriteResult, AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = apply_in_transaction(&tx, policy, request)?;
    tx.commit()?;
    Ok(result)
}

/// Shared current-authority, request-identity and replay check. No mutation.
pub(super) fn preflight(
    tx: &Connection,
    policy: &AccessPolicy,
    request: &WriteGroup,
) -> Result<(String, Option<WriteResult>), AgentError> {
    authorize_modules(policy, request)?;
    store::valid_uuid(&request.request_id)?;
    if request.mutations.is_empty()
        || request.mutations.len() > MAX_MUTATIONS
        || serde_json::to_vec(request)?.len() > MAX_REQUEST_BYTES
    {
        return Err(AgentError::new(
            "limit",
            "Group must contain 1–20 mutations and at most 1 MiB",
        ));
    }
    let absent_updates = authorize_current_folders(tx, policy, request)?;
    let hash = store::digest(request)?;
    let cached: Option<(String,String)> = tx.query_row(
        "SELECT payload_hash,result_json FROM agent_operations WHERE credential_id=?1 AND request_id=?2",
        params![policy.credential_id,request.request_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((old_hash, json)) = cached {
        // A replay of an absent update needs the matching request and its
        // original in-scope result. Do not expose a mismatch or unreadable
        // history while the target's scope is still unproven.
        if !absent_updates.is_empty() && old_hash != hash {
            return Err(forbidden());
        }
        let mut result: WriteResult = serde_json::from_str(&json).map_err(|e| {
            if absent_updates.is_empty() {
                AgentError::from(e)
            } else {
                forbidden()
            }
        })?;
        // Original scope is checked too: moved/purged records cannot turn a
        // previously restricted cached image into an authorized disclosure.
        for record in &result.records {
            if !policy
                .modules
                .iter()
                .any(|m| m == record.target.kind.module())
            {
                return Err(forbidden());
            }
            if record.target.kind == RecordKind::Note {
                authorize_folder(
                    tx,
                    policy,
                    record.fields["folder_uuid"]
                        .as_str()
                        .ok_or_else(forbidden)?,
                )?;
                // A reused ID can name entirely different targets. Do not
                // disclose a mismatch until the cached targets also pass.
                authorize_current_note(tx, policy, &record.target.uuid)?;
            }
        }
        if !absent_updates.iter().all(|target| {
            result.records.iter().any(|record| &record.target == *target)
        }) {
            return Err(forbidden());
        }
        if old_hash != hash {
            return Err(AgentError::new(
                "request_mismatch",
                "Request UUID was already used with another payload",
            ));
        }
        result.replayed = true;
        return Ok((hash, Some(result)));
    }
    if !absent_updates.is_empty() {
        return Err(forbidden());
    }
    Ok((hash, None))
}

pub(super) fn apply_in_transaction(
    tx: &Connection,
    policy: &AccessPolicy,
    request: &WriteGroup,
) -> Result<WriteResult, AgentError> {
    let (hash, cached) = preflight(tx, policy, request)?;
    if let Some(result) = cached { return Ok(result); }
    let committed: i64 = tx.query_row(
        "SELECT COALESCE(SUM(mutation_count),0) FROM agent_operations WHERE credential_id=?1 AND source='agent' AND committed_at_ms>?2",
        params![policy.credential_id,chrono::Utc::now().timestamp_millis()-60_000], |r| r.get(0))?;
    if committed + request.mutations.len() as i64 > MUTATIONS_PER_MINUTE {
        return Err(AgentError::new(
            "rate_limit",
            "Credential mutation quota exceeded",
        ));
    }

    let mut initial = BTreeMap::<RecordRef, Option<Snapshot>>::new();
    let mut creates = BTreeSet::new();
    // Validate every revision against pre-group state, including repeated
    // targets and task+child overlaps, before doing the first content write.
    for mutation in &request.mutations {
        store::validate_patch(mutation)?;
        if !initial.contains_key(&mutation.target) {
            let snapshot = match store::read(&tx, &mutation.target) {
                Ok(s) => Some(s),
                Err(e) if e.code == "not_found" && mutation.create => None,
                Err(e) => return Err(e),
            };
            initial.insert(mutation.target.clone(), snapshot);
        }
        let current = initial[&mutation.target].as_ref();
        if mutation.create {
            if current.is_some()
                || mutation.expected_revision.is_some()
                || !creates.insert(mutation.target.clone())
            {
                return Err(AgentError::new(
                    "conflict",
                    "Creation UUID already exists or repeats",
                ));
            }
        } else {
            let current =
                current.ok_or_else(|| AgentError::new("not_found", "Update target is absent"))?;
            if mutation.expected_revision.as_deref() != Some(store::digest(current)?.as_str()) {
                return Err(AgentError::new(
                    "conflict",
                    "Record changed since it was read",
                ));
            }
        }
    }
    let mut units = Vec::<(RecordRef, Option<Snapshot>)>::new();
    for mutation in &request.mutations {
        let unit = unit_target(mutation, initial[&mutation.target].as_ref())?;
        if units.iter().any(|(id, _)| id == &unit) {
            continue;
        }
        let before = match store::read(&tx, &unit) {
            Ok(s) => Some(s),
            Err(e) if e.code == "not_found" && creates.contains(&unit) => None,
            Err(e) => return Err(e),
        };
        units.push((unit, before));
    }

    // Create parents before children even if the group lists them in reverse.
    // Deferral is bounded by MAX_MUTATIONS; unrelated validation errors abort.
    let mut pending: Vec<_> = request.mutations.iter().filter(|m| m.create).collect();
    while !pending.is_empty() {
        let mut remaining = Vec::new();
        let old_len = pending.len();
        for mutation in pending {
            let result =
                store::new_snapshot(&tx, mutation).and_then(|s| store::write(&tx, &s, true));
            match result {
                Ok(()) => {}
                Err(e) if e.code == "not_found" => remaining.push(mutation),
                Err(e) => return Err(e),
            }
        }
        if remaining.len() == old_len {
            return Err(AgentError::new(
                "invalid",
                "Missing or cyclic creation relations",
            ));
        }
        pending = remaining;
    }
    for mutation in request.mutations.iter().filter(|m| !m.create) {
        let mut snapshot = store::read(&tx, &mutation.target)?;
        for (key, value) in mutation.fields.as_object().unwrap() {
            snapshot.fields[key] = value.clone();
        }
        store::write(&tx, &snapshot, false)?;
    }
    let records = request
        .mutations
        .iter()
        .map(|m| get_record(&tx, &m.target))
        .collect::<Result<Vec<_>, _>>()?;
    let result = WriteResult {
        operation_id: uuid::Uuid::new_v4().to_string(),
        records,
        replayed: false,
    };
    insert_operation(
        &tx,
        &result,
        Some((policy, request, &hash)),
        &request.label,
        request.mutations.len(),
    )?;
    for (order, (target, before)) in units.iter().enumerate() {
        // Task snapshots revalidate every live child, including unchanged
        // descendants of a checkbox reparented by this group.
        let after = store::read(&tx, target)?;
        insert_revision(&tx, &result.operation_id, order, before.as_ref(), &after)?;
    }
    Ok(result)
}

fn insert_operation(
    conn: &Connection,
    result: &WriteResult,
    agent: Option<(&AccessPolicy, &WriteGroup, &str)>,
    label: &str,
    count: usize,
) -> Result<(), AgentError> {
    let inserted = conn.execute(
        "INSERT INTO agent_operations(operation_id,credential_id,request_id,payload_hash,label,source,created_at,committed_at_ms,mutation_count,result_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![result.operation_id,agent.map(|(p,_,_)|p.credential_id.as_str()),agent.map(|(_,r,_)|r.request_id.as_str()),agent.map(|(_,_,h)|h),label,if agent.is_some(){"agent"}else{"user_undo"},store::now(),chrono::Utc::now().timestamp_millis(),count as i64,serde_json::to_string(result)?])?;
    require_journal_insert(inserted)
}

fn insert_revision(
    conn: &Connection,
    operation: &str,
    order: usize,
    before: Option<&Snapshot>,
    after: &Snapshot,
) -> Result<(), AgentError> {
    let inserted = conn.execute(
        "INSERT INTO agent_revisions(operation_id,unit_order,record_kind,record_uuid,before_json,after_json) VALUES(?1,?2,?3,?4,?5,?6)",
        params![operation,order as i64,after.target.kind.name(),after.target.uuid,serde_json::to_string(&before)?,serde_json::to_string(after)?])?;
    require_journal_insert(inserted)
}

fn require_journal_insert(inserted: usize) -> Result<(), AgentError> {
    if inserted != 1 {
        return Err(AgentError::new("storage", "Recovery history was not recorded"));
    }
    Ok(())
}

pub fn undo_operation(
    conn: &mut Connection,
    operation_id: &str,
) -> Result<WriteResult, AgentError> {
    undo_prepared(conn, operation_id, None, |result, _| Ok(result))
}
pub fn undo_record(
    conn: &mut Connection,
    operation_id: &str,
    target: &RecordRef,
) -> Result<WriteResult, AgentError> {
    undo_prepared(conn, operation_id, Some(target), |result, _| Ok(result))
}

pub(super) fn undo_prepared<T>(
    conn: &mut Connection,
    operation_id: &str,
    target: Option<&RecordRef>,
    prepare: impl FnOnce(WriteResult, BTreeSet<RecordRef>) -> Result<T, AgentError>,
) -> Result<T, AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let source: Option<String> = tx
        .query_row(
            "SELECT source FROM agent_operations WHERE operation_id=?1",
            [operation_id],
            |r| r.get(0),
        )
        .optional()?;
    match source.as_deref() {
        None => return Err(AgentError::new("not_found", "Operation does not exist")),
        Some("agent") => {}
        _ => {
            return Err(AgentError::new(
                "already_undone",
                "Undo operations cannot be undone; redo is not supported",
            ))
        }
    }
    let mut statement = tx.prepare("SELECT before_json,after_json,undone_by FROM agent_revisions WHERE operation_id=?1 ORDER BY unit_order DESC")?;
    let rows = statement
        .query_map([operation_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let mut selected = Vec::new();
    for (before, after, undone_by) in rows {
        let before: Option<Snapshot> = serde_json::from_str(&before)?;
        let after: Snapshot = serde_json::from_str(&after)?;
        if target.is_some_and(|t| {
            t != &after.target && !after.children.iter().any(|child| &child.target == t)
        }) {
            continue;
        }
        if undone_by.is_some() {
            return Err(AgentError::new(
                "already_undone",
                "A selected recovery unit was already undone; use remaining individual units",
            ));
        }
        let current = store::read(&tx, &after.target).map_err(|_| {
            AgentError::new(
                "conflict",
                "Record or parent is deleted, missing or changed",
            )
        })?;
        if current != after {
            return Err(AgentError::new(
                "conflict",
                "Later changes prevent automatic undo",
            ));
        }
        selected.push((before, after));
    }
    if selected.is_empty() {
        return Err(AgentError::new(
            "not_found",
            "Recovery unit does not belong to this operation",
        ));
    }
    let mut restored = Vec::new();
    let mut affected = BTreeSet::new();
    for (before, after) in &selected {
        let snapshot = match before {
            Some(before) => store::restore(&tx, before, after)?,
            None => store::tombstone(&tx, after)?,
        };
        affected.insert(snapshot.target.clone());
        affected.extend(after.children.iter().chain(&snapshot.children).map(|child| child.target.clone()));
        restored.push(snapshot);
    }
    let result = WriteResult {
        operation_id: uuid::Uuid::new_v4().to_string(),
        records: restored
            .iter()
            .map(Snapshot::record)
            .collect::<Result<Vec<_>, _>>()?,
        replayed: false,
    };
    insert_operation(&tx, &result, None, "Undo agent operation", restored.len())?;
    for (order, ((_, after), restored)) in selected.iter().zip(&restored).enumerate() {
        insert_revision(&tx, &result.operation_id, order, Some(after), restored)?;
        require_journal_insert(tx.execute("UPDATE agent_revisions SET undone_by=?1 WHERE operation_id=?2 AND record_kind=?3 AND record_uuid=?4 AND undone_by IS NULL",params![result.operation_id,operation_id,after.target.kind.name(),after.target.uuid])?)?;
    }
    let prepared = prepare(result, affected)?;
    tx.commit()?;
    Ok(prepared)
}
