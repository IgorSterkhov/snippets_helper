//! Publish only commit identifiers and affected targets, then request the
//! ordinary verified synchronization pass. No content or credentials leave
//! the journal over an event.
use super::{journal, runtime::Runtime, RecordRef};
use crate::{db::{queries, DbState}, sync::coordinator::{self, Mode}};
use serde::Serialize;
use std::{fs::File, future::Future, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::Duration};
use tauri::{Emitter, Manager};

#[derive(Clone, Serialize)]
pub(crate) struct CommittedChange {
    pub operation_id: String,
    pub targets: Vec<RecordRef>,
}

pub(super) type CommitHook = Arc<dyn Fn(CommittedChange) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SyncState {
    Pending,
    Paused,
    Failed,
    Completed,
}

impl SyncState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending", Self::Paused => "paused",
            Self::Failed => "failed", Self::Completed => "completed",
        }
    }
}

#[derive(Clone, Serialize)]
struct SyncEvent<'a> {
    operation_id: &'a str,
    status: SyncState,
}

fn emit_state(app: &tauri::AppHandle, operation_id: &str, status: SyncState) {
    if app.emit("agent:sync-state", SyncEvent { operation_id, status }).is_err() {
        log::warn!("Could not notify desktop views of local MCP sync state");
    }
}

#[derive(Default)]
struct SyncWake {
    // None: idle. Some: worker owns the drain, with a possible later wake.
    requested: Mutex<Option<bool>>,
}

impl SyncWake {
    fn request(&self) -> bool {
        let mut requested = self.requested.lock().unwrap_or_else(|e| e.into_inner());
        requested.replace(true).is_none()
    }

    fn take(&self, closing: &AtomicBool) -> bool {
        let mut requested = self.requested.lock().unwrap_or_else(|e| e.into_inner());
        let run = *requested == Some(true) && !closing.load(Ordering::Acquire);
        *requested = run.then_some(false);
        run
    }
}

enum SyncAttempt {
    RunPass,
    SettingsUnreadable,
}

async fn drain_sync<F, Fut>(
    runtime: &Runtime,
    host: &str,
    wake: &SyncWake,
    pass: F,
    mut emit: impl FnMut(&str, SyncState),
) where
    F: Fn() -> Fut,
    Fut: Future<Output = SyncState>,
{
    let db = runtime.profile_db();
    let closing = runtime.close_flag();
    while wake.take(&closing) {
        // A late commit gets another pass, even if this one happened to upload it.
        let Some((_lease, through, attempt)) = wait_for_sync_work(runtime, host, &closing).await else { continue; };
        if closing.load(Ordering::Acquire) { continue; }
        let status = match attempt {
            SyncAttempt::RunPass => pass().await,
            SyncAttempt::SettingsUnreadable => SyncState::Failed,
        };
        if status == SyncState::Pending { continue; }
        let mut after = 0;
        while !closing.load(Ordering::Acquire) {
            let page = journal::record_sync_page(&mut db.lock_recover(), after, through, status);
            match page {
                Ok(page) if page.is_empty() => break,
                Ok(page) => {
                    for (sequence, id) in page {
                        emit(&id, status);
                        after = sequence;
                    }
                }
                Err(_) => {
                    log::warn!("Could not save local MCP sync outcomes");
                    break;
                }
            }
        }
    }
}

