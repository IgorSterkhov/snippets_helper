//! Native, trusted-UI snapshot and optimistic write boundary.
use super::{backup, get_record, AgentError, ContentRecord, RecordKind, RecordRef};
use crate::db::queries;
use rusqlite::{types::ValueRef, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const TRUSTED_WRITES_KEY: &str = "agent.trusted_writes_enabled";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentSnapshot {
    pub profile_id: String,
    pub record: ContentRecord,
    pub model: Value,
    pub checkboxes: Vec<Value>,
    pub links: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<Box<ContentSnapshot>>,
}

#[derive(Clone)]
pub struct Guard {
    pub kind: RecordKind,
    pub id: i64,
    pub expected_revision: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Commit {
    pub snapshots: Vec<ContentSnapshot>,
}

#[derive(Debug, Serialize)]
pub struct Created<T: Serialize> {
    #[serde(flatten)]
    pub model: T,
    pub snapshots: Vec<ContentSnapshot>,
}

pub fn create<T: Serialize>(conn: &mut Connection, kind: RecordKind, action: impl FnOnce(&Connection) -> rusqlite::Result<T>, id: impl FnOnce(&T) -> Option<i64>) -> Result<Created<T>, AgentError> {
    let (created, _) = write(conn, &[], |tx| -> Result<Created<T>, AgentError> {
        let model = action(tx)?;
        let local_id = id(&model).ok_or_else(|| AgentError::new("storage", "Created record has no identity"))?;
        let committed = snapshot_in(tx, kind, local_id, false)?;
        Ok(Created { model, snapshots: vec![committed] })
    })?;
    Ok(created)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedRevision {
    pub id: i64,
    pub revision: String,
}

pub fn guards(
    kind: RecordKind,
    ids: &[i64],
    expected: Option<Vec<ExpectedRevision>>,
) -> Result<Vec<Guard>, AgentError> {
    let mut revisions = std::collections::BTreeMap::new();
    if let Some(expected) = expected {
        for item in expected {
            if revisions.insert(item.id, item.revision).is_some() {
                return Err(AgentError::new("invalid", "Duplicate revision ID"));
            }
        }
        if revisions.len() != ids.len() || ids.iter().any(|id| !revisions.contains_key(id)) {
            return Err(AgentError::new(
                "invalid",
                "Revision IDs must exactly match reordered IDs",
            ));
        }
    }
    Ok(ids
        .iter()
        .map(|id| Guard {
            kind,
            id: *id,
            expected_revision: revisions.remove(id),
        })
        .collect())
}

pub fn commit(
    conn: &mut Connection,
    kind: RecordKind,
    id: i64,
    expected_revision: Option<String>,
    action: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> Result<Commit, AgentError> {
    let (_, snapshots) = write(
        conn,
        &[Guard {
            kind,
            id,
            expected_revision,
        }],
        action,
    )?;
    Ok(Commit { snapshots })
}

pub fn child_write<T>(
    conn: &mut Connection,
    kind: RecordKind,
    id: i64,
    expected_revision: Option<String>,
    action: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<(T, Vec<ContentSnapshot>), AgentError> {
    let parent = task_id(conn, kind, id)?;
    write(
        conn,
        &[Guard {
            kind: RecordKind::Task,
            id: parent,
            expected_revision,
        }],
        |tx| {
            let actual: i64 = tx.query_row(
                &format!(
                    "SELECT task_id FROM {} WHERE id=?1 AND sync_status!='deleted'",
                    kind.table()
                ),
                [id],
                |r| r.get(0),
            )?;
            if actual != parent {
                return Err(rusqlite::Error::InvalidQuery);
            }
            action(tx)
        },
    )
}

pub fn reordered(
    conn: &mut Connection,
    kind: RecordKind,
    ids: &[i64],
    expected: Option<Vec<ExpectedRevision>>,
    action: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> Result<Commit, AgentError> {
    let guards = guards(kind, ids, expected)?;
    let (_, snapshots) = write(conn, &guards, action)?;
    Ok(Commit { snapshots })
}

pub fn trusted_writes_enabled(conn: &Connection) -> Result<bool, AgentError> {
    let computer = hostname::get()
        .map_err(|_| AgentError::new("settings", "Cannot identify this computer"))?
        .to_string_lossy()
        .to_string();
    match queries::get_setting(conn, &computer, TRUSTED_WRITES_KEY)?.as_deref() {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        _ => Err(AgentError::new(
            "settings",
            "Malformed trusted-write setting; editing blocked",
        )),
    }
}

pub fn snapshot(
    conn: &mut Connection,
    kind: RecordKind,
    id: Option<i64>,
    uuid: Option<&str>,
) -> Result<ContentSnapshot, AgentError> {
    let tx = conn.transaction()?;
    let id = match (id, uuid) {
        (Some(id), None) => id,
        (None, Some(uuid)) => {
            super::store::valid_uuid(uuid)?;
            // get_record also rejects an ambiguous UUID.
            get_record(
                &tx,
                &RecordRef {
                    kind,
                    uuid: uuid.into(),
                },
            )?;
            tx.query_row(
                &format!("SELECT id FROM {} WHERE uuid=?1", kind.table()),
                [uuid],
                |r| r.get(0),
            )?
        }
        _ => {
            return Err(AgentError::new(
                "invalid",
                "Provide exactly one local ID or UUID",
            ))
        }
    };
    let result = snapshot_in(&tx, kind, id, true)?;
    tx.commit()?;
    Ok(result)
}

fn model(conn: &Connection, kind: RecordKind, id: i64) -> Result<Value, AgentError> {
    let mut stmt = conn.prepare(&format!("SELECT * FROM {} WHERE id=?1", kind.table()))?;
    let names = stmt
        .column_names()
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    let value = stmt.query_row([id], |row| {
        let mut object = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            let value = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) if name == "is_pinned" || name == "is_checked" => {
                    Value::Bool(n != 0)
                }
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Text(s) if name == "created_at" || name == "updated_at" => {
                    serde_json::to_value(queries::parse_dt(&String::from_utf8_lossy(s)))
                        .map_err(|_| rusqlite::Error::InvalidQuery)?
                }
                ValueRef::Text(s) => Value::String(String::from_utf8_lossy(s).into_owned()),
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            object.insert(name.clone(), value);
        }
        Ok(Value::Object(object))
    })?;
    Ok(value)
}

fn snapshot_in(
    conn: &Connection,
    kind: RecordKind,
    id: i64,
    with_parent: bool,
) -> Result<ContentSnapshot, AgentError> {
    let model = model(conn, kind, id)?;
    let uuid = model["uuid"]
        .as_str()
        .ok_or_else(|| AgentError::new("invalid", "Missing UUID"))?;
    let record = get_record(
        conn,
        &RecordRef {
            kind,
            uuid: uuid.into(),
        },
    )?;
    let profile_id = conn.query_row(
        "SELECT profile_uuid FROM agent_local_profile WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let (checkboxes, links) = if kind == RecordKind::Task {
        (
            queries::list_task_checkboxes(conn, id)?
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()?,
            queries::list_task_links(conn, id)?
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()?,
        )
    } else {
        (vec![], vec![])
    };
    let task = if with_parent && matches!(kind, RecordKind::Checkbox | RecordKind::TaskLink) {
        Some(Box::new(snapshot_in(
            conn,
            RecordKind::Task,
            model["task_id"]
                .as_i64()
                .ok_or_else(|| AgentError::new("invalid", "Missing task ID"))?,
            false,
        )?))
    } else {
        None
    };
    Ok(ContentSnapshot {
        profile_id,
        record,
        model,
        checkboxes,
        links,
        task,
    })
}

/// Every child mutation guards its owning TASK aggregate, never a child-only
/// witness. Resolve the owner again within the write transaction at call sites.
pub fn task_id(conn: &Connection, kind: RecordKind, id: i64) -> Result<i64, AgentError> {
    if !matches!(kind, RecordKind::Checkbox | RecordKind::TaskLink) {
        return Err(AgentError::new("invalid", "Not a task child"));
    }
    Ok(conn.query_row(
        &format!(
            "SELECT task_id FROM {} WHERE id=?1 AND sync_status!='deleted'",
            kind.table()
        ),
        [id],
        |r| r.get(0),
    )?)
}

pub fn write<T, E: Into<AgentError>>(
    conn: &mut Connection,
    guards: &[Guard],
    action: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<(T, Vec<ContentSnapshot>), AgentError> {
    write_with_preflight(
        conn,
        guards,
        |source| {
            let path = source.path().filter(|p| !p.is_empty()).ok_or_else(|| {
                AgentError::new("backup", "Enabled writes require a persistent profile")
            })?;
            let directory = std::path::Path::new(path)
                .parent()
                .ok_or_else(|| AgentError::new("backup", "Missing profile directory"))?
                .join("agent-backups");
            backup::ensure_daily_backup(source, &directory).map(|_| ())
        },
        action,
    )
}

fn write_with_preflight<T, E: Into<AgentError>>(
    conn: &mut Connection,
    guards: &[Guard],
    ensure_backup: impl FnOnce(&Connection) -> Result<(), AgentError>,
    action: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<(T, Vec<ContentSnapshot>), AgentError> {
    let backed = trusted_writes_enabled(conn)?;
    if backed {
        ensure_backup(conn)?;
    }
    write_prepared(conn, guards, backed, action)
}

fn write_prepared<T, E: Into<AgentError>>(
    conn: &mut Connection,
    guards: &[Guard],
    backed: bool,
    action: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<(T, Vec<ContentSnapshot>), AgentError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let enabled = trusted_writes_enabled(&tx)?;
    if enabled && !backed {
        return Err(AgentError::new(
            "retry",
            "Trusted writes enabled during save; retry to create backup",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for guard in guards {
        if !seen.insert((guard.kind, guard.id)) {
            return Err(AgentError::new("invalid", "Duplicate write guard"));
        }
        let current = snapshot_in(&tx, guard.kind, guard.id, false)?;
        if guard.kind == RecordKind::Task {
            // A legacy/corrupt cross-task parent pointer is not in this task's
            // aggregate. Recursive checkbox deletion must not follow it.
            let foreign_children: i64 = tx.query_row(
                "SELECT count(*) FROM task_checkboxes child JOIN task_checkboxes parent ON parent.id=child.parent_id WHERE parent.task_id=?1 AND child.task_id!=?1 AND child.sync_status!='deleted'",
                [guard.id], |r| r.get(0),
            )?;
            if foreign_children != 0 { return Err(AgentError::new("conflict", "Task has a cross-task child relation; repair it before editing")); }
        }
        match guard.expected_revision.as_deref() {
            Some(revision) if revision != current.record.revision => {
                return Err(AgentError::new(
                    "conflict",
                    "Record changed since this editor opened",
                ))
            }
            // An old UI without an editor baseline must not undo an explicit
            // sync resolution, even when agent writes have been turned off.
            None if enabled || (matches!(guard.kind, RecordKind::Note | RecordKind::Snippet)
                && tx.query_row("SELECT EXISTS(SELECT 1 FROM sync_comparisons c JOIN sync_resolution_archives a ON a.comparison_id=c.id WHERE c.kind=?1 AND c.record_uuid=?2)",
                    rusqlite::params![guard.kind.table(),current.record.target.uuid],|r|r.get::<_,bool>(0))?) => {
                return Err(AgentError::new(
                    "conflict",
                    "This editor has no original revision; explicitly reload/rebase",
                ))
            }
            _ => {}
        }
    }
    let value = action(&tx).map_err(Into::into)?;
    let mut snapshots = Vec::new();
    for guard in guards {
        match snapshot_in(&tx, guard.kind, guard.id, false) {
            Ok(value) => snapshots.push(value),
            Err(e) if e.code == "deleted" => {
                // The same error also describes a tombstoned relation. Only
                // an actually tombstoned guarded root may omit its snapshot;
                // invalid category/status/parent writes must roll back.
                let root_deleted: bool = tx.query_row(
                    &format!("SELECT sync_status='deleted' FROM {} WHERE id=?1", guard.kind.table()),
                    [guard.id],
                    |row| row.get(0),
                )?;
                if !root_deleted {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    tx.commit()?;
    Ok((value, snapshots))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{apply_group, get_record, AccessPolicy, Mutation, RecordRef, WriteGroup};
    use crate::db::{init_test_db, queries};
    use serde_json::json;

    fn setting(conn: &Connection, value: &str) {
        let computer = hostname::get().unwrap().to_string_lossy().to_string();
        conn.execute("INSERT INTO app_settings(computer_id,setting_key,setting_value) VALUES(?1,?2,?3)
            ON CONFLICT(computer_id,setting_key) DO UPDATE SET setting_value=excluded.setting_value",
            [&computer,TRUSTED_WRITES_KEY,value]).unwrap();
    }

    #[test]
    fn interim_repair_generic_settings_cannot_toggle_trusted_writes() {
        let conn=init_test_db();
        let computer=hostname::get().unwrap().to_string_lossy().into_owned();
        assert!(queries::set_setting(&conn,&computer,TRUSTED_WRITES_KEY,"true").is_err());
        assert!(!trusted_writes_enabled(&conn).unwrap());
        setting(&conn,"true");
        assert!(queries::set_setting(&conn,&computer,TRUSTED_WRITES_KEY,"false").is_err());
        assert!(trusted_writes_enabled(&conn).unwrap());
    }

    #[test]
    fn resolution_old_editor_without_a_revision_cannot_overwrite_an_adopted_record() {
        let mut c=init_test_db();
        let s=queries::create_shortcut(&c,"retained","server","","[]","").unwrap();
        c.execute("INSERT INTO sync_comparisons(scope,kind,record_uuid,label,local_at,local_status) VALUES('fixture','shortcuts',?1,'old','today','saved')",[&s.uuid]).unwrap();
        c.execute("INSERT INTO sync_resolution_archives(comparison_id,saved_at,preimage) VALUES(?1,'today','{}')",[c.last_insert_rowid()]).unwrap();
        let id=s.id.unwrap();
        assert!(commit(&mut c,RecordKind::Snippet,id,None,|tx|queries::update_shortcut(tx,id,"old","unreviewed","","[]","")).is_err());
        let current=snapshot(&mut c,RecordKind::Snippet,Some(id),None).unwrap();
        assert_eq!(current.record.fields["value"],"server");
        assert!(commit(&mut c,RecordKind::Snippet,id,Some(current.record.revision),|tx|queries::update_shortcut(tx,id,"retained","edited","","[]","")).is_ok());
    }

    fn assert_deleted_metadata_selection_rolls_back(category: bool) {
        let mut conn = init_test_db();
        let task = queries::create_task(&conn, "Original", None, None).unwrap();
        let metadata_id = if category {
            let item = queries::create_task_category(&conn, "Stale category", "red").unwrap();
            queries::delete_task_category(&conn, item.id.unwrap()).unwrap();
            item.id.unwrap()
        } else {
            let item = queries::create_task_status(&conn, "Stale status", "red").unwrap();
            queries::delete_task_status(&conn, item.id.unwrap()).unwrap();
            item.id.unwrap()
        };
        let before = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        let result = commit(&mut conn, RecordKind::Task, task.id.unwrap(), Some(before.record.revision.clone()), |tx| {
            queries::update_task(tx, task.id.unwrap(), "Must roll back", category.then_some(metadata_id), (!category).then_some(metadata_id), false, None, None, "")
        });
        assert!(result.is_err(), "deleted relation was committed with an empty snapshot: {result:?}");
        assert_eq!(result.unwrap_err().code, "deleted");
        let after = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        assert_eq!(after.record, before.record);
        assert_eq!(after.model, before.model);
    }

    #[test]
    fn deleted_category_selection_rolls_back_instead_of_returning_empty_snapshot() {
        assert_deleted_metadata_selection_rolls_back(true);
    }

    #[test]
    fn deleted_status_selection_rolls_back_instead_of_returning_empty_snapshot() {
        assert_deleted_metadata_selection_rolls_back(false);
    }

    #[test]
    fn deleted_checkbox_parent_selection_rolls_back_instead_of_returning_empty_snapshot() {
        let mut conn = init_test_db();
        let task = queries::create_task(&conn, "Task", None, None).unwrap();
        let child = queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Child").unwrap();
        let parent = queries::create_task_checkbox(&conn, task.id.unwrap(), None, "Stale parent").unwrap();
        queries::delete_task_checkbox(&conn, parent.id.unwrap()).unwrap();
        let before = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        let result = commit(&mut conn, RecordKind::Task, task.id.unwrap(), Some(before.record.revision.clone()), |tx| {
            queries::reorder_task_checkboxes(tx, task.id.unwrap(), &[queries::CheckboxReorderEntry {id: child.id.unwrap(), parent_id: parent.id, sort_order: 0}])
        });
        assert!(result.is_err(), "deleted parent was committed with an empty snapshot: {result:?}");
        assert_eq!(result.unwrap_err().code, "deleted");
        let after = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        assert_eq!(after.record, before.record);
        assert_eq!(after.checkboxes, before.checkboxes);
    }

    #[test]
    fn intentionally_tombstoned_root_still_returns_success_without_live_snapshot() {
        let mut conn = init_test_db();
        let task = queries::create_task(&conn, "Task", None, None).unwrap();
        let before = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        let result = commit(&mut conn, RecordKind::Task, task.id.unwrap(), Some(before.record.revision), |tx| queries::delete_task(tx, task.id.unwrap())).unwrap();
        assert!(result.snapshots.is_empty());
        let status: String = conn.query_row("SELECT sync_status FROM tasks WHERE id=?1", [task.id.unwrap()], |r|r.get(0)).unwrap();
        assert_eq!(status, "deleted");
    }

    #[test]
    fn legacy_depth_three_checklist_remains_editable_and_outdentable_when_disabled() {
        let mut conn = init_test_db();
        assert!(!trusted_writes_enabled(&conn).unwrap());
        let task = queries::create_task(&conn, "Legacy task", None, None).unwrap();
        let nodes: Vec<_> = ["Root", "Depth 1", "Depth 2", "Depth 3"].into_iter()
            .map(|text| queries::create_task_checkbox(&conn, task.id.unwrap(), None, text).unwrap())
            .collect();
        let entries: Vec<_> = nodes.iter().enumerate().map(|(index, node)| queries::CheckboxReorderEntry {
            id: node.id.unwrap(), parent_id: index.checked_sub(1).and_then(|parent| nodes[parent].id), sort_order: 0,
        }).collect();
        // This is the established UI/native nesting path, not direct corrupt SQL.
        queries::reorder_task_checkboxes(&conn, task.id.unwrap(), &entries).unwrap();
        let opened = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        assert_eq!(opened.checkboxes.len(), 4);
        let saved = commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| {
            queries::update_task(tx, task.id.unwrap(), "Edited legacy task", None, None, false, None, None, "")
        }).unwrap();
        assert_eq!(saved.snapshots[0].model["title"], "Edited legacy task");
        let deepest = nodes[3].id.unwrap();
        let outdented = commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| {
            queries::reorder_task_checkboxes(tx, task.id.unwrap(), &[queries::CheckboxReorderEntry {id: deepest, parent_id: nodes[1].id, sort_order: 0}])
        }).unwrap();
        assert_eq!(outdented.snapshots[0].checkboxes.iter().find(|node| node["id"] == deepest).unwrap()["parent_id"], nodes[1].id.unwrap());
        let nested = commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| {
            queries::reorder_task_checkboxes(tx, task.id.unwrap(), &[queries::CheckboxReorderEntry {id: deepest, parent_id: nodes[2].id, sort_order: 0}])
        }).unwrap();
        assert_eq!(nested.snapshots[0].checkboxes.len(), 4);
        let deleted = commit(&mut conn, RecordKind::Task, task.id.unwrap(), None, |tx| queries::delete_task(tx, task.id.unwrap())).unwrap();
        assert!(deleted.snapshots.is_empty());
    }

    #[test]
    fn root_creation_returns_its_committed_pair_before_a_later_agent_edit() {
        let mut conn = init_test_db();
        let created = create(&mut conn, RecordKind::Task, |tx| queries::create_task(tx, "Created A", None, None), |model| model.id).unwrap();
        assert_eq!(created.snapshots.len(), 1);
        let baseline = &created.snapshots[0];
        assert_eq!(baseline.model["title"], "Created A");
        assert_eq!(baseline.model, serde_json::to_value(&created.model).unwrap());
        queries::update_task(&conn, created.model.id.unwrap(), "Later B", None, None, false, None, None, "").unwrap();
        assert_ne!(baseline.record.revision, get_record(&conn, &baseline.record.target).unwrap().revision);
        assert_eq!(baseline.record.fields["title"], "Created A");
    }

    #[test]
    fn pinned_reorders_work_inside_guarded_transaction() {
        let mut conn = init_test_db();
        let folder = queries::create_note_folder(&conn, "F", 0, None).unwrap();
        let note = queries::create_note(&conn, folder.id.unwrap(), "N", "").unwrap();
        queries::update_note(&conn, note.id.unwrap(), "N", "", true).unwrap();
        let snippet = queries::create_shortcut(&conn, "S", "", "", "[]", "").unwrap();
        queries::set_shortcut_pinned(&conn, snippet.id.unwrap(), true).unwrap();
        reordered(&mut conn, RecordKind::Note, &[note.id.unwrap()], None, |tx| queries::reorder_pinned_notes(tx, &[note.id.unwrap()])).unwrap();
        reordered(&mut conn, RecordKind::Snippet, &[snippet.id.unwrap()], None, |tx| queries::reorder_pinned_shortcuts(tx, &[snippet.id.unwrap()])).unwrap();
    }

    #[test]
    fn recursive_checkbox_delete_cannot_touch_another_tasks_unwitnessed_child() {
        let mut conn = init_test_db();
        let a = queries::create_task(&conn, "A", None, None).unwrap();
        let b = queries::create_task(&conn, "B", None, None).unwrap();
        let parent = queries::create_task_checkbox(&conn, a.id.unwrap(), None, "parent").unwrap();
        let foreign = queries::create_task_checkbox(&conn, b.id.unwrap(), parent.id, "foreign").unwrap();
        let baseline = snapshot(&mut conn, RecordKind::Task, a.id, None).unwrap();
        let result = child_write(&mut conn, RecordKind::Checkbox, parent.id.unwrap(), Some(baseline.record.revision), |tx| queries::delete_task_checkbox(tx, parent.id.unwrap()));
        assert!(result.is_err(), "deleted an unwitnessed foreign task child");
        let status: String = conn.query_row("SELECT sync_status FROM task_checkboxes WHERE id=?1", [foreign.id.unwrap()], |r| r.get(0)).unwrap();
        assert_ne!(status, "deleted");
    }

    #[test]
    fn native_enablement_is_strict_and_fail_closed() {
        let conn = init_test_db();
        assert!(!trusted_writes_enabled(&conn).unwrap());
        setting(&conn, "true");
        assert!(trusted_writes_enabled(&conn).unwrap());
        setting(&conn, "false");
        assert!(!trusted_writes_enabled(&conn).unwrap());
        for bad in ["", "1", "TRUE", " true ", "null"] {
            setting(&conn, bad);
            assert!(trusted_writes_enabled(&conn).is_err(), "accepted {bad}");
        }
        conn.execute_batch("DROP TABLE app_settings").unwrap();
        assert!(trusted_writes_enabled(&conn).is_err());
    }

    #[test]
    fn snapshot_model_matches_existing_ui_dto_and_profile_survives_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile.db");
        let mut conn = Connection::open(&path).unwrap();
        crate::db::run_migrations(&conn).unwrap();
        let folder = queries::create_note_folder(&conn, "F", 0, None).unwrap();
        let note = queries::create_note(&conn, folder.id.unwrap(), "Заметка", "📝").unwrap();
        let before = snapshot(&mut conn, RecordKind::Note, note.id, None).unwrap();
        assert_eq!(before.model, serde_json::to_value(&note).unwrap());
        drop(conn);
        let mut conn = Connection::open(&path).unwrap();
        crate::db::run_migrations(&conn).unwrap();
        let after = snapshot(&mut conn, RecordKind::Note, None, Some(&note.uuid)).unwrap();
        assert_eq!(before.profile_id, after.profile_id);
        assert_eq!(before.record, after.record);
    }

    #[test]
    fn stale_ui_save_cannot_overwrite_agent_and_snapshot_opens_current_pair() {
        let mut conn = init_test_db();
        let folder = queries::create_note_folder(&conn, "folder", 0, None).unwrap();
        let note = queries::create_note(&conn, folder.id.unwrap(), "Title", "A-list").unwrap();
        let target = RecordRef {
            kind: RecordKind::Note,
            uuid: note.uuid.clone(),
        };
        let baseline = get_record(&conn, &target).unwrap();
        apply_group(
            &mut conn,
            &AccessPolicy {
                enabled: true,
                credential_id: "test".into(),
                modules: vec!["notes".into()],
                note_folder_uuids: vec![folder.uuid],
            },
            &WriteGroup {
                request_id: uuid::Uuid::new_v4().to_string(),
                label: "test".into(),
                mutations: vec![Mutation {
                    target: target.clone(),
                    expected_revision: Some(baseline.revision.clone()),
                    create: false,
                    fields: json!({"content":"B-agent"}),
                }],
            },
        )
        .unwrap();
        let result = write(
            &mut conn,
            &[Guard {
                kind: RecordKind::Note,
                id: note.id.unwrap(),
                expected_revision: Some(baseline.revision),
            }],
            |tx| queries::update_note(tx, note.id.unwrap(), "Title", "A-editor", false),
        );
        assert!(result.is_err(), "stale UI save was accepted");
        let opened = snapshot(&mut conn, RecordKind::Note, note.id, None).unwrap();
        assert_eq!(opened.model["content"], "B-agent");
        assert_eq!(opened.record.fields["content"], "B-agent");
        assert_eq!(
            opened.record.revision,
            get_record(&conn, &target).unwrap().revision
        );
    }

    #[test]
    fn disabled_legacy_write_remains_available_but_enabled_missing_guard_is_rejected() {
        let mut conn = init_test_db();
        let task = queries::create_task(&conn, "A", None, None).unwrap();
        let guard = Guard {
            kind: RecordKind::Task,
            id: task.id.unwrap(),
            expected_revision: None,
        };
        write(&mut conn, &[guard.clone()], |tx| {
            queries::reorder_tasks(tx, &[task.id.unwrap()])
        })
        .unwrap();
        setting(&conn, "true");
        let result = write(&mut conn, &[guard], |tx| {
            queries::reorder_tasks(tx, &[task.id.unwrap()])
        });
        assert!(
            result.is_err(),
            "enabled write without baseline was accepted"
        );
    }

    #[test]
    fn failed_multi_write_rolls_back_all_changes() {
        let mut conn = init_test_db();
        let task = queries::create_task(&conn, "A", None, None).unwrap();
        let guard = Guard {
            kind: RecordKind::Task,
            id: task.id.unwrap(),
            expected_revision: None,
        };
        let result: Result<((), Vec<ContentSnapshot>), AgentError> =
            write(&mut conn, &[guard], |tx| {
                tx.execute(
                    "UPDATE tasks SET title='partial' WHERE id=?1",
                    [task.id.unwrap()],
                )?;
                Err(rusqlite::Error::InvalidQuery)
            });
        assert!(result.is_err());
        let title: String = conn
            .query_row(
                "SELECT title FROM tasks WHERE id=?1",
                [task.id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title, "A");
    }

    #[test]
    fn enabled_backup_failure_blocks_content_and_metadata_detach() {
        let mut conn = init_test_db();
        let category = queries::create_task_category(&conn, "Category", "red").unwrap();
        let task = queries::create_task(&conn, "Task", category.id, None).unwrap();
        setting(&conn, "true");
        let failure = |_: &Connection| Err(AgentError::new("backup", "Disk full"));
        let result = write_with_preflight(&mut conn, &[], failure, |tx| {
            queries::delete_task_category(tx, category.id.unwrap())
        });
        assert_eq!(result.unwrap_err().code, "backup");
        let category_id: Option<i64> = conn
            .query_row(
                "SELECT category_id FROM tasks WHERE id=?1",
                [task.id.unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(category_id, category.id);
    }

    #[test]
    fn metadata_detach_failure_rolls_back_metadata_tombstone() {
        let mut conn = init_test_db();
        let category = queries::create_task_category(&conn, "Category", "red").unwrap();
        queries::create_task(&conn, "Task", category.id, None).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_detach BEFORE UPDATE ON tasks BEGIN SELECT RAISE(ABORT,'no detach'); END;").unwrap();
        assert!(write(&mut conn, &[], |tx| queries::delete_task_category(tx, category.id.unwrap())).is_err());
        let status: String = conn.query_row("SELECT sync_status FROM task_categories WHERE id=?1", [category.id.unwrap()], |r| r.get(0)).unwrap();
        assert_ne!(status, "deleted");
    }

    #[test]
    fn disabled_to_enabled_between_phases_requires_backup_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile.db");
        let mut conn = Connection::open(&path).unwrap();
        crate::db::run_migrations(&conn).unwrap();
        let task = queries::create_task(&conn, "Original", None, None).unwrap();
        let base = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        assert!(!trusted_writes_enabled(&conn).unwrap());
        let other = Connection::open(&path).unwrap();
        setting(&other, "true");
        let result = write_prepared(
            &mut conn,
            &[Guard {
                kind: RecordKind::Task,
                id: task.id.unwrap(),
                expected_revision: Some(base.record.revision),
            }],
            false,
            |tx| queries::delete_task(tx, task.id.unwrap()),
        );
        assert_eq!(result.unwrap_err().code, "retry");
        assert_eq!(
            snapshot(&mut conn, RecordKind::Task, task.id, None)
                .unwrap()
                .model["title"],
            "Original"
        );
    }

    #[test]
    fn task_children_and_full_model_share_baseline_and_rapid_saves_advance_only_on_success() {
        let mut conn = init_test_db();
        let task = queries::create_task(&conn, "Parent", None, None).unwrap();
        let checkbox = queries::create_task_checkbox(&conn, task.id.unwrap(), None, "A").unwrap();
        let before = snapshot(&mut conn, RecordKind::Checkbox, checkbox.id, None).unwrap();
        let parent = before.task.unwrap();
        let (_, saved) = child_write(
            &mut conn,
            RecordKind::Checkbox,
            checkbox.id.unwrap(),
            Some(parent.record.revision.clone()),
            |tx| queries::update_task_checkbox(tx, checkbox.id.unwrap(), "B", true),
        )
        .unwrap();
        assert_eq!(saved[0].checkboxes[0]["text"], "B");
        assert_eq!(
            saved[0].record.fields["checkboxes"][0]["fields"]["text"],
            "B"
        );
        assert!(child_write(
            &mut conn,
            RecordKind::Checkbox,
            checkbox.id.unwrap(),
            Some(parent.record.revision.clone()),
            |tx| queries::update_task_checkbox(tx, checkbox.id.unwrap(), "stale", false)
        )
        .is_err());
        let (_, second) = child_write(
            &mut conn,
            RecordKind::Checkbox,
            checkbox.id.unwrap(),
            Some(saved[0].record.revision.clone()),
            |tx| queries::update_task_checkbox(tx, checkbox.id.unwrap(), "C", true),
        )
        .unwrap();
        assert_eq!(second[0].checkboxes[0]["text"], "C");
        assert!(commit(
            &mut conn,
            RecordKind::Task,
            task.id.unwrap(),
            Some(parent.record.revision),
            |tx| queries::delete_task(tx, task.id.unwrap())
        )
        .is_err());
    }

    #[test]
    fn exact_reorder_guards_and_sqlite_write_lock_prevent_partial_or_concurrent_changes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile.db");
        let mut conn = Connection::open(&path).unwrap();
        crate::db::run_migrations(&conn).unwrap();
        let task = queries::create_task(&conn, "Parent", None, None).unwrap();
        let before = snapshot(&mut conn, RecordKind::Task, task.id, None).unwrap();
        assert!(guards(RecordKind::Task, &[task.id.unwrap()], Some(vec![])).is_err());
        let revisions = vec![ExpectedRevision {
            id: task.id.unwrap(),
            revision: before.record.revision,
        }];
        reordered(
            &mut conn,
            RecordKind::Task,
            &[task.id.unwrap()],
            Some(revisions),
            |tx| {
                let other = Connection::open(&path).unwrap();
                other.busy_timeout(std::time::Duration::ZERO).unwrap();
                assert!(other
                    .execute("UPDATE tasks SET title='concurrent'", [])
                    .is_err());
                queries::reorder_tasks(tx, &[task.id.unwrap()])
            },
        )
        .unwrap();
        assert_eq!(
            snapshot(&mut conn, RecordKind::Task, task.id, None)
                .unwrap()
                .model["title"],
            "Parent"
        );
    }
}
