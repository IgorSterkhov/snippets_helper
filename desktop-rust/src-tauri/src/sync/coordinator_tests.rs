use super::*;
use crate::db::run_migrations;
use std::{
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Poll,
};
use tokio::sync::Notify;

#[path = "binding_tests.rs"]
mod binding_tests;
#[path = "comparison_tests.rs"]
mod comparison_tests;

struct Controlled {
    calls: Mutex<Vec<(&'static str, Option<Value>)>>,
    pause: &'static str,
    paused: AtomicBool,
    entered: Notify,
    release: Notify,
    fail: &'static str,
    account: &'static str,
    pull: Value,
    push_response: Option<Value>,
}

impl Controlled {
    fn new(pause: &'static str, fail: &'static str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            pause,
            paused: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
            fail,
            account:"account",
            pull: json!({"changes":{},"server_time":"new-cursor"}),
            push_response: None,
        }
    }
}

impl Transport for Controlled {
    async fn request(&self, path: &'static str, body: Option<Value>) -> Result<Value, String> {
        self.calls.lock().unwrap().push((path, body.clone()));
        if path == self.pause && !self.paused.swap(true, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if path == self.fail {
            return Err("synthetic network failure".into());
        }
        match path {
            "/v1/auth/me" => {
                Ok(json!({"user_id":self.account,"name":"Test","created_at":"2026-01-01"}))
            }
            "/v1/sync/push" => {
                if let Some(response) = &self.push_response {
                    return Ok(response.clone());
                }
                let accepted: Map<String, Value> = body.unwrap()["changes"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(table, rows)| {
                        (
                            table.clone(),
                            json!(rows
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|r| r["uuid"].clone())
                                .collect::<Vec<_>>()),
                        )
                    })
                    .collect();
                Ok(json!({"accepted_uuids":accepted,"rejected_uuids":{},"conflicts":[]}))
            }
            "/v1/sync/pull" => Ok(self.pull.clone()),
            _ => panic!("unexpected request"),
        }
    }
}

fn database() -> Arc<Mutex<Connection>> {
    let conn = Connection::open_in_memory().unwrap();
    run_migrations(&conn).unwrap();
    for table in super::super::schema::SYNCED_TABLES {
        conn.execute(&format!("UPDATE {table} SET sync_status='synced'"), [])
            .unwrap();
    }
    queries::set_setting(&conn, "test", "sync_api_url", "https://localhost").unwrap();
    queries::set_setting(&conn, "test", "sync_api_key", "key-a").unwrap();
    queries::set_setting(&conn, "test", "last_sync_at", "old-cursor").unwrap();
    conn.execute("INSERT INTO shortcuts(name,value,uuid,updated_at,sync_status,user_id) VALUES('snippet','A','snippet','2026-01-01 00:00:01','pending','account')",[]).unwrap();
    Arc::new(Mutex::new(conn))
}

