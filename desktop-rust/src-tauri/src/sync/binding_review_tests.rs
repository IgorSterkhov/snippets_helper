use super::*;

// All fixtures are local. Metadata remains owned by the current account; the
// dependency's immutable binding, not a foreign metadata row, must reject it.
fn metadata_fixture(table: &str) -> (Arc<Mutex<Connection>>, Value, RecordRef) {
    let (db, _) = local_snippet();
    let (row, target) = {
        let mut conn = db.lock().unwrap();
        conn.execute(
            "UPDATE shortcuts SET sync_status='synced',user_id='account'",
            [],
        )
        .unwrap();
        let (id, target) = match table {
            "note_folders" => {
                let root = queries::create_note_folder(&conn, "Root", 0, None).unwrap();
                let child = queries::create_note_folder(&conn, "Child", 0, root.id).unwrap();
                let note =
                    queries::create_note(&conn, child.id.unwrap(), "Note", "Keep note").unwrap();
                (
                    root.id.unwrap(),
                    RecordRef {
                        kind: RecordKind::Note,
                        uuid: note.uuid,
                    },
                )
            }
            "task_categories" => {
                let category = queries::create_task_category(&conn, "Category", "red").unwrap();
                let task = queries::create_task(&conn, "Task", category.id, None).unwrap();
                queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Keep child").unwrap();
                (
                    category.id.unwrap(),
                    RecordRef {
                        kind: RecordKind::Task,
                        uuid: task.uuid,
                    },
                )
            }
            "task_statuses" => {
                let status = queries::create_task_status(&conn, "Status", "red").unwrap();
                let task = queries::create_task(&conn, "Task", None, status.id).unwrap();
                queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Keep child").unwrap();
                (
                    status.id.unwrap(),
                    RecordRef {
                        kind: RecordKind::Task,
                        uuid: task.uuid,
                    },
                )
            }
            _ => unreachable!(),
        };
        bind(&mut conn, &target, "account");
        let metadata_uuid: String = conn
            .query_row(
                &format!("SELECT uuid FROM {table} WHERE id=?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap();
        let mut row = queries::get_pending_rows(&conn, table)
            .unwrap()
            .into_iter()
            .find(|r| r["uuid"] == metadata_uuid)
            .unwrap();
        for table in [
            "tasks",
            "task_checkboxes",
            "notes",
            "note_folders",
            "task_categories",
            "task_statuses",
        ] {
            conn.execute(
                &format!("UPDATE {table} SET sync_status='synced',user_id='account'"),
                [],
            )
            .unwrap();
        }
        row["user_id"] = json!("account");
        row["updated_at"] = json!("2099-01-01 00:00:00");
        row["is_deleted"] = json!(true);
        (row, target)
    };
    (db, row, target)
}

#[tokio::test]
async fn sync_binding_review_metadata_delete_rechecks_dependents_before_send_ack_and_pull() {
    for table in ["task_categories", "task_statuses", "note_folders"] {
        for phase in ["prepare", "ack", "pull"] {
            let (db, row, target) = metadata_fixture(table);
            let mut fake = Controlled::new(
                if phase == "ack" {
                    "/v1/sync/push"
                } else if phase == "pull" {
                    "/v1/sync/pull"
                } else {
                    ""
                },
                "",
            );
            {
                let conn = db.lock().unwrap();
                if phase != "pull" {
                    if table=="note_folders" && phase=="ack" {
                        // Send a real leaf tombstone. A subtree already known
                        // to be ambiguous would now be withheld before HTTP.
                        conn.execute("UPDATE note_folders SET parent_id=NULL WHERE name='Child'",[]).unwrap();
                    }
                    conn.execute(
                        &format!("UPDATE {table} SET sync_status='deleted' WHERE uuid=?1"),
                        [row["uuid"].as_str().unwrap()],
                    )
                    .unwrap();
                }
                if phase == "prepare" {
                    conn.execute(
                        &format!(
                            "UPDATE {} SET user_id='foreign' WHERE uuid=?1",
                            target.kind.table()
                        ),
                        [&target.uuid],
                    )
                    .unwrap();
                }
            }
            if phase == "pull" {
                fake.pull = json!({"changes":{table:[row.clone()]},"server_time":"new-cursor"});
            }
            let transport = Arc::new(fake);
            let job = tokio::spawn(run(
                Arc::new(Coordinator::new()),
                db.clone(),
                transport.clone(),
                if phase == "pull" {
                    Mode::PushPull
                } else {
                    Mode::PushOnly
                },
            ));
            if phase != "prepare" {
                transport.entered.notified().await;
                if table=="note_folders" && phase=="ack" {
                    db.lock().unwrap().execute("UPDATE note_folders SET parent_id=(SELECT id FROM note_folders WHERE name='Root') WHERE name='Child'",[]).unwrap();
                }
                db.lock()
                    .unwrap()
                    .execute(
                        &format!(
                            "UPDATE {} SET user_id='foreign' WHERE uuid=?1",
                            target.kind.table()
                        ),
                        [&target.uuid],
                    )
                    .unwrap();
                transport.release.notify_one();
            }
            assert!(
                job.await.unwrap().is_err(),
                "{table}/{phase} must preserve foreign dependent"
            );
            let conn = db.lock().unwrap();
            assert_eq!(owner(&conn, &target), "foreign");
            let status: String = conn
                .query_row(
                    &format!("SELECT sync_status FROM {table} WHERE uuid=?1"),
                    [row["uuid"].as_str().unwrap()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                status,
                if phase == "pull" { "synced" } else { "deleted" },
                "{table}/{phase}: metadata effect rolled back"
            );
            assert_eq!(
                queries::get_setting(&conn, "test", "last_sync_at")
                    .unwrap()
                    .as_deref(),
                Some("old-cursor")
            );
            if phase == "prepare" {
                assert_eq!(transport.calls.lock().unwrap().len(), 1);
            }
        }
    }
}

#[tokio::test]
async fn sync_binding_review_metadata_owned_synced_dependents_allow_ordinary_tombstone_pull() {
    for table in ["task_categories", "task_statuses", "note_folders"] {
        let (db, row, target) = metadata_fixture(table);
        let mut fake = Controlled::new("", "");
        fake.pull = json!({"changes":{table:[row.clone()]},"server_time":"new-cursor"});
        let outcome = run(
            Arc::new(Coordinator::new()),
            db.clone(),
            Arc::new(fake),
            Mode::PushPull,
        )
        .await;
        if table=="note_folders" {
            assert!(outcome.unwrap_err().contains("preserved locally"));
        } else {outcome.unwrap();}
        let conn = db.lock().unwrap();
        assert_eq!(owner(&conn, &target), "account");
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("new-cursor")
        );
    }
}

#[tokio::test]
async fn sync_binding_review_offline_native_task_delete_tombstones_children_then_acks() {
    let (db, unrelated) = local_snippet();
    let (task_uuid, child_uuid, old_deleted_uuid) = {
        let mut conn = db.lock().unwrap();
        let task = queries::create_task(&conn, "Delete offline", None, None).unwrap();
        let child =
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Hidden text").unwrap();
        let deleted =
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Already deleted")
                .unwrap();
        queries::create_task_link(
            &conn,
            task.id.unwrap(),
            "https://example.com",
            Some("Hidden link"),
        )
        .unwrap();
        conn.execute("UPDATE task_checkboxes SET sync_status='deleted',updated_at='2025-01-01 00:00:00' WHERE uuid=?1",[&deleted.uuid]).unwrap();
        // Actual native command's guarded transaction + real deletion helper.
        agent::ui::commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| {
            queries::delete_task(tx, task.id.unwrap())
        })
        .unwrap();
        assert_eq!(
            conn.query_row::<String, _, _>(
                "SELECT sync_status FROM task_checkboxes WHERE uuid=?1",
                [&child.uuid],
                |r| r.get(0)
            )
            .unwrap(),
            "deleted",
            "native delete must record intent for descendants atomically"
        );
        assert_eq!(
            conn.query_row::<String, _, _>(
                "SELECT updated_at FROM task_checkboxes WHERE uuid=?1",
                [&deleted.uuid],
                |r| r.get(0)
            )
            .unwrap(),
            "2025-01-01 00:00:00"
        );
        (task.uuid, child.uuid, deleted.uuid)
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
    let conn = db.lock().unwrap();
    for (table, uuid) in [
        ("tasks", task_uuid),
        ("task_checkboxes", child_uuid),
        ("task_checkboxes", old_deleted_uuid),
    ] {
        assert_eq!(
            conn.query_row::<i64, _, _>(
                &format!("SELECT count(*) FROM {table} WHERE uuid=?1"),
                [uuid],
                |r| r.get(0)
            )
            .unwrap(),
            0
        );
    }
    assert_eq!(owner(&conn, &unrelated), "account");
    assert_eq!(
        binding_count(&conn),
        1,
        "deleted subtree never receives live bindings"
    );
    let calls = transport.calls.lock().unwrap();
    let changes = &calls
        .iter()
        .find(|c| c.0 == "/v1/sync/push")
        .unwrap()
        .1
        .as_ref()
        .unwrap()["changes"];
    for table in ["tasks", "task_checkboxes", "task_links"] {
        for row in changes[table].as_array().unwrap() {
            assert_eq!(
                row["is_deleted"], true,
                "hidden content must not upload live"
            );
        }
    }
}

#[tokio::test]
async fn sync_binding_review_native_task_delete_failure_rolls_back_parent_and_children() {
    let (db, _) = local_snippet();
    let mut conn = db.lock().unwrap();
    let task = queries::create_task(&conn, "Task", None, None).unwrap();
    queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Child").unwrap();
    conn.execute_batch("CREATE TRIGGER fail_child_delete BEFORE UPDATE OF sync_status ON task_checkboxes WHEN NEW.sync_status='deleted' BEGIN SELECT RAISE(ABORT,'storage failure'); END;").unwrap();
    assert!(
        agent::ui::commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| {
            queries::delete_task(tx, task.id.unwrap())
        })
        .is_err()
    );
    for table in ["tasks", "task_checkboxes"] {
        assert_eq!(
            conn.query_row::<String, _, _>(&format!("SELECT sync_status FROM {table}"), [], |r| r
                .get(0))
                .unwrap(),
            "pending"
        );
    }
}

#[tokio::test]
async fn sync_binding_review_legacy_hidden_units_defer_while_unrelated_note_and_cursor_commit() {
    for deleted_parent in ["tasks", "task_checkboxes"] {
        let (db, _) = local_snippet();
        let (task_uuid, note_uuid, child_uuid) = {
            let conn = db.lock().unwrap();
            let task = queries::create_task(&conn, "Legacy", None, None).unwrap();
            let root =
                queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Parent").unwrap();
            let child =
                queries::create_task_checkbox(&conn, task.id.unwrap(), root.id, "Must stay hidden")
                    .unwrap();
            queries::create_task_link(&conn, task.id.unwrap(), "https://example.com", None)
                .unwrap();
            let uuid = if deleted_parent == "tasks" {
                &task.uuid
            } else {
                &root.uuid
            };
            conn.execute(
                &format!("UPDATE {deleted_parent} SET sync_status='deleted' WHERE uuid=?1"),
                [uuid],
            )
            .unwrap();
            let folder = queries::create_note_folder(&conn, "Unrelated folder", 0, None).unwrap();
            let note =
                queries::create_note(&conn, folder.id.unwrap(), "Unrelated note", "Must sync")
                    .unwrap();
            (task.uuid, note.uuid, child.uuid)
        };
        let transport = Arc::new(Controlled::new("", ""));
        let error = run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        )
        .await
        .unwrap_err();
        assert!(error.contains("pending"));
        assert!(
            error.contains("explicit repair"),
            "persistent hidden subtree needs actionable diagnosis, not retry: {error}"
        );
        assert!(error.contains("preserved locally"));
        let conn = db.lock().unwrap();
        assert_eq!(
            conn.query_row::<String, _, _>(
                "SELECT sync_status FROM notes WHERE uuid=?1",
                [note_uuid],
                |r| r.get(0)
            )
            .unwrap(),
            "synced"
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
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("new-cursor")
        );
        let calls = transport.calls.lock().unwrap();
        let changes = &calls
            .iter()
            .find(|c| c.0 == "/v1/sync/push")
            .unwrap()
            .1
            .as_ref()
            .unwrap()["changes"];
        for table in ["tasks", "task_checkboxes", "task_links"] {
            assert!(changes.get(table).is_none(), "entire unsafe task omitted");
        }
    }
}

