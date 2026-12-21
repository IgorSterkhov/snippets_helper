use super::*;
use crate::db::{init_test_db, queries};
use rusqlite::Connection;
use serde_json::{json, Value};
use uuid::Uuid;

struct Fixture {
    conn: Connection,
    policy: AccessPolicy,
    note: RecordRef,
    task: RecordRef,
    snippet: RecordRef,
    checkbox: RecordRef,
    link: RecordRef,
    note_id: i64,
    task_id: i64,
}

impl Fixture {
    fn new() -> Self {
        let conn = init_test_db();
        let folder = queries::create_note_folder(&conn, "Работа 📁", 0, None).unwrap();
        let note =
            queries::create_note(&conn, folder.id.unwrap(), "Заметка", "Исходная заметка 📝")
                .unwrap();
        let task = queries::create_task(&conn, "Задача 🚀", None, None).unwrap();
        let snippet =
            queries::create_shortcut(&conn, "Код", "SELECT 'Привет 🌍'", "Описание", "[]", "")
                .unwrap();
        let checkbox =
            queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Проверить ✅").unwrap();
        let link = queries::create_task_link(
            &conn,
            task.id.unwrap(),
            "https://example.com",
            Some("Ссылка"),
        )
        .unwrap();
        Self {
            policy: AccessPolicy {
                enabled: true,
                credential_id: "credential-1".into(),
                modules: vec!["notes".into(), "tasks".into(), "snippets".into()],
                note_folder_uuids: vec![folder.uuid],
            },
            note: RecordRef {
                kind: RecordKind::Note,
                uuid: note.uuid,
            },
            task: RecordRef {
                kind: RecordKind::Task,
                uuid: task.uuid,
            },
            snippet: RecordRef {
                kind: RecordKind::Snippet,
                uuid: snippet.uuid,
            },
            checkbox: RecordRef {
                kind: RecordKind::Checkbox,
                uuid: checkbox.uuid,
            },
            link: RecordRef {
                kind: RecordKind::TaskLink,
                uuid: link.uuid,
            },
            note_id: note.id.unwrap(),
            task_id: task.id.unwrap(),
            conn,
        }
    }
    fn update(&self, target: &RecordRef, fields: Value) -> Mutation {
        Mutation {
            target: target.clone(),
            expected_revision: Some(get_record(&self.conn, target).unwrap().revision),
            create: false,
            fields,
        }
    }
    fn group(&self, mutations: Vec<Mutation>) -> WriteGroup {
        WriteGroup {
            request_id: Uuid::new_v4().to_string(),
            label: "Правки 🤖".into(),
            mutations,
        }
    }
    fn note_update(&self, content: &str) -> WriteGroup {
        self.group(vec![self.update(&self.note, json!({"content":content}))])
    }
    fn apply(&mut self, request: &WriteGroup) -> Result<WriteResult, AgentError> {
        apply_group(&mut self.conn, &self.policy, request)
    }
    fn note_content(&self) -> String {
        self.conn
            .query_row(
                "SELECT content FROM notes WHERE id=?1",
                [self.note_id],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn operation_count(&self) -> i64 {
        self.conn
            .query_row("SELECT count(*) FROM agent_operations", [], |r| r.get(0))
            .unwrap()
    }
    fn user_updates_note(&self, content: &str) {
        queries::update_note(&self.conn, self.note_id, "Заметка", content, false).unwrap();
    }
}

#[test]
fn stale_agent_revision_does_not_overwrite_user_edit() {
    let mut f = Fixture::new();
    let request = f.note_update("Агент 🚀");
    f.user_updates_note("Моя версия 📝");
    assert_eq!(f.apply(&request).unwrap_err().code, "conflict");
    assert_eq!(f.note_content(), "Моя версия 📝");
    assert_eq!(f.operation_count(), 0);
}

#[test]
fn failed_history_insert_rolls_back_content() {
    let mut f = Fixture::new();
    f.conn.execute_batch("CREATE TRIGGER fail_history BEFORE INSERT ON agent_operations BEGIN SELECT RAISE(ABORT, 'history unavailable'); END;").unwrap();
    let request = f.note_update("Не должно сохраниться");
    assert!(f.apply(&request).is_err());
    assert_eq!(f.note_content(), "Исходная заметка 📝");
}

#[test]
fn all_record_types_support_partial_updates_and_task_revision_tracks_children() {
    let mut f = Fixture::new();
    let task_before = get_record(&f.conn, &f.task).unwrap().revision;
    let request = f.group(vec![
        f.update(&f.note, json!({"content":"Новая 📝"})),
        f.update(&f.snippet, json!({"value":"SELECT '🚀'"})),
        f.update(&f.task, json!({"notes_md":"План"})),
        f.update(&f.checkbox, json!({"is_checked":true})),
        f.update(&f.link, json!({"label":null})),
    ]);
    let result = f.apply(&request).unwrap();
    assert_eq!(result.records.len(), 5);
    assert_eq!(f.note_content(), "Новая 📝");
    assert_eq!(
        get_record(&f.conn, &f.snippet).unwrap().fields["description"],
        "Описание"
    );
    assert_eq!(
        get_record(&f.conn, &f.checkbox).unwrap().fields["is_checked"],
        true
    );
    assert_eq!(
        get_record(&f.conn, &f.link).unwrap().fields["label"],
        Value::Null
    );
    assert_ne!(get_record(&f.conn, &f.task).unwrap().revision, task_before);
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(f.note_content(), "Исходная заметка 📝");
    assert_eq!(get_record(&f.conn, &f.task).unwrap().revision, task_before);
}

#[test]
fn retry_returns_cached_result_before_revision_validation_but_after_current_permissions() {
    let mut f = Fixture::new();
    let request = f.note_update("Агент 🚀");
    let first = f.apply(&request).unwrap();
    f.user_updates_note("Позже 📝");
    let retry = f.apply(&request).unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.operation_id, first.operation_id);
    assert_eq!(retry.records, first.records);
    assert_eq!(f.operation_count(), 1);
    let mut different = request.clone();
    different.label = "Другое".into();
    assert_eq!(f.apply(&different).unwrap_err().code, "request_mismatch");
    f.policy.note_folder_uuids.clear();
    assert_eq!(f.apply(&request).unwrap_err().code, "forbidden");
}

#[test]
fn invalid_patch_missing_revision_and_late_conflict_leave_entire_group_unchanged() {
    for patch in [
        json!({"surprise":1}),
        json!({"title":null}),
        json!({"is_pinned":1}),
        json!({"folder_uuid":Uuid::new_v4().to_string()}),
    ] {
        let mut f = Fixture::new();
        let req = f.group(vec![
            f.update(&f.note, json!({"content":"Must roll back"})),
            f.update(&f.note, patch),
        ]);
        assert!(f.apply(&req).is_err());
        assert_eq!(f.note_content(), "Исходная заметка 📝");
    }
    let mut f = Fixture::new();
    let mut req = f.note_update("No revision");
    req.mutations[0].expected_revision = None;
    assert_eq!(f.apply(&req).unwrap_err().code, "conflict");
    let mut req = f.note_update("Missing");
    req.mutations[0].target.uuid = Uuid::new_v4().to_string();
    assert_eq!(f.apply(&req).unwrap_err().code, "forbidden");
}

#[test]
fn repeated_edits_coalesce_and_partial_undo_disables_whole_group_only() {
    let mut f = Fixture::new();
    let request = f.group(vec![
        f.update(&f.note, json!({"content":"First"})),
        f.update(&f.note, json!({"content":"Last"})),
        f.update(&f.snippet, json!({"value":"New"})),
    ]);
    let result = f.apply(&request).unwrap();
    assert_eq!(f.note_content(), "Last");
    undo_record(&mut f.conn, &result.operation_id, &f.note).unwrap();
    assert_eq!(f.note_content(), "Исходная заметка 📝");
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "already_undone"
    );
    assert_eq!(
        undo_record(&mut f.conn, &result.operation_id, &f.note)
            .unwrap_err()
            .code,
        "already_undone"
    );
    undo_record(&mut f.conn, &result.operation_id, &f.snippet).unwrap();
}

