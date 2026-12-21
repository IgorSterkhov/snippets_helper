use super::*;
use crate::agent::{get_record, ui};
use crate::db::run_migrations;
use rusqlite::{params, Connection};
use uuid::Uuid;

struct Fixture {
    root: tempfile::TempDir,
    db: DbState,
    key: String,
    folder: String,
    hidden: String,
    note: RecordRef,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(root.path().join("profile.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        run_migrations(&conn).unwrap();
        let folder = queries::create_note_folder(&conn, "Allowed", 0, None).unwrap();
        let hidden = queries::create_note_folder(&conn, "Restricted", 0, folder.id).unwrap();
        let note = queries::create_note(&conn, folder.id.unwrap(), "Note", "До 📝").unwrap();
        permissions::configure(
            &mut conn,
            true,
            &["notes".into(), "snippets".into(), "tasks".into()],
            &[folder.uuid.clone()],
        )
        .unwrap();
        let key = permissions::test_rotate_write(&mut conn);
        Self {
            root,
            db: DbState::new(conn),
            key,
            folder: folder.uuid,
            hidden: hidden.uuid,
            note: RecordRef { kind: RecordKind::Note, uuid: note.uuid },
        }
    }

    fn flag(&self, value: &str) {
        let computer = hostname::get().unwrap();
        self.db.lock_recover().execute(
            "INSERT INTO app_settings(computer_id,setting_key,setting_value) VALUES(?1,?2,?3)
             ON CONFLICT(computer_id,setting_key) DO UPDATE SET setting_value=excluded.setting_value",
            params![computer.to_string_lossy(), ui::TRUSTED_WRITES_KEY, value],
        ).unwrap();
    }

    fn simulate_narrower_grant(&self, folders: &[String]) {
        // Production settings would revoke the key. Simulate a current
        // narrowed policy with the same identity to reach replay policy checks.
        let mut conn = self.db.lock_recover();
        let tx = conn.transaction().unwrap();
        let folders = serde_json::to_string(folders).unwrap();
        for table in ["agent_mcp_access", "agent_mcp_write_grant"] {
            tx.execute(&format!("UPDATE {table} SET modules='[\"notes\"]',note_folders=?1"), [&folders]).unwrap();
        }
        tx.commit().unwrap();
    }

    fn peer(&self) -> Peer {
        let mut peer = Peer::authenticate(&self.db, &self.key).unwrap();
        initialize(&mut peer, &self.db, "2025-11-25");
        peer
    }

    fn count(&self, table: &str) -> i64 {
        self.db
            .lock_recover()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn send(&self, peer: &mut Peer, req: Value, on_commit: impl FnOnce(String, Vec<RecordRef>)) -> Option<Value> {
        peer.handle_with_commit(&self.db, &serde_json::to_vec(&req).unwrap(), |commit| {
            // Assert the lock is free before touching it in a callback. Read
            // the commit from another connection, not a pending transaction.
            assert!(self.db.0.try_lock().is_ok());
            let conn = Connection::open(self.root.path().join("profile.db")).unwrap();
            let count: i64 = conn.query_row("SELECT count(*) FROM agent_operations WHERE operation_id=?1", [&commit.operation_id], |r| r.get(0)).unwrap();
            assert_eq!(count, 1);
            on_commit(commit.operation_id, commit.targets);
        })
    }

    fn write(&self, peer: &mut Peer, group: &Value) -> (Value, Option<(String, Vec<RecordRef>)>) {
        let mut committed = None;
        let reply = self.send(peer, request(group), |id, records| committed = Some((id, records))).unwrap();
        (reply, committed)
    }

    fn update(&self, target: &RecordRef, fields: Value) -> Value {
        let record = get_record(&self.db.lock_recover(), target).unwrap();
        mutation(target, false, json!(record.revision), fields)
    }
}

fn target(kind: RecordKind) -> RecordRef {
    RecordRef { kind, uuid: Uuid::new_v4().to_string() }
}

fn mutation(target: &RecordRef, create: bool, revision: Value, fields: Value) -> Value {
    json!({"target":target,"create":create,"expected_revision":revision,"fields":fields})
}

fn group(mutations: Vec<Value>) -> Value {
    json!({"request_id":Uuid::new_v4(),"label":"MCP test 🚀","mutations":mutations})
}

fn request(group: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":"write","method":"tools/call","params":{"name":"apply_changes","arguments":group}})
}

fn receipt(reply: &Value) -> &Value {
    assert_eq!(reply["result"]["isError"], false, "unexpected response: {reply}");
    let data = &reply["result"]["structuredContent"];
    let text: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text, data);
    data
}

fn assert_rejected(outcome: (Value, Option<(String, Vec<RecordRef>)>), code: &str) {
    let (reply, event) = outcome;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["code"], code, "{reply}");
    assert!(event.is_none());
}