#[tokio::test]
async fn sync_binding_review_new_live_child_during_delete_ack_preserves_unit_not_unrelated_work() {
    for child_status in ["pending", "synced"] {
        let (db, unrelated) = local_snippet();
        let (task_id, task_uuid) = {
            let mut conn = db.lock().unwrap();
            let task = queries::create_task(&conn, "Task", None, None).unwrap();
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Delete child").unwrap();
            agent::ui::commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| {
                queries::delete_task(tx, task.id.unwrap())
            })
            .unwrap();
            assert_eq!(
                conn.query_row::<String, _, _>(
                    "SELECT sync_status FROM task_checkboxes WHERE task_id=?1",
                    [task.id.unwrap()],
                    |r| r.get(0)
                )
                .unwrap(),
                "deleted"
            );
            (task.id.unwrap(), task.uuid)
        };
        let transport = Arc::new(Controlled::new("/v1/sync/push", ""));
        let job = tokio::spawn(run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        ));
        transport.entered.notified().await;
        let child = {
            let conn = db.lock().unwrap();
            let child =
                queries::create_task_checkbox(&conn, task_id, None, "New after deletion").unwrap();
            conn.execute(
                "UPDATE task_checkboxes SET sync_status=?1 WHERE uuid=?2",
                rusqlite::params![child_status, child.uuid],
            )
            .unwrap();
            child
        };
        transport.release.notify_one();
        assert!(job.await.unwrap().unwrap_err().contains("pending"));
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
                "SELECT text FROM task_checkboxes WHERE uuid=?1",
                [child.uuid],
                |r| r.get(0)
            )
            .unwrap(),
            "New after deletion"
        );
        assert_eq!(
            conn.query_row::<String, _, _>(
                "SELECT sync_status FROM shortcuts WHERE uuid=?1",
                [unrelated.uuid],
                |r| r.get(0)
            )
            .unwrap(),
            "synced"
        );
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("new-cursor")
        );
    }
}