#[test]
fn later_user_edit_or_deleted_lifecycle_blocks_undo() {
    for action in ["edit", "delete", "purge"] {
        let mut f = Fixture::new();
        let request = f.note_update("Agent");
        let result = f.apply(&request).unwrap();
        match action {
            "edit" => f.user_updates_note("User"),
            "delete" => {
                f.conn
                    .execute("UPDATE notes SET sync_status='deleted'", [])
                    .unwrap();
            }
            _ => {
                f.conn.execute("DELETE FROM notes", []).unwrap();
            }
        }
        assert!(undo_operation(&mut f.conn, &result.operation_id).is_err());
        assert_eq!(f.operation_count(), 1);
    }
}

#[test]
fn task_and_checkbox_are_one_undo_unit_and_later_child_blocks_group_undo() {
    let mut f = Fixture::new();
    let request = f.group(vec![
        f.update(&f.task, json!({"title":"Changed"})),
        f.update(&f.checkbox, json!({"text":"Changed child"})),
    ]);
    let result = f.apply(&request).unwrap();
    undo_record(&mut f.conn, &result.operation_id, &f.checkbox).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.task).unwrap().fields["title"],
        "Задача 🚀"
    );
    let request = f.group(vec![f.update(&f.task, json!({"title":"Changed"}))]);
    let result = f.apply(&request).unwrap();
    queries::create_task_checkbox(&f.conn, f.task_id, None, "Later").unwrap();
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "conflict"
    );
}

fn create(kind: RecordKind, fields: Value) -> Mutation {
    Mutation {
        target: RecordRef {
            kind,
            uuid: Uuid::new_v4().to_string(),
        },
        expected_revision: None,
        create: true,
        fields,
    }
}

