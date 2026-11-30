//! Real coordinator/SQLite/agent regressions; only HTTP is synthetic.
use super::*;
use crate::agent::{
    self, AccessPolicy, InitialOwnerBinding, Mutation, RecordKind, RecordRef, WriteGroup,
};

#[path = "binding_review_tests.rs"]
mod review_tests;

fn local_snippet() -> (Arc<Mutex<Connection>>, RecordRef) {
    let db = database();
    let target = {
        let conn = db.lock().unwrap();
        conn.execute("DELETE FROM shortcuts WHERE uuid='snippet'", [])
            .unwrap();
        let row = queries::create_shortcut(&conn, "Local", "Original 📝", "", "[]", "").unwrap();
        RecordRef {
            kind: RecordKind::Snippet,
            uuid: row.uuid,
        }
    };
    (db, target)
}

fn policy() -> AccessPolicy {
    AccessPolicy {
        enabled: true,
        credential_id: "binding-tests".into(),
        modules: vec!["snippets".into(), "notes".into(), "tasks".into()],
        note_folder_uuids: vec![],
    }
}

fn edit(conn: &mut Connection, target: &RecordRef, fields: Value) -> agent::WriteResult {
    let revision = agent::get_record(conn, target).unwrap().revision;
    agent::apply_group(
        conn,
        &policy(),
        &WriteGroup {
            request_id: uuid::Uuid::new_v4().to_string(),
            label: "Agent edit".into(),
            mutations: vec![Mutation {
                target: target.clone(),
                expected_revision: Some(revision),
                create: false,
                fields,
            }],
        },
    )
    .unwrap()
}

fn bind(conn: &mut Connection, target: &RecordRef, account: &str) {
    let binding = InitialOwnerBinding {
        target: target.clone(),
        expected_revision: agent::get_record(conn, target).unwrap().revision,
    };
    agent::bind_initial_owner(conn, account, &[binding]).unwrap();
}

fn owner(conn: &Connection, target: &RecordRef) -> String {
    conn.query_row(
        &format!("SELECT user_id FROM {} WHERE uuid=?1", target.kind.table()),
        [&target.uuid],
        |r| r.get(0),
    )
    .unwrap()
}

fn binding_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM agent_owner_bindings", [], |r| {
        r.get(0)
    })
    .unwrap()
}

fn snippet_echo(conn: &Connection, target: &RecordRef) -> Value {
    let mut row = queries::get_pending_rows(conn, "shortcuts")
        .unwrap()
        .into_iter()
        .find(|r| r["uuid"] == target.uuid)
        .unwrap();
    row["user_id"] = json!("account");
    row["updated_at"] = json!("2099-01-01 00:00:00");
    row["is_deleted"] = json!(false);
    json!({"changes":{"shortcuts":[row]}, "server_time":"new-cursor"})
}

// Missing coordinator binding must make the real own echo invalidate recovery.
#[tokio::test]
async fn sync_binding_verified_echo_preserves_revision_history_and_reopen_undo() {
    let (db, target) = local_snippet();
    let file = tempfile::NamedTempFile::new().unwrap();
    let (result, history, revision) = {
        let mut conn = db.lock().unwrap();
        conn.execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
            .unwrap();
        *conn = Connection::open(file.path()).unwrap();
        let result = edit(&mut conn, &target, json!({"value":"Agent 🚀"}));
        let history: String = conn
            .query_row("SELECT after_json FROM agent_revisions", [], |r| r.get(0))
            .unwrap();
        let revision = agent::get_record(&conn, &target).unwrap().revision;
        (result, history, revision)
    };
    let mut fake = Controlled::new("", "");
    fake.pull = snippet_echo(&db.lock().unwrap(), &target);
    let transport = Arc::new(fake);
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    )
    .await
    .unwrap();
    {
        let calls = transport.calls.lock().unwrap();
        assert_eq!(
            calls[1].1.as_ref().unwrap()["changes"]["shortcuts"][0]["user_id"],
            "account",
            "bind before preparing the upload"
        );
    }
    let mut conn = db.lock().unwrap();
    *conn = Connection::open(file.path()).unwrap();
    run_migrations(&conn).unwrap();
    assert_eq!(owner(&conn, &target), "account");
    assert_eq!(
        agent::get_record(&conn, &target).unwrap().revision,
        revision
    );
    assert_eq!(
        conn.query_row::<String, _, _>("SELECT after_json FROM agent_revisions", [], |r| r.get(0))
            .unwrap(),
        history
    );
    agent::undo_operation(&mut conn, &result.operation_id).unwrap();
    assert_eq!(
        agent::get_record(&conn, &target).unwrap().fields["value"],
        "Original 📝"
    );
    assert_eq!(owner(&conn, &target), "account");
}

