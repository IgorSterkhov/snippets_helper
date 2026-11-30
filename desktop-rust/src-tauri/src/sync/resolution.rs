//! Local-only conflict resolution. Inputs to writes come from native reads,
//! not form values. No client, publisher, sync cursor or file I/O here.
use super::{comparison, session::Session};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

const STORE: &str = "Could not save the resolution. No partial change was applied.";
const FOLDER: &str =
    "The note folder or its parent is unavailable, ambiguous or belongs to a different account.";
const STALE: &str = "The versions changed. Check current versions again; nothing was applied.";
pub(super) const INCOMPLETE: &str = "Only complete, live, readable versions can be accepted.";
const NOW: &str = "%Y-%m-%d %H:%M:%S%.f";

fn folder_id(c: &Connection, u: &str) -> Result<i64, String> {
    c.query_row(
        "SELECT min(id) FROM note_folders WHERE uuid=?1 HAVING count(*)=1",
        [u],
        |r| r.get(0),
    )
    .map_err(|_| FOLDER.into())
}
pub(super) fn folder_chain(
    c: &Connection,
    mut id: i64,
    account: &str,
) -> Result<Vec<String>, String> {
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    loop {
        if path.len() >= 128 || !seen.insert(id) {
            return Err(FOLDER.into());
        }
        let (u,parent):(String,Option<i64>)=c.query_row("SELECT uuid,parent_id FROM note_folders WHERE id=?1 AND user_id=?2 AND sync_status IN ('synced','pending')",params![id,account],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|_|FOLDER)?;
        if u.is_empty() || folder_id(c, &u)? != id {
            return Err(FOLDER.into());
        }
        path.push(u);
        if let Some(p) = parent {
            id = p;
        } else {
            return Ok(path);
        }
    }
}

// Numeric server IDs are not local identities, and can collide across devices.
fn wire_path(c: &Connection, page: &Value, expected: &[String]) -> bool {
    let Some(rows) = page["changes"]["note_folders"].as_array() else {
        return false;
    };
    let mut by_uuid = HashMap::new();
    let mut by_number = HashMap::new();
    for row in rows {
        if let Some(u) = row["uuid"].as_str() {
            by_uuid.insert(u, row);
        }
        if let Some(n) = row["id"].as_i64() {
            by_number
                .entry(n)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(row));
        }
    }
    expected.iter().enumerate().all(|(i, u)| {
        let Some(r) = by_uuid.get(u.as_str()) else {
            return false;
        };
        if r["is_deleted"] != false {
            return false;
        }
        let next = expected.get(i + 1).map(String::as_str);
        let parent = match r.get("parent_id") {
            Some(Value::Null) => None,
            Some(n) => {
                let Some(p) = n.as_i64().and_then(|n| by_number.get(&n)).and_then(|r| *r) else {
                    return false;
                };
                let Some(u) = p["uuid"].as_str() else {
                    return false;
                };
                // Normal pull still applies note_folders.parent_id numerically.
                // Do not release the fence into a known incompatible replay.
                if folder_id(c, u).ok() != n.as_i64() {
                    return false;
                }
                Some(u)
            }
            None => return false,
        };
        parent == next
            && r.get("parent_uuid")
                .is_none_or(|v| v.as_str() == next && (v.is_string() || v.is_null()))
    })
}

fn timestamp(v: &Value) -> Option<String> {
    let dt = crate::db::queries::parse_dt(v.as_str()?);
    (dt != Default::default()).then(|| dt.format(NOW).to_string())
}
fn flag(v: &Value) -> Option<bool> {
    v.as_bool().or_else(|| match v.as_i64() {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    })
}
fn complete(kind: &str, v: &Value) -> bool {
    if flag(&v["is_deleted"]) != Some(false)
        || flag(&v["is_pinned"]).is_none()
        || v["pinned_sort_order"]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .is_none()
        || timestamp(&v["updated_at"]).is_none()
    {
        return false;
    }
    match kind {
        "notes" => {
            ["title", "content", "folder_uuid"]
                .iter()
                .all(|k| v[k].is_string())
                && timestamp(&v["created_at"]).is_some()
        }
        "shortcuts" => {
            ["name", "value", "description", "links", "obsidian_note"]
                .iter()
                .all(|k| v[k].is_string())
                && serde_json::from_str::<Value>(v["links"].as_str().unwrap_or("")).is_ok_and(|l| {
                    l.as_array().is_some_and(|a| {
                        a.iter().all(|link| {
                            link["url"].is_string()
                                && link.get("title").is_none_or(Value::is_string)
                        })
                    })
                })
        }
        _ => false,
    }
}