#[test]
fn creates_all_types_retries_and_undo_leaves_recovery_after_tombstone_purge() {
    let mut f = Fixture::new();
    let task = create(RecordKind::Task, json!({"title":"Созданная"}));
    let note = create(
        RecordKind::Note,
        json!({"folder_uuid":f.policy.note_folder_uuids[0], "title":"Новая", "content":"🚀"}),
    );
    let request = f.group(vec![
        task.clone(),
        create(
            RecordKind::Checkbox,
            json!({"task_uuid":task.target.uuid, "text":"Проверить"}),
        ),
        create(
            RecordKind::TaskLink,
            json!({"task_uuid":task.target.uuid, "url":"https://example.org"}),
        ),
        note.clone(),
        create(
            RecordKind::Snippet,
            json!({"name":"Новый", "value":"Привет"}),
        ),
    ]);
    let result = f.apply(&request).unwrap();
    assert!(f.apply(&request).unwrap().replayed);
    assert_eq!(f.operation_count(), 1);
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(
        get_record(&f.conn, &note.target).unwrap_err().code,
        "deleted"
    );
    f.conn
        .execute("DELETE FROM notes WHERE sync_status='deleted'", [])
        .unwrap();
    assert_eq!(f.operation_count(), 2);
    let images: String = f
        .conn
        .query_row(
            "SELECT after_json FROM agent_revisions WHERE operation_id=?1 AND record_kind='note'",
            [&result.operation_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(images.contains("🚀"));
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "already_undone"
    );
}

#[test]
fn authorization_disabled_modules_and_exact_folder_scopes_are_enforced() {
    let mut f = Fixture::new();
    let request = f.note_update("No");
    f.policy.enabled = false;
    assert_eq!(f.apply(&request).unwrap_err().code, "forbidden");
    f.policy.enabled = true;
    f.policy.credential_id.clear();
    assert_eq!(f.apply(&request).unwrap_err().code, "forbidden");
    f.policy.credential_id = "credential-1".into();
    f.policy.modules.clear();
    assert_eq!(f.apply(&request).unwrap_err().code, "forbidden");
    f.policy.modules.push("notes".into());
    let folder_id: i64 = f
        .conn
        .query_row(
            "SELECT folder_id FROM notes WHERE id=?1",
            [f.note_id],
            |r| r.get(0),
        )
        .unwrap();
    let child_folder = queries::create_note_folder(&f.conn, "Child", 0, Some(folder_id)).unwrap();
    let child_note = create(
        RecordKind::Note,
        json!({"folder_uuid":child_folder.uuid,"content":"No"}),
    );
    assert_eq!(
        f.apply(&f.group(vec![child_note])).unwrap_err().code,
        "forbidden"
    );
    assert_eq!(f.operation_count(), 0);
}

#[test]
fn duplicate_uuid_and_deleted_relations_fail_closed() {
    let mut f = Fixture::new();
    let mut duplicate = create(
        RecordKind::Note,
        json!({"folder_uuid":f.policy.note_folder_uuids[0]}),
    );
    duplicate.target = f.note.clone();
    assert_eq!(
        f.apply(&f.group(vec![duplicate])).unwrap_err().code,
        "conflict"
    );
    let mut duplicate_in_group = create(RecordKind::Snippet, json!({"name":"New"}));
    let req = f.group(vec![duplicate_in_group.clone(), duplicate_in_group.clone()]);
    assert!(f.apply(&req).is_err());
    duplicate_in_group.target.uuid = "not-a-uuid".into();
    assert!(f.apply(&f.group(vec![duplicate_in_group])).is_err());
    f.conn
        .execute(
            "UPDATE tasks SET sync_status='deleted' WHERE id=?1",
            [f.task_id],
        )
        .unwrap();
    let child = create(
        RecordKind::Checkbox,
        json!({"task_uuid":f.task.uuid,"text":"No"}),
    );
    assert!(f.apply(&f.group(vec![child])).is_err());
    assert!(get_record(&f.conn, &f.checkbox).is_err());
    assert_eq!(f.operation_count(), 0);
}

#[test]
fn ambiguous_uuid_and_owner_changes_are_not_silently_overwritten() {
    let mut f = Fixture::new();
    let req = f.note_update("No");
    f.conn
        .execute("UPDATE notes SET user_id='other' WHERE id=?1", [f.note_id])
        .unwrap();
    assert_eq!(f.apply(&req).unwrap_err().code, "conflict");
    f.conn.execute("INSERT INTO notes(folder_id,title,content,created_at,updated_at,uuid) SELECT folder_id,title,content,created_at,updated_at,uuid FROM notes WHERE id=?1", [f.note_id]).unwrap();
    assert!(get_record(&f.conn, &f.note).is_err());
}

#[test]
fn bookkeeping_is_ignored_but_lifecycle_is_not() {
    let f = Fixture::new();
    let old = get_record(&f.conn, &f.note).unwrap();
    f.conn
        .execute(
            "UPDATE notes SET sync_status='synced',updated_at='2030-01-01 00:00:00'",
            [],
        )
        .unwrap();
    assert_eq!(get_record(&f.conn, &f.note).unwrap().revision, old.revision);
    f.conn
        .execute("UPDATE note_folders SET sync_status='deleted'", [])
        .unwrap();
    assert!(get_record(&f.conn, &f.note).is_err());
}

#[test]
fn group_mutation_byte_and_persistent_rate_limits_have_boundaries() {
    let mut f = Fixture::new();
    let mutation = f.update(&f.note, json!({"content":"Same"}));
    assert_eq!(
        f.apply(&f.group(vec![mutation.clone(); 21]))
            .unwrap_err()
            .code,
        "limit"
    );
    assert_eq!(f.apply(&f.group(vec![])).unwrap_err().code, "limit");
    let too_big = f.note_update(&"📝".repeat(262144));
    assert_eq!(f.apply(&too_big).unwrap_err().code, "limit");
    for _ in 0..3 {
        let mutation = f.update(&f.note, json!({"content":"Same"}));
        f.apply(&f.group(vec![mutation; 20])).unwrap();
    }
    let request = f.note_update("61st");
    assert_eq!(f.apply(&request).unwrap_err().code, "rate_limit");
    f.policy.credential_id = "other-credential".into();
    f.apply(&request).unwrap();
}

#[test]
fn skipped_undo_marker_rolls_back_restoration() {
    let mut conn = crate::db::init_test_db();
    let target = RecordRef { kind: RecordKind::Snippet, uuid: uuid::Uuid::new_v4().to_string() };
    let policy = AccessPolicy { enabled: true, credential_id: "fixture".into(), modules: vec!["snippets".into()], note_folder_uuids: vec![] };
    let result = apply_group(&mut conn, &policy, &WriteGroup {
        request_id: uuid::Uuid::new_v4().to_string(), label: "test".into(),
        mutations: vec![Mutation { target: target.clone(), expected_revision: None, create: true, fields: serde_json::json!({"name":"Recovery", "value":"text"}) }],
    }).unwrap();
    conn.execute_batch("CREATE TRIGGER skip_undo BEFORE UPDATE OF undone_by ON agent_revisions BEGIN SELECT RAISE(IGNORE); END;").unwrap();
    assert_eq!(undo_operation(&mut conn, &result.operation_id).unwrap_err().code, "storage");
    assert_eq!(get_record(&conn, &target).unwrap().fields["value"], "text");
    assert_eq!(list_history(&conn, None, None).unwrap().entries.len(), 1);
}

#[test]
fn undo_history_failure_rolls_back_restoration_and_undo_marker() {
    let mut f = Fixture::new();
    let request = f.note_update("Agent");
    let result = f.apply(&request).unwrap();
    f.conn.execute_batch("CREATE TRIGGER fail_history BEFORE INSERT ON agent_revisions BEGIN SELECT RAISE(ABORT,'fail'); END;").unwrap();
    assert!(undo_operation(&mut f.conn, &result.operation_id).is_err());
    assert_eq!(f.note_content(), "Agent");
    f.conn.execute_batch("DROP TRIGGER fail_history").unwrap();
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
}

#[test]
fn history_paging_is_bounded_and_details_preserve_before_after_and_partial_status() {
    let mut f = Fixture::new();
    for index in 0..51 {
        f.apply(&f.note_update(&format!("Change {index}"))).unwrap();
    }
    let first = list_history(&f.conn, None, None).unwrap();
    assert_eq!(first.entries.len(), 20);
    assert_eq!(first.entries[0].label, "Правки 🤖");
    assert_eq!(first.entries[0].source, "agent");
    let next = list_history(&f.conn, first.next_before, Some(50)).unwrap();
    assert_eq!(next.entries.len(), 31);
    assert_eq!(next.next_before, None);
    assert!(first.entries.iter().all(|a| next
        .entries
        .iter()
        .all(|b| a.operation_id != b.operation_id)));
    assert_eq!(
        list_history(&f.conn, None, Some(999))
            .unwrap()
            .entries
            .len(),
        50
    );
    assert!(list_history(&f.conn, None, Some(0)).is_err());
    let operation = &first.entries[0].operation_id;
    let versions = history_revisions(&f.conn, operation).unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].before["fields"]["content"], "Change 49");
    assert_eq!(versions[0].after["fields"]["content"], "Change 50");
    assert_eq!(versions[0].undone_by, None);
    undo_operation(&mut f.conn, operation).unwrap();
    assert!(history_revisions(&f.conn, operation).unwrap()[0]
        .undone_by
        .is_some());
    assert!(history_storage_bytes(&f.conn).unwrap() > 1000);
}

