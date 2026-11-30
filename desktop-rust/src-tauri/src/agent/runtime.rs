//! Trusted application lifecycle for the read-only MCP endpoint. Does not
//! configure any external client or switch on MCP writes.
use super::{ipc::Endpoint, permissions, AgentError};
use crate::db::DbState;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

pub(crate) use permissions::SelectableFolder;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsInput {
    pub enabled: bool,
    pub modules: Vec<String>,
    pub note_folder_uuids: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct SettingsStatus {
    pub enabled: bool,
    pub modules: Vec<String>,
    pub note_folder_uuids: Vec<String>,
    pub has_credential: bool,
    pub endpoint: Option<String>,
    pub endpoint_error: Option<&'static str>,
}

pub(crate) struct IssuedCredential {
    pub token: String,
    #[cfg(test)]
    pub status: SettingsStatus,
}

pub(crate) struct SettingsView {
    pub status: SettingsStatus,
    pub folders: Vec<SelectableFolder>,
    pub folders_truncated: bool,
    pub language: &'static str,
}

struct Running {
    endpoint: Endpoint,
    address: String,
    profile: Uuid,
}

#[derive(Default)]
struct Lifecycle {
    running: Option<Running>,
    endpoint_error: Option<&'static str>,
    closing: bool,
    management: Option<std::fs::File>,
}

pub(crate) struct Runtime {
    db: Arc<DbState>,
    dir: Option<PathBuf>,
    // Serialize control operations. Content workers only acquire the DB lock.
    state: Mutex<Lifecycle>,
}

impl Runtime {
    pub fn new(db: Arc<DbState>, dir: Option<PathBuf>) -> Self {
        Self {
            db,
            dir,
            state: Mutex::new(Lifecycle::default()),
        }
    }

    #[cfg(test)]
    pub async fn status(&self) -> Result<SettingsStatus, AgentError> {
        let lifecycle = self.state.lock().await;
        let (access, profile) = self.load()?;
        Ok(status_of(&lifecycle, access, profile))
    }

    pub async fn view(&self, computer: &str) -> Result<SettingsView, AgentError> {
        let lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        let mut conn = self.db.lock_recover();
        let tx = conn.transaction()?;
        let (access, profile) = load_access(&tx)?;
        let (folders, folders_truncated) = permissions::folder_choices(&tx, &access.folders)?;
        let language = match crate::db::queries::get_setting(&tx, computer, "ui_language")?.as_deref() {
            Some("ru") => "ru",
            _ => "en",
        };
        Ok(SettingsView {
            status: status_of(&lifecycle, access, profile),
            folders,
            folders_truncated,
            language,
        })
    }

    /// Restore the configured service on startup. Failure to bind is a status,
    /// not a failure of normal desktop startup or a reason to change settings.
    pub async fn reconcile(&self) -> Result<SettingsStatus, AgentError> {
        let mut lifecycle = self.state.lock().await;
        self.reconcile_locked(&mut lifecycle).await
    }

    pub async fn configure(&self, input: SettingsInput) -> Result<SettingsStatus, AgentError> {
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        self.claim_management(&mut lifecycle)?;
        permissions::configure(
            &mut self.db.lock_recover(),
            input.enabled,
            &input.modules,
            &input.note_folder_uuids,
        )?;
        self.reconcile_locked(&mut lifecycle).await
    }

    pub async fn rotate(&self) -> Result<IssuedCredential, AgentError> {
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        // Validate the stored scopes/profile before replacing a usable token.
        let (access, profile) = self.load()?;
        if !access.enabled {
            return Err(AgentError::new("unauthorized", "MCP access is disabled"));
        }
        self.claim_management(&mut lifecycle)?;
        let token = permissions::rotate(&mut self.db.lock_recover())?;
        if let Some(running) = lifecycle.running.as_ref() {
            running.endpoint.revoke_clients();
        }
        let _status = self
            .apply(
                &mut lifecycle,
                permissions::StoredAccess {
                    has_credential: true,
                    ..access
                },
                profile,
            )
            .await;
        Ok(IssuedCredential {
            token,
            #[cfg(test)]
            status: _status,
        })
    }

    pub async fn revoke(&self) -> Result<SettingsStatus, AgentError> {
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        self.claim_management(&mut lifecycle)?;
        permissions::revoke(&mut self.db.lock_recover())?;
        self.reconcile_locked(&mut lifecycle).await
    }

    /// Stop accepting at actual application exit, without clearing the saved
    /// credential. A window hidden to the tray never calls this function.
    pub async fn stop(&self) {
        let mut lifecycle = self.state.lock().await;
        lifecycle.closing = true;
        stop_listener(&mut lifecycle).await;
        lifecycle.management.take();
    }

    async fn reconcile_locked(
        &self,
        lifecycle: &mut Lifecycle,
    ) -> Result<SettingsStatus, AgentError> {
        ensure_open(lifecycle)?;
        match self.load() {
            Ok((access, profile)) => Ok(self.apply(lifecycle, access, profile).await),
            Err(e) => {
                stop_listener(lifecycle).await;
                Err(e)
            }
        }
    }

    fn load(&self) -> Result<(permissions::StoredAccess, Uuid), AgentError> {
        let mut conn = self.db.lock_recover();
        let tx = conn.transaction()?;
        load_access(&tx)
    }

    // Separate from the endpoint so the very first enable/issue sequence,
    // disable, and attempts to change scopes are serialized across processes.
    // The OS releases this lease on process exit, including a crash. Never
    // unlink the lockfile (doing so would split the lock between two inodes).
    fn claim_management(&self, lifecycle: &mut Lifecycle) -> Result<(), AgentError> {
        if lifecycle.management.is_some() {
            return Ok(());
        }
        let error = || {
            AgentError::new("unavailable","Cannot manage MCP in this instance; use the owning desktop window or check the private profile directory")
        };
        let dir = self.dir.as_deref().ok_or_else(error)?;
        super::private_fs::private_directory(dir).map_err(|_| error())?;
        let path = dir.join("management.lock");
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Do not follow leaf reparse points; deny renaming the locked file.
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
            };
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        let file = opts.open(&path).map_err(|_| error())?;
        super::private_fs::regular_file(&path).map_err(|_| error())?;
        file.try_lock().map_err(|_| error())?;
        lifecycle.management = Some(file);
        Ok(())
    }

    async fn apply(
        &self,
        lifecycle: &mut Lifecycle,
        access: permissions::StoredAccess,
        profile: Uuid,
    ) -> SettingsStatus {
        lifecycle.endpoint_error = None;
        let should_run = access.enabled && access.has_credential;
        if !should_run
            || lifecycle
                .running
                .as_ref()
                .is_some_and(|r| r.profile != profile || !r.endpoint.is_running())
        {
            stop_listener(lifecycle).await;
        }
        if should_run && lifecycle.running.is_none() {
            if self.claim_management(lifecycle).is_err() {
                lifecycle.endpoint_error = Some(
                    "MCP is managed by another desktop instance or the profile is unavailable",
                );
                return status_of(lifecycle, access, profile);
            }
            match self.bind(profile) {
                Ok(running) => lifecycle.running = Some(running),
                Err(_) => lifecycle.endpoint_error = Some("Local MCP endpoint is unavailable"),
            }
        }
        status_of(lifecycle, access, profile)
    }

    fn bind(&self, profile: Uuid) -> io::Result<Running> {
        #[cfg(unix)]
        let (address, endpoint) = {
            let dir = self.dir.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "No private application data directory",
                )
            })?;
            let address = Endpoint::unix_path(dir)
                .into_os_string()
                .into_string()
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Invalid local socket path")
                })?;
            (address, Endpoint::unix(dir, self.db.clone())?)
        };
        #[cfg(windows)]
        let (address, endpoint) = (
            Endpoint::windows_name(profile),
            Endpoint::windows(profile, self.db.clone())?,
        );
        Ok(Running {
            endpoint,
            address,
            profile,
        })
    }
}

