use super::*;
use rusqlite::{Connection, TransactionBehavior};

/// Production agent entry point. `resolve_policy` must capture only immutable
/// authenticated session identity, never a previously resolved AccessPolicy.
/// It reads current enablement, credential generation and scopes from each tx.
pub fn apply_group_with_backup(
    conn: &mut Connection,
    request: &WriteGroup,
    directory: &std::path::Path,
    resolve_policy: impl Fn(&Connection) -> Result<AccessPolicy, AgentError>,
) -> Result<WriteResult, AgentError> {
    apply_with_prewrite(conn, request, resolve_policy, |source| {
        backup::ensure_daily_backup(source, directory).map(|_| ())
    })
}

fn apply_with_prewrite(
    conn: &mut Connection,
    request: &WriteGroup,
    resolve_policy: impl Fn(&Connection) -> Result<AccessPolicy, AgentError>,
    before_write: impl FnOnce(&Connection) -> Result<(), AgentError>,
) -> Result<WriteResult, AgentError> {
    {
        let tx = conn.transaction()?;
        let policy = resolve_policy(&tx)?;
        let (_, cached) = history::preflight(&tx, &policy, request)?;
        if let Some(result) = cached {
            return Ok(result);
        }
        tx.commit()?;
    }
    before_write(conn)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let policy = resolve_policy(&tx)?;
    let result = history::apply_in_transaction(&tx, &policy, request)?;
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{queries, run_migrations};
    use serde_json::json;

    fn resolver(conn: &Connection) -> Result<AccessPolicy, AgentError> {
        let value: String = conn.query_row("SELECT setting_value FROM app_settings WHERE computer_id='test' AND setting_key='authority'", [], |r| r.get(0))?;
        let v: serde_json::Value = serde_json::from_str(&value)?;
        // The authenticated session captured generation '1'; rotation must deny it.
        if v["generation"] != "1" {
            return Err(AgentError::new("forbidden", "Credential revoked"));
        }
        Ok(AccessPolicy {
            enabled: v["enabled"] == true,
            credential_id: "credential1".into(),
            modules: vec!["notes".into()],
            note_folder_uuids: serde_json::from_value(v["folders"].clone())?,
        })
    }

    #[test]
    fn final_transaction_rechecks_disable_rotation_and_scope_from_second_connection() {
        for change in ["disable", "rotate", "scope"] {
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
            let initial = json!({"enabled":true,"generation":"1","folders":[folder.uuid]});
            queries::set_setting(&conn, "test", "authority", &initial.to_string()).unwrap();
            let result = apply_with_prewrite(&mut conn, &request, resolver, |_| {
                let other = Connection::open(&path).unwrap();
                let mut changed = initial.clone();
                match change {
                    "disable" => changed["enabled"] = json!(false),
                    "rotate" => changed["generation"] = json!("2"),
                    _ => changed["folders"] = json!([]),
                }
                queries::set_setting(&other, "test", "authority", &changed.to_string()).unwrap();
                Ok(())
            });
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
        assert!(apply_with_prewrite(&mut conn, &request, |_| Ok(policy.clone()), fail).is_err());
        assert_eq!(get_record(&conn, &target).unwrap().fields["value"], "A");
        apply_group(&mut conn, &policy, &request).unwrap();
        assert!(
            apply_with_prewrite(&mut conn, &request, |_| Ok(policy.clone()), fail)
                .unwrap()
                .replayed
        );
        let revoked = AccessPolicy {
            enabled: false,
            ..policy
        };
        assert!(apply_with_prewrite(&mut conn, &request, |_| Ok(revoked.clone()), fail).is_err());
    }
}
