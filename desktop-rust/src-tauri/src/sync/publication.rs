//! The sync preflight and Share buttons are separate IPC calls. Never reread
//! unverified endpoint/credentials or publish a different saved revision.
use super::{comparison, session::Session};
use crate::db::note_recovery::HiddenNotes;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

const STALE:&str="This record or sync account changed, or sync is paused. Save and sync this record before publishing.";

pub(super) fn proof(
    c: &Connection,
    s: &Session,
    table: &str,
    uuid: &str,
) -> Result<String, String> {
    let (account, epoch) = comparison::verified(c, s)?;
    let sql=match table {
        "notes"=>"SELECT json_array(n.title,n.content,f.uuid,n.is_pinned,n.pinned_sort_order,n.created_at,n.updated_at) FROM notes n JOIN note_folders f ON f.id=n.folder_id WHERE n.uuid=?1 AND n.user_id=?2 AND n.sync_status='synced'",
        "shortcuts"=>"SELECT json_array(name,value,description,links,obsidian_note,is_pinned,pinned_sort_order,updated_at) FROM shortcuts WHERE uuid=?1 AND user_id=?2 AND sync_status='synced'",
        _=>return Err("Invalid publication prerequisite".into())
    };
    let paused=c.query_row("SELECT EXISTS(SELECT 1 FROM sync_comparisons c JOIN sync_comparison_holds h ON h.comparison_id=c.id WHERE c.scope=?1 AND c.kind=?2 AND c.record_uuid=?3)",params![comparison::scope(s,&account),table,uuid],|r|r.get::<_,bool>(0)).map_err(|e|e.to_string())?;
    if paused {
        return Err("Sync paused for this record. Its public link is unchanged.".into());
    }
    if table == "notes"
        && HiddenNotes::load(c)
            .map_err(|e| e.to_string())?
            .notes
            .contains(uuid)
    {
        return Err(STALE.into());
    }
    crate::agent::verify_sync_owner(c, table, uuid, &account).map_err(|_| STALE)?;
    let revision: String = c
        .query_row(sql, params![uuid, account], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or(STALE)?;
    let mut hash = Sha256::new();
    hash.update(
        serde_json::json!([epoch, table, uuid])
            .to_string()
            .as_bytes(),
    );
    hash.update(revision.as_bytes());
    Ok(hex::encode(hash.finalize()))
}

pub(crate) struct Admission {
    pub url: String,
    pub key: String,
    pub ca: Option<Vec<u8>>,
}

pub(crate) fn admit(
    c: &mut Connection,
    computer: &str,
    item_type: &str,
    uuid: &str,
    expected: Option<&str>,
) -> Result<Admission, String> {
    let table = match item_type {
        "note" => "notes",
        "shortcut" => "shortcuts",
        _ => return Err("Unsupported publication type".into()),
    };
    let expected = expected.ok_or(STALE)?;
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let s = Session::capture(&tx, computer)?;
    if proof(&tx, &s, table, uuid)? != expected {
        return Err(STALE.into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Admission {
        url: s.api_url.trim_end_matches('/').into(),
        key: s.api_key,
        ca: s.ca_pem,
    })
}
