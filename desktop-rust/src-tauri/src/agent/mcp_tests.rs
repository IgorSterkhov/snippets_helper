use super::{
    permissions,
    protocol::{self, Peer},
    RecordKind, RecordRef,
};
use crate::db::{init_test_db, queries, DbState};
use serde_json::{json, Value};

mod write;

fn frame(peer: &mut Peer, db: &DbState, request: Value) -> Option<Value> {
    peer.handle(db, &serde_json::to_vec(&request).unwrap())
}

fn call(peer: &mut Peer, db: &DbState, name: &str, args: Value) -> Value {
    frame(
        peer,
        db,
        json!({"jsonrpc":"2.0","id":"tool","method":"tools/call",
        "params":{"name":name,"arguments":args}}),
    )
    .unwrap()
}

fn initialize(peer: &mut Peer, db: &DbState, version: &str) -> Value {
    let reply = frame(peer, db, json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":version,"capabilities":{},"clientInfo":{"name":"test","version":"1"}}})).unwrap();
    assert!(frame(
        peer,
        db,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .is_none());
    reply
}

fn fixture() -> (DbState, String, RecordRef, RecordRef) {
    let mut conn = init_test_db();
    let allowed = queries::create_note_folder(&conn, "Открытая 📁", 0, None).unwrap();
    let hidden = queries::create_note_folder(&conn, "Hidden label", 0, allowed.id).unwrap();
    let visible =
        queries::create_note(&conn, allowed.id.unwrap(), "Открытая 📝", "Текст 🚀").unwrap();
    let private =
        queries::create_note(&conn, hidden.id.unwrap(), "Hidden title", "Hidden body").unwrap();
    permissions::configure(&mut conn, true, &["notes".into()], &[allowed.uuid]).unwrap();
    let secret = permissions::rotate(&mut conn).unwrap();
    (
        DbState::new(conn),
        secret,
        RecordRef {
            kind: RecordKind::Note,
            uuid: visible.uuid,
        },
        RecordRef {
            kind: RecordKind::Note,
            uuid: private.uuid,
        },
    )
}

#[test]
fn stale_write_flag_does_not_elevate_an_existing_read_key() {
    let (db, token, _, _) = fixture();
    let host = hostname::get().unwrap();
    db.lock_recover().execute(
        "INSERT INTO app_settings(computer_id,setting_key,setting_value) VALUES(?1,?2,'true')",
        rusqlite::params![host.to_string_lossy(), super::ui::TRUSTED_WRITES_KEY],
    ).unwrap();
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    let reply = peer.handle_with_commit(&db, br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, |_| panic!("unexpected commit")).unwrap();
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 4);
}

#[test]
fn mcp_read_lifecycle_and_only_read_tools() {
    let (db, token, _, _) = fixture();
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    assert_eq!(
        frame(
            &mut peer,
            &db,
            json!({"jsonrpc":"2.0","id":0,"method":"ping"})
        )
        .unwrap()["result"],
        json!({})
    );
    assert!(call(&mut peer, &db, "list_note_folders", json!({}))
        .get("error")
        .is_some());
    let reply = initialize(&mut peer, &db, "2025-03-26");
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
    let tools = frame(
        &mut peer,
        &db,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .unwrap();
    let tools = tools["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    assert!(tools
        .iter()
        .all(|tool| tool["annotations"]["readOnlyHint"] == true));
    assert!(call(&mut peer, &db, "apply_changes", json!({}))
        .get("error")
        .is_some());
    assert!(frame(
        &mut peer,
        &db,
        json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"apply_changes"}})
    )
    .is_none());
}

