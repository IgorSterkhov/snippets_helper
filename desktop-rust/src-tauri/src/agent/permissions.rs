//! Profile-local access settings. Never exposed as MCP operations.
use super::{store, ui, AccessPolicy, AgentError};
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
    pub trusted_write: bool,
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
        trusted_write: has_credential && active_write_grant(conn),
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
    let previous = settings(&tx)?;
    if enabled && !folders.is_empty() {
        let (choices, _) = folder_choices(&tx, &previous.folders)?;
        if !modules.iter().any(|m| m == "notes")
            || folders.iter().any(|uuid| !choices.iter().any(|row| &row.uuid == uuid))
        {
            return Err(AgentError::new(
                "folder_selection_changed",
                "Available folders changed; reload MCP settings before saving",
            ));
        }
    }
    let same_scope = same_choices(&previous.modules, modules) && same_choices(&previous.folders, folders);
    let keep_key = enabled && (same_scope || !has_grant(&tx)?);
    if !enabled || !same_scope {
        clear_write_grant(&tx)?;
    }
    // Keep the persisted ordering on an equivalent save, so that scope
    // comparison is stable and merely reordering a list cannot revoke access.
    let (modules, folders) = if same_scope {
        (&previous.modules[..], &previous.folders[..])
    } else {
        (modules, folders)
    };
    tx.execute(
        "INSERT INTO agent_mcp_access(singleton,enabled,modules,note_folders) VALUES(1,?1,?2,?3)
         ON CONFLICT(singleton) DO UPDATE SET enabled=excluded.enabled,modules=excluded.modules,
           note_folders=excluded.note_folders,
           credential_id=CASE WHEN ?4 THEN credential_id ELSE NULL END,
           secret_hash=CASE WHEN ?4 THEN secret_hash ELSE NULL END",
        params![
            enabled,
            serde_json::to_string(modules)?,
            serde_json::to_string(folders)?,
            keep_key,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Invalidate the credential without altering module or folder selections.
pub(super) fn revoke(conn: &mut Connection) -> Result<(), AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    clear_write_grant(&tx)?;
    tx.execute(
        "UPDATE agent_mcp_access SET credential_id=NULL,secret_hash=NULL WHERE singleton=1",
        [],
    )?;
    tx.commit().map_err(Into::into)
}

/// Trusted caller only. The new secret is returned once and never stored as plaintext.
pub(super) fn rotate(conn: &mut Connection) -> Result<String, AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let secret = replace_key(&tx)?;
    tx.commit()?;
    Ok(secret)
}

fn replace_key(conn: &Connection) -> Result<String, AgentError> {
    clear_write_grant(conn)?;
    let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let hash: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
    if conn.execute("UPDATE agent_mcp_access SET credential_id=?1,secret_hash=?2 WHERE singleton=1 AND enabled=1",
        params![Uuid::new_v4().to_string(), hash.as_slice()])? != 1 {
        return Err(denied());
    }
    Ok(secret)
}

fn same_choices(first: &[String], second: &[String]) -> bool {
    first.len() == second.len() && first.iter().collect::<BTreeSet<_>>() == second.iter().collect()
}

fn computer_id() -> Result<String, AgentError> {
    hostname::get().ok().filter(|name| !name.is_empty())
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| AgentError::new("settings", "Cannot identify this computer"))
}

fn has_grant(conn: &Connection) -> Result<bool, AgentError> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM agent_mcp_write_grant)", [], |row| row.get(0))?)
}

fn clear_write_grant(conn: &Connection) -> Result<(), AgentError> {
    conn.execute("DELETE FROM agent_mcp_write_grant WHERE singleton=1", [])?;
    conn.execute("DELETE FROM app_settings WHERE setting_key=?1", [ui::TRUSTED_WRITES_KEY])?;
    Ok(())
}

pub(super) fn review_changed() -> AgentError {
    AgentError::new("review_changed", "Saved access or folder details changed; review MCP settings again")
}

