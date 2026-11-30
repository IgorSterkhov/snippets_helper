//! Pending local content wins no timestamp contest: unresolved pulls fail atomically.
use super::client::SyncClient;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

pub(super) type Rows<'a> = HashMap<&'a str, HashMap<&'a str, &'a Value>>;

pub(super) fn index(changes: &Map<String, Value>) -> Rows<'_> {
    changes
        .iter()
        .map(|(table, rows)| {
            (
                table.as_str(),
                rows.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| {
                        row.get("uuid")
                            .and_then(Value::as_str)
                            .map(|uuid| (uuid, row))
                    })
                    .collect(),
            )
        })
        .collect()
}

pub(super) fn protected_table(table: &str) -> bool {
    matches!(
        table,
        "note_folders" | "notes" | "shortcuts" | "tasks" | "task_checkboxes" | "task_links"
    )
}

pub(super) fn task_uuid(
    conn: &Connection,
    table: &str,
    uuid: &str,
) -> Result<Option<String>, String> {
    if table == "tasks" {
        return Ok(Some(uuid.to_owned()));
    }
    if !matches!(table, "task_checkboxes" | "task_links") {
        return Ok(None);
    }
    conn.query_row(
        &format!("SELECT t.uuid FROM {table} c JOIN tasks t ON t.id=c.task_id WHERE c.uuid=?1"),
        [uuid],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(super) fn changed_tasks(
    conn: &Connection,
    sent: &Rows<'_>,
    current: &Rows<'_>,
) -> Result<HashSet<String>, String> {
    let mut changed = HashSet::new();
    for table in ["tasks", "task_checkboxes", "task_links"] {
        for (&uuid, &row) in current.get(table).into_iter().flat_map(|rows| rows.iter()) {
            let unchanged = sent
                .get(table)
                .and_then(|rows| rows.get(uuid))
                .is_some_and(|sent| *sent == row);
            if !unchanged {
                if let Some(uuid) = row.get("uuid").and_then(Value::as_str) {
                    if let Some(task) = task_uuid(conn, table, uuid)? {
                        changed.insert(task);
                    }
                }
            }
        }
    }
    Ok(changed)
}

pub(super) fn ack_matches(
    conn: &Connection,
    table: &str,
    row: &Value,
    current: &Rows<'_>,
    changed: &HashSet<String>,
) -> Result<bool, String> {
    if !protected_table(table) {
        return Ok(true);
    }
    if !current
        .get(table)
        .and_then(|rows| rows.get(row["uuid"].as_str().unwrap_or("")))
        .is_some_and(|current| *current == row)
    {
        return Ok(false);
    }
    if let Some(uuid) = row.get("uuid").and_then(Value::as_str) {
        if task_uuid(conn, table, uuid)?.is_some_and(|task| changed.contains(&task)) {
            return Ok(false);
        }
    }
    Ok(true)
}

// Compare complete stored content, resolving local FKs to the wire UUIDs.
// This is NOT a timestamp-based own-echo guess: pending live rows never qualify.
// Downloaded tombstones and unchanged synced members of a dirty task aggregate
// may replay without changing the pending member or its lifecycle/relations.
fn unchanged_existing(
    conn: &Connection,
    table: &str,
    incoming: &Value,
    account: Option<&str>,
) -> Result<bool, String> {
    use rusqlite::types::Value as SqlValue;
    let Some(uuid) = incoming.get("uuid").and_then(Value::as_str) else {
        return Ok(false);
    };
    let fields = super::schema::data_columns(table);
    if fields.is_empty() {
        return Ok(false);
    }
    let mut keys = Vec::new();
    let mut expressions = Vec::new();
    for field in fields.iter().copied().chain(["user_id", "sync_status"]) {
        let relation = match (table, field) {
            ("notes", "folder_id") => Some(("note_folders", "folder_uuid")),
            ("note_folders", "parent_id") if incoming.get("parent_uuid").is_some() => {
                Some(("note_folders", "parent_uuid"))
            }
            ("tasks", "category_id") => Some(("task_categories", "category_uuid")),
            ("tasks", "status_id") => Some(("task_statuses", "status_uuid")),
            ("task_checkboxes" | "task_links", "task_id") => Some(("tasks", "task_uuid")),
            ("task_checkboxes", "parent_id") => Some(("task_checkboxes", "parent_uuid")),
            _ => None,
        };
        if let Some((parent, key)) = relation {
            expressions.push(format!(
                "(SELECT uuid FROM {parent} WHERE id=local.{field})"
            ));
            keys.push(key);
        } else {
            expressions.push(format!("local.{field}"));
            keys.push(field);
        }
    }
    let sql = format!(
        "SELECT {} FROM {table} local WHERE uuid=?1",
        expressions.join(",")
    );
    let local: Option<Vec<SqlValue>> = conn
        .query_row(&sql, [uuid], |r| {
            (0..keys.len()).map(|i| r.get(i)).collect()
        })
        .optional()
        .map_err(|e| e.to_string())?;
    let Some(local) = local else {
        return Ok(false);
    };
    for (key, value) in keys.into_iter().zip(local) {
        let candidate = incoming.get(key);
        let equal = match (key, value) {
            ("sync_status", SqlValue::Text(status)) => {
                let deleted = incoming
                    .get("is_deleted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                (status == "deleted" && deleted) || (status == "synced" && !deleted)
            }
            ("user_id", SqlValue::Text(owner)) => {
                candidate.and_then(Value::as_str).or(account).unwrap_or("") == owner
            }
            (_, SqlValue::Null) => candidate.is_none_or(Value::is_null),
            (_, SqlValue::Integer(value)) => candidate.is_some_and(|c| {
                c.as_i64() == Some(value) || c.as_bool().map(i64::from) == Some(value)
            }),
            ("created_at", SqlValue::Text(value)) => {
                candidate.and_then(Value::as_str).is_some_and(|c| {
                    c == value
                        || (crate::db::queries::parse_dt(c) != Default::default()
                            && crate::db::queries::parse_dt(c)
                                == crate::db::queries::parse_dt(&value))
                })
            }
            (_, SqlValue::Text(value)) => candidate.and_then(Value::as_str) == Some(value.as_str()),
            _ => false,
        };
        if !equal {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn pending_dependents(
    conn: &Connection,
    table: &str,
    uuid: &str,
) -> Result<bool, String> {
    let sql = match table {
        "note_folders" => "WITH RECURSIVE folders(id) AS (SELECT id FROM note_folders WHERE uuid=?1 UNION SELECT f.id FROM note_folders f JOIN folders p ON f.parent_id=p.id) SELECT EXISTS(SELECT 1 FROM notes WHERE folder_id IN folders AND sync_status IN ('pending','deleted'))",
        "task_categories" => "SELECT EXISTS(SELECT 1 FROM tasks t JOIN task_categories p ON p.id=t.category_id WHERE p.uuid=?1 AND (t.sync_status IN ('pending','deleted') OR EXISTS(SELECT 1 FROM task_checkboxes c WHERE c.task_id=t.id AND c.sync_status IN ('pending','deleted')) OR EXISTS(SELECT 1 FROM task_links c WHERE c.task_id=t.id AND c.sync_status IN ('pending','deleted'))))",
        "task_statuses" => "SELECT EXISTS(SELECT 1 FROM tasks t JOIN task_statuses p ON p.id=t.status_id WHERE p.uuid=?1 AND (t.sync_status IN ('pending','deleted') OR EXISTS(SELECT 1 FROM task_checkboxes c WHERE c.task_id=t.id AND c.sync_status IN ('pending','deleted')) OR EXISTS(SELECT 1 FROM task_links c WHERE c.task_id=t.id AND c.sync_status IN ('pending','deleted'))))",
        _ => return Ok(false),
    };
    conn.query_row(sql, [uuid], |r| r.get(0))
        .map_err(|e| e.to_string())
}

pub(super) fn preflight_pull(
    client: &SyncClient,
    conn: &Connection,
    result: &Value,
    account: Option<&str>,
) -> Result<(), String> {
    let blocked = pull_conflicts(client, conn, result, account)?;
    if let Some((table, uuid)) = blocked.into_iter().next() {
        return Err(format!("Sync conflict: incoming {table}/{uuid} affects pending local content; pull and cursor unchanged"));
    }
    Ok(())
}

pub(super) type Blocked = std::collections::BTreeSet<(String, String)>;

pub(super) fn pull_conflicts(
    client: &SyncClient,
    conn: &Connection,
    result: &Value,
    account: Option<&str>,
) -> Result<Blocked, String> {
    let mut blocked = Blocked::new();
    let Some(incoming) = result.get("changes").and_then(Value::as_object) else {
        return Ok(blocked);
    };
    let (pending, _, _) = client.collect_pending(conn)?;
    let mut protected_tasks = HashSet::new();
    for table in ["tasks", "task_checkboxes", "task_links"] {
        for row in pending
            .get(table)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(uuid) = row["uuid"].as_str() {
                if let Some(task) = task_uuid(conn, table, uuid)? {
                    protected_tasks.insert(task);
                }
            }
        }
    }
    let pending = index(&pending);
    for (table, rows) in incoming {
        for row in rows.as_array().into_iter().flatten() {
            let Some(uuid) = row.get("uuid").and_then(Value::as_str) else {
                continue;
            };
            let local = pending.get(table.as_str()).and_then(|rows| rows.get(uuid));
            if protected_table(table) {
                let previous_task = task_uuid(conn, table, uuid)?;
                let incoming_task = if table == "tasks" {
                    Some(uuid)
                } else {
                    row.get("task_uuid").and_then(Value::as_str)
                };
                if local.is_some()
                    || previous_task.is_some_and(|t| protected_tasks.contains(&t))
                    || incoming_task.is_some_and(|t| protected_tasks.contains(t))
                {
                    if unchanged_existing(conn, table, row, account)? {
                        continue;
                    }
                    blocked.insert((table.clone(), uuid.to_owned()));
                }
            }
            // Parent metadata echoes are harmless. A parent tombstone is not:
            // it invalidates a pending note/task's lifecycle and recovery unit.
            if row.get("is_deleted").and_then(Value::as_bool) == Some(true) {
                if pending_dependents(conn, table, uuid)?
                    && !unchanged_existing(conn, table, row, account)?
                {
                    blocked.insert((table.clone(), uuid.to_owned()));
                }
            }
        }
    }
    Ok(blocked)
}
