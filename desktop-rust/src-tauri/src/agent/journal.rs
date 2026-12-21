//! Journal data for the exact embedded user window; never an MCP tool.
use super::{backup, dispatch::{CommittedChange, SyncState}, history, store, AgentError, HistoryEntry, RecordRef};
use crate::db::DbState;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use serde_json::Value;

const MAX_DETAIL_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;
const MAX_SNAPSHOT_CHILDREN: u64 = 512;
const SYNC_PAGE_SIZE: usize = 64;

pub(super) fn ensure_inspectable(conn: &Connection, operation_id: &str) -> Result<(), AgentError> {
    // The full page also needs its current snapshots. Reserve sufficient
    // room for an unchanged copy and for wire metadata before committing.
    let valid: bool = conn.query_row(
        "SELECT COALESCE(sum(octet_length(before_json)+octet_length(after_json)),0)<=?2
          AND COALESCE(max(max(octet_length(before_json),octet_length(after_json))),0)<=?3
          AND COALESCE(max(max(COALESCE(json_array_length(before_json,'$.children'),0),
             json_array_length(after_json,'$.children'))),0)<=?4
         FROM agent_revisions WHERE operation_id=?1",
        params![operation_id, 3 * 1024 * 1024, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_CHILDREN], |r| r.get(0),
    )?;
    if !valid {
        return Err(AgentError::new("result_too_large", "Recovery snapshots would exceed the journal display budget"));
    }
    Ok(())
}

#[derive(Serialize)]
struct Entry {
    #[serde(flatten)]
    summary: HistoryEntry,
    sync_status: String,
}

#[derive(Serialize)]
struct Page {
    entries: Vec<Entry>,
    next_before: Option<i64>,
    storage_bytes: i64,
    unread_count: i64,
}

pub(crate) fn list(conn: &Connection, before: Option<i64>, limit: Option<usize>) -> Result<String, AgentError> {
    let page = history::list_history(conn, before, limit)?;
    let entries = page.entries.into_iter().map(|summary| entry(conn, summary)).collect::<Result<_, _>>()?;
    Ok(serde_json::to_string(&Page {
        entries, next_before: page.next_before,
        storage_bytes: history::history_storage_bytes(conn)?, unread_count: unread_count(conn)?,
    })?)
}

fn entry(conn: &Connection, summary: HistoryEntry) -> Result<Entry, AgentError> {
    let status = sync_status(conn, &summary.operation_id)?;
    Ok(Entry { summary, sync_status: status.unwrap_or_else(|| SyncState::Pending.as_str().into()) })
}

pub(crate) fn unread_count(conn: &Connection) -> Result<i64, AgentError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM agent_operations WHERE source='agent' AND sequence >
         COALESCE((SELECT sequence FROM agent_journal_seen WHERE singleton=1),0)", [], |row| row.get(0),
    )?)
}

pub(crate) fn mark_seen(conn: &mut Connection, through: i64) -> Result<i64, AgentError> {
    if through < 0 {
        return Err(AgentError::new("invalid", "Invalid journal sequence"));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO agent_journal_seen(singleton,sequence) VALUES
         (1,min(?1,(SELECT COALESCE(max(sequence),0) FROM agent_operations)))
         ON CONFLICT(singleton) DO UPDATE SET sequence=max(excluded.sequence,sequence)", [through],
    )?;
    let count = unread_count(&tx)?;
    tx.commit()?;
    Ok(count)
}

#[derive(Serialize)]
struct Snapshot {
    target: RecordRef,
    lifecycle: String,
    fields: Value,
    children: Vec<Self>,
}

impl From<store::Snapshot> for Snapshot {
    fn from(snapshot: store::Snapshot) -> Self {
        Self { target: snapshot.target, lifecycle: snapshot.lifecycle,
            fields: snapshot.fields, children: snapshot.children.into_iter().map(Into::into).collect() }
    }
}

#[derive(Serialize)]
struct Revision {
    target: RecordRef,
    before: Option<Snapshot>,
    after: Snapshot,
    current: Option<Snapshot>,
    undo_status: &'static str,
    undone_by: Option<String>,
}

#[derive(Serialize)]
struct Detail {
    operation: Entry,
    revisions: Vec<Revision>,
}