#[test]
fn trusted_write_fresh_database_does_not_inherit_the_first_profile() {
    let first = Fixture::new();
    let marker = format!("Временный маркер 🧪 {}", Uuid::new_v4());
    let mut peer = first.peer();
    let body = group(vec![first.update(&first.note, json!({"content": marker}))]);
    let (reply, committed) = first.write(&mut peer, &body);
    let op = receipt(&reply)["operation_id"].as_str().unwrap();
    assert_eq!(committed.unwrap().0, op);
    let original = first.db.lock_recover();
    let profile = |conn: &Connection| {
        conn.query_row("SELECT profile_uuid FROM agent_local_profile WHERE singleton=1", [],
            |r| r.get::<_, String>(0)).unwrap()
    };
    let original_uuid = profile(&original);
    let backup: String = original.query_row("SELECT filename FROM agent_backups", [], |r| r.get(0)).unwrap();
    assert!(first.root.path().join("agent-backups").join(&backup).is_file());
    drop(original);

    // Same initialization steps as init_db, without consulting the operating
    // system's data directory or changing process-global environment variables.
    let second = tempfile::tempdir().unwrap();
    assert_ne!(first.root.path(), second.path());
    let conn = Connection::open(second.path().join("profile.db")).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    run_migrations(&conn).unwrap();
    assert_ne!(profile(&conn), original_uuid);
    let matches: i64 = conn.query_row("SELECT count(*) FROM notes WHERE uuid=?1 OR content=?2",
        params![first.note.uuid, marker], |r| r.get(0)).unwrap();
    assert_eq!(matches, 0);
    for table in ["agent_mcp_access", "agent_mcp_write_grant", "agent_operations", "agent_revisions", "agent_backups"] {
        let count: i64 = conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0, "fresh profile inherited {table}");
    }
    let computer = hostname::get().unwrap();
    assert_eq!(queries::get_setting(&conn, &computer.to_string_lossy(), ui::TRUSTED_WRITES_KEY).unwrap(), None);
    assert!(!second.path().join("agent-backups").exists());
    assert!(Peer::authenticate(&DbState::new(conn), &first.key).is_err());

    let still_original = first.db.lock_recover();
    assert_eq!(profile(&still_original), original_uuid);
    assert_eq!(get_record(&still_original, &first.note).unwrap().fields["content"], marker);
    drop(still_original);
    assert!(Peer::authenticate(&first.db, &first.key).is_ok());
    assert_eq!(first.count("agent_operations"), 1);
    assert_eq!(first.count("agent_backups"), 1);
    assert!(first.root.path().join("agent-backups").join(backup).is_file());
}