#[test]
fn mcp_read_rejects_invalid_and_bounded_protocol_frames() {
    let (db, token, _, _) = fixture();
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    assert_eq!(peer.handle(&db, b"{").unwrap()["error"]["code"], -32700);
    assert!(peer
        .handle(&db, &vec![b' '; protocol::MAX_FRAME_BYTES + 1])
        .unwrap()
        .get("error")
        .is_some());
    assert_eq!(
        initialize(&mut peer, &db, "2099-09-09")["result"]["protocolVersion"],
        "2025-11-25"
    );
    let answer = frame(
        &mut peer,
        &db,
        json!({"jsonrpc":"2.0","id":"keep","method":"unknown"}),
    )
    .unwrap();
    assert_eq!(answer["id"], "keep");
    assert_eq!(answer["error"]["code"], -32601);
    assert_eq!(
        call(
            &mut peer,
            &db,
            "get_record",
            json!({"kind":"note","uuid":"wrong","extra":true})
        )["result"]["isError"],
        true
    );
    assert_eq!(
        call(
            &mut peer,
            &db,
            "search_records",
            json!({"kind":"note","limit":51})
        )["result"]["isError"],
        true
    );
    assert_eq!(
        frame(
            &mut peer,
            &db,
            json!({"jsonrpc":"2.0","id":2,"method":"ping","params":false})
        )
        .unwrap()["error"]["code"],
        -32602
    );
}