pub(crate) fn detail(conn: &Connection, operation_id: &str) -> Result<String, AgentError> {
    store::valid_uuid(operation_id)?;
    let summary = conn.query_row(
        "SELECT o.sequence,o.operation_id,substr(o.label,1,200),o.source,o.created_at,o.mutation_count,count(r.operation_id),
         count(r.undone_by) FROM agent_operations o LEFT JOIN agent_revisions r USING(operation_id)
         WHERE o.operation_id=?1 GROUP BY o.sequence", [operation_id], |r| {
            Ok(HistoryEntry { sequence:r.get(0)?, operation_id:r.get(1)?, label:r.get(2)?,
                source:r.get(3)?, created_at:r.get(4)?, mutation_count:r.get(5)?, unit_count:r.get(6)?, undone_count:r.get(7)? })
        },
    ).optional()?.ok_or_else(|| AgentError::new("not_found", "Operation does not exist"))?;
    let too_large = || AgentError::new("result_too_large", "Recovery operation exceeds the display budget");
    let stored_bytes: usize = conn.query_row(
        "SELECT COALESCE(sum(octet_length(before_json)+octet_length(after_json)),0)
         FROM agent_revisions WHERE operation_id=?1", [operation_id], |r| r.get(0),
    )?;
    if stored_bytes > MAX_DETAIL_BYTES || summary.unit_count > history::MAX_MUTATIONS as i64 {
        return Err(too_large());
    }
    // The label is bounded to 200 characters above; reserve the envelope,
    // summary and metadata for all 20 units before allocating current views.
    let mut remaining = MAX_DETAIL_BYTES.saturating_sub(stored_bytes + 16 * 1024);
    let mut stmt = conn.prepare("SELECT before_json,after_json,undone_by FROM agent_revisions WHERE operation_id=?1 ORDER BY unit_order")?;
    let mut rows = stmt.query([operation_id])?;
    let mut revisions = Vec::new();
    while let Some(row) = rows.next()? {
        let before: Option<store::Snapshot> = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let after: store::Snapshot = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let undone_by: Option<String> = row.get(2)?;
        // Compare within the per-unit safety bound even when earlier units
        // have used up the response budget. Omission is not a conflict.
        let current = store::bounded_snapshot(conn, &after.target, MAX_SNAPSHOT_BYTES as u64, MAX_SNAPSHOT_CHILDREN);
        let undo_status = match (summary.source.as_str(), &undone_by, &current) {
            (source, _, _) if source != "agent" => "not_undoable",
            (_, Some(_), _) => "undone",
            (_, _, Ok(snapshot)) if snapshot == &after => "available",
            (_, _, Err(error)) if error.code == "result_too_large" => "unavailable",
            _ => "conflict",
        };
        let current = if let Ok(snapshot) = current.map(Snapshot::from) {
            let bytes = serde_json::to_vec(&snapshot)?.len();
            if bytes <= remaining {
                remaining -= bytes;
                Some(snapshot)
            } else {
                None
            }
        } else {
            None
        };
        revisions.push(Revision { target: after.target.clone(), before: before.map(Into::into),
            after: after.into(), current, undo_status, undone_by });
    }
    let text = serde_json::to_string(&Detail { operation: entry(conn, summary)?, revisions })?;
    if text.len() > MAX_DETAIL_BYTES { Err(too_large()) } else { Ok(text) }
}

pub(super) fn undo(
    db: &DbState, operation_id: &str, target: Option<&RecordRef>, live: impl Fn() -> bool,
) -> Result<(String, CommittedChange), AgentError> {
    store::valid_uuid(operation_id)?;
    if let Some(target) = target { store::valid_uuid(&target.uuid)?; }
    let mut conn = db.lock_recover();
    let closing = || AgentError::new("unavailable", "The application is closing");
    if !live() { return Err(closing()); }
    backup::ensure_profile_backup(&conn).map_err(|_| AgentError::new("backup", "Required recovery backup could not be verified"))?;
    if !live() { return Err(closing()); }
    history::undo_prepared(&mut conn, operation_id, target, |result, targets| {
        if !live() { return Err(closing()); }
        let change = CommittedChange { operation_id: result.operation_id, targets: targets.into_iter().collect() };
        let wire = serde_json::to_string(&change)?;
        if wire.len() > MAX_DETAIL_BYTES {
            return Err(AgentError::new("result_too_large", "Undo affects too many records"));
        }
        Ok((wire, change))
    })
}