#[tokio::test]
async fn interim_repair_confirmed_folder_delete_sends_note_tombstones_and_purges_leaf_last() {
    let db = database();
    let (folder, note) = {
        let conn = db.lock().unwrap();
        let f = queries::create_note_folder(&conn, "Remove", 0, None).unwrap();
        let n = queries::create_note(&conn, f.id.unwrap(), "local", "test 📝").unwrap();
        queries::delete_note_folder(&conn, f.id.unwrap()).unwrap();
        (f.uuid, n.uuid)
    };
    let transport = Arc::new(Controlled::new("", ""));
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushOnly,
    )
    .await
    .unwrap();
    let calls = transport.calls.lock().unwrap();
    let sent = &calls
        .iter()
        .find(|c| c.0 == "/v1/sync/push")
        .unwrap()
        .1
        .as_ref()
        .unwrap()["changes"];
    assert!(sent["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["uuid"] == note && r["is_deleted"] == true));
    let conn = db.lock().unwrap();
    for (table, uuid) in [("notes", note), ("note_folders", folder)] {
        assert_eq!(
            conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE uuid=?1"),
                [uuid],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn interim_repair_legacy_deleted_folder_preserves_data_and_allows_independent_sync() {
    let db = database();
    let (folder, note) = {
        let conn = db.lock().unwrap();
        let f = queries::create_note_folder(&conn, "Hidden", 0, None).unwrap();
        let n = queries::create_note(&conn, f.id.unwrap(), "Original", "preserve 📝").unwrap();
        conn.execute(
            "UPDATE note_folders SET sync_status='deleted' WHERE id=?1",
            [f.id],
        )
        .unwrap();
        (f, n)
    };
    let mut fake = Controlled::new("", "");
    let remote = uuid::Uuid::new_v4().to_string();
    fake.pull = json!({"changes":{"shortcuts":[{"uuid":remote,"name":"Remote","value":"downloaded","description":"","links":"[]","obsidian_note":"","is_pinned":false,"pinned_sort_order":0,"updated_at":"2026-11-29 00:01:00"}],
        "notes":[{"uuid":note.uuid,"folder_uuid":folder.uuid,"content":"wrong","updated_at":"2099-01-01 00:00:00"}]},"server_time":"later"});
    let transport = Arc::new(fake);
    let session = transaction(&db, |conn| Session::capture(conn, "test")).unwrap();
    let codec = SyncClient::from_session(&session).unwrap();
    let mut observed = false;
    let outcome = Coordinator::new().execute_observing_pending_pull(
        &db, session, Mode::PushPull, &codec, transport.as_ref(), || {
            let conn = db.try_lock().expect("notify after releasing the DB lock");
            let pulled: String = conn.query_row(
                "SELECT value FROM shortcuts WHERE uuid=?1", [&remote], |row| row.get(0),
            ).unwrap();
            assert_eq!(pulled, "downloaded");
            observed = true;
        },
    ).await;
    let reason = outcome.unwrap_err();
    assert!(reason.starts_with("Sync pending: notes or subfolders"), "{reason}");
    let calls = transport.calls.lock().unwrap();
    let sent = &calls
        .iter()
        .find(|c| c.0 == "/v1/sync/push")
        .expect("unrelated edits must upload")
        .1
        .as_ref()
        .unwrap()["changes"];
    assert!(sent.get("notes").is_none() && sent.get("note_folders").is_none());
    let conn = db.lock().unwrap();
    let saved: (String, String, String) = conn
        .query_row(
            "SELECT content,user_id,sync_status FROM notes WHERE uuid=?1",
            [note.uuid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(saved, ("preserve 📝".into(), "".into(), "pending".into()));
    assert_eq!(
        conn.query_row("SELECT value FROM shortcuts WHERE uuid=?1", [remote], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "downloaded"
    );
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
    assert!(observed, "an unrelated pull committed while the hidden note remained pending");
}

#[tokio::test]
async fn interim_repair_partial_folder_ack_survives_restart_until_note_is_accepted() {
    let db = database();
    let (folder, note) = {
        let c = db.lock().unwrap();
        c.execute("UPDATE shortcuts SET sync_status='synced'", [])
            .unwrap();
        let f = queries::create_note_folder(&c, "Parent", 0, None).unwrap();
        let n = queries::create_note(&c, f.id.unwrap(), "Child", "note").unwrap();
        queries::delete_note_folder(&c, f.id.unwrap()).unwrap();
        (f.uuid, n.uuid)
    };
    let mut first = Controlled::new("", "");
    first.push_response = Some(
        json!({"accepted_uuids":{"note_folders":[folder]},"rejected_uuids":{"notes":[note]},"conflicts":[]}),
    );
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(first),
        Mode::PushOnly
    )
    .await
    .is_err());
    let file = tempfile::NamedTempFile::new().unwrap();
    {
        let mut c = db.lock().unwrap();
        c.execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
            .unwrap();
        *c = Connection::open(file.path()).unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    }
    let second = Arc::new(Controlled::new("", ""));
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        second.clone(),
        Mode::PushOnly,
    )
    .await
    .unwrap();
    let calls = second.calls.lock().unwrap();
    let sent = &calls
        .iter()
        .find(|c| c.0 == "/v1/sync/push")
        .unwrap()
        .1
        .as_ref()
        .unwrap()["changes"];
    assert!(
        sent.get("note_folders").is_none(),
        "never repost a tombstone already accepted at a newer server timestamp"
    );
    assert_eq!(
        db.lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM note_folders WHERE uuid=?1",
                [folder],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn interim_repair_conflict_still_downloads_independent_changes_and_fences_cursor() {
    let db = database();
    let mut transport = Controlled::new("", "");
    transport.push_response = Some(
        json!({"accepted_uuids":{},"rejected_uuids":{},"conflicts":[{"table":"shortcuts","uuid":"snippet","resolution":"server_wins","server_updated_at":"2026-11-29"}]}),
    );
    let wire = |uuid: &str, value: &str| json!({"uuid":uuid,"name":uuid,"value":value,"description":"","links":"[]","obsidian_note":"","is_pinned":false,"pinned_sort_order":0,"updated_at":"2026-11-29 00:01:00","user_id":"account","is_deleted":false});
    transport.pull = json!({"changes":{"shortcuts":[wire("snippet","remote choice"),wire("other","independent")]},"server_time":"later"});
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(transport),
        Mode::FullPull
    )
    .await
    .is_err());
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row("SELECT value FROM shortcuts WHERE uuid='other'", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "independent"
    );
    assert_eq!(
        c.query_row(
            "SELECT value FROM shortcuts WHERE uuid='snippet' AND sync_status='pending'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "A"
    );
    assert_eq!(
        queries::get_setting(&c, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn interim_repair_purged_tombstones_are_not_requeued_by_the_server_echo() {
    let db = database();
    let echo = {
        let c = db.lock().unwrap();
        let f = queries::create_note_folder(&c, "Removed", 0, None).unwrap();
        queries::create_note(&c, f.id.unwrap(), "Child", "Text").unwrap();
        queries::delete_note_folder(&c, f.id.unwrap()).unwrap();
        let codec = SyncClient::from_session(&Session::capture(&c, "test").unwrap()).unwrap();
        let mut changes = codec.collect_pending(&c).unwrap().0;
        changes.remove("shortcuts");
        for row in changes.values_mut().flat_map(|v| v.as_array_mut().unwrap()) {
            row["updated_at"] = json!("2099-01-01 00:00:00");
        }
        json!({"changes":changes,"server_time":"later"})
    };
    for pass in 0..2 {
        let mut fake = Controlled::new("", "");
        fake.pull = echo.clone();
        let transport = Arc::new(fake);
        run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        )
        .await
        .unwrap();
        if pass == 1 {
            assert!(!transport
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.0 == "/v1/sync/push"));
        }
        let c = db.lock().unwrap();
        assert!(queries::get_pending_rows(&c, "note_folders")
            .unwrap()
            .is_empty());
        assert!(queries::get_pending_rows(&c, "notes").unwrap().is_empty());
    }
}

#[tokio::test]
async fn interim_repair_child_then_parent_delete_settles_one_batch_from_leaves() {
    let db = database();
    let (parent, child) = {
        let c = db.lock().unwrap();
        let p = queries::create_note_folder(&c, "Outer", 0, None).unwrap();
        let f = queries::create_note_folder(&c, "Inner", 0, p.id).unwrap();
        queries::create_note(&c, f.id.unwrap(), "Leaf note", "text").unwrap();
        assert!(queries::delete_note_folder(&c, p.id.unwrap()).is_err());
        queries::delete_note_folder(&c, f.id.unwrap()).unwrap();
        queries::delete_note_folder(&c, p.id.unwrap()).unwrap();
        (p.uuid, f.uuid)
    };
    let transport = Arc::new(Controlled::new("", ""));
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    )
    .await
    .unwrap();
    assert_eq!(
        transport
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == "/v1/sync/push")
            .count(),
        1
    );
    let c = db.lock().unwrap();
    let count: i64 = c
        .query_row(
            "SELECT count(*) FROM note_folders WHERE uuid IN (?1,?2)",
            [parent, child],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        c.query_row("SELECT count(*) FROM sync_note_delete_receipts", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn interim_repair_promoted_folder_echo_does_not_undo_inflight_rename() {
    let db = database();
    let (folder, wire) = {
        let c = db.lock().unwrap();
        let f = queries::create_note_folder(&c, "Before", 0, None).unwrap();
        let mut row = queries::get_pending_rows(&c, "note_folders")
            .unwrap()
            .remove(0);
        row["updated_at"] = json!("2099-01-01 00:00:00");
        (f.uuid, row)
    };
    let mut fake = Controlled::new("/v1/sync/push", "");
    fake.pull = json!({"changes":{"note_folders":[wire]},"server_time":"later"});
    let transport = Arc::new(fake);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    ));
    transport.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE note_folders SET name='After' WHERE uuid=?1",
            [&folder],
        )
        .unwrap();
    transport.release.notify_one();
    assert!(job.await.unwrap().is_err());
    assert_eq!(
        db.lock()
            .unwrap()
            .query_row(
                "SELECT name FROM note_folders WHERE uuid=?1 AND sync_status='pending'",
                [folder],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "After"
    );
}

#[test]
fn interim_repair_nested_numeric_wire_quarantine_covers_ancestor_deletes() {
    let db = database();
    let c = db.lock().unwrap();
    let a = queries::create_note_folder(&c, "Live ancestor", 0, None).unwrap();
    let h = queries::create_note_folder(&c, "Hidden", 0, a.id).unwrap();
    queries::create_note(&c, h.id.unwrap(), "Pending", "body").unwrap();
    c.execute(
        "UPDATE note_folders SET sync_status='deleted' WHERE uuid=?1",
        [h.uuid],
    )
    .unwrap();
    let mut hidden = HiddenNotes::load(&c).unwrap();
    hidden.include_incoming_folders(&[
        json!({"uuid":"Y","id":901,"parent_id":900}),
        json!({"uuid":"X","id":900,"parent_id":h.id}),
    ]);
    assert!(hidden.contains("notes", &json!({"uuid":"new","folder_uuid":"Y"})));
    assert!(hidden.contains("notes", &json!({"uuid":"new","folder_id":901})));
    assert!(hidden.contains("note_folders", &json!({"uuid":a.uuid,"is_deleted":true})));
    assert!(!hidden.contains("note_folders", &json!({"uuid":a.uuid,"is_deleted":false})));
    let mut missing_id = HiddenNotes::load(&c).unwrap();
    missing_id.include_incoming_folders(&[
        json!({"uuid":"unrelated-root","id":null,"parent_id":null}),
        json!({"uuid":"Y","id":null,"parent_id":a.id}),
        json!({"uuid":"X","id":null,"parent_id":h.id}),
    ]);
    assert!(missing_id.contains("notes", &json!({"uuid":"new","folder_uuid":"Y"})));
    assert!(missing_id.contains("notes", &json!({"uuid":"new","folder_id":a.id})));
    assert!(!missing_id.contains(
        "notes",
        &json!({"uuid":"new","folder_uuid":"unrelated-root"})
    ));
}

#[tokio::test]
async fn interim_repair_racing_child_preserves_ack_until_manually_moved() {
    let db = database();
    let (folder, destination, original) = {
        let c = db.lock().unwrap();
        let folder = queries::create_note_folder(&c, "Deleted", 0, None).unwrap();
        let destination = queries::create_note_folder(&c, "Live", 0, None).unwrap();
        let original =
            queries::create_note(&c, folder.id.unwrap(), "Original", "Was deleted").unwrap();
        queries::delete_note_folder(&c, folder.id.unwrap()).unwrap();
        (folder, destination, original)
    };
    let first = Arc::new(Controlled::new("/v1/sync/push", ""));
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        first.clone(),
        Mode::PushOnly,
    ));
    first.entered.notified().await;
    let child = queries::create_note(
        &db.lock().unwrap(),
        folder.id.unwrap(),
        "Racing note",
        "Keep me",
    )
    .unwrap();
    first.release.notify_one();
    assert!(job.await.unwrap().is_err());
    {
        let c = db.lock().unwrap();
        assert_eq!(
            c.query_row(
                "SELECT content FROM notes WHERE uuid=?1",
                [&child.uuid],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "Keep me"
        );
        c.execute(
            "UPDATE notes SET folder_id=?1 WHERE uuid=?2",
            rusqlite::params![destination.id, child.uuid],
        )
        .unwrap();
    }
    let second = Arc::new(Controlled::new("", ""));
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        second.clone(),
        Mode::PushOnly,
    )
    .await
    .unwrap();
    for (path, body) in second.calls.lock().unwrap().iter() {
        if *path == "/v1/sync/push" {
            assert!(body.as_ref().unwrap()["changes"]["notes"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|r| r["uuid"] != original.uuid));
            assert!(body.as_ref().unwrap()["changes"]
                .get("note_folders")
                .is_none());
        }
    }
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM note_folders WHERE uuid=?1",
            [folder.uuid],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

async fn run(
    coordinator: Arc<Coordinator>,
    db: Arc<Mutex<Connection>>,
    transport: Arc<Controlled>,
    mode: Mode,
) -> Result<Value, String> {
    let session = transaction(&db, |c| Session::capture(c, "test"))?;
    let codec = SyncClient::from_session(&session)?;
    coordinator
        .execute(&db, session, mode, &codec, transport.as_ref())
        .await
}

async fn assert_pending<F: Future>(mut future: Pin<&mut F>) {
    std::future::poll_fn(|cx| {
        assert!(
            future.as_mut().poll(cx).is_pending(),
            "queued request must not complete in the earlier pass"
        );
        Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn protected_sync_queued_force_gets_own_payload_and_preserves_cursor_on_network_failure() {
    let coordinator = Arc::new(Coordinator::new());
    let db = database();
    let transport = Arc::new(Controlled::new("/v1/sync/push", "/v1/sync/pull"));
    let first = tokio::spawn(run(
        coordinator.clone(),
        db.clone(),
        transport.clone(),
        Mode::PushOnly,
    ));
    transport.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE shortcuts SET value='B',updated_at='2026-01-01 00:00:02'",
            [],
        )
        .unwrap();
    let second = run(coordinator, db.clone(), transport.clone(), Mode::FullPull);
    tokio::pin!(second);
    assert_pending(second.as_mut()).await;
    assert_eq!(transport.calls.lock().unwrap().len(), 2);
    assert_eq!(
        queries::get_setting(&db.lock().unwrap(), "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
    transport.release.notify_one();
    assert!(first.await.unwrap().unwrap_err().contains("pending"));
    assert!(second.await.unwrap_err().contains("network failure"));
    let calls = transport.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            "/v1/auth/me",
            "/v1/sync/push",
            "/v1/auth/me",
            "/v1/sync/push",
            "/v1/sync/pull"
        ]
    );
    assert_eq!(
        calls[3].1.as_ref().unwrap()["changes"]["shortcuts"][0]["value"],
        "B"
    );
    assert!(calls[4].1.as_ref().unwrap()["last_sync_at"].is_null());
    assert_eq!(
        queries::get_setting(&db.lock().unwrap(), "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn protected_sync_settings_aba_discards_auth_ack_and_pull_effects() {
    for pause in ["/v1/auth/me", "/v1/sync/push", "/v1/sync/pull"] {
        let db = database();
        let transport = Arc::new(Controlled::new(pause, ""));
        let job = tokio::spawn(run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        ));
        transport.entered.notified().await;
        {
            let conn = db.lock().unwrap();
            queries::set_setting(&conn, "test", "sync_api_key", "key-b").unwrap();
            queries::set_setting(&conn, "test", "sync_api_key", "key-a").unwrap();
        }
        transport.release.notify_one();
        assert!(
            job.await.unwrap().unwrap_err().contains("session changed"),
            "{pause}"
        );
        let conn = db.lock().unwrap();
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor")
        );
        assert!(
            queries::get_setting(&conn, "test", "sync_user_id")
                .unwrap()
                .is_none(),
            "settings changes invalidate cached identity too"
        );
        if pause != "/v1/sync/pull" {
            let status: String = conn
                .query_row("SELECT sync_status FROM shortcuts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(status, "pending");
        }
    }
}

#[tokio::test]
async fn protected_sync_foreign_owned_pending_content_never_uploads() {
    let db = database();
    db.lock()
        .unwrap()
        .execute("UPDATE shortcuts SET user_id='other-account'", [])
        .unwrap();
    let transport = Arc::new(Controlled::new("", ""));
    assert!(run(
        Arc::new(Coordinator::new()),
        db,
        transport.clone(),
        Mode::PushOnly
    )
    .await
    .unwrap_err()
    .contains("account conflict"));
    assert_eq!(transport.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn protected_sync_forced_pull_apply_conflict_keeps_saved_cursor() {
    let db = database();
    let mut fake = Controlled::new("/v1/sync/pull", "");
    fake.pull = json!({"changes":{"shortcuts":[{"uuid":"snippet","value":"remote","updated_at":"2026-01-01 00:00:09"}]},"server_time":"new-cursor"});
    let transport = Arc::new(fake);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::FullPull,
    ));
    transport.entered.notified().await;
    db.lock()
        .unwrap()
        .execute("UPDATE shortcuts SET value='B',sync_status='pending'", [])
        .unwrap();
    transport.release.notify_one();
    assert!(job.await.unwrap().unwrap_err().contains("Sync conflict"));
    assert_eq!(
        queries::get_setting(&db.lock().unwrap(), "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn protected_sync_competing_cursor_discards_stale_pull() {
    let db = database();
    let transport = Arc::new(Controlled::new("/v1/sync/pull", ""));
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    ));
    transport.entered.notified().await;
    queries::set_setting(&db.lock().unwrap(), "test", "last_sync_at", "other-process").unwrap();
    transport.release.notify_one();
    assert!(job.await.unwrap().unwrap_err().contains("cursor changed"));
    assert_eq!(
        queries::get_setting(&db.lock().unwrap(), "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("other-process")
    );
}

#[test]
fn protected_sync_session_checks_ca_bytes_and_scopes_cursor() {
    let db = database();
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, "first bytes").unwrap();
    let conn = db.lock().unwrap();
    queries::set_setting(&conn, "test", "sync_ca_cert", ca.to_str().unwrap()).unwrap();
    let session = Session::capture(&conn, "test").unwrap();
    assert_eq!(
        session.cursor(&conn, "account", false).unwrap(),
        None,
        "legacy unscoped cursor must not carry over"
    );
    session.save_context(&conn, "account").unwrap();
    assert_eq!(
        session.cursor(&conn, "account", false).unwrap().as_deref(),
        Some("old-cursor")
    );
    assert_eq!(session.cursor(&conn, "other", false).unwrap(), None);
    assert_eq!(session.cursor(&conn, "account", true).unwrap(), None);
    std::fs::write(&ca, "replacement bytes").unwrap();
    assert!(session.check(&conn).is_err());
}

#[tokio::test]
async fn protected_sync_agent_note_edit_and_history_survive_promoted_echo_and_replayed_pull()
{
    use crate::agent::{self, AccessPolicy, Mutation, RecordKind, RecordRef, WriteGroup};
    let db = database();
    let (note, folder) = {
        let conn = db.lock().unwrap();
        conn.execute("UPDATE shortcuts SET sync_status='synced'", [])
            .unwrap();
        let folder = queries::create_note_folder(&conn, "folder", 0, None).unwrap();
        let note = queries::create_note(&conn, folder.id.unwrap(), "note", "A").unwrap();
        conn.execute("UPDATE notes SET user_id='account'", [])
            .unwrap();
        conn.execute("UPDATE note_folders SET user_id='account'", [])
            .unwrap();
        (note, folder)
    };
    let mut fake = Controlled::new("/v1/sync/push", "");
    fake.pull = json!({"changes":{"notes":[{"uuid":note.uuid,"folder_uuid":folder.uuid,"title":"note","content":"A","created_at":"2026-01-01 00:00:01","updated_at":"2099-01-01 00:00:00","is_pinned":false,"pinned_sort_order":0,"user_id":"account","is_deleted":false}]},"server_time":"new-cursor"});
    let transport = Arc::new(fake);
    let coordinator = Arc::new(Coordinator::new());
    let job = tokio::spawn(run(
        coordinator.clone(),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    ));
    transport.entered.notified().await;
    {
        let mut conn = db.lock().unwrap();
        let target = RecordRef {
            kind: RecordKind::Note,
            uuid: note.uuid.clone(),
        };
        let revision = agent::get_record(&conn, &target).unwrap().revision;
        agent::apply_group(
            &mut conn,
            &AccessPolicy {
                enabled: true,
                credential_id: "test-agent".into(),
                modules: vec!["notes".into()],
                note_folder_uuids: vec![folder.uuid.clone()],
            },
            &WriteGroup {
                request_id: uuid::Uuid::new_v4().to_string(),
                label: "In-flight agent edit".into(),
                mutations: vec![Mutation {
                    target,
                    expected_revision: Some(revision),
                    create: false,
                    fields: json!({"content":"Агент B 📝"}),
                }],
            },
        )
        .unwrap();
    }
    transport.release.notify_one();
    assert!(job.await.unwrap().unwrap_err().contains("Sync conflict"));
    let mut next = Controlled::new("", "");
    // The paused note is not resent. The previously withheld version is
    // still present on this page, so the cursor must remain behind it.
    next.pull = transport.pull.clone();
    let next=Arc::new(next);
    assert!(run(coordinator, db.clone(), next.clone(), Mode::PushPull)
        .await
        .unwrap_err()
        .contains("Sync conflict"));
    assert!(!next.calls.lock().unwrap().iter().any(|c|c.0=="/v1/sync/push"));
    let conn = db.lock().unwrap();
    let row: (String, String) = conn
        .query_row(
            "SELECT content,sync_status FROM notes WHERE uuid=?1",
            [note.uuid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("Агент B 📝".into(), "pending".into()));
    let count: i64 = conn
        .query_row("SELECT count(*) FROM agent_operations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn protected_sync_foreign_finance_natural_key_alias_is_not_rekeyed_on_pull() {
    let db = database();
    let incoming = {
        let conn = db.lock().unwrap();
        conn.execute("UPDATE shortcuts SET sync_status='synced'", [])
            .unwrap();
        conn.execute("INSERT INTO finance_transactions(source_fingerprint,uuid,created_at,updated_at,user_id) VALUES('same-import','foreign-uuid','2026-01-01 00:00:01','2026-01-01 00:00:01','other-account')",[]).unwrap();
        let mut row = queries::get_pending_rows(&conn, "finance_transactions")
            .unwrap()
            .remove(0);
        conn.execute("UPDATE finance_transactions SET sync_status='synced'", [])
            .unwrap();
        row["uuid"] = json!("incoming-uuid");
        row["user_id"] = json!("account");
        row["updated_at"] = json!("2026-01-01 00:00:03");
        row
    };
    let mut fake = Controlled::new("", "");
    fake.pull = json!({"changes":{"finance_transactions":[incoming]},"server_time":"new-cursor"});
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushPull
    )
    .await
    .is_err());
    let row: (String, String) = db
        .lock()
        .unwrap()
        .query_row(
            "SELECT uuid,user_id FROM finance_transactions WHERE source_fingerprint='same-import'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("foreign-uuid".into(), "other-account".into()));
}

#[tokio::test]
async fn protected_sync_unrelated_pull_commits_but_reports_inflight_local_edits_pending() {
    for pause in ["/v1/sync/push", "/v1/sync/pull"] {
        let db = database();
        let mut fake = Controlled::new(pause, "");
        fake.pull = json!({"changes":{"shortcuts":[{"uuid":"unrelated","name":"remote","value":"remote content","description":"","links":"[]","obsidian_note":"","is_pinned":false,"pinned_sort_order":0,"updated_at":"2026-01-01 00:00:03","user_id":"account","is_deleted":false}]},"server_time":"new-cursor"});
        let transport = Arc::new(fake);
        let job = tokio::spawn(run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        ));
        transport.entered.notified().await;
        {
            let conn = db.lock().unwrap();
            if pause == "/v1/sync/push" {
                conn.execute(
                    "UPDATE shortcuts SET value='B',updated_at='2026-01-01 00:00:02'",
                    [],
                )
                .unwrap();
            } else {
                queries::create_shortcut(&conn, "new local", "new local content", "", "[]", "")
                    .unwrap();
            }
        }
        transport.release.notify_one();
        assert!(job.await.unwrap().unwrap_err().contains("pending"));
        let conn = db.lock().unwrap();
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("new-cursor")
        );
        let value: String = conn
            .query_row(
                "SELECT value FROM shortcuts WHERE uuid='unrelated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(value, "remote content");
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM shortcuts WHERE sync_status='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
}

#[tokio::test]
async fn protected_sync_pending_pull_notifies_only_after_content_commits() {
    for (incoming, stale) in [(true, false), (false, false), (true, true)] {
        let db = database();
        let mut transport = Controlled::new("/v1/sync/push", "");
        if stale {
            db.lock().unwrap().execute("INSERT INTO shortcuts(name,value,uuid,updated_at,sync_status,user_id)
                VALUES('local','newer content','unrelated','2026-01-01 00:00:04','synced','account')", []).unwrap();
        }
        if incoming {
            transport.pull["changes"]["shortcuts"] = json!([{
                "uuid":"unrelated", "name":"remote", "value":"remote content", "description":"",
                "links":"[]", "obsidian_note":"", "is_pinned":false, "pinned_sort_order":0,
                "updated_at":"2026-01-01 00:00:03", "user_id":"account", "is_deleted":false
            }]);
        }
        let transport = Arc::new(transport);
        let worker_db = db.clone();
        let worker_transport = transport.clone();
        let pass = tokio::spawn(async move {
            let session = transaction(&worker_db, |conn| Session::capture(conn, "test")).unwrap();
            let codec = SyncClient::from_session(&session).unwrap();
            let mut observed = false;
            let outcome = Coordinator::new().execute_observing_pending_pull(
                &worker_db, session, Mode::Report { full: false, required: None },
                &codec, worker_transport.as_ref(), || {
                    let conn = worker_db.try_lock().expect("notify after releasing the DB lock");
                    let value: String = conn.query_row(
                        "SELECT value FROM shortcuts WHERE uuid='unrelated'", [], |row| row.get(0),
                    ).expect("the pulled row must already be visible");
                    assert_eq!(value, "remote content");
                    observed = true;
                },
            ).await;
            (outcome, observed)
        });
        transport.entered.notified().await;
        db.lock().unwrap().execute(
            "UPDATE shortcuts SET value='B',updated_at='2026-01-01 00:00:02' WHERE uuid='snippet'", [],
        ).unwrap();
        transport.release.notify_one();
        let (outcome, observed) = pass.await.unwrap();
        assert!(outcome.unwrap_err().starts_with("Sync pending:"));
        assert_eq!(observed, incoming && !stale, "only committed data changes should invalidate the views");
    }
}