#[test]
fn reopen_preserves_idempotency_rate_quota_and_journal() {
    let mut f = Fixture::new();
    let file = tempfile::NamedTempFile::new().unwrap();
    f.conn
        .execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
        .unwrap();
    f.conn = Connection::open(file.path()).unwrap();
    crate::db::run_migrations(&f.conn).unwrap();
    let request = f.note_update("Durable 🚀");
    let result = f.apply(&request).unwrap();
    for _ in 0..59 {
        f.apply(&f.note_update("Same")).unwrap();
    }
    f.conn = Connection::open(file.path()).unwrap();
    crate::db::run_migrations(&f.conn).unwrap();
    assert_eq!(f.apply(&request).unwrap().operation_id, result.operation_id);
    assert_eq!(
        f.apply(&f.note_update("61st")).unwrap_err().code,
        "rate_limit"
    );
    assert_eq!(f.operation_count(), 60);
}

#[test]
fn request_limit_accepts_exact_serialized_utf8_boundary() {
    let mut f = Fixture::new();
    let mut request = f.note_update("");
    let overhead = serde_json::to_vec(&request).unwrap().len();
    request.mutations[0].fields["content"] = json!("x".repeat(1024 * 1024 - overhead));
    assert_eq!(serde_json::to_vec(&request).unwrap().len(), 1024 * 1024);
    f.apply(&request).unwrap();
    assert_eq!(f.note_content().len(), 1024 * 1024 - overhead);
}

#[test]
fn deleted_child_and_new_dependents_prevent_unsafe_creation_undo() {
    let mut f = Fixture::new();
    let request = f.group(vec![f.update(&f.task, json!({"title":"Agent"}))]);
    let result = f.apply(&request).unwrap();
    f.conn
        .execute(
            "UPDATE task_checkboxes SET sync_status='deleted' WHERE uuid=?1",
            [&f.checkbox.uuid],
        )
        .unwrap();
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "conflict"
    );
    queries::purge_deleted(&f.conn, "task_checkboxes", &[f.checkbox.uuid.clone()]).unwrap();
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "conflict"
    );
    let task = create(RecordKind::Task, json!({"title":"Created"}));
    let result = f.apply(&f.group(vec![task.clone()])).unwrap();
    let task_id: i64 = f
        .conn
        .query_row(
            "SELECT id FROM tasks WHERE uuid=?1",
            [&task.target.uuid],
            |r| r.get(0),
        )
        .unwrap();
    queries::create_task_link(&f.conn, task_id, "https://later.example", None).unwrap();
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "conflict"
    );
}