pub(super) fn sync_status(conn: &Connection, operation_id: &str) -> Result<Option<String>, AgentError> {
    Ok(conn.query_row("SELECT status FROM agent_journal_sync WHERE operation_id=?1",
        [operation_id], |r| r.get(0)).optional()?)
}

/// No separate enqueue transaction: absence of an outcome on a committed
/// operation is the durable pending queue, including after process exit.
pub(super) fn pending_watermark(conn: &Connection) -> Result<Option<i64>, AgentError> {
    Ok(conn.query_row(
        "SELECT o.sequence FROM agent_operations o WHERE NOT EXISTS
         (SELECT 1 FROM agent_journal_sync s WHERE s.operation_id=o.operation_id)
         ORDER BY o.sequence DESC LIMIT 1", [], |r| r.get(0),
    ).optional()?)
}

pub(super) fn record_sync_page(conn: &mut Connection, after: i64, through: i64, status: SyncState) -> Result<Vec<(i64, String)>, AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pending = {
        let mut stmt = tx.prepare(
            "SELECT o.sequence,o.operation_id FROM agent_operations o
             WHERE o.sequence>?1 AND o.sequence<=?2 AND NOT EXISTS
             (SELECT 1 FROM agent_journal_sync s WHERE s.operation_id=o.operation_id)
             ORDER BY o.sequence LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![after, through, SYNC_PAGE_SIZE], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<Vec<(i64, String)>, _>>()?
    };
    for (_, id) in &pending {
        if tx.execute("INSERT INTO agent_journal_sync(operation_id,status) VALUES(?1,?2)", params![id, status.as_str()])? != 1 {
            return Err(AgentError::new("storage", "Journal sync outcome was not recorded"));
        }
    }
    tx.commit()?;
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent::{AccessPolicy, Mutation, RecordKind, WriteGroup}, db::{init_test_db, queries}};
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn omitted_current_snapshot_does_not_make_an_unchanged_unit_conflict() {
        let mut conn = init_test_db();
        let folder = queries::create_note_folder(&conn, "Folder", 0, None).unwrap();
        let mut mutations = Vec::new();
        for i in 0..6 {
            let body = if i == 4 { "a".repeat(300_000) } else { String::new() };
            let note = queries::create_note(&conn, folder.id.unwrap(), "Original", &body).unwrap();
            let target = RecordRef { kind: RecordKind::Note, uuid: note.uuid };
            let expected_revision = Some(store::get_record(&conn, &target).unwrap().revision);
            mutations.push(Mutation { target, expected_revision, create: false, fields: json!({"title":"Edited"}) });
        }
        let group = WriteGroup { request_id: Uuid::new_v4().to_string(), label: "Recovery test".into(), mutations };
        let policy = AccessPolicy { enabled: true, credential_id: "fixture".into(), modules: vec!["notes".into()], note_folder_uuids: vec![folder.uuid] };
        let outcome = history::apply_group(&mut conn, &policy, &group).unwrap();
        let grown = "x".repeat(1_900_000);
        for mutation in &group.mutations[..4] {
            conn.execute("UPDATE notes SET content=?1 WHERE uuid=?2", params![grown, mutation.target.uuid]).unwrap();
        }
        conn.execute("UPDATE notes SET content=?1 WHERE uuid=?2",
            params!["z".repeat(MAX_SNAPSHOT_BYTES + 1), group.mutations[5].target.uuid]).unwrap();
        let detail: Value = serde_json::from_str(&detail(&conn, &outcome.operation_id).unwrap()).unwrap();
        assert_eq!(detail["revisions"][0]["undo_status"], "conflict");
        assert!(detail["revisions"][4]["current"].is_null());
        assert_eq!(detail["revisions"][4]["undo_status"], "available");
        assert!(detail["revisions"][5]["current"].is_null());
        assert_eq!(detail["revisions"][5]["undo_status"], "unavailable");
        history::undo_record(&mut conn, &outcome.operation_id, &group.mutations[4].target).unwrap();
        assert_eq!(store::get_record(&conn, &group.mutations[4].target).unwrap().fields["title"], "Original");
    }
}