fn quarantined_fixture(
    deleted_parent: &str,
) -> (Arc<Mutex<Connection>>, String, RecordRef, Value, Value) {
    let (db, _) = local_snippet();
    let (task_uuid, leaf, row, metadata) = {
        let conn = db.lock().unwrap();
        let category = queries::create_task_category(&conn, "Category", "red").unwrap();
        let task = queries::create_task(&conn, "Deferred", category.id, None).unwrap();
        let root = queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Deleted ancestor")
            .unwrap();
        let leaf =
            queries::create_task_checkbox(&conn, task.id.unwrap(), root.id, "Synced but empty")
                .unwrap();
        let session = Session::capture(&conn, "test").unwrap();
        let changes = SyncClient::from_session(&session)
            .unwrap()
            .collect_pending(&conn)
            .unwrap()
            .0;
        let mut row = changes["task_checkboxes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["uuid"] == leaf.uuid)
            .unwrap()
            .clone();
        row["updated_at"] = json!("2099-01-01 00:00:00");
        row["user_id"] = json!("");
        let mut metadata = changes["task_categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["uuid"] == category.uuid)
            .unwrap()
            .clone();
        metadata["user_id"] = json!("account");
        metadata["is_deleted"] = json!(true);
        metadata["updated_at"] = json!("2099-01-01 00:00:00");
        conn.execute("UPDATE tasks SET sync_status='synced'", [])
            .unwrap();
        conn.execute("UPDATE task_checkboxes SET sync_status='synced'", [])
            .unwrap();
        conn.execute(
            "UPDATE task_categories SET sync_status='synced',user_id='account'",
            [],
        )
        .unwrap();
        let parent_uuid = if deleted_parent == "tasks" {
            &task.uuid
        } else {
            &root.uuid
        };
        conn.execute(
            &format!("UPDATE {deleted_parent} SET sync_status='deleted' WHERE uuid=?1"),
            [parent_uuid],
        )
        .unwrap();
        (
            task.uuid,
            RecordRef {
                kind: RecordKind::Checkbox,
                uuid: leaf.uuid,
            },
            row,
            metadata,
        )
    };
    (db, task_uuid, leaf, row, metadata)
}

#[tokio::test]
async fn sync_binding_review_quarantined_exact_empty_owner_echo_cannot_assign_or_advance() {
    for deleted_parent in ["tasks", "task_checkboxes"] {
        let (db, _, leaf, row, _) = quarantined_fixture(deleted_parent);
        let mut fake = Controlled::new("", "");
        fake.pull = json!({"changes":{"task_checkboxes":[row]},"server_time":"new-cursor"});
        let error = run(
            Arc::new(Coordinator::new()),
            db.clone(),
            Arc::new(fake),
            Mode::PushPull,
        )
        .await
        .unwrap_err();
        let conn = db.lock().unwrap();
        assert_eq!(
            owner(&conn, &leaf),
            "",
            "an exact wire echo must not supply a deferred row's initial owner"
        );
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor")
        );
        assert!(
            error.contains("conflict") && error.contains("deferred"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn sync_binding_review_quarantined_metadata_echo_cannot_apply_indirect_effect() {
    for deleted_parent in ["tasks", "task_checkboxes"] {
        let (db, _, leaf, _, metadata) = quarantined_fixture(deleted_parent);
        let mut fake = Controlled::new("/v1/sync/pull", "");
        fake.pull =
            json!({"changes":{"task_categories":[metadata.clone()]},"server_time":"new-cursor"});
        let transport = Arc::new(fake);
        let job = tokio::spawn(run(
            Arc::new(Coordinator::new()),
            db.clone(),
            transport.clone(),
            Mode::PushPull,
        ));
        transport.entered.notified().await;
        let original = {
            let conn = db.lock().unwrap();
            conn.execute(
                "UPDATE task_categories SET sync_status='deleted' WHERE uuid=?1",
                [metadata["uuid"].as_str().unwrap()],
            )
            .unwrap();
            conn.query_row::<String, _, _>(
                "SELECT updated_at FROM task_categories WHERE uuid=?1",
                [metadata["uuid"].as_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap()
        };
        transport.release.notify_one();
        let error = job.await.unwrap().unwrap_err();
        let conn = db.lock().unwrap();
        assert_eq!(owner(&conn, &leaf), "");
        assert_eq!(
            conn.query_row::<String, _, _>(
                "SELECT updated_at FROM task_categories WHERE uuid=?1",
                [metadata["uuid"].as_str().unwrap()],
                |r| r.get(0)
            )
            .unwrap(),
            original
        );
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor")
        );
        assert!(
            error.contains("conflict") && error.contains("deferred"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn sync_binding_review_quarantined_reparenting_checks_old_new_and_parent_locations() {
    for location in ["parent_reference", "old_task", "new_task"] {
        let (db, unsafe_task, leaf, unsafe_row, _) = quarantined_fixture("task_checkboxes");
        let (safe_task, safe_child, mut row) = {
            let mut conn = db.lock().unwrap();
            let task = queries::create_task(&conn, "Safe task", None, None).unwrap();
            let child =
                queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Safe child").unwrap();
            bind(
                &mut conn,
                &RecordRef {
                    kind: RecordKind::Task,
                    uuid: task.uuid.clone(),
                },
                "account",
            );
            let session = Session::capture(&conn, "test").unwrap();
            let changes = SyncClient::from_session(&session)
                .unwrap()
                .collect_pending(&conn)
                .unwrap()
                .0;
            let row = changes["task_checkboxes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["uuid"] == child.uuid)
                .unwrap()
                .clone();
            conn.execute(
                "UPDATE tasks SET sync_status='synced' WHERE uuid=?1",
                [&task.uuid],
            )
            .unwrap();
            conn.execute(
                "UPDATE task_checkboxes SET sync_status='synced' WHERE uuid=?1",
                [&child.uuid],
            )
            .unwrap();
            (task.uuid, child.uuid, row)
        };
        match location {
            "old_task" => {
                row = unsafe_row;
                row["task_uuid"] = json!(safe_task);
                row["parent_uuid"] = Value::Null;
            }
            "new_task" => {
                row["task_uuid"] = json!(unsafe_task);
            }
            "parent_reference" => {
                row["parent_uuid"] = json!(leaf.uuid);
            }
            _ => unreachable!(),
        }
        row["updated_at"] = json!("2099-01-01 00:00:00");
        let mut fake = Controlled::new("", "");
        fake.pull = json!({"changes":{"task_checkboxes":[row]},"server_time":"new-cursor"});
        let error = run(
            Arc::new(Coordinator::new()),
            db.clone(),
            Arc::new(fake),
            Mode::PushPull,
        )
        .await
        .unwrap_err();
        let conn = db.lock().unwrap();
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor"),
            "{location}"
        );
        assert_eq!(
            conn.query_row::<Option<i64>, _, _>(
                "SELECT parent_id FROM task_checkboxes WHERE uuid=?1",
                [safe_child],
                |r| r.get(0)
            )
            .unwrap(),
            None
        );
        assert!(
            error.contains("conflict") && error.contains("deferred"),
            "{location}: {error}"
        );
    }
}
