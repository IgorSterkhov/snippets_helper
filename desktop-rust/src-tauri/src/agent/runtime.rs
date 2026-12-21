//! Trusted application lifecycle for the local MCP endpoint.
use super::{dispatch::CommitHook, ipc::Endpoint, permissions, AgentError};
use crate::db::DbState;
use serde::{Deserialize, Serialize};
use std::{fs::{File, TryLockError}, io, path::PathBuf, sync::{Arc, OnceLock, atomic::{AtomicBool, AtomicU64, Ordering}}, time::Duration};
use tokio::sync::{Mutex, Notify};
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
    pub trusted_writes_enabled: bool,
    pub write_review: Option<String>,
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
    has_hook: bool,
}

struct WriteReview {
    window_epoch: u64,
    ticket: String,
    fingerprint: String,
}

#[derive(Default)]
struct Lifecycle {
    running: Option<Running>,
    endpoint_error: Option<&'static str>,
    closing: bool,
    management: Option<Arc<File>>,
    write_review: Option<WriteReview>,
}

pub(crate) struct Runtime {
    db: Arc<DbState>,
    dir: Option<PathBuf>,
    // Serialize control operations. Content workers only acquire the DB lock.
    state: Mutex<Lifecycle>,
    hook: OnceLock<CommitHook>,
    closing: Arc<AtomicBool>,
    management_shutdown: Notify,
    // Odd epochs identify an open dedicated window; even epochs authorize
    // no confirmation. The native close handler does not wait on a DB lock.
    review_window: AtomicU64,
    opening_review_window: Mutex<()>,
}