#[test]
fn trusted_write_requires_opt_in_and_current_flag_for_discovery_and_dispatch() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let tools = json!({"jsonrpc":"2.0","id":9,"method":"tools/list"});
    let args = group(vec![f.update(&f.note, json!({"content":"New"}))]);
    let list = |peer: &mut Peer| f.send(peer, tools.clone(), |_, _| panic!("unrequested commit")).unwrap();
    assert_eq!(frame(&mut peer, &f.db, tools.clone()).unwrap()["result"]["tools"].as_array().unwrap().len(), 4);
    assert_eq!(frame(&mut peer, &f.db, request(&args)).unwrap()["error"]["code"], -32602);
    assert_eq!(list(&mut peer)["result"]["tools"][4]["name"], "apply_changes");
    let mut notification = request(&args);
    notification.as_object_mut().unwrap().remove("id");
    assert!(f.send(&mut peer, notification, |_, _| panic!("notification wrote")).is_none());
    for mode in ["false", "True", "true "] {
        f.flag(mode);
        assert_eq!(list(&mut peer)["result"]["tools"].as_array().unwrap().len(), 4);
        assert_eq!(f.write(&mut peer, &args).0["error"]["code"], -32602);
        assert_eq!(call(&mut peer, &f.db, "get_record", json!(f.note))["result"]["isError"], false);
    }
    assert_eq!(f.count("agent_operations"), 0);
    assert_eq!(f.count("agent_backups"), 0);
}

#[test]
fn trusted_write_creates_and_updates_all_kinds_with_compact_durable_receipts() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let [note, snippet, task, checkbox, link] = [
        RecordKind::Note, RecordKind::Snippet, RecordKind::Task, RecordKind::Checkbox, RecordKind::TaskLink,
    ].map(target);
    let large = "Ж🚀".repeat(33_000);
    let create = group(vec![
        mutation(&link, true, Value::Null, json!({"task_uuid":task.uuid,"url":"https://example.test"})),
        mutation(&note, true, Value::Null, json!({"folder_uuid":f.folder,"content":large})),
        mutation(&checkbox, true, Value::Null, json!({"task_uuid":task.uuid,"text":"Проверить 📝"})),
        mutation(&snippet, true, Value::Null, json!({"name":"S","value":"First"})),
        mutation(&task, true, Value::Null, json!({"title":"T"})),
    ]);
    let (reply, event) = f.write(&mut peer, &create);
    let first = receipt(&reply);
    assert_eq!(first["replayed"], false);
    assert!(reply.to_string().len() < 5_000);
    let conn = f.db.lock_recover();
    let records = first["records"].as_array().unwrap();
    assert_eq!(records.len(), 5);
    for (record, expected) in records.iter().zip([&link, &note, &checkbox, &snippet, &task]) {
        assert_eq!(record.as_object().unwrap().len(), 2);
        assert_eq!(record["target"], json!(expected));
        assert_eq!(record["revision"], get_record(&conn, expected).unwrap().revision);
    }
    assert_eq!(get_record(&conn, &note).unwrap().fields["content"], large);
    assert_eq!(get_record(&conn, &task).unwrap().fields["checkboxes"][0]["fields"]["text"], "Проверить 📝");
    let (op, changed) = event.unwrap();
    assert_eq!(first["operation_id"], op);
    assert_eq!(changed.len(), 5);
    drop(conn);
    assert_eq!(f.count("agent_revisions"), 3);

    let update = group(vec![
        f.update(&note, json!({"title":"After"})),
        f.update(&snippet, json!({"value":"Second"})),
        f.update(&task, json!({"title":"U"})),
        f.update(&checkbox, json!({"is_checked":true})),
        f.update(&link, json!({"label":"Reference"})),
    ]);
    let (updated, event) = f.write(&mut peer, &update);
    let changed = receipt(&updated);
    assert_eq!(changed["operation_id"], event.unwrap().0);
    assert_eq!(changed["replayed"], false);
    let (replay, event) = f.write(&mut f.peer(), &update);
    let replay = receipt(&replay);
    assert_eq!(replay["operation_id"], changed["operation_id"]);
    assert_eq!(replay["records"], changed["records"]);
    assert_eq!(replay["replayed"], true);
    assert!(event.is_none());
    assert_eq!(f.count("agent_operations"), 2);
    let reopened = Connection::open(f.root.path().join("profile.db")).unwrap();
    for (target, key, expected) in [
        (&note, "title", json!("After")), (&snippet, "value", json!("Second")),
        (&task, "title", json!("U")), (&checkbox, "is_checked", json!(true)),
        (&link, "label", json!("Reference")),
    ] {
        assert_eq!(get_record(&reopened, target).unwrap().fields[key], expected);
    }
    let filename: String = reopened.query_row("SELECT filename FROM agent_backups", [], |r| r.get(0)).unwrap();
    let backup = Connection::open_with_flags(f.root.path().join("agent-backups").join(filename), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(get_record(&backup, &f.note).unwrap().fields["content"], "До 📝");
    assert!(get_record(&backup, &note).is_err());
    assert_eq!(f.count("agent_backups"), 1);
}