pub(super) fn proof(
    c: &Connection,
    id: i64,
    ctx: &str,
    local_id: i64,
    kind: &str,
    uuid: &str,
    account: &str,
    local: &Value,
    remote: &Value,
    page: &Value,
) -> Result<String, String> {
    if !complete(kind, local) || !complete(kind, remote) {
        return Err(INCOMPLETE.into());
    }
    let mut paths = Vec::new();
    if kind == "notes" {
        for side in [local, remote] {
            paths.push(folder_chain(
                c,
                folder_id(c, side["folder_uuid"].as_str().ok_or(FOLDER)?)?,
                account,
            )?);
        }
        if !wire_path(c, page, &paths[1]) {
            return Err(FOLDER.into());
        }
    }
    static SECRET: OnceLock<uuid::Uuid> = OnceLock::new();
    let mut hash = Sha256::new();
    hash.update(SECRET.get_or_init(uuid::Uuid::new_v4).as_bytes());
    hash.update(json!([ctx, id, local_id, kind, uuid, account, local, remote, paths]).to_string());
    Ok(hex::encode(hash.finalize()))
}

fn write_row(
    c: &Connection,
    kind: &str,
    u: &str,
    account: &str,
    body: &Value,
    new_copy: bool,
    folder: Option<i64>,
) -> Result<(), String> {
    let text = |k: &str| body[k].as_str().ok_or(INCOMPLETE);
    let updated = if new_copy {
        chrono::Utc::now().naive_utc().format(NOW).to_string()
    } else {
        timestamp(&body["updated_at"]).ok_or(INCOMPLETE)?
    };
    let pin = flag(&body["is_pinned"]).ok_or(INCOMPLETE)?;
    let order = body["pinned_sort_order"].as_i64().ok_or(INCOMPLETE)?;
    let label = |s: &str| {
        if new_copy {
            format!("{s} (recovered)")
        } else {
            s.to_owned()
        }
    };
    let n=match kind{
        "notes"=>c.execute(if new_copy{
            "INSERT INTO notes(uuid,user_id,folder_id,title,content,created_at,updated_at,is_pinned,pinned_sort_order,sync_status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'pending')"
        }else{
            "UPDATE notes SET folder_id=?3,title=?4,content=?5,created_at=?6,updated_at=?7,is_pinned=?8,pinned_sort_order=?9,sync_status='synced' WHERE uuid=?1 AND user_id=?2"
        },params![u,account,folder.ok_or(FOLDER)?,label(text("title")?),text("content")?,timestamp(&body["created_at"]).ok_or(INCOMPLETE)?,updated,pin,order]),
        "shortcuts"=>c.execute(if new_copy{
            "INSERT INTO shortcuts(uuid,user_id,name,value,description,links,obsidian_note,updated_at,is_pinned,pinned_sort_order,sync_status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending')"
        }else{
            "UPDATE shortcuts SET name=?3,value=?4,description=?5,links=?6,obsidian_note=?7,updated_at=?8,is_pinned=?9,pinned_sort_order=?10,sync_status='synced' WHERE uuid=?1 AND user_id=?2"
        },params![u,account,label(text("name")?),text("value")?,text("description")?,text("links")?,text("obsidian_note")?,updated,pin,order]),
        _=>return Err(INCOMPLETE.into())
    }.map_err(|_|STORE)?;
    if n != 1 {
        return Err(STORE.into());
    }
    Ok(())
}

