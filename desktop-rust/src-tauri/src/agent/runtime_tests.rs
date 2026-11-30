use super::{
    ipc::Endpoint,
    runtime::{Runtime, SettingsInput},
};
use crate::db::{init_test_db, DbState};
use std::os::unix::fs::MetadataExt;
use std::{os::unix::net::UnixListener as StdListener, sync::Arc, time::Duration};
use tokio::net::UnixStream;

fn config(enabled: bool) -> SettingsInput {
    SettingsInput {
        enabled,
        modules: vec!["snippets".into()],
        note_folder_uuids: vec![],
    }
}

#[tokio::test]
async fn interim_repair_secondary_instance_cannot_change_primary_access() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap().join("mcp");
    let db = Arc::new(DbState::new(init_test_db()));
    let primary = Runtime::new(db.clone(), Some(dir.clone()));
    let second = Runtime::new(db, Some(dir));
    primary.configure(config(true)).await.unwrap();
    let issued = primary.rotate().await.unwrap();
    assert!(issued.status.endpoint.is_some());
    assert!(second.rotate().await.is_err());
    assert!(second.configure(config(false)).await.is_err());
    let status = primary.status().await.unwrap();
    assert!(status.enabled && status.has_credential && status.endpoint.is_some());
    primary.stop().await;
    assert!(!second.configure(config(false)).await.unwrap().enabled);
}

#[tokio::test]
async fn mcp_runtime_default_requires_issue_and_runs_on_restart() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap().join("mcp");
    let db = Arc::new(DbState::new(init_test_db()));
    let runtime = Runtime::new(db.clone(), Some(dir.clone()));
    let status = runtime.reconcile().await.unwrap();
    assert!(!status.enabled && !status.has_credential && status.endpoint.is_none());
    assert!(!dir.exists());
    assert!(runtime.rotate().await.is_err());
    let status = runtime.configure(config(true)).await.unwrap();
    assert!(status.enabled && !status.has_credential && status.endpoint.is_none());
    let issued = runtime.rotate().await.unwrap();
    assert_eq!(issued.token.len(), 64);
    assert!(issued.status.has_credential && issued.status.endpoint.is_some());
    assert!(UnixStream::connect(dir.join("mcp.sock")).await.is_ok());
    assert!(!serde_json::to_string(&runtime.status().await.unwrap())
        .unwrap()
        .contains(&issued.token));
    runtime.stop().await;
    assert!(UnixStream::connect(dir.join("mcp.sock")).await.is_err());

    let restarted = Runtime::new(db, Some(dir.clone()));
    let status = restarted.reconcile().await.unwrap();
    assert!(status.has_credential && status.endpoint.is_some());
    let status = restarted.configure(config(false)).await.unwrap();
    assert!(!status.enabled && !status.has_credential && status.endpoint.is_none());
    assert!(UnixStream::connect(dir.join("mcp.sock")).await.is_err());
    assert!(restarted
        .configure(config(true))
        .await
        .unwrap()
        .endpoint
        .is_none());
}

#[tokio::test]
async fn settings_revoke_keeps_scopes_but_rejects_the_previous_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap().join("mcp");
    let db = Arc::new(DbState::new(init_test_db()));
    let runtime = Runtime::new(db.clone(), Some(dir.clone()));
    runtime.configure(config(true)).await.unwrap();
    let first = runtime.rotate().await.unwrap();
    let revoked = runtime.revoke().await.unwrap();
    assert!(revoked.enabled && !revoked.has_credential && revoked.endpoint.is_none());
    assert_eq!(revoked.modules, vec!["snippets"]);
    assert!(UnixStream::connect(dir.join("mcp.sock")).await.is_err());
    let second = runtime.rotate().await.unwrap();
    let conn = db.lock_recover();
    assert!(super::permissions::authenticate(&conn, &first.token).is_err());
    assert!(super::permissions::authenticate(&conn, &second.token).is_ok());
}

#[tokio::test]
async fn settings_only_save_currently_selectable_folders_and_do_not_lose_saved_rows_at_cap() {
    use crate::db::queries::create_note_folder;

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap().join("mcp");
    let db = Arc::new(DbState::new(init_test_db()));
    let last = create_note_folder(&db.lock_recover(), "Работа 🦀", 999, None).unwrap();
    let runtime = Runtime::new(db.clone(), Some(dir));
    let save = |folder| SettingsInput {
        enabled: true,
        modules: vec!["notes".into()],
        note_folder_uuids: vec![folder],
    };
    runtime.configure(save(last.uuid.clone())).await.unwrap();
    let mut extra = String::new();
    {
        let conn = db.lock_recover();
        for n in 0..512 {
            extra = create_note_folder(&conn, &format!("folder {n}"), n, None).unwrap().uuid;
        }
    }
    let view = runtime.view("test").await.unwrap();
    assert!(view.folders_truncated);
    assert_eq!(view.folders.len(), 512);
    assert_eq!(view.folders[0].uuid, last.uuid);
    assert!(!view.folders.iter().any(|row| row.uuid == extra));
    assert!(runtime.configure(save(extra)).await.is_err());
    db.lock_recover()
        .execute("UPDATE note_folders SET sync_status='deleted' WHERE id=?1", [last.id])
        .unwrap();
    assert!(!runtime.view("test").await.unwrap().folders.iter().any(|row| row.uuid == last.uuid));
    assert!(runtime.configure(save(last.uuid.clone())).await.is_err());
    let disabled = runtime
        .configure(SettingsInput { enabled: false, ..save(last.uuid.clone()) })
        .await
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.note_folder_uuids, vec![last.uuid]);
}

#[tokio::test]
async fn mcp_runtime_recovers_stale_socket_but_never_displaces_live_or_non_socket_paths() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap().join("mcp");
    super::private_fs::private_directory(&dir).unwrap();
    let path = dir.join("mcp.sock");
    let db = Arc::new(DbState::new(init_test_db()));
    let live = StdListener::bind(&path).unwrap();
    assert!(Endpoint::unix(&dir, db.clone()).is_err());
    let client = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(&path))
        .await
        .unwrap()
        .unwrap();
    drop(client);
    drop(live);
    assert!(
        Endpoint::unix(&dir, db.clone()).is_err(),
        "an unrelated stale path is not ours"
    );
    assert!(path.exists());
    // Simulate the app-managed lease and socket left by an unclean exit.
    let m = std::fs::symlink_metadata(&path).unwrap();
    std::fs::write(
        dir.join("endpoint.lock"),
        format!(
            "KH-MCP-1 {} {} {} {}\n",
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec()
        ),
    )
    .unwrap();
    let endpoint = Endpoint::unix(&dir, db.clone()).unwrap();
    assert!(Endpoint::unix(&dir, db.clone()).is_err());
    endpoint.shutdown().await;
    std::fs::write(&path, b"not a socket").unwrap();
    assert!(Endpoint::unix(&dir, db).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"not a socket");
}

#[tokio::test]
async fn mcp_runtime_does_not_move_unregistered_bound_but_not_listening_socket() {
    use socket2::{Domain, SockAddr, Socket, Type};
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap().join("mcp");
    super::private_fs::private_directory(&dir).unwrap();
    let path = dir.join("mcp.sock");
    let other = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    other.bind(&SockAddr::unix(&path).unwrap()).unwrap();
    let inode = std::fs::symlink_metadata(&path).unwrap().ino();
    let db = Arc::new(DbState::new(init_test_db()));
    assert!(Endpoint::unix(&dir, db).is_err());
    assert_eq!(std::fs::symlink_metadata(&path).unwrap().ino(), inode);
}