#[tokio::test]
async fn sync_binding_note_wire_echo_and_reopen_preserve_agent_undo() {
    let (db, _) = local_snippet();
    let file = tempfile::NamedTempFile::new().unwrap();
    let (target, result, history, revision, pull) = {
        let mut conn = db.lock().unwrap();
        conn.execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
            .unwrap();
        *conn = Connection::open(file.path()).unwrap();
        let folder = queries::create_note_folder(&conn, "Folder 📁", 0, None).unwrap();
        let note =
            queries::create_note(&conn, folder.id.unwrap(), "Note", "Original note 📝").unwrap();
        let target = RecordRef {
            kind: RecordKind::Note,
            uuid: note.uuid.clone(),
        };
        let mut access = policy();
        access.note_folder_uuids.push(folder.uuid.clone());
        let before = agent::get_record(&conn, &target).unwrap().revision;
        let result = agent::apply_group(
            &mut conn,
            &access,
            &WriteGroup {
                request_id: uuid::Uuid::new_v4().to_string(),
                label: "Note edit".into(),
                mutations: vec![Mutation {
                    target: target.clone(),
                    expected_revision: Some(before),
                    create: false,
                    fields: json!({"content":"Agent note 🚀"}),
                }],
            },
        )
        .unwrap();
        let revision = agent::get_record(&conn, &target).unwrap().revision;
        let history: String = conn
            .query_row("SELECT after_json FROM agent_revisions", [], |r| r.get(0))
            .unwrap();
        let mut row = queries::get_pending_rows(&conn, "notes").unwrap().remove(0);
        row.as_object_mut().unwrap().remove("folder_id");
        row["folder_uuid"] = json!(folder.uuid);
        row["user_id"] = json!("account");
        row["updated_at"] = json!("2099-01-01 00:00:00");
        row["is_deleted"] = json!(false);
        let mut folder_row = queries::get_pending_rows(&conn, "note_folders")
            .unwrap()
            .remove(0);
        folder_row["user_id"] = json!("account");
        folder_row["parent_uuid"] = Value::Null;
        folder_row["updated_at"] = json!("2099-01-01 00:00:00");
        folder_row["is_deleted"] = json!(false);
        let pull = json!({"changes":{"note_folders":[folder_row],"notes":[row]},"server_time":"new-cursor"});
        (target, result, history, revision, pull)
    };
    let mut fake = Controlled::new("", "");
    fake.pull = pull;
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushPull,
    )
    .await
    .unwrap();
    let mut conn = db.lock().unwrap();
    *conn = Connection::open(file.path()).unwrap();
    run_migrations(&conn).unwrap();
    assert_eq!(
        agent::get_record(&conn, &target).unwrap().revision,
        revision
    );
    assert_eq!(
        conn.query_row::<String, _, _>("SELECT after_json FROM agent_revisions", [], |r| r.get(0))
            .unwrap(),
        history
    );
    agent::undo_operation(&mut conn, &result.operation_id).unwrap();
    assert_eq!(
        agent::get_record(&conn, &target).unwrap().fields["content"],
        "Original note 📝"
    );
    assert_eq!(owner(&conn, &target), "account");
}