#[test]
fn trusted_write_snippet_schema_does_not_advertise_vault_pointer() {
    let f = Fixture::new();
    let tools = f.send(&mut f.peer(), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        |_, _| panic!("tools/list must not commit")).unwrap();
    let apply = tools["result"]["tools"].as_array().unwrap().iter()
        .find(|tool| tool["name"] == "apply_changes").unwrap();
    let variants = apply["inputSchema"]["properties"]["mutations"]["items"]["oneOf"]
        .as_array().unwrap();
    for create in [true, false] {
        let variant = variants.iter().find(|variant| {
            let properties = &variant["properties"];
            properties["target"]["properties"]["kind"]["const"] == "snippet"
                && properties["create"]["const"] == create
        }).unwrap();
        let fields = &variant["properties"]["fields"];
        assert_eq!(fields["additionalProperties"], false);
        assert_eq!(fields["properties"]["value"]["type"], "string");
        assert!(fields["properties"].get("obsidian_note").is_none());
    }
}

#[test]
fn trusted_write_snippet_create_rejects_vault_pointer() {
    let f = Fixture::new();
    let snippet = target(RecordKind::Snippet);
    let args = group(vec![mutation(&snippet, true, Value::Null,
        json!({"value":"new content","obsidian_note":"Vault/Note.md"}))]);
    assert_rejected(f.write(&mut f.peer(), &args), "invalid");
    assert!(get_record(&f.db.lock_recover(), &snippet).is_err());
    assert_eq!(f.count("agent_operations"), 0);
}

#[test]
fn trusted_write_snippet_update_and_undo_preserve_owner_vault_pointer() {
    let f = Fixture::new();
    let owner_path = "Vault/Folder/Заметка 📝.md";
    let owner = queries::create_shortcut(&f.db.lock_recover(), "Owned", "Original", "", "[]", owner_path).unwrap();
    let snippet = RecordRef { kind: RecordKind::Snippet, uuid: owner.uuid };
    let mut peer = f.peer();

    let args = group(vec![f.update(&snippet, json!({"value":"rejected","obsidian_note":""}))]);
    assert_rejected(f.write(&mut peer, &args), "invalid");
    assert_eq!(f.count("agent_operations"), 0);
    assert_eq!(get_record(&f.db.lock_recover(), &snippet).unwrap().fields["value"], "Original");

    let args = group(vec![f.update(&snippet, json!({"value":"Changed"}))]);
    let (reply, _) = f.write(&mut peer, &args);
    let operation = receipt(&reply)["operation_id"].as_str().unwrap();
    let mut conn = f.db.lock_recover();
    let fields = get_record(&conn, &snippet).unwrap().fields;
    assert_eq!(fields["value"], "Changed");
    assert_eq!(fields["obsidian_note"], owner_path);
    crate::agent::undo_operation(&mut conn, operation).unwrap();
    let fields = get_record(&conn, &snippet).unwrap().fields;
    assert_eq!(fields["value"], "Original");
    assert_eq!(fields["obsidian_note"], owner_path);
}

#[test]
fn trusted_write_rejects_an_uninspectable_recovery_snapshot_before_commit() {
    let f = Fixture::new();
    f.db.lock_recover().execute("UPDATE notes SET content=?1 WHERE uuid=?2",
        params!["x".repeat(2 * 1024 * 1024 + 1), f.note.uuid]).unwrap();
    let args = group(vec![f.update(&f.note, json!({"title":"Must not commit"}))]);
    assert_rejected(f.write(&mut f.peer(), &args), "result_too_large");
    assert_eq!(get_record(&f.db.lock_recover(), &f.note).unwrap().fields["title"], "Note");
    assert_eq!(f.count("agent_operations"), 0);
    assert_eq!(f.count("agent_revisions"), 0);
}

