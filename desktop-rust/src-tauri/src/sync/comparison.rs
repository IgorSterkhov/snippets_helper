//! Local observations, not a source for publishing or replacing content.
use super::{protection::Blocked, session::Session};
use crate::db::note_recovery::HiddenNotes;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub(super) const MAX_SNAPSHOT: usize = 512 * 1024;
const FIELDS_NOTES: &[&str] = &[
    "title",
    "content",
    "folder_uuid",
    "is_pinned",
    "pinned_sort_order",
    "created_at",
    "updated_at",
    "is_deleted",
];
const FIELDS_SNIPPETS: &[&str] = &[
    "name",
    "value",
    "description",
    "links",
    "obsidian_note",
    "is_pinned",
    "pinned_sort_order",
    "updated_at",
    "is_deleted",
];
pub(super) fn fields(table: &str) -> Option<&'static [&'static str]> {
    match table {
        "notes" => Some(FIELDS_NOTES),
        "shortcuts" => Some(FIELDS_SNIPPETS),
        _ => None,
    }
}

fn endpoint(s: &Session) -> String {
    s.api_url.trim_end_matches('/').to_owned()
}
fn ca(s: &Session) -> String {
    s.ca_pem
        .as_ref()
        .map(|pem| hex::encode(Sha256::digest(pem)))
        .unwrap_or_default()
}
pub(super) fn scope(s: &Session, account: &str) -> String {
    json!([s.profile, endpoint(s), account]).to_string()
}