async fn wait_for_sync_work(
    runtime: &Runtime, host: &str, closing: &AtomicBool,
) -> Option<(Arc<File>, i64, SyncAttempt)> {
    let db = runtime.profile_db();
    let mut backoff = Duration::from_millis(100);
    while !closing.load(Ordering::Acquire) {
        // Do not turn ordinary inactive profiles into MCP owners at startup.
        if sync_attempt(db, host).is_none() || pending_watermark(db).is_none() {
            return None;
        }
        // A second app in this profile must not start a parallel pass or
        // record the owner's outcome. Neither a DB nor lifecycle lock spans
        // the pass; only the private OS lease stays pinned.
        match runtime.try_pin_profile_management().await {
            Ok(Some(lease)) => {
                // Settings and pending work can both change before acquisition.
                let attempt = sync_attempt(db, host)?;
                return pending_watermark(db).map(|through| (lease, through, attempt));
            }
            Ok(None) => {
                // Keep this startup wake alive through an owner's shutdown.
                // No SQL connection, lifecycle guard or file lease is held
                // during the wait. The next iteration rechecks eligibility.
                if !runtime.wait_for_management_retry(backoff).await { return None; }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
            Err(_) => return None,
        }
    }
    None
}

fn pending_watermark(db: &DbState) -> Option<i64> {
    match journal::pending_watermark(&db.lock_recover()) {
        Ok(watermark) => watermark,
        Err(_) => {
            log::warn!("Could not read the local MCP sync queue");
            None
        }
    }
}

struct SyncDispatch {
    app: tauri::AppHandle,
    db: DbState,
    closing: Arc<AtomicBool>,
    wake: SyncWake,
    // Order terminal notifications after any still-pending notification.
    notifications: Mutex<()>,
}

impl SyncDispatch {
    fn request(self: &Arc<Self>) {
        if self.closing.load(Ordering::Acquire) { return; }
        let Some(host) = hostname::get().ok().filter(|host| !host.is_empty()) else { return; };
        if !self.wake.request() { return; }
        let dispatch = self.clone();
        tauri::async_runtime::spawn(async move {
            let runtime = dispatch.app.state::<Runtime>();
            let host = host.to_string_lossy();
            drain_sync(&runtime, &host, &dispatch.wake, || {
                sync_once(&dispatch.db, &host, || {
                    if !dispatch.closing.load(Ordering::Acquire) &&
                        dispatch.app.emit("agent:sync-pull-applied", ()).is_err() {
                        log::warn!("Could not notify desktop views of a committed pull");
                    }
                })
            }, |id, status| {
                let _guard = dispatch.notifications.lock().unwrap_or_else(|e| e.into_inner());
                emit_state(&dispatch.app, id, status);
            }).await;
        });
    }
}

pub(crate) fn install(app: &tauri::AppHandle) {
    let runtime = app.state::<Runtime>();
    let dispatch = Arc::new(SyncDispatch { app: app.clone(), db: app.state::<DbState>().inner().clone(),
        closing: runtime.close_flag(), wake: SyncWake::default(), notifications: Mutex::new(()) });
    let committed = dispatch.clone();
    runtime.set_commit_hook(Arc::new(move |change| {
        // Endpoint workers are drained on the UI thread during shutdown.
        // The commit callback only hands off; it never waits on the WebView.
        let dispatch = committed.clone();
        tauri::async_runtime::spawn(async move {
            let operation_id = change.operation_id.clone();
            if dispatch.app.emit("agent:content-changed", change).is_err() {
                log::warn!("Could not notify desktop views of a local MCP commit");
            }
            {
                let _guard = dispatch.notifications.lock().unwrap_or_else(|e| e.into_inner());
                let status = journal::sync_status(&dispatch.db.lock_recover(), &operation_id);
                if matches!(status, Ok(None)) {
                    emit_state(&dispatch.app, &operation_id, SyncState::Pending);
                }
            }
            dispatch.request();
        });
    }));
    // Resume committed work independently of whether the listener can start.
    dispatch.request();
}

fn sync_attempt(db: &DbState, host: &str) -> Option<SyncAttempt> {
    let conn = db.lock_recover();
    let configured = ["sync_api_url", "sync_api_key"].into_iter().try_fold(true, |have, key| {
        queries::get_setting(&conn, host, key)
            .map(|value| have && value.is_some_and(|s| !s.trim().is_empty()))
    });
    match configured {
        Ok(true) => Some(SyncAttempt::RunPass),
        Ok(false) => None,
        // A read failure still needs an owner to report a terminal outcome.
        Err(_) => Some(SyncAttempt::SettingsUnreadable),
    }
}

pub(super) async fn sync_once(db: &DbState, host: &str, on_pending_pull: impl FnOnce()) -> SyncState {
    match sync_attempt(db, host) {
        None => return SyncState::Pending,
        Some(SyncAttempt::SettingsUnreadable) => return SyncState::Failed,
        Some(SyncAttempt::RunPass) => {}
    }
    // The coordinator captures and rechecks the verified account session.
    // This status describes a pass, never a receipt for this operation.
    match coordinator::request_observing_pending_pull(&db.0, host,
        Mode::Report { full: false, required: None }, on_pending_pull).await {
        Ok(report) if report["paused"].as_u64().unwrap_or_default() > 0 => SyncState::Paused,
        Ok(_) => SyncState::Completed,
        Err(message) if message.starts_with("Sync pending:") || message == "Sync queue is full; retry synchronization"
            || message.ends_with("not configured") => SyncState::Pending,
        Err(_) => SyncState::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::{Cell, RefCell}, future::ready};

    const HOST: &str = "fixture-sync";

    fn configure_sync(db: &DbState) {
        let conn = db.lock_recover();
        queries::set_setting(&conn, HOST, "sync_api_url", "https://example.invalid").unwrap();
        queries::set_setting(&conn, HOST, "sync_api_key", "disposable-fixture-value").unwrap();
    }

    fn commits(db: &DbState, count: usize) -> Vec<String> {
        let mut conn = db.lock_recover();
        let tx = conn.transaction().unwrap();
        let ids = (0..count).map(|_| {
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute("INSERT INTO agent_operations(operation_id,label,source,created_at,committed_at_ms,mutation_count,result_json)
                VALUES(?1,'fixture','agent','',0,1,'{}')", [&id]).unwrap();
            id
        }).collect();
        tx.commit().unwrap();
        ids
    }

    fn outcome(db: &DbState, id: &str) -> Option<String> {
        use rusqlite::OptionalExtension;
        db.lock_recover().query_row("SELECT status FROM agent_journal_sync WHERE operation_id=?1", [id], |r| r.get(0)).optional().unwrap()
    }

    #[tokio::test]
    async fn closing_instance_cancels_the_management_backoff() {
        use std::{future::poll_fn, task::Poll};
        let runtime = Runtime::new(Arc::new(DbState::new(crate::db::init_test_db())), None);
        let delay = runtime.wait_for_management_retry(Duration::from_secs(10));
        tokio::pin!(delay);
        assert!(poll_fn(|cx| Poll::Ready(delay.as_mut().poll(cx).is_pending())).await);
        runtime.stop().await;
        assert!(!tokio::time::timeout(Duration::from_secs(1), delay).await.expect("shutdown did not cancel the backoff"));
    }

    #[tokio::test]
    async fn journal_sync_only_the_profile_owner_starts_a_pass_and_emits_the_outcome() {
        use super::super::runtime::SettingsInput;
        use std::{future::poll_fn, task::Poll, time::Duration};
        use tokio::{sync::Notify, time::timeout};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profile.db");
        let dir = tmp.path().canonicalize().unwrap().join("mcp");
        let owner_db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        crate::db::run_migrations(&owner_db.lock_recover()).unwrap();
        configure_sync(&owner_db);
        let second_db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        let owner = Runtime::new(owner_db.clone(), Some(dir.clone()));
        let second = Runtime::new(second_db.clone(), Some(dir));
        let second_wake = SyncWake::default();
        assert!(second_wake.request());
        drain_sync(&second, HOST, &second_wake, || async { panic!("no committed pending work") }, |_, _| {}).await;
        // The MCP endpoint can be disabled or revoked; recovery still needs
        // the same profile owner rather than its own competing authority.
        owner.configure(SettingsInput { enabled: false, modules: vec![], note_folder_uuids: vec![] }).await.unwrap();
        let first = &commits(&owner_db, 1)[0];
        second.set_commit_hook(Arc::new(|_| panic!("secondary instance committed an undo")));
        assert_eq!(second.undo(first.clone(), None).await.unwrap_err().code, "unavailable");
        let owner_wake = SyncWake::default();
        assert!(owner_wake.request());
        let mut outcomes = Vec::new();
        let secondary_passes = Cell::new(0);
        let owner_entered = Notify::new();
        let secondary_checked = Notify::new();
        timeout(Duration::from_secs(5), async {
            tokio::join!(
                drain_sync(&owner, HOST, &owner_wake, || async {
                    assert!(owner_db.0.try_lock().is_ok(), "a profile lease must not hold the database lock");
                    owner_entered.notify_one();
                    secondary_checked.notified().await;
                    SyncState::Completed
                }, |id, status| outcomes.push((id.to_owned(), status))),
                async {
                    owner_entered.notified().await;
                    assert!(second_wake.request());
                    let run = drain_sync(&second, HOST, &second_wake, || ready({
                        secondary_passes.set(secondary_passes.get() + 1);
                        SyncState::Completed
                    }), |_, _| {});
                    tokio::pin!(run);
                    let waiting = poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx).is_pending())).await;
                    secondary_checked.notify_one();
                    if waiting { run.await; }
                },
            );
        }).await.expect("owner outcome and contention waiter did not complete");
        assert_eq!(secondary_passes.get(), 0, "a secondary instance started a pass");
        assert_eq!(outcomes, [(first.clone(), SyncState::Completed)]);
        assert_eq!(outcome(&owner_db, first).as_deref(), Some("completed"));

        let interrupted = &commits(&owner_db, 1)[0];
        assert!(owner_wake.request());
        let owner_stopping = Notify::new();
        let secondary_checked = Notify::new();
        let mut resumed = Vec::new();
        timeout(Duration::from_secs(5), async {
            tokio::join!(
                drain_sync(&owner, HOST, &owner_wake, || async {
                    owner.stop().await;
                    // The running pass still pins the lease after stop.
                    owner_stopping.notify_one();
                    secondary_checked.notified().await;
                    SyncState::Completed
                }, |_, _| panic!("a closing owner reported an outcome")),
                async {
                    owner_stopping.notified().await;
                    assert!(second_wake.request());
                    let run = drain_sync(&second, HOST, &second_wake, || ready(SyncState::Paused), |id, status| {
                        resumed.push((id.to_owned(), status));
                    });
                    tokio::pin!(run);
                    let waiting = poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx).is_pending())).await;
                    assert!(outcome(&second_db, interrupted).is_none(), "secondary ran before the owner's pass unwound");
                    secondary_checked.notify_one();
                    // There is no second wake when the owner finishes.
                    if waiting { run.await; }
                },
            );
        }).await.expect("a single startup wake did not resume the interrupted pass");
        assert_eq!(resumed, [(interrupted.clone(), SyncState::Paused)]);
        assert_eq!(outcome(&owner_db, first).as_deref(), Some("completed"));
        second.stop().await;
    }

    #[tokio::test]
    async fn sync_configuration_read_error_is_recorded_once_by_the_owner_without_a_pass() {
        use crate::agent::{apply_group, get_record, AccessPolicy, Mutation, RecordKind, WriteGroup};
        use std::{future::poll_fn, task::Poll};
        use tokio::time::timeout;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profile.db");
        let dir = tmp.path().canonicalize().unwrap().join("mcp");
        let db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        let (operation, target) = {
            let mut conn = db.lock_recover();
            crate::db::run_migrations(&conn).unwrap();
            let folder = queries::create_note_folder(&conn, "Folder", 0, None).unwrap();
            let note = queries::create_note(&conn, folder.id.unwrap(), "Title", "Before edit").unwrap();
            let target = RecordRef { kind: RecordKind::Note, uuid: note.uuid };
            let expected_revision = Some(get_record(&conn, &target).unwrap().revision);
            let policy = AccessPolicy { enabled: true, credential_id: "fixture".into(), modules: vec!["notes".into()], note_folder_uuids: vec![folder.uuid] };
            let group = WriteGroup {
                request_id: uuid::Uuid::new_v4().to_string(),
                label: "Fixture edit".into(),
                mutations: vec![Mutation {
                    target: target.clone(), expected_revision, create: false,
                    fields: serde_json::json!({"content": "Сохранено"}),
                }],
            };
            let operation = apply_group(&mut conn, &policy, &group).unwrap().operation_id;
            conn.execute(
                "INSERT INTO app_settings(computer_id, setting_key, setting_value) VALUES (?1, 'sync_api_url', x'FF')",
                [HOST],
            ).unwrap();
            (operation, target)
        };
        let second_db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        let second = Runtime::new(second_db.clone(), Some(dir.clone()));
        let owner = Runtime::new(db.clone(), Some(dir.clone()));
        let no_pass = || async { panic!("a settings read error must not start a pass") };
        let second_wake = SyncWake::default();
        assert!(second_wake.request());
        timeout(Duration::from_secs(3), drain_sync(&second, "unconfigured-fixture", &second_wake, no_pass,
            |_, _| panic!("absent configuration is not an outcome")))
            .await.expect("absent configuration did not return promptly");
        assert!(!dir.join("management.lock").exists(), "missing configuration claimed management");

        let lease = owner.pin_profile_management().await.unwrap();
        assert!(second_wake.request());
        let contender = drain_sync(&second, HOST, &second_wake, no_pass,
            |_, _| panic!("a contender reported the owner's outcome"));
        tokio::pin!(contender);
        let waiting = poll_fn(|cx| Poll::Ready(contender.as_mut().poll(cx).is_pending())).await;
        assert!(outcome(&second_db, &operation).is_none());

        let wake = SyncWake::default();
        let mut events = Vec::new();
        for _ in 0..2 {
            assert!(wake.request());
            timeout(Duration::from_secs(3), drain_sync(&owner, HOST, &wake, no_pass, |id, status| {
                assert_eq!(outcome(&second_db, id).as_deref(), Some("failed"));
                events.push((id.to_owned(), status));
            })).await.expect("the owner did not finish its wake");
        }
        assert_eq!(outcome(&db, &operation).as_deref(), Some("failed"));
        assert_eq!(events, [(operation, SyncState::Failed)]);
        assert!(waiting, "a contender must wait for the owner even when settings cannot be read");
        owner.stop().await;
        drop(lease);
        timeout(Duration::from_secs(3), contender).await.expect("the contender did not drain after the outcome");

        let saved: (String, String) = db.lock_recover().query_row(
            "SELECT content, sync_status FROM notes WHERE uuid=?1", [&target.uuid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(saved, ("Сохранено".into(), "pending".into()));
    }

    #[tokio::test]
    async fn sync_configuration_read_error_after_lease_acquisition_does_not_start_a_pass() {
        use rusqlite::functions::FunctionFlags;
        use tokio::time::timeout;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profile.db");
        let dir = tmp.path().canonicalize().unwrap().join("mcp");
        let db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        {
            let conn = db.lock_recover();
            crate::db::run_migrations(&conn).unwrap();
            queries::set_setting(&conn, HOST, "sync_api_url", "https://127.0.0.1:1").unwrap();
            queries::set_setting(&conn, HOST, "sync_api_key", "disposable-fixture-value").unwrap();
            let lock = dir.join("management.lock");
            // Return a value that SQLite cannot decode as String only after
            // the real acquisition step creates the profile's lockfile.
            conn.create_scalar_function("fixture_lock_exists", 0, FunctionFlags::SQLITE_UTF8,
                move |_| Ok(lock.is_file())).unwrap();
            conn.execute_batch("CREATE TEMP VIEW app_settings AS
                SELECT computer_id, setting_key,
                    CASE WHEN setting_key = 'sync_api_key' AND fixture_lock_exists()
                         THEN x'FF' ELSE setting_value END AS setting_value
                FROM main.app_settings;").unwrap();
        }
        let operation = &commits(&db, 1)[0];
        let runtime = Runtime::new(db.clone(), Some(dir));
        let wake = SyncWake::default();
        assert!(wake.request());
        let mut events = Vec::new();
        timeout(Duration::from_secs(3), drain_sync(&runtime, HOST, &wake,
            || async { panic!("settings became unreadable during acquisition") },
            |id, status| events.push((id.to_owned(), status)),
        )).await.expect("the drain did not finish after the second settings check failed");
        assert_eq!(outcome(&db, operation).as_deref(), Some("failed"));
        assert_eq!(events, [(operation.clone(), SyncState::Failed)]);
    }

    #[tokio::test]
    async fn sync_dispatch_pages_a_burst_and_fences_late_commits_between_passes() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(DbState::new(crate::db::init_test_db()));
        configure_sync(&db);
        let runtime = Runtime::new(db.clone(), Some(tmp.path().canonicalize().unwrap().join("mcp")));
        let prior = &commits(&db, 1)[0];
        db.lock_recover().execute("INSERT INTO agent_journal_sync VALUES(?1,'failed')", [prior]).unwrap();
        let first = &commits(&db, 1)[0];
        let wake = SyncWake::default();
        assert!(wake.request());
        let pass = Cell::new(0);
        let late = RefCell::new(Vec::new());
        let mut events = Vec::new();
        drain_sync(&runtime, HOST, &wake, || ready(match pass.replace(pass.get() + 1) {
            0 => {
                *late.borrow_mut() = commits(&db, 600);
                for _ in 0..600 { assert!(!wake.request(), "burst started another worker"); }
                SyncState::Completed
            }
            1 => {
                assert_eq!(outcome(&db, first).as_deref(), Some("completed"));
                assert!(late.borrow().iter().all(|id| outcome(&db, id).is_none()));
                SyncState::Paused
            }
            _ => panic!("a coalesced burst needs exactly one subsequent pass"),
        }), |id, status| {
            assert_eq!(outcome(&db, id).as_deref(), Some(status.as_str()));
            events.push((id.to_owned(), status));
        }).await;
        assert_eq!(pass.get(), 2);
        assert_eq!(outcome(&db, prior).as_deref(), Some("failed"));
        assert_eq!(events[0], (first.clone(), SyncState::Completed));
        assert_eq!(events.len(), 601);
        assert!(late.borrow().iter().zip(&events[1..]).all(|(id, event)| event == &(id.clone(), SyncState::Paused)));
    }

    #[tokio::test]
    async fn interrupted_sync_work_resumes_from_db_and_missing_configuration_does_not_spin() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profile.db");
        let dir = tmp.path().canonicalize().unwrap().join("mcp");
        let db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        crate::db::run_migrations(&db.lock_recover()).unwrap();
        configure_sync(&db);
        let first = &commits(&db, 1)[0];
        let runtime = Runtime::new(db.clone(), Some(dir.clone()));
        let closing = runtime.close_flag();
        let wake = SyncWake::default();
        assert!(wake.request());
        let late = RefCell::new(Vec::new());
        drain_sync(&runtime, HOST, &wake, || ready({
            *late.borrow_mut() = commits(&db, 1);
            assert!(!wake.request());
            closing.store(true, Ordering::Release);
            SyncState::Completed
        }), |_, _| panic!("outcome reporting started after shutdown")).await;
        runtime.stop().await;
        drop(runtime);
        drop(db);

        let db = Arc::new(DbState::new(rusqlite::Connection::open(&path).unwrap()));
        let runtime = Runtime::new(db.clone(), Some(dir.clone()));
        let wake = SyncWake::default();
        assert!(wake.request());
        drain_sync(&runtime, "isolated-no-configuration", &wake, || async {
            panic!("missing configuration should not start a pass");
        }, |_, _| panic!("missing configuration is not an outcome")).await;
        let unblocked = Runtime::new(db.clone(), Some(dir));
        let _still_free = unblocked.pin_profile_management().await.expect("missing sync config should not claim the profile");
        drop(_still_free);
        unblocked.stop().await;
        assert!(outcome(&db, first).is_none());
        assert!(late.borrow().iter().all(|id| outcome(&db, id).is_none()));

        // A fresh worker waking at startup requests a pass without a new edit.
        assert!(wake.request());
        let mut resumed = Vec::new();
        drain_sync(&runtime, HOST, &wake, || ready(SyncState::Completed), |id, _| resumed.push(id.to_owned())).await;
        assert_eq!(resumed, [first.clone(), late.borrow()[0].clone()]);
    }
}
