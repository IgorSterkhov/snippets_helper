//! Profile-local access settings. Never exposed as MCP operations.
use super::{store, AccessPolicy, AgentError};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use serde::Serialize;
use std::collections::BTreeSet;
#[cfg(test)]
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub(super) const MAX_FOLDERS: usize = 512;
#[cfg(test)]
const SECRET_LEN: usize = 64;

// A session retains the identity, not the presented secret. A new credential
// always has a fresh ID, and disabling clears it, even if re-enabled later.
pub(super) struct Session {
    profile_id: String,
    credential_id: String,
}

pub(super) struct StoredAccess {
    pub enabled: bool,
    pub modules: Vec<String>,
    pub folders: Vec<String>,
    pub has_credential: bool,
}

#[derive(Serialize)]
pub(crate) struct SelectableFolder {
    pub uuid: String,
    name: String,
    parent_name: Option<String>,
}

pub(super) fn folder_choices(
    conn: &Connection,
    saved: &[String],
) -> Result<(Vec<SelectableFolder>, bool), AgentError> {
    // Put previously selected live folders first so none disappear at the
    // cap. A UUID that refers to two rows (even a tombstone) is ambiguous.
    let mut stmt = conn.prepare(
        "SELECT f.uuid,
                CASE WHEN octet_length(f.name)<=8192 THEN substr(f.name,1,200) ELSE '…' END,
                CASE WHEN octet_length(p.name)<=8192 THEN substr(p.name,1,200) END
         FROM note_folders f LEFT JOIN note_folders p ON p.id=f.parent_id AND p.sync_status!='deleted'
         WHERE f.sync_status!='deleted' AND octet_length(f.uuid)=36 AND length(f.uuid)=36
           AND substr(f.uuid,9,1)='-' AND substr(f.uuid,14,1)='-'
           AND substr(f.uuid,19,1)='-' AND substr(f.uuid,24,1)='-'
           AND length(replace(f.uuid,'-',''))=32
           AND replace(f.uuid,'-','') NOT GLOB '*[^0-9a-f]*'
           AND f.uuid IN (SELECT uuid FROM note_folders GROUP BY uuid HAVING count(*)=1)
         ORDER BY (f.uuid IN (SELECT value FROM json_each(?1))) DESC, f.sort_order,
                  substr(f.name,1,200) COLLATE NOCASE, f.uuid
         LIMIT ?2",
    )?;
    let mut folders = stmt
        .query_map(params![serde_json::to_string(saved)?, (MAX_FOLDERS + 1) as i64], |row| {
            Ok(SelectableFolder {
                uuid: row.get(0)?,
                name: row.get(1)?,
                parent_name: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let truncated = folders.len() > MAX_FOLDERS;
    folders.truncate(MAX_FOLDERS);
    Ok((folders, truncated))
}

pub(super) fn settings(conn: &Connection) -> Result<StoredAccess, AgentError> {
    let row = conn
        .query_row(
            "SELECT enabled,modules,note_folders,credential_id IS NOT NULL
         FROM agent_mcp_access WHERE singleton=1",
            [],
            |r| {
                Ok((
                    r.get::<_, bool>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?;
    let (enabled, modules, folders, has_credential) = match row {
        None => (false, Vec::new(), Vec::new(), false),
        Some((enabled, modules, folders, has_credential)) => {
            let modules = serde_json::from_str(&modules).map_err(|_| invalid_scopes())?;
            let folders = serde_json::from_str(&folders).map_err(|_| invalid_scopes())?;
            (enabled, modules, folders, enabled && has_credential)
        }
    };
    validate_scopes(&modules, &folders)?;
    Ok(StoredAccess {
        enabled,
        modules,
        folders,
        has_credential,
    })
}

fn denied() -> AgentError {
    AgentError::new(
        "unauthorized",
        "MCP access is disabled or the credential is invalid",
    )
}

fn invalid_scopes() -> AgentError {
    AgentError::new("invalid", "Invalid MCP module or folder permissions")
}

fn validate_scopes(modules: &[String], folders: &[String]) -> Result<(), AgentError> {
    if modules.len() > 3
        || folders.len() > MAX_FOLDERS
        || modules
            .iter()
            .any(|m| !matches!(m.as_str(), "notes" | "snippets" | "tasks"))
        || modules.iter().collect::<BTreeSet<_>>().len() != modules.len()
        || folders.iter().collect::<BTreeSet<_>>().len() != folders.len()
        || folders.iter().any(|f| store::valid_uuid(f).is_err())
    {
        return Err(invalid_scopes());
    }
    Ok(())
}

/// Trusted caller only. Contents and existing credential are not returned.
pub(super) fn configure(
    conn: &mut Connection,
    enabled: bool,
    modules: &[String],
    folders: &[String],
) -> Result<(), AgentError> {
    validate_scopes(modules, folders)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if enabled && !folders.is_empty() {
        let (choices, _) = folder_choices(&tx, &settings(&tx)?.folders)?;
        if !modules.iter().any(|m| m == "notes")
            || folders.iter().any(|uuid| !choices.iter().any(|row| &row.uuid == uuid))
        {
            return Err(AgentError::new(
                "folder_selection_changed",
                "Available folders changed; reload MCP settings before saving",
            ));
        }
    }
    tx.execute(
        "INSERT INTO agent_mcp_access(singleton,enabled,modules,note_folders) VALUES(1,?1,?2,?3)
         ON CONFLICT(singleton) DO UPDATE SET enabled=excluded.enabled,modules=excluded.modules,
           note_folders=excluded.note_folders,
           credential_id=CASE WHEN excluded.enabled THEN credential_id ELSE NULL END,
           secret_hash=CASE WHEN excluded.enabled THEN secret_hash ELSE NULL END",
        params![
            enabled,
            serde_json::to_string(modules)?,
            serde_json::to_string(folders)?
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Invalidate the credential without altering module or folder selections.
pub(super) fn revoke(conn: &mut Connection) -> Result<(), AgentError> {
    conn.execute(
        "UPDATE agent_mcp_access SET credential_id=NULL,secret_hash=NULL WHERE singleton=1",
        [],
    )?;
    Ok(())
}

/// Trusted caller only. The new secret is returned once and never stored as plaintext.
pub(super) fn rotate(conn: &mut Connection) -> Result<String, AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let hash: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
    if tx.execute("UPDATE agent_mcp_access SET credential_id=?1,secret_hash=?2 WHERE singleton=1 AND enabled=1",
        params![Uuid::new_v4().to_string(), hash.as_slice()])? != 1 {
        return Err(denied());
    }
    tx.commit()?;
    Ok(secret)
}

/// The derived HMAC key never leaves trusted memory/SQLite; it is not a public verifier.
pub(super) fn active_key(conn: &Connection) -> Result<(Session, [u8; 32]), AgentError> {
    let found: Option<(String, String, Vec<u8>)> = conn
        .query_row(
            "SELECT p.profile_uuid,a.credential_id,a.secret_hash
         FROM agent_mcp_access a JOIN agent_local_profile p ON p.singleton=a.singleton
         WHERE a.singleton=1 AND a.enabled=1 AND a.credential_id IS NOT NULL",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (profile_id, credential_id, expected) = found.ok_or_else(denied)?;
    let key = expected.try_into().map_err(|_| denied())?;
    Ok((
        Session {
            profile_id,
            credential_id,
        },
        key,
    ))
}

#[cfg(test)]
pub(super) fn authenticate(conn: &Connection, secret: &str) -> Result<Session, AgentError> {
    if secret.len() != SECRET_LEN || !secret.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Err(denied());
    }
    let (session, expected) = active_key(conn)?;
    let actual: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
    if !bool::from(actual.as_slice().ct_eq(expected.as_slice())) {
        return Err(denied());
    }
    Ok(session)
}

/// Call inside the same SQLite transaction as the read (not just handshake).
/// This only grants reads. A future write resolver must additionally require
/// `ui::trusted_writes_enabled` at both backed-write authorization points.
pub(super) fn resolve_read(
    conn: &Connection,
    session: &Session,
) -> Result<AccessPolicy, AgentError> {
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT a.modules,a.note_folders
         FROM agent_mcp_access a JOIN agent_local_profile p ON p.singleton=a.singleton
         WHERE a.singleton=1 AND a.enabled=1 AND a.credential_id=?1 AND p.profile_uuid=?2",
            params![session.credential_id, session.profile_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (modules, folders) = found.ok_or_else(denied)?;
    let modules: Vec<String> = serde_json::from_str(&modules).map_err(|_| denied())?;
    let note_folder_uuids: Vec<String> = serde_json::from_str(&folders).map_err(|_| denied())?;
    validate_scopes(&modules, &note_folder_uuids).map_err(|_| denied())?;
    Ok(AccessPolicy {
        enabled: true,
        credential_id: session.credential_id.clone(),
        modules,
        note_folder_uuids,
    })
}