#[test]
fn invalid_cross_task_and_deleted_checkbox_parents_are_rejected() {
    let mut f = Fixture::new();
    let other = queries::create_task(&f.conn, "Other", None, None).unwrap();
    let other_child =
        queries::create_task_checkbox(&f.conn, other.id.unwrap(), None, "Other").unwrap();
    let cross = f.group(vec![
        f.update(&f.checkbox, json!({"parent_uuid":other_child.uuid}))
    ]);
    assert_eq!(f.apply(&cross).unwrap_err().code, "invalid");
    let cycle = f.group(vec![
        f.update(&f.checkbox, json!({"parent_uuid":f.checkbox.uuid}))
    ]);
    assert_eq!(f.apply(&cycle).unwrap_err().code, "invalid");
    f.conn
        .execute(
            "UPDATE task_checkboxes SET sync_status='deleted' WHERE uuid=?1",
            [&other_child.uuid],
        )
        .unwrap();
    assert!(f.apply(&cross).is_err());
    assert_eq!(f.operation_count(), 0);
}

#[test]
fn depth_three_checklist_supports_agent_edit_and_undo_but_rejects_depth_four() {
    let mut f = Fixture::new();
    let root_id: i64 = f.conn.query_row("SELECT id FROM task_checkboxes WHERE uuid=?1", [&f.checkbox.uuid], |r| r.get(0)).unwrap();
    let mut ids = vec![root_id];
    let mut deepest = f.checkbox.clone();
    for text in ["Depth 1", "Depth 2", "Depth 3"] {
        let item = queries::create_task_checkbox(&f.conn, f.task_id, None, text).unwrap();
        ids.push(item.id.unwrap());
        deepest = RecordRef {kind: RecordKind::Checkbox, uuid: item.uuid};
    }
    let entries: Vec<_> = ids.iter().enumerate().map(|(index, id)| queries::CheckboxReorderEntry {
        id: *id, parent_id: index.checked_sub(1).map(|parent| ids[parent]), sort_order: 0,
    }).collect();
    queries::reorder_task_checkboxes(&f.conn, f.task_id, &entries).unwrap();
    let request = f.group(vec![f.update(&deepest, json!({"text":"Edited deepest ✅"}))]);
    let result = f.apply(&request).unwrap();
    assert_eq!(get_record(&f.conn, &deepest).unwrap().fields["text"], "Edited deepest ✅");
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(get_record(&f.conn, &deepest).unwrap().fields["text"], "Depth 3");

    let extra = queries::create_task_checkbox(&f.conn, f.task_id, None, "Extra root").unwrap();
    let extra = RecordRef {kind:RecordKind::Checkbox,uuid:extra.uuid};
    let original = get_record(&f.conn, &f.task).unwrap();
    let operation_count = f.operation_count();
    let invalid = f.group(vec![f.update(&extra, json!({"parent_uuid":deepest.uuid}))]);
    assert_eq!(f.apply(&invalid).unwrap_err().code, "invalid");
    assert_eq!(get_record(&f.conn, &f.task).unwrap(), original);
    assert_eq!(f.operation_count(), operation_count);
}

#[test]
fn undo_restores_checkbox_hierarchy_without_transient_cycles() {
    let mut f = Fixture::new();
    // Fix UUID order so naive UUID-order restoration would restore A->B while
    // B still points at A, despite both complete graphs being valid.
    f.conn
        .execute(
            "UPDATE task_checkboxes SET uuid='00000000-0000-4000-8000-000000000001' WHERE uuid=?1",
            [&f.checkbox.uuid],
        )
        .unwrap();
    f.checkbox.uuid = "00000000-0000-4000-8000-000000000001".into();
    let b = queries::create_task_checkbox(&f.conn, f.task_id, None, "B").unwrap();
    f.conn
        .execute(
            "UPDATE task_checkboxes SET uuid='00000000-0000-4000-8000-000000000002' WHERE id=?1",
            [b.id.unwrap()],
        )
        .unwrap();
    let b = RecordRef {
        kind: RecordKind::Checkbox,
        uuid: "00000000-0000-4000-8000-000000000002".into(),
    };
    f.conn.execute("UPDATE task_checkboxes SET parent_id=(SELECT id FROM task_checkboxes WHERE uuid=?1) WHERE uuid=?2",rusqlite::params![b.uuid,f.checkbox.uuid]).unwrap();
    let request = f.group(vec![
        f.update(&f.checkbox, json!({"parent_uuid":null})),
        f.update(&b, json!({"parent_uuid":f.checkbox.uuid})),
    ]);
    let result = f.apply(&request).unwrap();
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.checkbox).unwrap().fields["parent_uuid"],
        b.uuid
    );
    assert_eq!(
        get_record(&f.conn, &b).unwrap().fields["parent_uuid"],
        Value::Null
    );
}

#[test]
fn snippet_links_use_existing_title_url_shape_and_round_trip_through_undo() {
    let mut f = Fixture::new();
    let links = json!([{"title":"Документация 📖","url":"https://example.com/docs"}]);
    let result = f
        .apply(&f.group(vec![f.update(&f.snippet, json!({"links":links}))]))
        .unwrap();
    assert_eq!(
        get_record(&f.conn, &f.snippet).unwrap().fields["links"],
        links
    );
    let stored: String = f
        .conn
        .query_row(
            "SELECT links FROM shortcuts WHERE uuid=?1",
            [&f.snippet.uuid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), links);
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.snippet).unwrap().fields["links"],
        json!([])
    );
}

#[test]
fn corrupt_stored_field_type_is_rejected_without_a_panic() {
    let f = Fixture::new();
    f.conn
        .execute(
            "UPDATE notes SET is_pinned='bad data' WHERE id=?1",
            [f.note_id],
        )
        .unwrap();
    assert_eq!(get_record(&f.conn, &f.note).unwrap_err().code, "invalid");
}