#[test]
fn trusted_write_denies_scope_before_replay_and_on_revocation() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let update = group(vec![f.update(&f.note, json!({"content":"Private detail"}))]);
    let (first, _) = f.write(&mut peer, &update);
    receipt(&first);
    assert_rejected(f.write(&mut peer, &group(vec![mutation(&target(RecordKind::Note), true, Value::Null, json!({"folder_uuid":f.hidden}))])), "forbidden");
    let mut mismatch = update.clone();
    mismatch["label"] = json!("Another payload");
    assert_rejected(f.write(&mut peer, &mismatch), "request_mismatch");
    let mut mismatch = update.clone();
    mismatch["mutations"][0]["fields"]["content"] = json!("Different update");
    assert_rejected(f.write(&mut peer, &mismatch), "request_mismatch");
    let move_to = |uuid: &str| {
        f.db.lock_recover().execute("UPDATE notes SET folder_id=(SELECT id FROM note_folders WHERE uuid=?1) WHERE uuid=?2", params![uuid, f.note.uuid]).unwrap();
    };
    move_to(&f.hidden);
    assert_rejected(f.write(&mut peer, &update), "forbidden");
    // A changed target must not reveal an existing, now-private request ID.
    mismatch["mutations"] = group(vec![mutation(&target(RecordKind::Snippet), true, Value::Null, json!({"value":"different"}))])["mutations"].clone();
    assert_rejected(f.write(&mut peer, &mismatch), "forbidden");
    move_to(&f.folder);
    let conn = f.db.lock_recover();
    conn.execute("INSERT INTO note_folders(name,updated_at,uuid,sync_status) VALUES('duplicate','',?1,'deleted')", [&f.folder]).unwrap();
    drop(conn);
    assert_rejected(f.write(&mut peer, &update), "forbidden");
    f.db.lock_recover().execute("DELETE FROM note_folders WHERE name='duplicate'", []).unwrap();
    f.db.lock_recover().execute("UPDATE note_folders SET sync_status='deleted' WHERE uuid=?1", [&f.folder]).unwrap();
    assert_rejected(f.write(&mut peer, &update), "forbidden");
    f.db.lock_recover().execute("UPDATE note_folders SET sync_status='synced' WHERE uuid=?1", [&f.folder]).unwrap();
    f.simulate_narrower_grant(std::slice::from_ref(&f.hidden));
    move_to(&f.hidden);
    assert_rejected(f.write(&mut peer, &update), "forbidden");
    permissions::revoke(&mut f.db.lock_recover()).unwrap();
    let (denied, event) = f.write(&mut peer, &update);
    assert_eq!(denied["error"]["code"], -32001);
    assert!(denied.get("result").is_none());
    assert!(event.is_none());
    assert_eq!(f.count("agent_operations"), 1);
}

#[test]
fn trusted_write_hides_absent_notes_like_private_notes_without_a_backup() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let private = {
        let conn = f.db.lock_recover();
        let id = conn.query_row("SELECT id FROM note_folders WHERE uuid=?1", [&f.hidden], |r| r.get(0)).unwrap();
        let note = queries::create_note(&conn, id, "Restricted", "Private content").unwrap();
        RecordRef { kind: RecordKind::Note, uuid: note.uuid }
    };
    let absent = target(RecordKind::Note);
    let attempt = |note| group(vec![mutation(note, false, json!("supplied revision"), json!({"title":"Attempt"}))]);
    let (private_reply, event) = f.write(&mut peer, &attempt(&private));
    assert!(event.is_none());
    let (absent_reply, event) = f.write(&mut peer, &attempt(&absent));
    assert!(event.is_none());
    assert_eq!(private_reply, absent_reply);
    assert_eq!(absent_reply["result"]["structuredContent"]["code"], "forbidden");
    f.simulate_narrower_grant(&[]);
    assert_eq!(f.write(&mut peer, &attempt(&absent)).0, private_reply);
    assert_eq!(f.count("agent_backups"), 0);
    assert!(!f.root.path().join("agent-backups").exists());
    assert_eq!(f.count("agent_operations"), 0);
}