#[tokio::test]
async fn sync_binding_later_user_edit_survives_and_undo_conflicts() {
    let (db, target) = local_snippet();
    let result = edit(&mut db.lock().unwrap(), &target, json!({"value":"Agent"}));
    let mut fake = Controlled::new("/v1/sync/push", "");
    fake.pull = snippet_echo(&db.lock().unwrap(), &target);
    let transport = Arc::new(fake);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    ));
    transport.entered.notified().await;
    db.lock().unwrap().execute("UPDATE shortcuts SET value='Later user',updated_at='2098-01-01 00:00:00',sync_status='pending' WHERE uuid=?1", [&target.uuid]).unwrap();
    transport.release.notify_one();
    assert!(job.await.unwrap().is_err());
    let mut conn = db.lock().unwrap();
    assert_eq!(owner(&conn, &target), "account");
    assert_eq!(
        agent::get_record(&conn, &target).unwrap().fields["value"],
        "Later user"
    );
    assert_eq!(
        agent::undo_operation(&mut conn, &result.operation_id)
            .unwrap_err()
            .code,
        "conflict"
    );
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn sync_binding_legacy_synced_empty_content_and_child_candidates_are_witnessed() {
    let (db, snippet) = local_snippet();
    let (targets, revisions, timestamps) = {
        let conn = db.lock().unwrap();
        let folder = queries::create_note_folder(&conn, "Local folder", 0, None).unwrap();
        let note = queries::create_note(&conn, folder.id.unwrap(), "Note", "Text").unwrap();
        let task = queries::create_task(&conn, "Task", None, None).unwrap();
        // Parent is already owned; only child candidates cause task normalization.
        conn.execute(
            "UPDATE tasks SET user_id='account' WHERE uuid=?1",
            [&task.uuid],
        )
        .unwrap();
        let checkbox =
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Check").unwrap();
        let link =
            queries::create_task_link(&conn, task.id.unwrap(), "https://example.com", Some("Link"))
                .unwrap();
        conn.execute("INSERT INTO shortcuts(name,value,uuid,sync_status,user_id,updated_at) VALUES('Deleted','keep','deleted-test','deleted','','2026-01-01 00:00:01')", []).unwrap();
        let targets = vec![
            snippet,
            RecordRef {
                kind: RecordKind::Note,
                uuid: note.uuid,
            },
            RecordRef {
                kind: RecordKind::Task,
                uuid: task.uuid,
            },
            RecordRef {
                kind: RecordKind::Checkbox,
                uuid: checkbox.uuid,
            },
            RecordRef {
                kind: RecordKind::TaskLink,
                uuid: link.uuid,
            },
        ];
        for table in [
            "shortcuts",
            "notes",
            "tasks",
            "task_checkboxes",
            "task_links",
            "note_folders",
        ] {
            conn.execute(
                &format!("UPDATE {table} SET sync_status='synced' WHERE sync_status!='deleted'"),
                [],
            )
            .unwrap();
        }
        let revisions = targets
            .iter()
            .map(|t| agent::get_record(&conn, t).unwrap().revision)
            .collect::<Vec<_>>();
        let timestamps = targets
            .iter()
            .map(|t| {
                conn.query_row::<String, _, _>(
                    &format!("SELECT updated_at FROM {} WHERE uuid=?1", t.kind.table()),
                    [&t.uuid],
                    |r| r.get(0),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        (targets, revisions, timestamps)
    };
    // A network failure leaves initial ownership committed without ordinary ACK/purge.
    let fake = Arc::new(Controlled::new("", "/v1/sync/push"));
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        fake,
        Mode::PushOnly
    )
    .await
    .is_err());
    let conn = db.lock().unwrap();
    for ((target, revision), timestamp) in targets.iter().zip(revisions).zip(timestamps) {
        assert_eq!(owner(&conn, target), "account");
        assert_eq!(agent::get_record(&conn, target).unwrap().revision, revision);
        assert_eq!(
            conn.query_row::<String, _, _>(
                &format!(
                    "SELECT updated_at FROM {} WHERE uuid=?1",
                    target.kind.table()
                ),
                [&target.uuid],
                |r| r.get(0)
            )
            .unwrap(),
            timestamp
        );
        assert_eq!(
            conn.query_row::<String, _, _>(
                &format!(
                    "SELECT sync_status FROM {} WHERE uuid=?1",
                    target.kind.table()
                ),
                [&target.uuid],
                |r| r.get(0)
            )
            .unwrap(),
            "synced"
        );
    }
    assert_eq!(
        binding_count(&conn),
        4,
        "already owned task is not retroactively normalized"
    );
    assert_eq!(
        conn.query_row::<String, _, _>("SELECT user_id FROM note_folders", [], |r| r.get(0))
            .unwrap(),
        ""
    );
    assert_eq!(
        conn.query_row::<String, _, _>(
            "SELECT user_id FROM shortcuts WHERE uuid='deleted-test'",
            [],
            |r| r.get(0)
        )
        .unwrap(),
        ""
    );
}

#[tokio::test]
async fn sync_binding_failed_or_stale_auth_never_assigns_cached_account() {
    for changed in [false, true] {
        let (db, target) = local_snippet();
        queries::set_setting(
            &db.lock().unwrap(),
            "test",
            "sync_user_id",
            "cached-wrong-account",
        )
        .unwrap();
        let transport = Arc::new(Controlled::new(
            if changed { "/v1/auth/me" } else { "" },
            if changed { "" } else { "/v1/auth/me" },
        ));
        let job = tokio::spawn(run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        ));
        if changed {
            transport.entered.notified().await;
            let conn = db.lock().unwrap();
            queries::set_setting(&conn, "test", "sync_api_key", "key-b").unwrap();
            queries::set_setting(&conn, "test", "sync_api_key", "key-a").unwrap();
            transport.release.notify_one();
        }
        assert!(job.await.unwrap().is_err());
        let conn = db.lock().unwrap();
        assert_eq!(owner(&conn, &target), "");
        assert_eq!(binding_count(&conn), 0);
        assert_eq!(transport.calls.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn sync_binding_tampered_or_cleared_outgoing_owner_never_uploads() {
    for (replacement, status) in [
        ("", "pending"),
        ("account", "pending"),
        ("", "deleted"),
        ("account", "deleted"),
    ] {
        let (db, target) = local_snippet();
        {
            let mut conn = db.lock().unwrap();
            bind(&mut conn, &target, "original-account");
            conn.execute(
                "UPDATE shortcuts SET user_id=?1,sync_status=?2 WHERE uuid=?3",
                rusqlite::params![replacement, status, target.uuid],
            )
            .unwrap();
        }
        let transport = Arc::new(Controlled::new("", ""));
        assert!(
            run(
                Arc::new(Coordinator::new()),
                db.clone(),
                transport.clone(),
                Mode::PushOnly
            )
            .await
            .is_err(),
            "bound owner {replacement:?} must fail closed"
        );
        assert_eq!(
            transport.calls.lock().unwrap().len(),
            1,
            "must reject before upload"
        );
        assert_eq!(owner(&db.lock().unwrap(), &target), replacement);
    }
}

#[tokio::test]
async fn sync_binding_synced_owner_tampered_during_pull_cannot_be_repaired_by_echo() {
    for replacement in ["", "account"] {
        let (db, target) = local_snippet();
        let mut fake = Controlled::new("/v1/sync/pull", "");
        {
            let mut conn = db.lock().unwrap();
            fake.pull = snippet_echo(&conn, &target);
            bind(
                &mut conn,
                &target,
                if replacement.is_empty() {
                    "account"
                } else {
                    "original-account"
                },
            );
            conn.execute(
                "UPDATE shortcuts SET sync_status='synced' WHERE uuid=?1",
                [&target.uuid],
            )
            .unwrap();
        }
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
                "UPDATE shortcuts SET user_id=?1 WHERE uuid=?2",
                rusqlite::params![replacement, target.uuid],
            )
            .unwrap();
        transport.release.notify_one();
        assert!(job.await.unwrap().is_err());
        let conn = db.lock().unwrap();
        assert_eq!(owner(&conn, &target), replacement);
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor")
        );
    }
}

#[tokio::test]
async fn sync_binding_retained_mapping_after_purge_rejects_foreign_pull_atomically() {
    let (db, target) = local_snippet();
    let mut fake = Controlled::new("", "");
    {
        let mut conn = db.lock().unwrap();
        fake.pull = snippet_echo(&conn, &target);
        bind(&mut conn, &target, "original-account");
        conn.execute("DELETE FROM shortcuts WHERE uuid=?1", [&target.uuid])
            .unwrap();
    }
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushPull
    )
    .await
    .is_err());
    let conn = db.lock().unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT count(*) FROM shortcuts", [], |r| r.get(0))
            .unwrap(),
        0
    );
    assert_eq!(binding_count(&conn), 1);
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn sync_binding_storage_failure_rolls_back_all_assignments_and_identity_cache() {
    let (db, target) = local_snippet();
    {
        let conn = db.lock().unwrap();
        queries::create_shortcut(&conn, "Second", "Second", "", "[]", "").unwrap();
        conn.execute_batch("CREATE TRIGGER binding_failure BEFORE INSERT ON agent_owner_bindings WHEN (SELECT count(*) FROM agent_owner_bindings)>0 BEGIN SELECT RAISE(ABORT,'synthetic binding storage failure'); END;").unwrap();
    }
    let transport = Arc::new(Controlled::new("", ""));
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushOnly
    )
    .await
    .is_err());
    let conn = db.lock().unwrap();
    assert_eq!(owner(&conn, &target), "");
    assert_eq!(
        conn.query_row::<i64, _, _>(
            "SELECT count(*) FROM shortcuts WHERE user_id!=''",
            [],
            |r| r.get(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(binding_count(&conn), 0);
    assert!(queries::get_setting(&conn, "test", "sync_user_id")
        .unwrap()
        .is_none());
    assert_eq!(transport.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sync_binding_synced_empty_created_during_push_or_pull_is_bound_before_echo() {
    for pause in ["/v1/sync/push", "/v1/sync/pull"] {
        let (db, first) = local_snippet();
        let uuid = uuid::Uuid::new_v4().to_string();
        let target = RecordRef {
            kind: RecordKind::Snippet,
            uuid: uuid.clone(),
        };
        let mut fake = Controlled::new(pause, "");
        fake.pull = json!({"changes":{"shortcuts":[{"uuid":uuid,"name":"Late","value":"Agent late","description":"","links":"[]","obsidian_note":"","is_pinned":false,"pinned_sort_order":0,"updated_at":"2099-01-01 00:00:00","user_id":"account","is_deleted":false}]},"server_time":"new-cursor"});
        let transport = Arc::new(fake);
        let job = tokio::spawn(run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        ));
        transport.entered.notified().await;
        let result = {
            let mut conn = db.lock().unwrap();
            conn.execute("INSERT INTO shortcuts(name,value,uuid,sync_status,user_id,updated_at) VALUES('Late','Original late',?1,'pending','','2026-01-01 00:00:01')",[&target.uuid]).unwrap();
            let result = edit(&mut conn, &target, json!({"value":"Agent late"}));
            conn.execute(
                "UPDATE shortcuts SET sync_status='synced' WHERE uuid=?1",
                [&target.uuid],
            )
            .unwrap();
            result
        };
        transport.release.notify_one();
        job.await.unwrap().unwrap();
        let mut conn = db.lock().unwrap();
        assert_eq!(owner(&conn, &first), "account");
        assert_eq!(
            binding_count(&conn),
            2,
            "late empty owner needs an authenticated witness, not a pull-derived owner"
        );
        agent::undo_operation(&mut conn, &result.operation_id).unwrap();
        assert_eq!(
            agent::get_record(&conn, &target).unwrap().fields["value"],
            "Original late"
        );
    }
}

#[tokio::test]
async fn sync_binding_untouched_foreign_synced_rows_are_not_rebound_or_loaded_as_content() {
    let (db, target) = local_snippet();
    db.lock().unwrap().execute("INSERT INTO shortcuts(name,value,uuid,sync_status,user_id,links,updated_at) VALUES('Foreign','Keep','legacy-foreign-id','synced','other-account','invalid legacy JSON','2026-01-01 00:00:01')",[]).unwrap();
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(Controlled::new("", "")),
        Mode::PushOnly,
    )
    .await
    .unwrap();
    let conn = db.lock().unwrap();
    assert_eq!(owner(&conn, &target), "account");
    assert_eq!(binding_count(&conn), 1);
    assert_eq!(
        conn.query_row::<String, _, _>(
            "SELECT user_id FROM shortcuts WHERE uuid='legacy-foreign-id'",
            [],
            |r| r.get(0)
        )
        .unwrap(),
        "other-account"
    );
}

#[tokio::test]
async fn sync_binding_task_wire_echo_keeps_aggregate_revision_and_undo() {
    let (db, _) = local_snippet();
    let (task_target, child_target, result, revision, pull) = {
        let mut conn = db.lock().unwrap();
        let task = queries::create_task(&conn, "Task", None, None).unwrap();
        let child =
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Original child").unwrap();
        queries::create_task_link(
            &conn,
            task.id.unwrap(),
            "https://example.com",
            Some("Original link"),
        )
        .unwrap();
        let task_target = RecordRef {
            kind: RecordKind::Task,
            uuid: task.uuid,
        };
        let child_target = RecordRef {
            kind: RecordKind::Checkbox,
            uuid: child.uuid,
        };
        let result = edit(&mut conn, &child_target, json!({"text":"Agent child ✅"}));
        let revision = agent::get_record(&conn, &task_target).unwrap().revision;
        let session = Session::capture(&conn, "test").unwrap();
        let codec = SyncClient::from_session(&session).unwrap();
        let mut changes = codec.collect_pending(&conn).unwrap().0;
        for rows in changes.values_mut() {
            for row in rows.as_array_mut().unwrap() {
                row["user_id"] = json!("account");
                row["updated_at"] = json!("2099-01-01 00:00:00");
            }
        }
        (
            task_target,
            child_target,
            result,
            revision,
            json!({"changes":changes,"server_time":"new-cursor"}),
        )
    };
    let mut fake = Controlled::new("", "");
    fake.pull = pull;
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushPull,
    )
    .await
    .unwrap();
    let mut conn = db.lock().unwrap();
    assert_eq!(
        agent::get_record(&conn, &task_target).unwrap().revision,
        revision
    );
    assert_eq!(binding_count(&conn), 4);
    agent::undo_operation(&mut conn, &result.operation_id).unwrap();
    assert_eq!(
        agent::get_record(&conn, &child_target).unwrap().fields["text"],
        "Original child"
    );
    assert_eq!(owner(&conn, &task_target), "account");
    assert_eq!(owner(&conn, &child_target), "account");
}

#[tokio::test]
async fn sync_binding_ack_rechecks_bound_synced_children_before_delete_cascade() {
    let (db, _) = local_snippet();
    let (task_uuid, child_uuid) = {
        let mut conn = db.lock().unwrap();
        let task = queries::create_task(&conn, "Task", None, None).unwrap();
        let child =
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Keep child").unwrap();
        bind(
            &mut conn,
            &RecordRef {
                kind: RecordKind::Task,
                uuid: task.uuid.clone(),
            },
            "account",
        );
        conn.execute(
            "UPDATE tasks SET sync_status='deleted' WHERE uuid=?1",
            [&task.uuid],
        )
        .unwrap();
        conn.execute(
            "UPDATE task_checkboxes SET sync_status='deleted' WHERE uuid=?1",
            [&child.uuid],
        )
        .unwrap();
        (task.uuid, child.uuid)
    };
    let transport = Arc::new(Controlled::new("/v1/sync/push", ""));
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushOnly,
    ));
    transport.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE task_checkboxes SET user_id='',sync_status='synced' WHERE uuid=?1",
            [&child_uuid],
        )
        .unwrap();
    transport.release.notify_one();
    assert!(job.await.unwrap().is_err());
    let conn = db.lock().unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>(
            "SELECT count(*) FROM tasks WHERE uuid=?1",
            [task_uuid],
            |r| r.get(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row::<String, _, _>(
            "SELECT user_id FROM task_checkboxes WHERE uuid=?1",
            [child_uuid],
            |r| r.get(0)
        )
        .unwrap(),
        ""
    );
    assert_eq!(binding_count(&conn), 3);
}

#[tokio::test]
async fn sync_binding_live_empty_child_under_deleted_task_defers_without_stalling_other_records() {
    let (db, target) = local_snippet();
    {
        let conn = db.lock().unwrap();
        let task = queries::create_task(&conn, "Deleted task", None, None).unwrap();
        queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Live orphan").unwrap();
        conn.execute(
            "UPDATE tasks SET sync_status='deleted' WHERE uuid=?1",
            [task.uuid],
        )
        .unwrap();
    }
    let transport = Arc::new(Controlled::new("", ""));
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushOnly
    )
    .await
    .is_err());
    let conn = db.lock().unwrap();
    assert_eq!(owner(&conn, &target), "account");
    assert_eq!(binding_count(&conn), 1);
    assert_eq!(transport.calls.lock().unwrap().len(), 2);
    assert_eq!(
        conn.query_row::<String, _, _>(
            "SELECT sync_status FROM shortcuts WHERE uuid=?1",
            [target.uuid],
            |r| r.get(0)
        )
        .unwrap(),
        "synced"
    );
}