/// Bind consent to the displayed scope, including the selected live folder
/// labels and displayed parents, never to the renderer's untrusted draft.
pub(super) fn write_review(
    conn: &Connection,
    access: &StoredAccess,
    choices: &[SelectableFolder],
) -> Result<Option<String>, AgentError> {
    let selected: Vec<_> = choices.iter().filter(|row| access.folders.contains(&row.uuid)).collect();
    if !access.enabled || selected.len() != access.folders.len() || !access.modules.iter().any(|m| m != "notes" || !selected.is_empty()) {
        return Ok(None);
    }
    let profile: String = conn.query_row("SELECT profile_uuid FROM agent_local_profile WHERE singleton=1", [], |row| row.get(0))?;
    let credential: Option<String> = conn.query_row("SELECT credential_id FROM agent_mcp_access WHERE singleton=1", [], |row| row.get(0))?;
    let host = computer_id()?;
    Ok(Some(store::digest(&(profile, host, credential, &access.modules, &access.folders, selected))?))
}

pub(super) fn rotate_write(
    conn: &mut Connection,
    fingerprint: &str,
    enabled: bool,
    modules: &[String],
    folders: &[String],
    window_is_live: impl Fn() -> bool,
) -> Result<String, AgentError> {
    validate_scopes(modules, folders)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let access = settings(&tx)?;
    let (choices, _) = folder_choices(&tx, &access.folders)?;
    if !window_is_live() || !enabled || !same_choices(&access.modules, modules) || !same_choices(&access.folders, folders)
        || write_review(&tx, &access, &choices)?.as_deref() != Some(fingerprint)
    {
        return Err(review_changed());
    }
    let host = computer_id()?;
    let secret = replace_key(&tx)?;
    if tx.execute(
        "INSERT INTO agent_mcp_write_grant(singleton,profile_uuid,computer_id,credential_id,modules,note_folders)
         SELECT a.singleton,p.profile_uuid,?1,a.credential_id,a.modules,a.note_folders
         FROM agent_mcp_access a JOIN agent_local_profile p USING(singleton) WHERE a.singleton=1",
        [&host],
    )? != 1 || tx.execute(
        "INSERT INTO app_settings(computer_id,setting_key,setting_value) VALUES(?1,?2,'true')",
        params![host, ui::TRUSTED_WRITES_KEY],
    )? != 1 {
        return Err(AgentError::new("storage", "Trusted write access could not be saved"));
    }
    if !window_is_live() { return Err(review_changed()); }
    tx.commit()?;
    Ok(secret)
}

#[cfg(test)]
pub(super) fn test_rotate_write(conn: &mut Connection) -> String {
    let access = settings(conn).unwrap();
    let (choices, _) = folder_choices(conn, &access.folders).unwrap();
    let fingerprint = write_review(conn, &access, &choices).unwrap().unwrap();
    rotate_write(conn, &fingerprint, access.enabled, &access.modules, &access.folders, || true).unwrap()
}

pub(super) fn active_write_grant(conn: &Connection) -> bool {
    active_key(conn).is_ok_and(|(session, _)| trusted_writes_allowed(conn, &session))
}

/// Only the endpoint-owning instance may invalidate a stale grant on startup.
pub(super) fn prune_stale_grant(conn: &mut Connection) -> Result<(), AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !active_write_grant(&tx) {
        clear_write_grant(&tx)?;
    }
    tx.commit().map_err(Into::into)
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
/// This only grants reads.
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

/// Only inspect the canonical app setting after resolving the live session.
/// A malformed setting is write-denied without taking away working reads.
pub(super) fn trusted_writes_allowed(conn: &Connection, session: &Session) -> bool {
    let Ok(host) = computer_id() else { return false; };
    matches!(ui::trusted_writes_enabled(conn), Ok(true)) && conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_mcp_write_grant g
         JOIN agent_mcp_access a USING(singleton) JOIN agent_local_profile p USING(singleton)
         WHERE g.singleton=1 AND g.profile_uuid=?1 AND p.profile_uuid=?1
           AND g.credential_id=?2 AND a.credential_id=?2 AND g.computer_id=?3
           AND a.enabled=1 AND a.modules=g.modules AND a.note_folders=g.note_folders)",
        params![session.profile_id, session.credential_id, host], |row| row.get::<_, bool>(0),
    ).unwrap_or(false)
}

/// The trusted settings workflow must rotate the credential when granting
/// writes. The protocol never changes either the grant or the credential.
pub(super) fn resolve_write(
    conn: &Connection,
    session: &Session,
) -> Result<AccessPolicy, AgentError> {
    let policy = resolve_read(conn, session)?;
    if trusted_writes_allowed(conn, session) {
        Ok(policy)
    } else {
        Err(AgentError::new("forbidden", "Trusted writes are not enabled"))
    }
}
