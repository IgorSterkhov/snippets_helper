use super::*;
use crate::db::run_migrations;

fn fixture() -> (rusqlite::Connection, SyncClient) {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    run_migrations(&conn).unwrap();
    for table in super::super::schema::SYNCED_TABLES {
        conn.execute(&format!("UPDATE {table} SET sync_status='synced'"),[]).unwrap();
    }
    conn.execute_batch("INSERT INTO shortcuts(name,value,uuid,updated_at,sync_status) VALUES('snippet','A','snippet','2026-01-01 00:00:01','pending');
        INSERT INTO tasks(title,uuid,created_at,updated_at,sync_status) VALUES('task','task','2026-01-01 00:00:01','2026-01-01 00:00:01','synced');
        INSERT INTO task_checkboxes(task_id,text,uuid,created_at,updated_at,sync_status) SELECT id,'child','child','2026-01-01 00:00:01','2026-01-01 00:00:01','synced' FROM tasks WHERE uuid='task';").unwrap();
    queries::set_setting(&conn, "test", "last_sync_at", "old-cursor").unwrap();
    (
        conn,
        SyncClient::new("https://localhost", "test", None).unwrap(),
    )
}

fn snippet_echo() -> Value {
    json!({"uuid":"snippet", "name":"snippet", "value":"A", "description":"", "links":"[]", "obsidian_note":"", "is_pinned":0, "pinned_sort_order":0, "updated_at":"2026-01-01 00:00:03", "user_id":"", "is_deleted":false})
}

#[test]
fn interim_repair_malformed_push_ack_never_marks_or_purges() {
    for response in [
        json!({}), json!({"accepted_uuids":null}), json!({"accepted_uuids":[]}),
        json!({"accepted_uuids":{"shortcuts":["snippet"],"tasks":"bad"},"rejected_uuids":{},"conflicts":[]}),
        json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":"bad","conflicts":[]}),
        json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[{}]}),
    ] {
        let (conn, client) = fixture();
        let f = queries::create_note_folder(&conn, "work", 0, None).unwrap();
        let n = queries::create_note(&conn, f.id.unwrap(), "removed", "still here").unwrap();
        queries::delete_note(&conn, n.id.unwrap()).unwrap();
        let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
        assert!(client.process_push_response(&conn,&sent,&deleted,&response).is_err(),"{response}");
        let states: (String,String) = conn.query_row(
            "SELECT (SELECT sync_status FROM shortcuts WHERE uuid='snippet'),sync_status FROM notes WHERE uuid=?1",
            [&n.uuid], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(states, ("pending".into(), "deleted".into()), "{response}");
    }
}

