use super::{open_database, reserve_webview_directory, Session};
use crate::{
    agent::{
        ipc_tests::{challenge, reply, send},
        permissions, private_fs, runtime::SettingsInput, RecordKind, RecordRef,
    },
    db::queries,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use uuid::Uuid;

const ID: Uuid = Uuid::from_u128(1);
const SECOND: Uuid = Uuid::from_u128(2);
const DIRECTORY: &str = "com.keyboard-helper.qa.00000000-0000-0000-0000-000000000001";

fn temp_parent() -> (tempfile::TempDir, PathBuf) {
    // UNIX socket addresses must also fit when TMPDIR is a long CI path.
    #[cfg(unix)]
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(windows)]
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    (temp, parent)
}

#[test]
fn refuses_existing_or_linked_roots() {
    let (_temp, parent) = temp_parent();
    let path = parent.join(DIRECTORY);
    fs::create_dir(&path).unwrap();
    let file = path.join("qa.sqlite3");
    fs::write(&file, b"not ours").unwrap();

    // An ordinary opener and a retry/reuse path both violate this contract.
    let result = Session::new_for_test(&parent, ID);
    assert_eq!(result.err(), Some("Could not create a fresh QA profile"));
    assert_eq!(fs::read(&file).unwrap(), b"not ours");
    assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
    fs::create_dir(parent.join(format!("com.keyboard-helper.qa.{SECOND}"))).unwrap();
    assert_eq!(
        Session::new_for_test(&parent, SECOND).err(),
        Some("Could not create a fresh QA profile")
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let nested = parent.join("real");
        fs::create_dir(&nested).unwrap();
        symlink(&path, nested.join(DIRECTORY)).unwrap();
        assert!(Session::new_for_test(&nested, ID).is_err());
        let alias = parent.join("alias");
        symlink(&nested, &alias).unwrap();
        assert!(Session::new_for_test(&alias, SECOND).is_err());
        assert!(!nested.join(format!("com.keyboard-helper.qa.{SECOND}")).exists());
        assert_eq!(fs::read(&file).unwrap(), b"not ours");
        assert!(!path.join("qa.sqlite3-wal").exists());
    }
}

#[test]
fn refuses_sidecars_before_open() {
    let (_temp, parent) = temp_parent();
    for (index, leaf) in ["qa.sqlite3-wal", "qa.sqlite3-shm", "qa.sqlite3-journal"].into_iter().enumerate() {
        let fresh = parent.join(index.to_string());
        let _dir = private_fs::open_private_directory(&fresh).unwrap();
        let foreign = fresh.join(leaf);
        fs::write(&foreign, b"untouched sidecar").unwrap();
        assert_eq!(open_database(&fresh).err(), Some("Unexpected QA SQLite sidecar"));
        assert_eq!(fs::read(&foreign).unwrap(), b"untouched sidecar");
        assert!(!fresh.join("qa.sqlite3").exists());
    }
}

#[test]
fn refuses_aliased_database_before_open() {
    let (_temp, parent) = temp_parent();
    let fresh = parent.join("fresh");
    let _dir = private_fs::open_private_directory(&fresh).unwrap();
    let foreign = parent.join("foreign");
    fs::write(&foreign, b"database left untouched").unwrap();
    fs::hard_link(&foreign, fresh.join("qa.sqlite3")).unwrap();
    assert_eq!(open_database(&fresh).err(), Some("Could not reserve the QA database"));
    assert_eq!(fs::read(&foreign).unwrap(), b"database left untouched");
    assert_eq!(fs::read_dir(&fresh).unwrap().count(), 1);
}