#[test]
fn trusted_write_can_only_replay_a_purged_update_with_matching_authorized_receipt() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let args = group(vec![f.update(&f.note, json!({"title":"Reviewed"}))]);
    let (first, _) = f.write(&mut peer, &args);
    let first = receipt(&first);
    {
        let conn = f.db.lock_recover();
        conn.execute("DELETE FROM notes WHERE uuid=?1", [&f.note.uuid]).unwrap();
    }
    let (reply, event) = f.write(&mut peer, &args);
    let replay = receipt(&reply);
    assert_eq!(replay["operation_id"], first["operation_id"]);
    assert_eq!(replay["replayed"], true);
    assert!(event.is_none());
    let mut mismatch = args.clone();
    mismatch["label"] = json!("Not the original request");
    assert_rejected(f.write(&mut peer, &mismatch), "forbidden");
    f.simulate_narrower_grant(&[]);
    assert_rejected(f.write(&mut peer, &args), "forbidden");
    assert_eq!(f.count("notes"), 0);
    assert_eq!(f.count("agent_operations"), 1);
}

#[test]
fn trusted_write_rejects_stale_child_and_parent_without_partial_writes() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let task = target(RecordKind::Task);
    let child = target(RecordKind::Checkbox);
    let (reply, _) = f.write(&mut peer, &group(vec![
        mutation(&task, true, Value::Null, json!({"title":"Task"})),
        mutation(&child, true, Value::Null, json!({"task_uuid":task.uuid,"text":"Child"})),
    ]));
    receipt(&reply);
    let stale_parent = f.update(&task, json!({"title":"Stale"}));
    let stale_child = f.update(&child, json!({"text":"Stale"}));
    let (reply, event) = f.write(&mut peer, &group(vec![f.update(&child, json!({"text":"Later"}))]));
    receipt(&reply);
    let (_, targets) = event.unwrap();
    assert_eq!(targets.len(), 2);
    assert!(targets.contains(&task) && targets.contains(&child));
    for stale in [stale_parent, stale_child] {
        assert_rejected(f.write(&mut peer, &group(vec![f.update(&f.note, json!({"title":"No"})), stale])), "conflict");
    }
    assert_eq!(f.count("agent_operations"), 2);
    assert_eq!(get_record(&f.db.lock_recover(), &f.note).unwrap().fields["title"], "Note");
}

#[test]
fn trusted_write_blocks_on_backup_and_rolls_back_on_history_failure() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let args = group(vec![f.update(&f.note, json!({"content":"Should not persist"}))]);
    let backup = f.root.path().join("agent-backups");
    std::fs::write(&backup, "not a directory").unwrap();
    let (reply, event) = f.write(&mut peer, &args);
    assert_eq!(reply["result"]["structuredContent"]["code"], "backup", "{reply}");
    assert!(!reply.to_string().contains(f.root.path().to_str().unwrap()));
    assert!(event.is_none());
    assert_eq!(get_record(&f.db.lock_recover(), &f.note).unwrap().fields["content"], "До 📝");
    assert_eq!(f.count("agent_operations"), 0);
    assert_eq!(f.count("agent_revisions"), 0);
    std::fs::remove_file(backup).unwrap();
    f.db.lock_recover().execute_batch("CREATE TRIGGER broken_history BEFORE INSERT ON agent_revisions BEGIN SELECT RAISE(ABORT,'journal broken'); END;").unwrap();
    assert_rejected(f.write(&mut peer, &args), "storage");
    assert_eq!(get_record(&f.db.lock_recover(), &f.note).unwrap().fields["content"], "До 📝");
    assert_eq!(f.count("agent_operations"), 0);
    assert_eq!(f.count("agent_revisions"), 0);
}

