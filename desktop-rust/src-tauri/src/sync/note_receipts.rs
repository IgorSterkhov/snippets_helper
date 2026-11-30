//! A server-confirmed tombstone may have to wait for child acknowledgements.
//! Store that fact in the same transaction as the ACK. SQLite triggers
//! invalidate it if any field of that note/folder subsequently changes.
use rusqlite::{params, Connection};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

pub(super) const TABLES: [&str; 2] = ["notes", "note_folders"];
pub(super) type Receipts = HashMap<String, HashSet<String>>;

pub(super) fn record(
    conn: &Connection,
    scope: &str,
    table: &str,
    uuid: &str,
) -> Result<(), String> {
    conn.execute(
        "INSERT OR IGNORE INTO sync_note_delete_receipts(scope,kind,uuid) VALUES(?1,?2,?3)",
        params![scope, table, uuid],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn known(conn: &Connection, scope: &str) -> Result<Receipts, String> {
    let mut stmt = conn
        .prepare("SELECT kind,uuid FROM sync_note_delete_receipts WHERE scope=?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([scope], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut known = Receipts::new();
    for row in rows {
        let (table, uuid) = row.map_err(|e| e.to_string())?;
        known.entry(table).or_default().insert(uuid);
    }
    Ok(known)
}

// Only owner-checked, non-quarantined local tombstones may participate.
pub(super) fn settle(
    conn: &Connection,
    scope: &str,
    visible: &Map<String, Value>,
) -> Result<Receipts, String> {
    let mut known = known(conn, scope)?;
    for (table, uuids) in &mut known {
        let visible: HashSet<_> = visible
            .get(table)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|r| r["is_deleted"] == true)
            .filter_map(|r| r["uuid"].as_str())
            .collect();
        uuids.retain(|uuid| visible.contains(uuid.as_str()));
    }
    for uuid in known.get("notes").into_iter().flatten() {
        conn.execute("DELETE FROM notes WHERE uuid=?1 AND sync_status='deleted'
            AND EXISTS(SELECT 1 FROM sync_note_delete_receipts WHERE scope=?2 AND kind='notes' AND uuid=?1)",
            params![uuid,scope]).map_err(|e|e.to_string())?;
    }
    let mut remaining = known.get("note_folders").cloned().unwrap_or_default();
    while !remaining.is_empty() {
        let mut removed = Vec::new();
        for uuid in &remaining {
            let count=conn.execute("DELETE FROM note_folders WHERE uuid=?1 AND sync_status='deleted'
                AND NOT EXISTS (SELECT 1 FROM notes n WHERE n.folder_id=note_folders.id)
                AND NOT EXISTS (SELECT 1 FROM note_folders f WHERE f.parent_id=note_folders.id)
                AND EXISTS(SELECT 1 FROM sync_note_delete_receipts WHERE scope=?2 AND kind='note_folders' AND uuid=?1)",params![uuid,scope]).map_err(|e|e.to_string())?;
            if count > 0 {
                removed.push(uuid.clone());
            }
        }
        if removed.is_empty() {
            break;
        }
        for uuid in removed {
            remaining.remove(&uuid);
        }
    }
    Ok(known)
}