impl Runtime {
    pub fn new(db: Arc<DbState>, dir: Option<PathBuf>) -> Self {
        Self {
            db,
            dir,
            state: Mutex::new(Lifecycle::default()),
            hook: OnceLock::new(),
            closing: Arc::new(AtomicBool::new(false)),
            management_shutdown: Notify::new(),
            review_window: AtomicU64::new(0),
            opening_review_window: Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub async fn status(&self) -> Result<SettingsStatus, AgentError> {
        let lifecycle = self.state.lock().await;
        let (access, profile) = self.load()?;
        Ok(status_of(&lifecycle, access, profile))
    }

    pub async fn view(&self, computer: &str) -> Result<SettingsView, AgentError> {
        let epoch = self.review_window.load(Ordering::Acquire);
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        let mut conn = self.db.lock_recover();
        let tx = conn.transaction()?;
        let (access, profile) = load_access(&tx)?;
        let (folders, folders_truncated) = permissions::folder_choices(&tx, &access.folders)?;
        let fingerprint = if epoch & 1 == 1 { permissions::write_review(&tx, &access, &folders)? } else { None };
        if self.review_window.load(Ordering::Acquire) != epoch {
            return Err(permissions::review_changed());
        }
        if lifecycle.write_review.as_ref().filter(|review| review.window_epoch == epoch).map(|review| &review.fingerprint) != fingerprint.as_ref() {
            lifecycle.write_review = fingerprint.map(|fingerprint| WriteReview { window_epoch: epoch, ticket: Uuid::new_v4().to_string(), fingerprint });
        }
        let language = match crate::db::queries::get_setting(&tx, computer, "ui_language")?.as_deref() {
            Some("ru") => "ru",
            _ => "en",
        };
        let mut status = status_of(&lifecycle, access, profile);
        status.write_review = lifecycle.write_review.as_ref().filter(|review| review.window_epoch == epoch).map(|review| review.ticket.clone());
        Ok(SettingsView {
            status,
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
        lifecycle.write_review = None;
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
        lifecycle.write_review = None;
        if let Some(running) = lifecycle.running.as_ref() {
            running.endpoint.revoke_clients();
        }
        let _status = self
            .apply(
                &mut lifecycle,
                permissions::StoredAccess {
                    has_credential: true,
                    trusted_write: false,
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

    pub(super) fn set_commit_hook(&self, hook: CommitHook) {
        // The application installs exactly one hook before reconciliation.
        assert!(self.hook.set(hook).is_ok(), "MCP commit hook already installed");
    }

    pub(super) fn close_flag(&self) -> Arc<AtomicBool> {
        self.closing.clone()
    }

    pub(super) fn profile_db(&self) -> &DbState {
        &self.db
    }

    /// Pin the exact lease that owns endpoint/settings changes. Keep it
    /// alive through asynchronous work, even if stop drops Runtime's copy.
    pub(super) async fn pin_profile_management(&self) -> Result<Arc<File>, AgentError> {
        self.try_pin_profile_management().await?.ok_or_else(management_unavailable)
    }

    /// Only actual lock contention is a retryable absence of the lease.
    pub(super) async fn try_pin_profile_management(&self) -> Result<Option<Arc<File>>, AgentError> {
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        if self.closing.load(Ordering::Acquire) {
            return Err(AgentError::new("unavailable", "The application is closing"));
        }
        if !self.try_claim_management(&mut lifecycle)? {
            return Ok(None);
        }
        Ok(Some(lifecycle.management.as_ref().expect("successful management claim").clone()))
    }

    pub(super) async fn wait_for_management_retry(&self, delay: Duration) -> bool {
        if self.closing.load(Ordering::Acquire) { return false; }
        tokio::select! { biased;
            _ = self.management_shutdown.notified() => false,
            _ = tokio::time::sleep(delay) => !self.closing.load(Ordering::Acquire),
        }
    }

    pub(crate) async fn lock_review_window_open(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.opening_review_window.lock().await
    }

    pub(crate) fn begin_write_review(&self) -> u64 {
        let mut epoch = self.review_window.load(Ordering::Acquire);
        loop {
            let next = (epoch | 1).wrapping_add(2);
            match self.review_window.compare_exchange_weak(epoch, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return next,
                Err(current) => epoch = current,
            }
        }
    }

    pub(crate) fn retire_write_review(&self, epoch: u64) {
        // A late Destroyed notification from an earlier window must not
        // retire the replacement window's review ticket.
        let _ = self.review_window.compare_exchange(epoch, epoch.wrapping_add(1), Ordering::AcqRel, Ordering::Acquire);
    }

    pub async fn rotate_write(&self, review: &str, input: SettingsInput) -> Result<IssuedCredential, AgentError> {
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        if self.hook.get().is_none() {
            return Err(AgentError::new("unavailable", "MCP write event dispatch is unavailable"));
        }
        let epoch = self.review_window.load(Ordering::Acquire);
        let fingerprint = lifecycle.write_review.as_ref()
            .filter(|confirmation| confirmation.ticket == review && confirmation.window_epoch == epoch)
            .map(|confirmation| confirmation.fingerprint.clone())
            .ok_or_else(permissions::review_changed)?;
        self.claim_management(&mut lifecycle)?;
        if self.closing.load(Ordering::Acquire) {
            return Err(AgentError::new("unavailable", "The application is closing"));
        }
        let token = permissions::rotate_write(&mut self.db.lock_recover(), &fingerprint, input.enabled, &input.modules, &input.note_folder_uuids,
            || self.review_window.load(Ordering::Acquire) == epoch && !self.closing.load(Ordering::Acquire))?;
        lifecycle.write_review = None;
        if let Some(running) = lifecycle.running.as_ref() {
            running.endpoint.revoke_clients();
        }
        let _status = self.reconcile_locked(&mut lifecycle).await?;
        Ok(IssuedCredential { token, #[cfg(test)] status: _status })
    }

    /// Keep publication in the blocking task even if the command's caller closes.
    pub async fn undo(&self, operation_id: String, target: Option<super::RecordRef>) -> Result<String, AgentError> {
        let hook = self.hook.get().cloned()
            .ok_or_else(|| AgentError::new("unavailable", "Recovery event dispatch is unavailable"))?;
        let lease = self.pin_profile_management().await?;
        let db = self.db.clone();
        let closing = self.close_flag();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let (wire, change) = super::journal::undo(&db, &operation_id, target.as_ref(), || !closing.load(Ordering::Acquire))?;
            hook(change);
            Ok(wire)
        }).await.map_err(|_| AgentError::new("unavailable", "Recovery worker is unavailable"))?
    }

    pub async fn revoke(&self) -> Result<SettingsStatus, AgentError> {
        let mut lifecycle = self.state.lock().await;
        ensure_open(&lifecycle)?;
        self.claim_management(&mut lifecycle)?;
        permissions::revoke(&mut self.db.lock_recover())?;
        lifecycle.write_review = None;
        self.reconcile_locked(&mut lifecycle).await
    }

    /// Stop accepting at actual application exit, without clearing the saved
    /// credential. A window hidden to the tray never calls this function.
    pub async fn stop(&self) {
        self.closing.store(true, Ordering::Release);
        self.management_shutdown.notify_one();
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
        let mut loaded = self.load();
        if loaded.as_ref().is_ok_and(|(access, _)| access.enabled && access.has_credential)
            && self.claim_management(lifecycle).is_ok()
        {
            let pruned = permissions::prune_stale_grant(&mut self.db.lock_recover());
            loaded = pruned.and_then(|_| self.load());
        }
        match loaded {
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
        if self.try_claim_management(lifecycle)? { Ok(()) } else { Err(management_unavailable()) }
    }

    fn try_claim_management(&self, lifecycle: &mut Lifecycle) -> Result<bool, AgentError> {
        if lifecycle.management.is_some() {
            return Ok(true);
        }
        let error = management_unavailable;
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
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(_) => return Err(error()),
        }
        lifecycle.management = Some(Arc::new(file));
        Ok(true)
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
                .is_some_and(|r| r.profile != profile || !r.endpoint.is_running() || r.has_hook != self.hook.get().is_some())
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
        let hook = self.hook.get().cloned();
        let has_hook = hook.is_some();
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
            (address, Endpoint::unix_with_hook(dir, self.db.clone(), hook, self.close_flag())?)
        };
        #[cfg(windows)]
        let (address, endpoint) = (
            Endpoint::windows_name(profile),
            Endpoint::windows_with_hook(profile, self.db.clone(), hook, self.close_flag())?,
        );
        Ok(Running {
            endpoint,
            address,
            profile,
            has_hook,
        })
    }
}

fn management_unavailable() -> AgentError {
    AgentError::new("unavailable", "Cannot manage MCP in this instance; use the owning desktop window or check the private profile directory")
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
        trusted_writes_enabled: access.trusted_write && lifecycle.running.as_ref().is_some_and(|r| r.has_hook) && endpoint.is_some(),
        write_review: None,
        endpoint,
        endpoint_error,
    }
}