#[test]
fn trusted_write_rolls_back_when_a_journal_insert_is_skipped() {
    for table in ["agent_revisions", "agent_operations"] {
        let f = Fixture::new();
        let mut peer = f.peer();
        f.db.lock_recover().execute_batch(&format!(
            "CREATE TRIGGER skip_history BEFORE INSERT ON {table} BEGIN SELECT RAISE(IGNORE); END;"
        )).unwrap();
        let args = group(vec![f.update(&f.note, json!({"content":"Should not persist"}))]);
        assert_rejected(f.write(&mut peer, &args), "storage");
        assert_eq!(get_record(&f.db.lock_recover(), &f.note).unwrap().fields["content"], "До 📝");
        assert_eq!(f.count("agent_operations"), 0);
        assert_eq!(f.count("agent_revisions"), 0);
    }
}

#[test]
fn trusted_write_rejects_reparenting_that_pushes_an_unchanged_descendant_too_deep() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let (subtree, descendant, destination) = {
        let conn = f.db.lock_recover();
        let task = queries::create_task(&conn, "Task", None, None).unwrap().id.unwrap();
        let add = |title, parent| queries::create_task_checkbox(&conn, task, parent, title).unwrap();
        let root = add("root", None);
        let depth_one = add("depth 1", root.id);
        let destination = add("depth 2", depth_one.id);
        let subtree = add("subtree root", None);
        let descendant = add("subtree child", subtree.id);
        let target = |uuid| RecordRef {kind: RecordKind::Checkbox, uuid};
        (target(subtree.uuid), target(descendant.uuid), destination.uuid)
    };
    let args = group(vec![f.update(&subtree, json!({"parent_uuid":destination}))]);
    assert_rejected(f.write(&mut peer, &args), "invalid");
    let conn = f.db.lock_recover();
    assert_eq!(get_record(&conn, &subtree).unwrap().fields["parent_uuid"], Value::Null);
    assert_eq!(get_record(&conn, &descendant).unwrap().fields["parent_uuid"], subtree.uuid);
    drop(conn);
    assert_eq!(f.count("agent_operations"), 0);
    assert_eq!(f.count("agent_revisions"), 0);
}

#[test]
fn trusted_write_strict_arguments_and_limits_are_enforced() {
    let f = Fixture::new();
    let mut peer = f.peer();
    let sample = f.update(&f.note, json!({"content":"Valid"}));
    let mut extra_group = group(vec![sample.clone()]);
    extra_group["sql"] = json!("not accepted");
    assert_rejected(f.write(&mut peer, &extra_group), "invalid");
    for (key, value) in [
        ("fields", json!({"user_id":"forbidden"})),
        ("fields", json!({"folder_uuid":f.folder})),
        ("fields", json!({"is_pinned":1})),
        ("expected_revision", Value::Null),
        ("delete", json!(true)),
        ("target", json!({"kind":"settings","uuid":f.note.uuid})),
    ] {
        let mut invalid = sample.clone();
        invalid[key] = value;
        assert_rejected(f.write(&mut peer, &group(vec![invalid])), "invalid");
    }
    for count in [0, 21] {
        assert_rejected(f.write(&mut peer, &group(vec![sample.clone(); count])), "limit");
    }
    let oversize = f.update(&f.note, json!({"content":"🚀".repeat(270_000)}));
    assert_eq!(f.write(&mut peer, &group(vec![oversize])).0["error"]["code"], -32600);
    assert_eq!(f.count("agent_operations"), 0);
    for _ in 0..3 {
        let current = f.update(&f.note, json!({"content":Uuid::new_v4()}));
        let (reply, _) = f.write(&mut f.peer(), &group(vec![current; 20]));
        receipt(&reply);
    }
    let over_rate = group(vec![f.update(&f.note, json!({"content":"Too soon"}))]);
    assert_rejected(f.write(&mut f.peer(), &over_rate), "rate_limit");
    assert_eq!(f.count("agent_operations"), 3);
}