#[test]
fn protected_sync_note_ack_preserves_same_timestamp_edit() {
    let (conn, client) = fixture();
    let folder = queries::create_note_folder(&conn, "folder", 0, None).unwrap();
    let note = queries::create_note(&conn, folder.id.unwrap(), "note", "A").unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    // A second mutation can share timestamp precision; the payload is the witness.
    conn.execute("UPDATE notes SET content='B' WHERE uuid=?1", [&note.uuid])
        .unwrap();
    client.process_push_response(&conn,&sent,&deleted,&json!({"accepted_uuids":{"notes":[note.uuid],"note_folders":[folder.uuid],"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[]})).unwrap();
    let row: (String, String) = conn
        .query_row(
            "SELECT content,sync_status FROM notes WHERE uuid=?1",
            [&note.uuid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("B".into(), "pending".into()));
}

#[test]
fn protected_sync_promoted_echo_preserves_edit_and_cursor_on_this_and_next_cycle() {
    let (conn, client) = fixture();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    conn.execute(
        "UPDATE shortcuts SET value='B',updated_at='2026-01-01 00:00:02' WHERE uuid='snippet'",
        [],
    )
    .unwrap();
    client
        .process_push_response(&conn, &sent, &deleted, &json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[]}))
        .unwrap();
    let response = json!({"changes":{"shortcuts":[snippet_echo()]},"server_time":"new-cursor"});
    for _ in 0..2 {
        let result = client.apply_pull(&conn, "test", &response);
        assert!(
            result.is_err(),
            "a promoted stale echo must be an explicit conflict"
        );
        let row: (String, String) = conn
            .query_row(
                "SELECT value,sync_status FROM shortcuts WHERE uuid='snippet'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("B".into(), "pending".into()));
        assert_eq!(
            queries::get_setting(&conn, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor")
        );
    }
}

#[test]
fn protected_sync_delete_ack_does_not_purge_resurrected_row() {
    let (conn, client) = fixture();
    conn.execute("UPDATE shortcuts SET sync_status='deleted'", [])
        .unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    conn.execute("UPDATE shortcuts SET value='restored',sync_status='pending',updated_at='2026-01-01 00:00:02'", []).unwrap();
    client
        .process_push_response(
            &conn,
            &sent,
            &deleted,
            &json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[]}),
        )
        .unwrap();
    let value: String = conn
        .query_row(
            "SELECT value FROM shortcuts WHERE uuid='snippet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(value, "restored");
}

#[test]
fn protected_sync_task_delete_ack_cannot_cascade_new_child_edit() {
    let (conn, client) = fixture();
    conn.execute("UPDATE tasks SET sync_status='deleted'", [])
        .unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    conn.execute("UPDATE task_checkboxes SET text='local edit',sync_status='pending',updated_at='2026-01-01 00:00:02'", []).unwrap();
    client.process_push_response(&conn,&sent,&deleted,&json!({"accepted_uuids":{"tasks":["task"],"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[]})).unwrap();
    let text: String = conn
        .query_row(
            "SELECT text FROM task_checkboxes WHERE uuid='child'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(text, "local edit");
}

#[test]
fn protected_sync_pull_rejects_task_aggregate_parent_repair_and_rolls_back_other_rows() {
    let (conn, client) = fixture();
    conn.execute("UPDATE shortcuts SET sync_status='synced'", [])
        .unwrap();
    conn.execute(
        "UPDATE tasks SET title='local edit',sync_status='pending'",
        [],
    )
    .unwrap();
    let response = json!({"changes":{
        "shortcuts":[snippet_echo()],
        "task_checkboxes":[{"uuid":"child", "task_uuid":"task", "parent_uuid":"new-parent", "text":"remote", "is_checked":0, "sort_order":0, "created_at":"2026-01-01 00:00:01", "updated_at":"2026-01-01 00:00:03"},
            {"uuid":"new-parent", "task_uuid":"task", "text":"parent", "is_checked":0, "sort_order":1, "created_at":"2026-01-01 00:00:01", "updated_at":"2026-01-01 00:00:03"}]}, "server_time":"new-cursor"});
    assert!(client.apply_pull(&conn, "test", &response).is_err());
    let state: (String, Option<i64>) = conn
        .query_row(
            "SELECT text,parent_id FROM task_checkboxes WHERE uuid='child'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, ("child".into(), None));
    let time: String = conn
        .query_row(
            "SELECT updated_at FROM shortcuts WHERE uuid='snippet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(time, "2026-01-01 00:00:01");
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[test]
fn protected_sync_pull_storage_failure_rolls_back_content_and_cursor() {
    let (conn, client) = fixture();
    conn.execute("UPDATE shortcuts SET sync_status='synced'", [])
        .unwrap();
    conn.execute_batch("CREATE TRIGGER fail_cursor BEFORE INSERT ON app_settings WHEN NEW.setting_key='last_sync_at' BEGIN SELECT RAISE(ABORT,'disk failure'); END;").unwrap();
    assert!(client
        .apply_pull(
            &conn,
            "test",
            &json!({"changes":{"shortcuts":[snippet_echo()]},"server_time":"new-cursor"})
        )
        .is_err());
    let time: String = conn
        .query_row(
            "SELECT updated_at FROM shortcuts WHERE uuid='snippet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(time, "2026-01-01 00:00:01");
}

#[test]
fn protected_sync_unrelated_pending_content_does_not_stall_synced_pull() {
    let (conn, client) = fixture();
    let response = json!({"changes":{"task_links":[{"uuid":"remote-link","task_uuid":"task","url":"https://example.test","label":"remote","sort_order":0,"created_at":"2026-01-01 00:00:01","updated_at":"2026-01-01 00:00:03"}]},"server_time":"new-cursor"});
    client.apply_pull(&conn, "test", &response).unwrap();
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("new-cursor")
    );
}

#[test]
fn protected_sync_mixed_ack_commits_accepted_rows_and_keeps_missing_table_pending() {
    let (conn, client) = fixture();
    let folder = queries::create_note_folder(&conn, "folder", 0, None).unwrap();
    let note = queries::create_note(&conn, folder.id.unwrap(), "note", "local").unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    assert!(client.process_push_response(&conn,&sent,&deleted,&json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":{"notes":[note.uuid]},"conflicts":[]})).is_err());
    let status: String = conn
        .query_row("SELECT sync_status FROM shortcuts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "synced");
    let status: String = conn
        .query_row("SELECT sync_status FROM notes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "pending");
    let status: String = conn
        .query_row(
            "SELECT sync_status FROM note_folders WHERE uuid=?1",
            [&folder.uuid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        status, "pending",
        "an explicit map missing the table is not implicit acceptance"
    );
}

fn task_echo() -> Value {
    json!({"uuid":"task","title":"task","category_uuid":null,"status_uuid":null,"is_pinned":false,"bg_color":null,"tracker_url":null,"notes_md":"","sort_order":0,"created_at":"2026-01-01T00:00:01","updated_at":"2026-01-01T00:00:03","user_id":"","is_deleted":false})
}

#[test]
fn protected_sync_identical_task_parent_echo_does_not_stall_pending_child() {
    let (conn, client) = fixture();
    conn.execute(
        "UPDATE task_checkboxes SET text='local child',sync_status='pending'",
        [],
    )
    .unwrap();
    client
        .apply_pull(
            &conn,
            "test",
            &json!({"changes":{"tasks":[task_echo()]},"server_time":"new-cursor"}),
        )
        .unwrap();
    let row: (String, String) = conn
        .query_row(
            "SELECT text,sync_status FROM task_checkboxes WHERE uuid='child'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("local child".into(), "pending".into()));
}

#[test]
fn protected_sync_metadata_delete_ack_preserves_pending_task_relation() {
    let (conn, client) = fixture();
    let category = queries::create_task_category(&conn, "work", "red").unwrap();
    conn.execute(
        "UPDATE tasks SET category_id=?1,sync_status='pending'",
        [category.id.unwrap()],
    )
    .unwrap();
    conn.execute(
        "UPDATE task_categories SET sync_status='deleted' WHERE uuid=?1",
        [&category.uuid],
    )
    .unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    let _ = client.process_push_response(&conn, &sent, &deleted, &json!({"accepted_uuids":{"task_categories":[category.uuid],"tasks":["task"],"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[]}));
    let id: Option<i64> = conn
        .query_row("SELECT category_id FROM tasks WHERE uuid='task'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(id, category.id);
}

#[test]
fn protected_sync_repeated_remote_tombstone_can_advance_cursor() {
    let (conn, client) = fixture();
    conn.execute("UPDATE shortcuts SET sync_status='synced'", [])
        .unwrap();
    let mut deleted = snippet_echo();
    deleted["is_deleted"] = json!(true);
    deleted["is_pinned"] = json!(false);
    let response = json!({"changes":{"shortcuts":[deleted]},"server_time":"new-cursor"});
    client.apply_pull(&conn, "test", &response).unwrap();
    client.apply_pull(&conn, "test", &response).unwrap();
    assert_eq!(
        queries::get_setting(&conn, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("new-cursor")
    );
}

#[test]
fn protected_sync_accepted_task_delete_cannot_cascade_rejected_child() {
    let (conn, client) = fixture();
    conn.execute("UPDATE tasks SET sync_status='deleted'", [])
        .unwrap();
    conn.execute("UPDATE task_checkboxes SET sync_status='pending'", [])
        .unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    let response = json!({"accepted_uuids":{"tasks":["task"],"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[{"table":"task_checkboxes","uuid":"child","resolution":"server_wins","server_updated_at":"2026-01-01 00:00:03"}]});
    assert!(client
        .process_push_response(&conn, &sent, &deleted, &response)
        .is_err());
    let state: (String, String) = conn
        .query_row(
            "SELECT text,sync_status FROM task_checkboxes WHERE uuid='child'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, ("child".into(), "pending".into()));
    let status: String = conn
        .query_row("SELECT sync_status FROM tasks WHERE uuid='task'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status, "deleted");
    let status: String = conn
        .query_row("SELECT sync_status FROM shortcuts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "synced");
}

#[test]
fn protected_sync_accepted_checkbox_delete_cannot_cascade_rejected_descendant() {
    let (conn, client) = fixture();
    conn.execute("UPDATE task_checkboxes SET sync_status='deleted'", [])
        .unwrap();
    conn.execute("INSERT INTO task_checkboxes(task_id,parent_id,text,uuid,created_at,updated_at,sync_status) SELECT task_id,id,'local grandchild','grandchild','2026-01-01 00:00:01','2026-01-01 00:00:02','pending' FROM task_checkboxes WHERE uuid='child'",[]).unwrap();
    let (sent, deleted, _) = client.collect_pending(&conn).unwrap();
    let response = json!({"accepted_uuids":{"task_checkboxes":["child"],"shortcuts":["snippet"]},"rejected_uuids":{"task_checkboxes":["grandchild"]},"conflicts":[]});
    assert!(client
        .process_push_response(&conn, &sent, &deleted, &response)
        .is_err());
    let state: (String, String) = conn
        .query_row(
            "SELECT text,sync_status FROM task_checkboxes WHERE uuid='grandchild'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, ("local grandchild".into(), "pending".into()));
}