#[test]
fn create_dependencies_are_sorted_and_owner_and_timestamps_survive_undo() {
    let mut f = Fixture::new();
    f.conn
        .execute("UPDATE note_folders SET user_id='account-1'", [])
        .unwrap();
    let note = create(
        RecordKind::Note,
        json!({"folder_uuid":f.policy.note_folder_uuids[0],"content":"Owned"}),
    );
    let task = create(RecordKind::Task, json!({"title":"Parent"}));
    let root = create(
        RecordKind::Checkbox,
        json!({"task_uuid":task.target.uuid,"text":"Root"}),
    );
    let child = create(
        RecordKind::Checkbox,
        json!({"task_uuid":task.target.uuid,"parent_uuid":root.target.uuid,"text":"Child"}),
    );
    let request = f.group(vec![child.clone(), root, task, note.clone()]);
    f.apply(&request).unwrap();
    assert_eq!(
        get_record(&f.conn, &child.target).unwrap().fields["text"],
        "Child"
    );
    let owner: String = f
        .conn
        .query_row(
            "SELECT user_id FROM notes WHERE uuid=?1",
            [&note.target.uuid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owner, "account-1");
    f.conn
        .execute(
            "UPDATE notes SET sync_status='synced',updated_at='2000-01-01 00:00:00' WHERE uuid=?1",
            [&note.target.uuid],
        )
        .unwrap();
    let result = f
        .apply(&f.group(vec![f.update(&note.target, json!({"content":"Agent"}))]))
        .unwrap();
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    let (owner, content, status, timestamp): (String, String, String, String) = f
        .conn
        .query_row(
            "SELECT user_id,content,sync_status,updated_at FROM notes WHERE uuid=?1",
            [&note.target.uuid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (owner.as_str(), content.as_str(), status.as_str()),
        ("account-1", "Owned", "pending")
    );
    assert!(timestamp.as_str() > "2000-01-01 00:00:00");
}

#[test]
fn permitted_create_retry_after_purge_is_cached_and_never_resurrects() {
    let mut f = Fixture::new();
    let note = create(
        RecordKind::Note,
        json!({"folder_uuid":f.policy.note_folder_uuids[0],"content":"Created"}),
    );
    let request = f.group(vec![note.clone()]);
    let first = f.apply(&request).unwrap();
    f.conn
        .execute(
            "UPDATE notes SET sync_status='deleted' WHERE uuid=?1",
            [&note.target.uuid],
        )
        .unwrap();
    queries::purge_deleted(&f.conn, "notes", &[note.target.uuid.clone()]).unwrap();
    let retry = f.apply(&request).unwrap();
    assert_eq!(retry.operation_id, first.operation_id);
    assert!(retry.replayed);
    assert_eq!(
        get_record(&f.conn, &note.target).unwrap_err().code,
        "not_found"
    );
    f.policy.note_folder_uuids.clear();
    assert_eq!(f.apply(&request).unwrap_err().code, "forbidden");
}

#[test]
fn sync_and_purge_apis_reject_local_history_tables() {
    let mut f = Fixture::new();
    let result = f.apply(&f.note_update("Agent")).unwrap();
    for table in [
        "agent_operations",
        "agent_revisions",
        "agent_owner_bindings",
    ] {
        assert!(queries::purge_deleted(&f.conn, table, &[result.operation_id.clone()]).is_err());
        assert!(queries::get_pending_rows(&f.conn, table).is_err());
        assert!(queries::upsert_from_server(&f.conn, table, &[]).is_err());
    }
    assert_eq!(f.operation_count(), 1);
}

fn owner_binding(conn: &Connection, target: &RecordRef) -> InitialOwnerBinding {
    InitialOwnerBinding {
        target: target.clone(),
        expected_revision: get_record(conn, target).unwrap().revision,
    }
}

fn echo_owner(conn: &Connection, target: &RecordRef, account: &str) {
    let mut row = queries::get_pending_rows(conn, target.kind.table())
        .unwrap()
        .into_iter()
        .find(|r| r["uuid"] == target.uuid)
        .unwrap();
    row["user_id"] = json!(account);
    queries::upsert_from_server(conn, target.kind.table(), &[row]).unwrap();
}

#[test]
fn authenticated_initial_owner_binding_keeps_creation_revision_and_undo_after_real_echo() {
    let mut f = Fixture::new();
    let mutation = create(
        RecordKind::Snippet,
        json!({"name":"Локальный 🚀","value":"same"}),
    );
    let request = f.group(vec![mutation.clone()]);
    let result = f.apply(&request).unwrap();
    let binding = owner_binding(&f.conn, &mutation.target);
    let original_history: String = f
        .conn
        .query_row(
            "SELECT after_json FROM agent_revisions WHERE operation_id=?1",
            [&result.operation_id],
            |r| r.get(0),
        )
        .unwrap();
    bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
    bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
    assert_eq!(
        get_record(&f.conn, &mutation.target).unwrap().revision,
        binding.expected_revision
    );
    echo_owner(&f.conn, &mutation.target, "account-a");
    assert_eq!(
        get_record(&f.conn, &mutation.target).unwrap().revision,
        binding.expected_revision
    );
    let after_history: String = f
        .conn
        .query_row(
            "SELECT after_json FROM agent_revisions WHERE operation_id=?1",
            [&result.operation_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after_history, original_history);
    assert_eq!(f.apply(&request).unwrap().records, result.records);
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(
        get_record(&f.conn, &mutation.target).unwrap_err().code,
        "deleted"
    );
}

#[test]
fn existing_local_note_edit_remains_recoverable_after_authenticated_first_echo() {
    let mut f = Fixture::new();
    let result = f.apply(&f.note_update("Агент 🚀")).unwrap();
    let binding = owner_binding(&f.conn, &f.note);
    bind_initial_owner(&mut f.conn, "account-a", &[binding]).unwrap();
    echo_owner(&f.conn, &f.note, "account-a");
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(f.note_content(), "Исходная заметка 📝");
    let raw_owner: String = f
        .conn
        .query_row("SELECT user_id FROM notes WHERE id=?1", [f.note_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(raw_owner, "account-a");
}

#[test]
fn authenticated_task_binding_covers_children_and_survives_reopen_and_real_echo() {
    let mut f = Fixture::new();
    let file = tempfile::NamedTempFile::new().unwrap();
    f.conn
        .execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
        .unwrap();
    f.conn = Connection::open(file.path()).unwrap();
    crate::db::run_migrations(&f.conn).unwrap();
    let result = f
        .apply(&f.group(vec![
            f.update(&f.task, json!({"title":"Agent"})),
            f.update(&f.checkbox, json!({"text":"Child"})),
            f.update(&f.link, json!({"label":"Link"})),
        ]))
        .unwrap();
    let binding = owner_binding(&f.conn, &f.task);
    bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
    for target in [&f.task, &f.checkbox, &f.link] {
        echo_owner(&f.conn, target, "account-a");
    }
    f.conn = Connection::open(file.path()).unwrap();
    crate::db::run_migrations(&f.conn).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.task).unwrap().revision,
        binding.expected_revision
    );
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.task).unwrap().fields["title"],
        "Задача 🚀"
    );
    assert_eq!(
        get_record(&f.conn, &f.checkbox).unwrap().fields["text"],
        "Проверить ✅"
    );
}

#[test]
fn different_account_echo_and_owner_clearing_cannot_use_the_original_local_identity() {
    for account in ["account-b", ""] {
        let mut f = Fixture::new();
        let result = f
            .apply(&f.group(vec![f.update(&f.snippet, json!({"value":"Agent"}))]))
            .unwrap();
        let binding = owner_binding(&f.conn, &f.snippet);
        bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
        echo_owner(&f.conn, &f.snippet, account);
        assert_eq!(
            get_record(&f.conn, &f.snippet).unwrap_err().code,
            "conflict"
        );
        assert_eq!(
            undo_operation(&mut f.conn, &result.operation_id)
                .unwrap_err()
                .code,
            "conflict"
        );
        assert_eq!(
            bind_initial_owner(&mut f.conn, "account-b", &[binding])
                .unwrap_err()
                .code,
            "conflict"
        );
        let value: String = f
            .conn
            .query_row(
                "SELECT value FROM shortcuts WHERE uuid=?1",
                [&f.snippet.uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(value, "Agent");
    }
}

#[test]
fn first_assignment_without_authenticated_binding_still_conflicts() {
    let mut f = Fixture::new();
    let result = f
        .apply(&f.group(vec![f.update(&f.snippet, json!({"value":"Agent"}))]))
        .unwrap();
    let before = get_record(&f.conn, &f.snippet).unwrap();
    echo_owner(&f.conn, &f.snippet, "account-a");
    let after = get_record(&f.conn, &f.snippet).unwrap();
    assert_eq!(after.fields, before.fields);
    assert_ne!(after.revision, before.revision);
    assert_eq!(
        undo_operation(&mut f.conn, &result.operation_id)
            .unwrap_err()
            .code,
        "conflict"
    );
    let stale = InitialOwnerBinding {
        target: f.snippet.clone(),
        expected_revision: before.revision,
    };
    assert_eq!(
        bind_initial_owner(&mut f.conn, "account-a", &[stale])
            .unwrap_err()
            .code,
        "conflict"
    );
}

#[test]
fn initial_owner_binding_rejects_stale_witness_and_rebinding() {
    let mut f = Fixture::new();
    let stale = owner_binding(&f.conn, &f.note);
    f.user_updates_note("Later");
    assert_eq!(
        bind_initial_owner(&mut f.conn, "account-a", &[stale])
            .unwrap_err()
            .code,
        "conflict"
    );
    let binding = owner_binding(&f.conn, &f.note);
    bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
    assert_eq!(
        bind_initial_owner(&mut f.conn, "account-b", &[binding])
            .unwrap_err()
            .code,
        "conflict"
    );
}

fn acknowledge_pending_without_pull(conn: &Connection, table: &str) -> Vec<Value> {
    let rows = queries::get_pending_rows(conn, table).unwrap();
    let witnesses = rows
        .iter()
        .map(|row| {
            (
                row["uuid"].as_str().unwrap().to_owned(),
                row["updated_at"].as_str().unwrap().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    queries::mark_as_synced(conn, table, &witnesses).unwrap();
    rows
}

#[test]
fn authenticated_binding_of_synced_empty_record_preserves_bookkeeping_and_recovery() {
    let mut f = Fixture::new();
    acknowledge_pending_without_pull(&f.conn, "shortcuts");
    let old_timestamp: String = f
        .conn
        .query_row(
            "SELECT updated_at FROM shortcuts WHERE uuid=?1",
            [&f.snippet.uuid],
            |r| r.get(0),
        )
        .unwrap();
    let binding = owner_binding(&f.conn, &f.snippet);
    bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
    let (owner, status, timestamp): (String, String, String) = f
        .conn
        .query_row(
            "SELECT user_id,sync_status,updated_at FROM shortcuts WHERE uuid=?1",
            [&f.snippet.uuid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(owner, "account-a");
    assert_eq!(status, "synced");
    assert_eq!(timestamp, old_timestamp);
    assert_eq!(
        get_record(&f.conn, &f.snippet).unwrap().revision,
        binding.expected_revision
    );
    let result = f
        .apply(&f.group(vec![f.update(&f.snippet, json!({"value":"Agent"}))]))
        .unwrap();
    let binding = owner_binding(&f.conn, &f.snippet);
    bind_initial_owner(&mut f.conn, "account-a", &[binding]).unwrap();
    echo_owner(&f.conn, &f.snippet, "account-a");
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.snippet).unwrap().fields["value"],
        "SELECT 'Привет 🌍'"
    );
}

#[test]
fn push_only_ack_then_parent_edit_keeps_synced_empty_children_recoverable() {
    let mut f = Fixture::new();
    let before = get_record(&f.conn, &f.task).unwrap();
    acknowledge_pending_without_pull(&f.conn, "tasks");
    let mut checkbox_echo = acknowledge_pending_without_pull(&f.conn, "task_checkboxes");
    let mut link_echo = acknowledge_pending_without_pull(&f.conn, "task_links");
    let result = f
        .apply(&f.group(vec![
            f.update(&f.task, json!({"title":"After hide-and-sync"})),
        ]))
        .unwrap();
    let child_status: String = f
        .conn
        .query_row(
            "SELECT sync_status FROM task_checkboxes WHERE uuid=?1",
            [&f.checkbox.uuid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(child_status, "synced");
    let binding = owner_binding(&f.conn, &f.task);
    bind_initial_owner(&mut f.conn, "account-a", &[binding.clone()]).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.task).unwrap().revision,
        binding.expected_revision
    );
    echo_owner(&f.conn, &f.task, "account-a");
    for row in checkbox_echo.iter_mut().chain(link_echo.iter_mut()) {
        row["user_id"] = json!("account-a");
    }
    queries::upsert_from_server(&f.conn, "task_checkboxes", &checkbox_echo).unwrap();
    queries::upsert_from_server(&f.conn, "task_links", &link_echo).unwrap();
    assert_eq!(
        get_record(&f.conn, &f.task).unwrap().revision,
        binding.expected_revision
    );
    undo_operation(&mut f.conn, &result.operation_id).unwrap();
    assert_eq!(get_record(&f.conn, &f.task).unwrap(), before);
}

#[test]
fn task_binding_is_atomic_on_child_conflict_and_storage_failure() {
    let mut f = Fixture::new();
    f.conn
        .execute(
            "UPDATE task_links SET user_id='account-b' WHERE uuid=?1",
            [&f.link.uuid],
        )
        .unwrap();
    let binding = owner_binding(&f.conn, &f.task);
    assert_eq!(
        bind_initial_owner(&mut f.conn, "account-a", &[binding])
            .unwrap_err()
            .code,
        "conflict"
    );
    let owner: String = f
        .conn
        .query_row("SELECT user_id FROM tasks WHERE id=?1", [f.task_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(owner, "");
    f.conn
        .execute(
            "UPDATE task_links SET user_id='' WHERE uuid=?1",
            [&f.link.uuid],
        )
        .unwrap();
    f.conn.execute_batch("CREATE TRIGGER fail_binding BEFORE INSERT ON agent_owner_bindings WHEN NEW.record_kind='task_link' BEGIN SELECT RAISE(ABORT,'unavailable'); END;").unwrap();
    let binding = owner_binding(&f.conn, &f.task);
    assert!(bind_initial_owner(&mut f.conn, "account-a", &[binding]).is_err());
    let count: i64 = f
        .conn
        .query_row("SELECT COUNT(*) FROM agent_owner_bindings", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    for table in ["tasks", "task_checkboxes", "task_links"] {
        let count: i64 = f
            .conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE user_id!=''"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[test]
fn bound_records_validate_related_raw_owner_not_normalized_identity() {
    for relation in ["category", "status", "child", "folder"] {
        let mut f = Fixture::new();
        let target = if relation == "folder" {
            f.note.clone()
        } else {
            f.task.clone()
        };
        let binding = owner_binding(&f.conn, &target);
        bind_initial_owner(&mut f.conn, "account-a", &[binding]).unwrap();
        match relation {
            "category" => {
                let category =
                    queries::create_task_category(&f.conn, "Foreign", "#ffffff").unwrap();
                f.conn
                    .execute(
                        "UPDATE task_categories SET user_id='account-b' WHERE id=?1",
                        [category.id.unwrap()],
                    )
                    .unwrap();
                let request = f.group(vec![
                    f.update(&f.task, json!({"category_uuid":category.uuid}))
                ]);
                assert_eq!(f.apply(&request).unwrap_err().code, "conflict");
            }
            "status" => {
                let status = queries::create_task_status(&f.conn, "Foreign", "#ffffff").unwrap();
                f.conn
                    .execute(
                        "UPDATE task_statuses SET user_id='account-b' WHERE id=?1",
                        [status.id.unwrap()],
                    )
                    .unwrap();
                let request = f.group(vec![f.update(&f.task, json!({"status_uuid":status.uuid}))]);
                assert_eq!(f.apply(&request).unwrap_err().code, "conflict");
            }
            "child" => {
                f.conn
                    .execute(
                        "UPDATE task_checkboxes SET user_id='account-b' WHERE uuid=?1",
                        [&f.checkbox.uuid],
                    )
                    .unwrap();
                assert_eq!(get_record(&f.conn, &f.task).unwrap_err().code, "conflict");
            }
            _ => {
                f.conn
                    .execute("UPDATE note_folders SET user_id='account-b'", [])
                    .unwrap();
                assert_eq!(get_record(&f.conn, &f.note).unwrap_err().code, "conflict");
            }
        }
    }
}