// Already inside the same transaction that re-read the local row and proof.
pub(super) fn adopt(
    c: &Connection,
    s: &Session,
    id: i64,
    ctx: &str,
    kind: &str,
    u: &str,
    account: &str,
    local: &Value,
    remote: &Value,
    proof: Option<&str>,
    requested: &str,
) -> Result<Value, String> {
    if proof != Some(requested) {
        return Err(STALE.into());
    }
    c.execute("INSERT INTO sync_resolution_archives(comparison_id,saved_at,preimage) VALUES(?1,strftime('%Y-%m-%dT%H:%M:%fZ','now'),?2)",params![id,local.to_string()]).map_err(|_|STORE)?;
    let archive_id = c.last_insert_rowid();
    let folder = remote["folder_uuid"]
        .as_str()
        .map(|u| folder_id(c, u))
        .transpose()?;
    write_row(c, kind, u, account, remote, false, folder)?;
    if c.execute(
        "DELETE FROM sync_comparison_holds WHERE comparison_id=?1",
        [id],
    )
    .map_err(|_| STORE)?
        != 1
    {
        return Err(STALE.into());
    }
    let epoch = uuid::Uuid::new_v4().to_string();
    c.execute("UPDATE sync_comparison_identity SET epoch=lower(hex(randomblob(16))) WHERE profile=?1 AND endpoint=?2 AND account=?3 AND computer_id!=?4",params![s.profile,s.api_url.trim_end_matches('/'),account,s.computer_id]).map_err(|_|STORE)?;
    if c.execute(
        "UPDATE sync_comparison_identity SET epoch=?1 WHERE computer_id=?2 AND epoch=?3",
        params![epoch, s.computer_id, ctx],
    )
    .map_err(|_| STORE)?
        != 1
    {
        return Err(STALE.into());
    }
    Ok(json!({"context":epoch,"archive_id":archive_id,"kind":kind,"uuid":u}))
}

pub(super) fn archives(c: &Connection, id: i64, before: Option<i64>) -> Result<Vec<Value>, String> {
    let mut stmt=c.prepare("SELECT id,saved_at,restored_uuid IS NOT NULL FROM sync_resolution_archives WHERE comparison_id=?1 AND id<?2 ORDER BY id DESC LIMIT 10").map_err(|_|STORE)?;
    let items=stmt.query_map(params![id,before.unwrap_or(i64::MAX)],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"at":r.get::<_,String>(1)?,"restored":r.get::<_,bool>(2)?}))).map_err(|_|STORE)?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_|STORE)?;
    Ok(items)
}

pub(crate) fn restore(
    c: &Connection,
    computer: &str,
    id: i64,
    context: &str,
    archive: i64,
) -> Result<Value, String> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| STORE)?;
    let s = Session::capture(&tx, computer).map_err(|_| super::live_comparison::CONTEXT)?;
    let (account, epoch) =
        comparison::verified(&tx, &s).map_err(|_| super::live_comparison::CONTEXT)?;
    if epoch != context {
        return Err(super::live_comparison::CONTEXT.into());
    }
    let (kind,raw,done):(String,String,Option<String>)=tx.query_row("SELECT c.kind,a.preimage,a.restored_uuid FROM sync_resolution_archives a JOIN sync_comparisons c ON c.id=a.comparison_id WHERE c.scope=?1 AND c.id=?2 AND a.id=?3",params![comparison::scope(&s,&account),id,archive],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(|_|STORE)?.ok_or(super::live_comparison::CONTEXT)?;
    if let Some(u) = done {
        return Ok(json!({"uuid":u,"kind":kind,"created":false}));
    }
    let pre: Value = serde_json::from_str(&raw).map_err(|_| STORE)?;
    if !complete(&kind, &pre) {
        return Err(INCOMPLETE.into());
    }
    let folder = if kind == "notes" {
        let original = folder_id(&tx, pre["folder_uuid"].as_str().ok_or(FOLDER)?);
        Some(
            match original.and_then(|id| folder_chain(&tx, id, &account).map(|_| id)) {
                Ok(id) => id,
                Err(_) => {
                    tx.execute("INSERT INTO note_folders(name,uuid,user_id,updated_at,sync_status) VALUES('Recovered notes',?1,?2,strftime('%Y-%m-%d %H:%M:%f','now'),'pending')",params![uuid::Uuid::new_v4().to_string(),account]).map_err(|_|STORE)?;
                    tx.last_insert_rowid()
                }
            },
        )
    } else {
        None
    };
    let u = uuid::Uuid::new_v4().to_string();
    write_row(&tx, &kind, &u, &account, &pre, true, folder)?;
    if tx.execute("UPDATE sync_resolution_archives SET restored_uuid=?1 WHERE id=?2 AND restored_uuid IS NULL",params![u,archive]).map_err(|_|STORE)?!=1{return Err(STORE.into());}
    tx.commit().map_err(|_| STORE)?;
    Ok(json!({"uuid":u,"kind":kind,"created":true}))
}