pub(super) fn epoch(c: &Connection, s: &Session) -> Result<Option<String>, String> {
    c.query_row(
        "SELECT epoch FROM sync_comparison_identity WHERE computer_id=?1",
        [&s.computer_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}
pub(super) fn witness(
    c: &Connection,
    s: &Session,
    account: &str,
    expected: Option<&str>,
) -> Result<String, String> {
    if epoch(c, s)?.as_deref() != expected {
        return Err("Verified sync account context changed while authenticating; retry".into());
    }
    c.execute("INSERT INTO sync_comparison_identity(computer_id,generation,profile,endpoint,ca_hash,account,epoch) VALUES(?1,?2,?3,?4,?5,?6,?7)
        ON CONFLICT(computer_id) DO UPDATE SET generation=excluded.generation,profile=excluded.profile,endpoint=excluded.endpoint,ca_hash=excluded.ca_hash,account=excluded.account,epoch=excluded.epoch
        WHERE generation!=excluded.generation OR profile!=excluded.profile OR endpoint!=excluded.endpoint OR ca_hash!=excluded.ca_hash OR account!=excluded.account",
        params![s.computer_id,s.generation,s.profile,endpoint(s),ca(s),account,uuid::Uuid::new_v4().to_string()]).map_err(|e|e.to_string())?;
    epoch(c, s)?.ok_or_else(|| "Missing verified account context".into())
}

pub(super) fn validate_page(changes: &Map<String, Value>, account: &str) -> Result<(), String> {
    for (table, rows) in changes {
        let mut seen = HashSet::new();
        for row in rows.as_array().ok_or("Invalid sync pull change list")? {
            let uuid = row["uuid"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Missing sync pull UUID")?;
            if !seen.insert(uuid) {
                return Err(format!("Ambiguous duplicate sync pull identity in {table}"));
            }
            // Current API omits user_id. Older fixtures may send the empty
            // owner; a supplied foreign or malformed explicit owner is unsafe.
            if row
                .get("user_id")
                .is_some_and(|v| !v.as_str().is_some_and(|s| s.is_empty() || s == account))
            {
                return Err(format!("Sync account conflict in incoming {table}"));
            }
        }
    }
    Ok(())
}

pub(super) fn snapshot(row: &Value, keys: &[&str]) -> Result<(&'static str, Option<String>), String> {
    // Bound copies before serialization. Unknown properties are never stored.
    let mut data = Map::new();
    let mut bytes = 0usize;
    for &key in keys {
        if let Some(v) = row.get(key) {
            if v.is_array() || v.is_object() {
                return Ok(("unavailable", None));
            }
            bytes = bytes.saturating_add(v.as_str().map_or(0, str::len));
            if bytes > MAX_SNAPSHOT {
                return Ok(("oversize", None));
            }
            data.insert(key.to_owned(), v.clone());
        }
    }
    let serialized = serde_json::to_string(&data).map_err(|e| e.to_string())?;
    if serialized.len() > MAX_SNAPSHOT {
        return Ok(("oversize", None));
    }
    Ok(("saved", Some(serialized)))
}

fn differing(local: &Value, remote: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|&k| {
        // The server may promote modification times. A clock difference, or a
        // missing wire property, is not evidence of differing saved content.
        if k == "updated_at" {
            return false;
        }
        let (Some(a), Some(b)) = (local.get(k), remote.get(k)) else {
            return false;
        };
        if a == b {
            return false;
        }
        if matches!(k, "is_pinned" | "is_deleted") {
            let flag = |v: &Value| {
                v.as_bool().or_else(|| match v.as_i64() {
                    Some(0) => Some(false),
                    Some(1) => Some(true),
                    _ => None,
                })
            };
            if let (Some(x), Some(y)) = (flag(a), flag(b)) {
                return x != y;
            }
        }
        if k == "created_at" {
            if let (Some(x), Some(y)) = (a.as_str(), b.as_str()) {
                let x = crate::db::queries::parse_dt(x);
                if x != Default::default() && x == crate::db::queries::parse_dt(y) {
                    return false;
                }
            }
        }
        true
    })
}

pub(super) fn observe(
    c: &Connection,
    scope: &str,
    account: &str,
    ids: &Blocked,
    pending: &Map<String, Value>,
    remote: Option<&Map<String, Value>>,
) -> Result<(), String> {
    if !ids.iter().any(|(t, _)| fields(t).is_some()) {
        return Ok(());
    }
    let hidden = HiddenNotes::load(c).map_err(|e| e.to_string())?;
    let local = super::protection::index(pending);
    let remote = remote.map(super::protection::index);
    for (table, uuid) in ids {
        let Some(keys) = fields(table) else {
            continue;
        };
        let Some(row) = local
            .get(table.as_str())
            .and_then(|rows| rows.get(uuid.as_str()))
            .copied()
        else {
            continue;
        };
        if hidden.contains(table, row) {
            continue;
        }
        if let Some(incoming) = &remote {
            if !incoming
                .get(table.as_str())
                .and_then(|r| r.get(uuid.as_str()))
                .is_some_and(|v| differing(row, v, keys))
            {
                continue;
            }
        }
        crate::agent::verify_sync_owner(c, table, uuid, account).map_err(|e| e.message)?;
        let existing = c
            .query_row(
                "SELECT id FROM sync_comparisons WHERE scope=?1 AND kind=?2 AND record_uuid=?3",
                params![scope, table, uuid],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let id = if let Some(id) = existing {
            id
        } else {
            let label: String = row[if table == "notes" { "title" } else { "name" }]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(80)
                .collect();
            let (status, body) = snapshot(row, keys)?;
            c.execute("INSERT INTO sync_comparisons(scope,kind,record_uuid,label,local_at,local_status,local_json)
            VALUES(?1,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now'),?5,?6) ON CONFLICT(scope,kind,record_uuid) DO NOTHING",
            params![scope,table,uuid,label,status,body]).map_err(|e|e.to_string())?;
            c.last_insert_rowid()
        };
        c.execute(
            "INSERT OR IGNORE INTO sync_comparison_holds(comparison_id) VALUES(?1)",
            [id],
        )
        .map_err(|e| e.to_string())?;
        if table == "notes" {
            if let Some(f) = row["folder_uuid"].as_str() {
                super::holds::remember_folder(c, id, f)?;
            }
        }
    }
    Ok(())
}

pub(super) fn fill_missing(
    c: &Connection,
    scope: &str,
    account: &str,
    changes: &Map<String, Value>,
) -> Result<(), String> {
    let mut stmt=c.prepare("SELECT kind,record_uuid FROM sync_comparisons WHERE scope=?1 AND remote_status='not_observed'").map_err(|e|e.to_string())?;
    let pending = stmt
        .query_map([scope], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    if pending.is_empty() {
        return Ok(());
    }
    let remote = super::protection::index(changes);
    for (t, u) in pending {
        if let Some(row) = remote.get(t.as_str()).and_then(|rows| rows.get(u.as_str())) {
            crate::agent::verify_sync_owner(c, &t, &u, account).map_err(|e| e.message)?;
            let (status, body) = snapshot(row, fields(&t).ok_or("Invalid comparison kind")?)?;
            c.execute("UPDATE sync_comparisons SET remote_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),remote_status=?1,remote_json=?2 WHERE scope=?3 AND kind=?4 AND record_uuid=?5 AND remote_status='not_observed'",params![status,body,scope,t,u]).map_err(|e|e.to_string())?;
        }
    }
    Ok(())
}

pub(super) fn verified(c: &Connection, s: &Session) -> Result<(String, String), String> {
    c.query_row("SELECT account,epoch FROM sync_comparison_identity WHERE computer_id=?1 AND generation=?2 AND profile=?3 AND endpoint=?4 AND ca_hash=?5",
        params![s.computer_id,s.generation,s.profile,endpoint(s),ca(s)],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|e|e.to_string())?.ok_or_else(||"No verified sync account for these settings".into())
}
// Caller holds one SQLite read transaction for both scope and content.
pub(crate) fn read_scoped(
    c: &Connection,
    computer: &str,
    id: Option<i64>,
    before: Option<i64>,
    context: Option<&str>,
    probe: bool,
) -> Result<Value, String> {
    let unavailable = "No verified sync account for these settings";
    let s = Session::capture(c, computer).map_err(|_| unavailable)?;
    let (account, epoch) = verified(c, &s)?;
    if (context.is_some() || id.is_some() || before.is_some() || probe)
        && context != Some(epoch.as_str())
    {
        return Err("Comparison context changed; refresh the saved list".into());
    }
    if probe {
        return Ok(json!({"context":epoch}));
    }
    let scope = scope(&s, &account);
    let summary = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
        Ok(
            json!({"id":r.get::<_,i64>(0)?,"kind":r.get::<_,String>(1)?,"record_uuid":r.get::<_,String>(2)?,
        "label":r.get::<_,String>(3)?,"local_at":r.get::<_,String>(4)?,"remote_at":r.get::<_,Option<String>>(5)?,
        "local_status":r.get::<_,String>(6)?,"remote_status":r.get::<_,String>(7)?,"paused":r.get::<_,bool>(8)?}),
        )
    };
    if let Some(id) = id {
        let (mut out,l,r)=c.query_row("SELECT id,kind,record_uuid,label,local_at,remote_at,local_status,remote_status,h.comparison_id IS NOT NULL,local_json,remote_json FROM sync_comparisons c LEFT JOIN sync_comparison_holds h ON h.comparison_id=c.id WHERE scope=?1 AND id=?2",
            params![scope,id],|r| Ok((summary(r)?,r.get::<_,Option<String>>(9)?,r.get::<_,Option<String>>(10)?))).optional().map_err(|e|e.to_string())?.ok_or("Comparison no longer available")?;
        for (k, v) in [("local", l), ("remote", r)] {
            out[k] = v
                .map(|v| serde_json::from_str(&v))
                .transpose()
                .map_err(|_| "Unreadable comparison")?
                .unwrap_or(Value::Null);
        }
        out["archives"]=json!(super::resolution::archives(c,id,before)?);
        return Ok(out);
    }
    let mut stmt=c.prepare("SELECT id,kind,record_uuid,label,local_at,remote_at,local_status,remote_status,h.comparison_id IS NOT NULL FROM sync_comparisons c LEFT JOIN sync_comparison_holds h ON h.comparison_id=c.id WHERE scope=?1 AND id<?2 ORDER BY id DESC LIMIT 30").map_err(|e|e.to_string())?;
    let rows = stmt
        .query_map(params![scope, before.unwrap_or(i64::MAX)], summary)
        .map_err(|e| e.to_string())?;
    Ok(
        json!({"context":epoch,"rows":rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e|e.to_string())?}),
    )
}

#[cfg(test)]
pub(super) fn read(
    c: &Connection,
    computer: &str,
    id: Option<i64>,
    before: Option<i64>,
) -> Result<Value, String> {
    let page = read_scoped(c, computer, None, None, None, false)?;
    if id.is_some() {
        return read_scoped(c, computer, id, None, page["context"].as_str(), false);
    }
    if before.is_some() {
        return Ok(
            read_scoped(c, computer, None, before, page["context"].as_str(), false)?["rows"]
                .clone(),
        );
    }
    Ok(page["rows"].clone())
}