#[test]
fn refuses_occupied_webview_directory_without_touching_its_contents() {
    let (_temp, parent) = temp_parent();
    let root = parent.join("fixture");
    let _root = private_fs::create_qa_directory(&root).unwrap();
    let webview = root.join("webview");
    let _existing = private_fs::create_qa_directory(&webview).unwrap();
    let sentinel = webview.join("sentinel");
    fs::write(&sentinel, b"existing browser data").unwrap();

    assert_eq!(reserve_webview_directory(&root).err(), Some("Could not create a fresh QA WebView directory"));
    assert_eq!(fs::read(&sentinel).unwrap(), b"existing browser data");
    assert_eq!(fs::read_dir(&webview).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn refuses_linked_webview_directory_without_touching_the_target() {
    let (_temp, parent) = temp_parent();
    let root = parent.join("fixture");
    let _root = private_fs::create_qa_directory(&root).unwrap();
    let foreign = parent.join("foreign");
    fs::create_dir(&foreign).unwrap();
    let sentinel = foreign.join("sentinel");
    fs::write(&sentinel, b"unrelated browser data").unwrap();
    let link = root.join("webview");
    std::os::unix::fs::symlink(&foreign, &link).unwrap();

    assert_eq!(reserve_webview_directory(&root).err(), Some("Could not create a fresh QA WebView directory"));
    assert_eq!(fs::read_link(&link).unwrap(), foreign);
    assert_eq!(fs::read(&sentinel).unwrap(), b"unrelated browser data");
    assert_eq!(fs::read_dir(&foreign).unwrap().count(), 1);
}

#[test]
fn independent_sessions() {
    let (_temp, parent) = temp_parent();
    let first = Session::new_for_test(&parent, ID).unwrap();
    let second = Session::new_for_test(&parent, SECOND).unwrap();
    assert_eq!(first.identifier(), DIRECTORY);
    assert!(first.root() == parent.join(DIRECTORY));
    assert!(first.ipc_dir() == first.root().join("agent-ipc"));
    assert!(first.root() != second.root());
    assert!(first.snapshot().unwrap().marker != second.snapshot().unwrap().marker);
    for session in [&first, &second] {
        let webview = session.root().join("webview");
        assert!(webview.is_dir(), "the session must reserve its browser directory before startup");
        assert_eq!(session.webview_dir(), webview.as_path());
        assert!(fs::read_dir(webview).unwrap().next().is_none());
    }
    let (a, b) = (first.db.lock_recover(), second.db.lock_recover());
    let profile = |conn: &Connection| conn.query_row(
        "SELECT profile_uuid FROM agent_local_profile", [], |row| row.get::<_, String>(0),
    ).unwrap();
    let (a_id, b_id) = (profile(&a), profile(&b));
    assert!(Uuid::parse_str(&a_id).unwrap() != Uuid::parse_str(&b_id).unwrap());
    let records = |conn: &Connection| {
        conn.prepare("SELECT uuid FROM notes UNION SELECT uuid FROM shortcuts UNION SELECT uuid FROM tasks UNION SELECT uuid FROM note_folders")
            .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
            .collect::<Result<std::collections::BTreeSet<_>, _>>().unwrap()
    };
    let (a_records, b_records) = (records(&a), records(&b));
    assert_eq!((a_records.len(), b_records.len()), (6, 6));
    assert!(a_records.is_disjoint(&b_records));
    for conn in [&*a, &*b] {
        let config = permissions::settings(conn).unwrap();
        assert!(!config.enabled && !config.has_credential && !config.trusted_write);
        assert!(config.modules.is_empty() && config.folders.is_empty());
        for table in ["agent_operations", "agent_owner_bindings", "agent_backups", "sync_cursor_context"] {
            let count: i64 = conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(count, 0);
        }
        let configured: i64 = conn.query_row(
            "SELECT count(*) FROM app_settings WHERE setting_key LIKE 'sync_%' AND setting_key != 'tasks_sync_backfill_v1'",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(configured, 0);
        let folders: (String, String) = conn.query_row(
            "SELECT p.name, c.name FROM note_folders c JOIN note_folders p ON c.parent_id=p.id",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(folders, ("QA · Заметки".into(), "QA · Закрытая".into()));
        let host = hostname::get().unwrap();
        assert_eq!(queries::get_setting(conn, &host.to_string_lossy(), "ui_language").unwrap().as_deref(), Some("ru"));
    }
}

#[test]
fn snapshot_only_reads_seeded_rows_and_caps_multibyte_text() {
    let (_temp, parent) = temp_parent();
    let session = Session::new_for_test(&parent, ID).unwrap();
    {
        let conn = session.db.lock_recover();
        let folder = conn.query_row("SELECT id FROM note_folders WHERE parent_id IS NULL", [], |r| r.get(0)).unwrap();
        let title = "Я".repeat(99) + "🧪Ж";
        let body = "ё".repeat(299) + "🧪Ж";
        conn.execute("UPDATE notes SET title=?1, content=?2 WHERE folder_id=?3",
            rusqlite::params![title, body, folder]).unwrap();
        queries::create_note(&conn, folder, "non-fixture row", "must not appear").unwrap();
    }
    let value = serde_json::to_value(session.snapshot().unwrap()).unwrap();
    assert_eq!(value.as_object().unwrap().len(), 2);
    let samples = value["samples"].as_array().unwrap();
    assert_eq!(samples.len(), 4);
    assert_eq!(samples.iter().filter(|s| s["kind"] == "note").count(), 2);
    assert_eq!(samples.iter().filter(|s| s["kind"] == "snippet").count(), 1);
    assert_eq!(samples.iter().filter(|s| s["kind"] == "task").count(), 1);
    let clipped = samples.iter().find(|row| row["truncated"] == true).unwrap();
    assert_eq!(clipped.as_object().unwrap().len(), 4);
    assert_eq!(clipped["title"], "Я".repeat(99) + "🧪");
    assert_eq!(clipped["text"], "ё".repeat(299) + "🧪");
    assert!(!value.to_string().contains("non-fixture row"));
}

#[cfg(windows)]
#[test]
fn windows_session_pins_private_directory_and_database() {
    let (_temp, outer) = temp_parent();
    let parent = outer.join("qa-parent");
    fs::create_dir(&parent).unwrap();
    // Test the ordinary drive form here; the other tests pass the Windows
    // verbatim drive path returned by canonicalize().
    let plain = Path::new(parent.to_str().unwrap().strip_prefix(r"\\?\").unwrap());
    let session = Session::new_for_test(plain, ID).unwrap();
    let db = session.root().join("qa.sqlite3");
    let webview = session.root().join("webview");
    // The existing openers verify live handles for owner/SYSTEM-only ACLs.
    assert!(fs::symlink_metadata(&webview).unwrap().file_type().is_dir());
    private_fs::open_private_directory(&webview).unwrap();
    private_fs::open_private_directory(session.root()).unwrap();
    private_fs::open_backup_file(&db, 1).unwrap();
    assert!(fs::rename(&db, session.root().join("renamed.sqlite3")).is_err());
    assert!(fs::rename(&webview, session.root().join("renamed-webview")).is_err());
    assert!(fs::rename(session.root(), parent.join("renamed")).is_err());
    assert!(fs::rename(&parent, outer.join("renamed-parent")).is_err());
    drop(session);
    fs::rename(&db, parent.join(DIRECTORY).join("renamed.sqlite3")).unwrap();
    fs::rename(&webview, parent.join(DIRECTORY).join("renamed-webview")).unwrap();
    fs::rename(parent.join(DIRECTORY), parent.join("renamed")).unwrap();
    fs::rename(&parent, outer.join("renamed-parent")).unwrap();
}

#[cfg(unix)]
#[test]
fn unix_session_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_temp, parent) = temp_parent();
    let session = Session::new_for_test(&parent, ID).unwrap();
    assert_eq!(fs::metadata(session.root()).unwrap().permissions().mode() & 0o777, 0o700);
    let webview = fs::symlink_metadata(session.root().join("webview")).unwrap();
    assert!(webview.file_type().is_dir());
    assert_eq!(webview.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(session.root().join("qa.sqlite3")).unwrap().permissions().mode() & 0o777, 0o600);
}

async fn connect(address: &str) -> std::io::Result<impl AsyncRead + AsyncWrite + Unpin> {
    #[cfg(unix)]
    return tokio::net::UnixStream::connect(address).await;
    #[cfg(windows)]
    return tokio::net::windows::named_pipe::ClientOptions::new().open(address);
}

async fn authenticate(io: &mut (impl AsyncRead + AsyncWrite + Unpin), token: &str) {
    let response = challenge(io, token, &[15; 32]).await;
    send(io, &response).await;
    assert!(reply(io).await.is_none());
}

async fn rpc(io: &mut (impl AsyncRead + AsyncWrite + Unpin), method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    send(io, &serde_json::to_vec(&request).unwrap()).await;
    let reply = reply(io).await.unwrap();
    assert!(reply.get("error").is_none(), "unexpected RPC error");
    assert_eq!(reply["id"], 1);
    reply["result"].clone()
}

async fn initialize(io: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
    let init = rpc(io, "initialize", json!({
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"portable-qa","version":"1"}
    })).await;
    assert_eq!(init["protocolVersion"], "2025-11-25");
    send(io, br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
    assert!(reply(io).await.is_none());
}

fn note(conn: &Connection, folder: &str) -> (String, RecordRef) {
    conn.query_row(
        "SELECT f.uuid,n.uuid FROM note_folders f JOIN notes n ON n.folder_id=f.id WHERE f.name=?1",
        [folder],
        |r| Ok((r.get(0)?, RecordRef { kind: RecordKind::Note, uuid: r.get(1)? })),
    ).unwrap()
}

#[tokio::test]
async fn qa_profile_real_write_recovery() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let (_temp, parent) = temp_parent();
        let first = Session::new_for_test(&parent, ID).unwrap();
        let baseline = serde_json::to_value(first.snapshot().unwrap()).unwrap();
        let (folder, visible, hidden) = {
            let conn = first.db.lock_recover();
            let (folder, visible) = note(&conn, "QA · Заметки");
            let (_, hidden) = note(&conn, "QA · Закрытая");
            (folder, visible, hidden)
        };
        let runtime = first.runtime();
        assert!(runtime.reconcile().await.unwrap().endpoint.is_none());
        let settings = || SettingsInput {
            enabled: true, modules: vec!["notes".into()], note_folder_uuids: vec![folder.clone()],
        };
        runtime.configure(settings()).await.unwrap();
        let read = runtime.rotate().await.unwrap();
        let address = read.status.endpoint.unwrap();
        let mut io = connect(&address).await.unwrap();
        authenticate(&mut io, &read.token).await;
        initialize(&mut io).await;
        let got = rpc(&mut io, "tools/call", json!({"name":"get_record","arguments":visible})).await;
        let before = got["structuredContent"]["fields"]["content"].as_str().unwrap();
        assert!(baseline["samples"].as_array().unwrap().iter().any(|r| r["text"] == before));
        let denied = rpc(&mut io, "tools/call", json!({"name":"get_record","arguments":hidden})).await;
        assert_eq!(denied["isError"], true);
        assert!(denied["structuredContent"]["fields"].is_null());
        drop(io);

        runtime.begin_write_review();
        let host = hostname::get().unwrap();
        let view = runtime.view(&host.to_string_lossy()).await.unwrap();
        assert_eq!(view.language, "ru");
        let grant = runtime.rotate_write(&view.status.write_review.unwrap(), settings()).await.unwrap();
        assert!(grant.status.trusted_writes_enabled);
        assert!(grant.status.endpoint.as_deref() == Some(address.as_str()));
        let mut idle = connect(&address).await.unwrap();
        authenticate(&mut idle, &grant.token).await;
        initialize(&mut idle).await;
        let edit = "Изменено в QA 🧪";
        let result = rpc(&mut idle, "tools/call", json!({
            "name":"apply_changes","arguments":{
                "request_id":Uuid::new_v4(),"label":"QA",
                "mutations":[{"target":visible,"create":false,
                    "expected_revision":got["structuredContent"]["revision"],"fields":{"content":edit}}]
            }
        })).await;
        let operation = result["structuredContent"]["operation_id"].as_str().unwrap();
        assert!(first.snapshot().unwrap().samples.iter().any(|r| r.text == edit));
        {
            let conn = first.db.lock_recover();
            let (dir, filename): (String, String) =
                conn.query_row("SELECT directory,filename FROM agent_backups", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert!(Path::new(&dir) == first.root().join("agent-backups"));
            let backup = Connection::open_with_flags(Path::new(&dir).join(filename), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(crate::agent::get_record(&backup, &visible).unwrap().fields["content"], before);
            assert!(crate::agent::list_history(&backup, None, None).unwrap().entries.is_empty());
        }
        runtime.undo(operation.into(), Some(visible)).await.unwrap();
        assert_eq!(serde_json::to_value(first.snapshot().unwrap()).unwrap(), baseline);
        {
            let conn = first.db.lock_recover();
            assert_eq!(crate::agent::list_history(&conn, None, None).unwrap().entries.len(), 2);
        }
        runtime.stop().await;
        let closed = idle.read(&mut [0]).await;
        assert!(matches!(closed, Ok(0)) || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe));
        assert!(connect(&address).await.is_err());

        let second = Session::new_for_test(&parent, SECOND).unwrap();
        let fresh = second.runtime();
        assert!(fresh.reconcile().await.unwrap().endpoint.is_none());
        assert!(permissions::authenticate(&second.db.lock_recover(), &grant.token).is_err());
        fresh.stop().await;
    }).await.expect("isolated QA recovery timed out");
}
