use super::*;
use rusqlite::{Connection, TransactionBehavior};

/// Production agent entry point. `resolve_policy` must capture only immutable
/// authenticated session identity, never a previously resolved AccessPolicy.
/// It reads current enablement, credential generation and scopes from each tx.
/// Prepare the bounded response before commit; packing failure rolls back the
/// content and history. The caller must dispatch any events after unlocking.
pub(super) fn apply_group_with_backup<T>(
    conn: &mut Connection,
    request: &WriteGroup,
    resolve_policy: impl Fn(&Connection) -> Result<AccessPolicy, AgentError>,
    prepare_result: impl FnOnce(WriteResult) -> Result<T, AgentError>,
) -> Result<T, AgentError> {
    apply_with_prewrite(
        conn,
        request,
        resolve_policy,
        backup::ensure_profile_backup,
        prepare_result,
    )
}

fn apply_with_prewrite<T>(
    conn: &mut Connection,
    request: &WriteGroup,
    resolve_policy: impl Fn(&Connection) -> Result<AccessPolicy, AgentError>,
    before_write: impl FnOnce(&Connection) -> Result<(), AgentError>,
    prepare_result: impl FnOnce(WriteResult) -> Result<T, AgentError>,
) -> Result<T, AgentError> {
    {
        let tx = conn.transaction()?;
        let policy = resolve_policy(&tx)?;
        let (_, cached) = history::preflight(&tx, &policy, request)?;
        if let Some(result) = cached {
            return prepare_result(result);
        }
        tx.commit()?;
    }
    before_write(conn)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let policy = resolve_policy(&tx)?;
    let result = history::apply_in_transaction(&tx, &policy, request)?;
    if !result.replayed {
        journal::ensure_inspectable(&tx, &result.operation_id)?;
    }
    let result = prepare_result(result)?;
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{queries, run_migrations};
    use rusqlite::params;
    use serde_json::json;

    fn flag(conn: &Connection, value: &str) {
        let host = hostname::get().unwrap();
        conn.execute(
            "INSERT INTO app_settings(computer_id,setting_key,setting_value) VALUES(?1,?2,?3)
             ON CONFLICT(computer_id,setting_key) DO UPDATE SET setting_value=excluded.setting_value",
            params![host.to_string_lossy(), ui::TRUSTED_WRITES_KEY, value],
        ).unwrap();
    }

    #[test]
    fn final_transaction_rechecks_canonical_authority_after_backup() {
        for change in ["flag", "malformed", "disable", "rotate", "scope", "profile"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("profile.db");
            let mut conn = Connection::open(&path).unwrap();
            run_migrations(&conn).unwrap();
            let folder = queries::create_note_folder(&conn, "folder", 0, None).unwrap();
            let note = queries::create_note(&conn, folder.id.unwrap(), "A", "original").unwrap();
            let target = RecordRef {
                kind: RecordKind::Note,
                uuid: note.uuid,
            };
            let request = WriteGroup {
                request_id: uuid::Uuid::new_v4().to_string(),
                label: "test".into(),
                mutations: vec![Mutation {
                    target: target.clone(),
                    expected_revision: Some(get_record(&conn, &target).unwrap().revision),
                    create: false,
                    fields: json!({"content":"forbidden change"}),
                }],
            };
            let modules = ["notes".into()];
            permissions::configure(&mut conn, true, &modules, &[folder.uuid]).unwrap();
            let key = permissions::test_rotate_write(&mut conn);
            let session = permissions::authenticate(&conn, &key).unwrap();
            let result = apply_with_prewrite(
                &mut conn,
                &request,
                |tx| permissions::resolve_write(tx, &session),
                |source| {
                    backup::ensure_profile_backup(source).unwrap();
                    let mut other = Connection::open(&path).unwrap();
                    match change {
                        "flag" => flag(&other, "false"),
                        "malformed" => flag(&other, "TRUE"),
                        "disable" => permissions::configure(&mut other, false, &modules, &[]).unwrap(),
                        "rotate" => { permissions::rotate(&mut other).unwrap(); }
                        "scope" => permissions::configure(&mut other, true, &modules, &[]).unwrap(),
                        "profile" => {
                            other.execute(
                                "UPDATE agent_local_profile SET profile_uuid=?1",
                                [uuid::Uuid::new_v4().to_string()],
                            ).unwrap();
                        }
                        _ => unreachable!(),
                    }
                    Ok(())
                },
                Ok,
            );
            assert!(result.is_err(), "accepted revoked {change}");
            assert_eq!(
                get_record(&conn, &target).unwrap().fields["content"],
                "original"
            );
            let count: i64 = conn
                .query_row("SELECT count(*) FROM agent_operations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }

    #[test]
    fn response_rejection_is_before_content_and_history_commit() {
        let root = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(root.path().join("profile.db")).unwrap();
        run_migrations(&conn).unwrap();
        permissions::configure(&mut conn, true, &["snippets".into()], &[]).unwrap();
        let key = permissions::test_rotate_write(&mut conn);
        let session = permissions::authenticate(&conn, &key).unwrap();
        let target = RecordRef { kind: RecordKind::Snippet, uuid: uuid::Uuid::new_v4().to_string() };
        let request = WriteGroup {
            request_id: uuid::Uuid::new_v4().to_string(),
            label: "test".into(),
            mutations: vec![Mutation {
                target: target.clone(),
                expected_revision: None,
                create: true,
                fields: json!({"name":"S","value":"new"}),
            }],
        };
        let resolve = |tx: &Connection| permissions::resolve_write(tx, &session);
        let failure = apply_group_with_backup(&mut conn, &request, resolve, |_: WriteResult| {
            Err::<(), _>(AgentError::new("result_too_large", "Test response rejection"))
        }).unwrap_err();
        assert_eq!(failure.code, "result_too_large");
        assert_eq!(get_record(&conn, &target).unwrap_err().code, "not_found");
        assert!(list_history(&conn, None, None).unwrap().entries.is_empty());
        assert!(!apply_group_with_backup(&mut conn, &request, resolve, Ok).unwrap().replayed);
    }

    #[test]
    fn permitted_replay_skips_failed_backup_but_new_write_is_blocked() {
        let mut conn = crate::db::init_test_db();
        let snippet = queries::create_shortcut(&conn, "S", "A", "", "[]", "").unwrap();
        let target = RecordRef {
            kind: RecordKind::Snippet,
            uuid: snippet.uuid,
        };
        let request = WriteGroup {
            request_id: uuid::Uuid::new_v4().to_string(),
            label: "test".into(),
            mutations: vec![Mutation {
                target: target.clone(),
                expected_revision: Some(get_record(&conn, &target).unwrap().revision),
                create: false,
                fields: json!({"value":"B"}),
            }],
        };
        let policy = AccessPolicy {
            enabled: true,
            credential_id: "test".into(),
            modules: vec!["snippets".into()],
            note_folder_uuids: vec![],
        };
        let fail = |_: &Connection| Err(AgentError::new("backup", "disk full"));
        assert!(apply_with_prewrite(&mut conn, &request, |_| Ok(policy.clone()), fail, Ok).is_err());
        assert_eq!(get_record(&conn, &target).unwrap().fields["value"], "A");
        apply_group(&mut conn, &policy, &request).unwrap();
        assert!(
            apply_with_prewrite(&mut conn, &request, |_| Ok(policy.clone()), fail, Ok)
                .unwrap()
                .replayed
        );
        let revoked = AccessPolicy {
            enabled: false,
            ..policy
        };
        assert!(apply_with_prewrite(&mut conn, &request, |_| Ok(revoked.clone()), fail, Ok).is_err());
    }
}