#[test]
fn mcp_read_exact_folder_permissions_and_local_only_ids() {
    let (db, token, visible, private) = fixture();
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    let folders = call(&mut peer, &db, "list_note_folders", json!({}));
    let items = folders["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "Открытая 📁");
    assert!(items[0].get("id").is_none());
    let page = call(
        &mut peer,
        &db,
        "search_records",
        json!({"kind":"note","query":"отк"}),
    );
    let items = page["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["target"]["uuid"], visible.uuid);
    assert!(!page.to_string().contains("Текст"));
    let record = call(
        &mut peer,
        &db,
        "get_record",
        serde_json::to_value(visible).unwrap(),
    );
    assert_eq!(
        record["result"]["structuredContent"]["fields"]["content"],
        "Текст 🚀"
    );
    assert!(record["result"]["structuredContent"]["revision"].is_string());
    let denied = call(
        &mut peer,
        &db,
        "get_record",
        serde_json::to_value(private).unwrap(),
    );
    assert_eq!(denied["result"]["isError"], true);
    assert!(!denied.to_string().contains("Hidden"));
    assert_eq!(
        call(&mut peer, &db, "search_records", json!({"kind":"snippet"}))["result"]["isError"],
        true
    );
}

#[test]
fn mcp_read_ambiguous_folder_and_owner_mismatch_do_not_leak_summaries() {
    let (db, token, visible, _) = fixture();
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    let folder_id: i64 = db
        .lock_recover()
        .query_row(
            "SELECT folder_id FROM notes WHERE uuid=?1",
            [&visible.uuid],
            |r| r.get(0),
        )
        .unwrap();
    {
        let conn = db.lock_recover();
        conn.execute(
            "UPDATE note_folders SET user_id='folder-owner' WHERE id=?1",
            [folder_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE notes SET user_id='wrong-owner' WHERE uuid=?1",
            [&visible.uuid],
        )
        .unwrap();
    }
    let found = call(&mut peer, &db, "search_records", json!({"kind":"note"}));
    assert!(!found.to_string().contains("Открытая"));
    {
        let conn = db.lock_recover();
        conn.execute("INSERT INTO note_folders(name,uuid,updated_at) SELECT 'Different private folder',uuid,updated_at FROM note_folders WHERE id=?1",[folder_id]).unwrap();
        let duplicate = conn.last_insert_rowid();
        queries::create_note(
            &conn,
            duplicate,
            "Secret duplicate title",
            "secret contents",
        )
        .unwrap();
    }
    for (tool, args) in [
        ("list_note_folders", json!({})),
        ("search_records", json!({"kind":"note"})),
    ] {
        let response = call(&mut peer, &db, tool, args);
        assert!(!response.to_string().contains("ifferent private folder"));
        assert!(!response.to_string().contains("ecret duplicate title"));
    }
}

#[test]
fn mcp_read_cleared_bound_owner_hides_record_from_search() {
    use super::{bind_initial_owner, get_record, InitialOwnerBinding};
    let (db, token, visible, _) = fixture();
    {
        let mut conn = db.lock_recover();
        let witness = InitialOwnerBinding {
            target: visible.clone(),
            expected_revision: get_record(&conn, &visible).unwrap().revision,
        };
        bind_initial_owner(&mut conn, "account", &[witness]).unwrap();
        conn.execute("UPDATE notes SET user_id='' WHERE uuid=?1", [&visible.uuid])
            .unwrap();
    }
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    assert_eq!(
        call(
            &mut peer,
            &db,
            "get_record",
            serde_json::to_value(visible).unwrap()
        )["result"]["isError"],
        true
    );
    assert!(
        !call(&mut peer, &db, "search_records", json!({"kind":"note"}))
            .to_string()
            .contains("Открытая")
    );
}

#[test]
fn mcp_read_rechecks_scopes_and_revokes_initialized_peers() {
    let (db, token, visible, _) = fixture();
    assert!(Peer::authenticate(&db, "not the token").is_err());
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    let args = serde_json::to_value(&visible).unwrap();
    permissions::configure(&mut db.lock_recover(), true, &["notes".into()], &[]).unwrap();
    assert_eq!(
        call(&mut peer, &db, "get_record", args.clone())["result"]["isError"],
        true
    );
    let replacement = permissions::rotate(&mut db.lock_recover()).unwrap();
    assert!(call(&mut peer, &db, "get_record", args.clone())
        .get("error")
        .is_some());
    assert!(Peer::authenticate(&db, &token).is_err());
    let mut other = Peer::authenticate(&db, &replacement).unwrap();
    initialize(&mut other, &db, "2025-11-25");
    permissions::configure(&mut db.lock_recover(), false, &[], &[]).unwrap();
    permissions::configure(&mut db.lock_recover(), true, &["notes".into()], &[]).unwrap();
    assert!(Peer::authenticate(&db, &replacement).is_err());
    assert!(call(&mut other, &db, "get_record", args)
        .get("error")
        .is_some());
}

#[test]
fn mcp_runtime_queued_read_rechecks_rotated_key_after_db_lock() {
    use std::{sync::mpsc, time::Duration};
    let (db, token, visible, _) = fixture();
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    let mut held = db.lock_recover();
    let (queued, started) = mpsc::sync_channel(0);
    std::thread::scope(|s| {
        let read = s.spawn(|| {
            assert!(matches!(
                db.0.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            queued.send(()).unwrap();
            call(
                &mut peer,
                &db,
                "get_record",
                serde_json::to_value(visible).unwrap(),
            )
        });
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        // Same database lock as the native rotate command. The old peer must
        // authorize only after it acquires the lock, not from handshake state.
        permissions::rotate(&mut held).unwrap();
        drop(held);
        let reply = read.join().unwrap();
        assert_eq!(reply["error"]["code"], -32001);
        assert!(!reply.to_string().contains("Текст"));
    });
}

#[test]
fn mcp_read_rejects_over_budget_stored_rows_and_large_task_aggregates() {
    let (db, token, visible, _) = fixture();
    let task = {
        let mut conn = db.lock_recover();
        conn.execute(
            "UPDATE notes SET content=?1 WHERE uuid=?2",
            rusqlite::params!["я".repeat(50_000), visible.uuid],
        )
        .unwrap();
        let task = queries::create_task(&conn, "Many children", None, None).unwrap();
        for _ in 0..129 {
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Small child").unwrap();
        }
        let folder = conn.query_row("SELECT f.uuid FROM note_folders f JOIN notes n ON n.folder_id=f.id WHERE n.uuid=?1",[&visible.uuid],|r|r.get(0)).unwrap();
        permissions::configure(
            &mut conn,
            true,
            &["notes".into(), "tasks".into()],
            &[folder],
        )
        .unwrap();
        RecordRef {
            kind: RecordKind::Task,
            uuid: task.uuid,
        }
    };
    let mut peer = Peer::authenticate(&db, &token).unwrap();
    initialize(&mut peer, &db, "2025-11-25");
    for target in [visible, task] {
        let answer = call(
            &mut peer,
            &db,
            "get_record",
            serde_json::to_value(target).unwrap(),
        );
        assert_eq!(
            answer["result"]["structuredContent"]["code"],
            "result_too_large"
        );
        assert!(!answer.to_string().contains("Small child"));
    }
}