fn load_access(conn: &rusqlite::Connection) -> Result<(permissions::StoredAccess, Uuid), AgentError> {
    let access = permissions::settings(conn)?;
    let profile: String = conn.query_row(
        "SELECT profile_uuid FROM agent_local_profile WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let uuid = Uuid::parse_str(&profile)
        .map_err(|_| AgentError::new("settings", "Invalid local MCP profile"))?;
    if uuid.to_string() != profile {
        return Err(AgentError::new("settings", "Invalid local MCP profile"));
    }
    Ok((access, uuid))
}

fn ensure_open(lifecycle: &Lifecycle) -> Result<(), AgentError> {
    if lifecycle.closing {
        Err(AgentError::new("unavailable", "The application is closing"))
    } else {
        Ok(())
    }
}

async fn stop_listener(lifecycle: &mut Lifecycle) {
    if let Some(running) = lifecycle.running.take() {
        running.endpoint.shutdown().await;
    }
}

fn status_of(
    lifecycle: &Lifecycle,
    access: permissions::StoredAccess,
    profile: Uuid,
) -> SettingsStatus {
    let endpoint = lifecycle
        .running
        .as_ref()
        .filter(|r| {
            access.enabled
                && access.has_credential
                && r.profile == profile
                && r.endpoint.is_running()
        })
        .map(|r| r.address.clone());
    let endpoint_error =
        if access.enabled && access.has_credential && endpoint.is_none() && !lifecycle.closing {
            lifecycle
                .endpoint_error
                .or(Some("Local MCP endpoint is not running"))
        } else {
            None
        };
    SettingsStatus {
        enabled: access.enabled,
        modules: access.modules,
        note_folder_uuids: access.folders,
        has_credential: access.has_credential,
        endpoint,
        endpoint_error,
    }
}
