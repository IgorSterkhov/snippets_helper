use super::{ipc::Endpoint, permissions};
use crate::db::{init_test_db, DbState};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{sync::Arc, time::Duration};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

#[cfg(unix)]
#[path = "ipc_pressure_tests.rs"]
mod pressure;

pub(super) async fn send(io: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) {
    io.write_u32(bytes.len() as u32).await.unwrap();
    io.write_all(bytes).await.unwrap();
}

pub(super) async fn reply(io: &mut (impl AsyncRead + Unpin)) -> Option<Value> {
    let bytes = bytes_reply(io).await;
    if bytes.is_empty() {
        None
    } else {
        Some(serde_json::from_slice(&bytes).unwrap())
    }
}

async fn bytes_reply(io: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let len = io.read_u32().await.unwrap() as usize;
    assert!(len <= 1024 * 1024);
    let mut bytes = vec![0u8; len];
    io.read_exact(&mut bytes).await.unwrap();
    bytes
}

fn proof(token: &str, role: &[u8], client: &[u8], server: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    let mut mac = Hmac::<Sha256>::new_from_slice(&Sha256::digest(token.as_bytes())).unwrap();
    mac.update(b"keyboard-helper-mcp-ipc-v1\0");
    mac.update(role);
    mac.update(client);
    mac.update(server);
    mac.finalize().into_bytes().to_vec()
}

pub(super) async fn challenge(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    token: &str,
    client: &[u8; 32],
) -> Vec<u8> {
    send(stream, client).await;
    let response = bytes_reply(stream).await;
    assert_eq!(response.len(), 64);
    let (nonce, server_proof) = response.split_at(32);
    assert!(
        server_proof == proof(token, b"server\0", client, nonce),
        "invalid server proof"
    );
    proof(token, b"client\0", client, nonce)
}

fn fixture() -> (Arc<DbState>, String) {
    let mut conn = init_test_db();
    permissions::configure(&mut conn, true, &["snippets".into()], &[]).unwrap();
    let token = permissions::rotate(&mut conn).unwrap();
    (Arc::new(DbState::new(conn)), token)
}

async fn request(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let message = json!({"jsonrpc": "2.0", "method": method, "id": id, "params": params});
    send(io, &serde_json::to_vec(&message).unwrap()).await;
    let response = reply(io).await.unwrap();
    assert_eq!(response["id"], id);
    assert!(response.get("error").is_none(), "{response}");
    response["result"].clone()
}

// Acceptance on the real desktop listener, using only a new in-memory DB.
// This exercises framing, negotiation, discovery and note scope together.
// It deliberately does not claim to test WebView2 or the packaged stdio bridge.
#[tokio::test]
async fn mcp_first_note_read_through_desktop_runtime() {
    use super::runtime::Runtime;
    use crate::db::queries::{create_note, create_note_folder};
    timeout(Duration::from_secs(15), async {
        let mut conn = init_test_db();
        let folder = create_note_folder(&conn, "QA folder", 0, None).unwrap();
        let unrelated = create_note_folder(&conn, "Other folder", 0, None).unwrap();
        let note = create_note(&conn, folder.id.unwrap(), "QA note", "Тестовая заметка 🌿").unwrap();
        let hidden = create_note(
            &conn, unrelated.id.unwrap(), "QA note (private)", "private QA marker",
        ).unwrap();
        permissions::configure(&mut conn, true, &["notes".into()], &[folder.uuid]).unwrap();
        let token = permissions::rotate(&mut conn).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("agent-ipc");
        let runtime = Runtime::new(Arc::new(DbState::new(conn)), Some(dir));
        let endpoint = runtime.reconcile().await.unwrap().endpoint.unwrap();
        #[cfg(unix)]
        let mut io = UnixStream::connect(&endpoint).await.unwrap();
        #[cfg(windows)]
        let mut io = tokio::net::windows::named_pipe::ClientOptions::new().open(&endpoint).unwrap();
        let mut nonce = [0; 32];
        nonce[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        nonce[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let mac = challenge(&mut io, &token, &nonce).await;
        send(&mut io, &mac).await;
        assert!(reply(&mut io).await.is_none());
        let init = request(&mut io, 1, "initialize", json!({
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "native-smoke", "version": "1"}
        })).await;
        assert_eq!(init["protocolVersion"], "2025-11-25");
        send(&mut io, br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(reply(&mut io).await.is_none());
        let tools = request(&mut io, 2, "tools/list", json!({})).await;
        assert!(tools["tools"].as_array().unwrap().iter().any(|t| t["name"] == "get_record"));
        let page = request(&mut io, 3, "tools/call", json!({
            "name": "search_records", "arguments": {"kind": "note", "query": "QA note"}
        })).await;
        let results = page["structuredContent"]["items"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["target"]["uuid"], note.uuid);
        let shown = request(&mut io, 4, "tools/call", json!({
            "name": "get_record", "arguments": results[0]["target"]
        })).await;
        assert_eq!(shown["isError"], false);
        assert_eq!(shown["structuredContent"]["fields"]["content"], "Тестовая заметка 🌿");
        let denied = request(&mut io, 5, "tools/call", json!({
            "name": "get_record", "arguments": {"kind":"note","uuid":hidden.uuid}
        })).await;
        assert_eq!(denied["isError"], true);
        assert!(!denied.to_string().contains("private QA marker"));
        runtime.stop().await;
        #[cfg(unix)]
        assert!(UnixStream::connect(&endpoint).await.is_err());
        #[cfg(windows)]
        assert!(tokio::net::windows::named_pipe::ClientOptions::new().open(&endpoint).is_err());
    }).await.expect("isolated MCP first read timed out");
}

#[tokio::test]
#[cfg(unix)]
async fn mcp_ipc_real_unix_socket_auth_revoke_shutdown_and_collision() {
    timeout(Duration::from_secs(5), async {
        let (db, token) = fixture();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("private");
        let path = dir.join("mcp.sock");
        let endpoint = Endpoint::unix(&dir, db.clone()).unwrap();
        assert!(Endpoint::unix(&dir, db.clone()).is_err());
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut stream = UnixStream::connect(&path).await.unwrap();
        let client_proof = challenge(&mut stream, &token, &[1; 32]).await;
        send(&mut stream, &client_proof).await;
        assert_eq!(reply(&mut stream).await, None);
        send(
            &mut stream,
            json!({"jsonrpc":"2.0","id":1,"method":"ping"})
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(reply(&mut stream).await.unwrap()["result"], json!({}));
        permissions::rotate(&mut db.lock_recover()).unwrap();
        send(
            &mut stream,
            json!({"jsonrpc":"2.0","id":2,"method":"ping"})
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(reply(&mut stream).await.unwrap()["error"]["code"], -32001);
        endpoint.shutdown().await;
        assert_eq!(stream.read(&mut [0u8; 1]).await.unwrap(), 0);
        assert!(UnixStream::connect(&path).await.is_err());
        assert!(!path.exists());
    })
    .await
    .unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn mcp_ipc_bad_secret_and_oversized_frame_close_without_data() {
    timeout(Duration::from_secs(5), async {
        let (db, token) = fixture();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("private");
        let path = dir.join("mcp.sock");
        let endpoint = Endpoint::unix(&dir, db).unwrap();
        for auth in [false, true] {
            let mut stream = UnixStream::connect(&path).await.unwrap();
            let client_proof = challenge(&mut stream, &token, &[2; 32]).await;
            let wrong = [0u8; 32];
            send(&mut stream, if auth { &client_proof } else { &wrong }).await;
            if auth {
                assert_eq!(reply(&mut stream).await, None);
                stream.write_u32(1024 * 1024 + 1).await.unwrap();
            }
            assert_eq!(stream.read(&mut [0u8; 1]).await.unwrap(), 0);
        }
        endpoint.shutdown().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn mcp_ipc_replay_and_revoked_in_progress_handshake_close() {
    timeout(Duration::from_secs(5), async {
        let (db, token) = fixture();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("private");
        let path = dir.join("mcp.sock");
        let endpoint = Endpoint::unix(&dir, db.clone()).unwrap();
        let mut first = UnixStream::connect(&path).await.unwrap();
        let original = challenge(&mut first, &token, &[3; 32]).await;
        let mut second = UnixStream::connect(&path).await.unwrap();
        let fresh = challenge(&mut second, &token, &[3; 32]).await;
        assert_ne!(original, fresh);
        send(&mut second, &original).await;
        assert_eq!(second.read(&mut [0; 1]).await.unwrap(), 0);
        permissions::rotate(&mut db.lock_recover()).unwrap();
        send(&mut first, &original).await;
        assert_eq!(first.read(&mut [0; 1]).await.unwrap(), 0);
        endpoint.shutdown().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn mcp_ipc_rejects_socket_beneath_untrusted_parent() {
    let (db, _) = fixture();
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().canonicalize().unwrap().join("untrusted");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
    let dir = parent.join("private");
    assert!(Endpoint::unix(&dir, db).is_err());
    assert!(!dir.exists());
}

#[tokio::test]
#[cfg(unix)]
async fn mcp_runtime_rotation_disconnects_all_idle_peers_without_rebind() {
    use super::runtime::Runtime;
    timeout(Duration::from_secs(5),async {
        let (db,token)=fixture();
        let record=crate::db::queries::create_shortcut(&db.lock_recover(),"Runtime snippet 📝","Fixture content","","[]","").unwrap();
        let tmp=tempfile::tempdir().unwrap();
        let dir=tmp.path().canonicalize().unwrap().join("mcp");
        let runtime=Runtime::new(db,Some(dir.clone()));
        let path=runtime.reconcile().await.unwrap().endpoint.unwrap();
        let mut old=Vec::new();
        for n in 0..4 {
            let mut stream=UnixStream::connect(&path).await.unwrap();
            let proof=challenge(&mut stream,&token,&[n;32]).await;
            send(&mut stream,&proof).await;
            assert!(reply(&mut stream).await.is_none());
            old.push(stream);
        }
        use std::os::unix::fs::MetadataExt;
        let inode=std::fs::metadata(&path).unwrap().ino();
        let issued=runtime.rotate().await.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(),inode,"rotation must not rebind");
        for stream in &mut old { assert_eq!(stream.read(&mut [0;1]).await.unwrap(),0); }
        let mut fresh=UnixStream::connect(&path).await.unwrap();
        let proof=challenge(&mut fresh,&issued.token,&[7;32]).await;
        send(&mut fresh,&proof).await;
        assert!(reply(&mut fresh).await.is_none());
        let init=json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"native-test","version":"1"}}});
        send(&mut fresh,init.to_string().as_bytes()).await;
        assert_eq!(reply(&mut fresh).await.unwrap()["result"]["protocolVersion"],"2025-11-25");
        send(&mut fresh,br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(reply(&mut fresh).await.is_none());
        let get=json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_record","arguments":{"kind":"snippet","uuid":record.uuid}}});
        send(&mut fresh,get.to_string().as_bytes()).await;
        assert_eq!(reply(&mut fresh).await.unwrap()["result"]["structuredContent"]["fields"]["value"],"Fixture content");
        runtime.stop().await;
    }).await.unwrap();
}

#[tokio::test]
#[cfg(windows)]
async fn mcp_runtime_windows_pipe_rejects_second_server_and_releases_after_stop() {
    use super::runtime::Runtime;
    use tokio::net::windows::named_pipe::ClientOptions;
    timeout(Duration::from_secs(10), async {
        let (db, token) = fixture();
        let profile: String = db
            .lock_recover()
            .query_row("SELECT profile_uuid FROM agent_local_profile", [], |r| {
                r.get(0)
            })
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("agent-ipc");
        let runtime = Runtime::new(db.clone(), Some(dir.clone()));
        let addr = runtime.reconcile().await.unwrap().endpoint.unwrap();
        assert!(Endpoint::windows(uuid::Uuid::parse_str(&profile).unwrap(), db.clone()).is_err());
        // Tokio's default uses SECURITY_IDENTIFICATION, not impersonation.
        let mut client = ClientOptions::new().open(&addr).unwrap();
        let proof = challenge(&mut client, &token, &[4; 32]).await;
        send(&mut client, &proof).await;
        assert!(reply(&mut client).await.is_none());
        send(&mut client, br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).await;
        assert_eq!(reply(&mut client).await.unwrap()["result"], json!({}));
        runtime.stop().await;
        assert!(ClientOptions::new().open(&addr).is_err());
        let restart = Runtime::new(db, Some(dir));
        assert_eq!(
            restart.reconcile().await.unwrap().endpoint.as_deref(),
            Some(addr.as_str())
        );
        restart.stop().await;
    })
    .await
    .unwrap();
}

fn qa_executable(variable: &str) -> std::path::PathBuf {
    let configured = std::env::var_os(variable)
        .unwrap_or_else(|| panic!("{variable} must name the explicitly built QA executable"));
    let path = std::path::PathBuf::from(configured);
    assert!(path.is_absolute(), "{variable} must be an absolute path");
    assert!(path.is_file(), "{variable} does not name a regular file");
    path.canonicalize()
        .unwrap_or_else(|_| panic!("{variable} could not be resolved"))
}

fn qa_notes_fixture() -> (Arc<DbState>, String, String, String) {
    use crate::db::queries::{create_note, create_note_folder};

    let mut conn = init_test_db();
    let allowed = create_note_folder(&conn, "Allowed QA folder", 0, None).unwrap();
    let private = create_note_folder(&conn, "Private QA folder", 0, None).unwrap();
    let shown = create_note(
        &conn,
        allowed.id.unwrap(),
        "Unicode QA note",
        "Разрешённая заметка 🧪",
    )
    .unwrap();
    let hidden = create_note(
        &conn,
        private.id.unwrap(),
        "Private QA note",
        "never expose this private fixture",
    )
    .unwrap();
    permissions::configure(&mut conn, true, &["notes".into()], &[allowed.uuid]).unwrap();
    let token = permissions::rotate(&mut conn).unwrap();
    (
        Arc::new(DbState::new(conn)),
        token,
        shown.uuid,
        hidden.uuid,
    )
}

/// A portable, test-only Windows listener. The controller supplies a fresh
/// derived key on private stdin; no credential, digest or content is logged.
/// No GUI, app configuration, persistent database or network sync is started.
#[cfg(windows)]
#[tokio::test]
#[ignore = "requires a disposable controller with two private stdio pipes"]
async fn mcp_wsl_disposable_fixture() {
    use std::io::{IsTerminal, Read, Write};
    use super::runtime::Runtime;

    assert!(!std::io::stdin().is_terminal() && !std::io::stdout().is_terminal());
    let (key_tx, key_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    // A detached reader lets the fixture exit on its deadline even if the
    // controller dies without closing an inherited handle.
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut key = [0u8; 32];
        if input.read_exact(&mut key).is_ok() && key_tx.send(key).is_ok() {
            let _ = stop_tx.send(matches!(input.read(&mut [0u8; 1]), Ok(0)));
        }
    });
    let key = timeout(Duration::from_secs(10), key_rx).await.unwrap().unwrap();
    let (db, _, shown, hidden) = qa_notes_fixture();
    assert_eq!(db.lock_recover().execute(
        "UPDATE agent_mcp_access SET secret_hash=?1 WHERE singleton=1 AND enabled=1",
        rusqlite::params![&key[..]],
    ).unwrap(), 1);
    let tmp = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(db, Some(tmp.path().canonicalize().unwrap().join("wsl-qa")));
    let endpoint = runtime.reconcile().await.unwrap().endpoint.unwrap();
    println!("KH_WSL_FIXTURE {}", json!({"endpoint":endpoint, "shown":shown, "hidden":hidden}));
    std::io::stdout().flush().unwrap();
    let ended = timeout(Duration::from_secs(150), stop_rx).await;
    runtime.stop().await;
    assert!(matches!(ended, Ok(Ok(true))), "QA controller did not close its pipe cleanly");
}

struct QaBridge {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    stderr: Option<tokio::process::ChildStderr>,
}

impl QaBridge {
    fn spawn(executable: &std::path::Path, endpoint: &str, token: &str) -> Self {
        use std::process::Stdio;

        let mut command = tokio::process::Command::new(executable);
        command
            .arg("--endpoint")
            .arg(endpoint)
            .env_clear()
            .env("KEYBOARD_HELPER_MCP_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command.spawn().expect("QA bridge failed to start");
        let stdin = child.stdin.take().expect("QA bridge stdin was not piped");
        let stdout = child.stdout.take().expect("QA bridge stdout was not piped");
        let stderr = child.stderr.take().expect("QA bridge stderr was not piped");
        Self {
            child,
            stdin: Some(stdin),
            stdout: tokio::io::BufReader::new(stdout).lines(),
            stderr: Some(stderr),
        }
    }

    async fn request(&mut self, message: Value) -> Value {
        use tokio::io::AsyncWriteExt;

        let stdin = self.stdin.as_mut().expect("QA bridge stdin is open");
        let encoded = serde_json::to_vec(&message).unwrap();
        stdin.write_all(&encoded).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.flush().await.unwrap();
        let line = timeout(Duration::from_secs(5), self.stdout.next_line())
            .await
            .expect("QA bridge response timed out")
            .expect("QA bridge stdout read failed")
            .expect("QA bridge exited before responding");
        serde_json::from_str(&line).expect("QA bridge emitted non-JSON stdout")
    }

    async fn wait(mut self, token: &str) -> (std::process::ExitStatus, Vec<u8>) {
        let status = timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("QA bridge did not exit while its stdin remained open")
            .expect("QA bridge wait failed");
        assert!(
            self.stdout.next_line().await.unwrap().is_none(),
            "QA bridge emitted unexpected stdout"
        );
        let mut diagnostics = Vec::new();
        self.stderr
            .take()
            .unwrap()
            .read_to_end(&mut diagnostics)
            .await
            .unwrap();
        let diagnostics = String::from_utf8_lossy(&diagnostics);
        assert!(
            !diagnostics.contains(token),
            "QA bridge diagnostics exposed its credential"
        );
        assert!(
            !diagnostics.contains("never expose this private fixture"),
            "QA bridge diagnostics exposed private content"
        );
        assert!(
            !diagnostics.contains("Разрешённая заметка 🧪"),
            "QA bridge diagnostics exposed response content"
        );
        (status, diagnostics.into_owned().into_bytes())
    }
}

async fn qa_assert_note_reads(bridge: &mut QaBridge, shown_uuid: &str, hidden_uuid: &str) {
    let initialized = bridge
        .request(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "native-helper-qa", "version": "1"}
            }
        }))
        .await;
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");

    let stdin = bridge.stdin.as_mut().unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    let tools = bridge
        .request(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        .await;
    assert_eq!(tools["id"], 2);
    assert!(tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "get_record"));

    let found = bridge
        .request(json!({
            "jsonrpc":"2.0", "id":3, "method":"tools/call",
            "params":{"name":"search_records","arguments":{"kind":"note","query":"Unicode QA"}}
        }))
        .await;
    let items = found["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["target"]["uuid"], shown_uuid);

    let shown = bridge
        .request(json!({
            "jsonrpc":"2.0", "id":4, "method":"tools/call",
            "params":{"name":"get_record","arguments":{"kind":"note","uuid":shown_uuid}}
        }))
        .await;
    assert_eq!(shown["result"]["isError"], false);
    assert_eq!(
        shown["result"]["structuredContent"]["fields"]["content"],
        "Разрешённая заметка 🧪"
    );

    let denied = bridge
        .request(json!({
            "jsonrpc":"2.0", "id":5, "method":"tools/call",
            "params":{"name":"get_record","arguments":{"kind":"note","uuid":hidden_uuid}}
        }))
        .await;
    assert_eq!(denied["result"]["isError"], true);
    assert!(!denied.to_string().contains("never expose this private fixture"));
}

/// Runs only by an explicit QA command with the separately built helper path.
/// It is ignored so ordinary native unit tests never substitute an old shim or
/// silently depend on a workspace-adjacent executable.
#[tokio::test]
#[ignore = "requires KEYBOARD_HELPER_QA_BRIDGE=/absolute/path/to/keyboard-helper-mcp"]
async fn mcp_built_bridge_runtime_stop_stopped_app_and_restart() {
    use super::runtime::Runtime;

    timeout(Duration::from_secs(35), async {
        let executable = qa_executable("KEYBOARD_HELPER_QA_BRIDGE");
        let (db, token, shown_uuid, hidden_uuid) = qa_notes_fixture();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("native-helper-qa");

        let runtime = Runtime::new(db.clone(), Some(dir.clone()));
        let endpoint = runtime.reconcile().await.unwrap().endpoint.unwrap();
        let mut bridge = QaBridge::spawn(&executable, &endpoint, &token);
        qa_assert_note_reads(&mut bridge, &shown_uuid, &hidden_uuid).await;

        // Keep stdin owned and open: application disconnect alone must wake the
        // helper so an updater can replace the executable on Windows.
        runtime.stop().await;
        let _ = bridge.wait(&token).await;

        let stopped = QaBridge::spawn(&executable, &endpoint, &token);
        let (stopped_status, _) = stopped.wait(&token).await;
        assert!(
            !stopped_status.success(),
            "QA bridge accepted a stopped application endpoint"
        );
        assert!(runtime.status().await.unwrap().endpoint.is_none());
        #[cfg(unix)]
        assert!(!std::path::Path::new(&endpoint).exists());
        #[cfg(windows)]
        assert!(
            tokio::net::windows::named_pipe::ClientOptions::new()
                .open(&endpoint)
                .is_err()
        );

        let restarted = Runtime::new(db, Some(dir));
        assert_eq!(
            restarted.reconcile().await.unwrap().endpoint.as_deref(),
            Some(endpoint.as_str())
        );
        let mut reconnected = QaBridge::spawn(&executable, &endpoint, &token);
        qa_assert_note_reads(&mut reconnected, &shown_uuid, &hidden_uuid).await;
        restarted.stop().await;
        let _ = reconnected.wait(&token).await;
    })
    .await
    .expect("built MCP bridge lifecycle QA timed out");
}

/// Opt-in acceptance through the real Codex app-server. The driver creates an
/// empty temporary CODEX_HOME and calls MCP tools directly, without a model turn.
#[tokio::test]
#[ignore = "requires absolute KEYBOARD_HELPER_QA_BRIDGE, KEYBOARD_HELPER_QA_CODEX and KEYBOARD_HELPER_QA_PYTHON paths"]
async fn mcp_built_bridge_codex_app_server_read_isolated() {
    use super::runtime::Runtime;
    use std::process::Stdio;

    timeout(Duration::from_secs(95), async {
        let bridge = qa_executable("KEYBOARD_HELPER_QA_BRIDGE");
        let codex = qa_executable("KEYBOARD_HELPER_QA_CODEX");
        let python = qa_executable("KEYBOARD_HELPER_QA_PYTHON");
        let (db, token, shown_uuid, hidden_uuid) = qa_notes_fixture();
        let tmp = tempfile::tempdir().unwrap();
        let runtime = Runtime::new(
            db,
            Some(tmp.path().canonicalize().unwrap().join("codex-helper-qa")),
        );
        let endpoint = runtime.reconcile().await.unwrap().endpoint.unwrap();
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("scripts/mcp_codex_smoke.py")
            .canonicalize()
            .expect("Codex QA driver is missing");

        let mut command = tokio::process::Command::new(python);
        command
            .arg(script)
            .arg("--codex")
            .arg(codex)
            .arg("--bridge")
            .arg(bridge)
            .arg("--endpoint")
            .arg(&endpoint)
            .arg("--visible-uuid")
            .arg(&shown_uuid)
            .arg("--hidden-uuid")
            .arg(&hidden_uuid)
            .env_clear()
            .env("KEYBOARD_HELPER_MCP_TOKEN", &token)
            .env("PYTHONUTF8", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let output = timeout(Duration::from_secs(85), command.output())
            .await
            .expect("Codex app-server QA driver timed out")
            .expect("Codex app-server QA driver failed to start");
        let combined = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
        let combined = String::from_utf8_lossy(&combined);
        assert!(
            !combined.contains(&token),
            "Codex QA diagnostics exposed the helper credential"
        );
        assert!(
            !combined.contains("never expose this private fixture"),
            "Codex QA diagnostics exposed private content"
        );
        assert!(
            !combined.contains("Разрешённая заметка 🧪"),
            "Codex QA diagnostics exposed response content"
        );
        assert!(output.status.success(), "Codex app-server QA failed");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "CODEX MCP QA: PASS (direct tool calls; no model turn)"
        );
        runtime.stop().await;
    })
    .await
    .expect("isolated Codex MCP QA timed out");
}

struct WriteFixture {
    db: Arc<DbState>,
    runtime: super::runtime::Runtime,
    nonce: uuid::Uuid,
    visible: String,
    hidden: String,
    token: String,
    address: String,
    events: tokio::sync::mpsc::UnboundedReceiver<super::dispatch::CommittedChange>,
    // Drop the runtime and DB handles before removing the Windows directory.
    root: tempfile::TempDir,
}

impl WriteFixture {
    async fn new() -> Self {
        Self::new_at(tempfile::tempdir().unwrap(), None).await
    }

    async fn new_at(root: tempfile::TempDir, derived_key: Option<[u8; 32]>) -> Self {
        use super::runtime::{Runtime, SettingsInput};
        use crate::db::{queries, run_migrations};
        let path = root.path().canonicalize().unwrap();
        let database = path.join("profile.db");
        let conn = rusqlite::Connection::open(&database).unwrap();
        if derived_key.is_some() {
            let actual: String = conn.query_row(
                "SELECT file FROM pragma_database_list WHERE name='main'", [], |row| row.get(0),
            ).unwrap();
            assert!(std::path::Path::new(&actual).canonicalize().unwrap() == database);
        }
        run_migrations(&conn).unwrap();
        let nonce = uuid::Uuid::new_v4();
        let folder = queries::create_note_folder(&conn, "Allowed QA folder", 0, None).unwrap();
        let private = queries::create_note_folder(&conn, "Private QA folder", 0, None).unwrap();
        let visible = queries::create_note(&conn, folder.id.unwrap(), &format!("Unicode QA note {nonce}"), "Разрешённая заметка 🧪").unwrap().uuid;
        let hidden = queries::create_note(&conn, private.id.unwrap(), "Private QA note", "never expose this private fixture").unwrap().uuid;
        let db = Arc::new(DbState::new(conn));
        let runtime = Runtime::new(db.clone(), Some(path.join(format!("qa-{}", &nonce.simple().to_string()[..12]))));
        runtime.begin_write_review();
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let observed = db.clone();
        runtime.set_commit_hook(Arc::new(move |change| {
            // Prove publication is outside the writer's DB lock and follows
            // durable history, for undo as well as native IPC.
            let conn = observed.0.try_lock().expect("post-commit hook ran under the DB lock");
            let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM agent_operations WHERE operation_id=?1)",
                [&change.operation_id], |r| r.get(0)).unwrap();
            assert!(exists);
            sender.send(change).unwrap();
        }));
        let settings = || SettingsInput { enabled: true, modules: vec!["notes".into(), "tasks".into(), "snippets".into()], note_folder_uuids: vec![folder.uuid.clone()] };
        runtime.configure(settings()).await.unwrap();
        let host = hostname::get().unwrap();
        let view = runtime.view(&host.to_string_lossy()).await.unwrap();
        let issued = runtime.rotate_write(&view.status.write_review.unwrap(), settings()).await.unwrap();
        let token = if let Some(key) = derived_key {
            assert_eq!(db.lock_recover().execute(
                "UPDATE agent_mcp_access SET secret_hash=?1 WHERE singleton=1 AND enabled=1",
                rusqlite::params![&key[..]],
            ).unwrap(), 1);
            String::new() // The controller alone knows the preimage.
        } else {
            issued.token
        };
        Self { root, db, runtime, nonce, visible, hidden, token, address: issued.status.endpoint.unwrap(), events }
    }

    fn visible_target(&self) -> super::RecordRef {
        super::RecordRef { kind: super::RecordKind::Note, uuid: self.visible.clone() }
    }
}

#[cfg(windows)]
fn checked_wsl_write_root() -> (std::path::PathBuf, std::fs::File) {
    use std::{io::Read, os::windows::ffi::OsStrExt, path::{Component, Path, PathBuf, Prefix}};
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};

    let path = PathBuf::from(std::env::var_os("KH_WSL_QA_ROOT").expect("no agreed Windows QA root"));
    let id = std::env::var("KH_WSL_QA_ROOT_ID").expect("no QA root challenge");
    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    assert!(path.file_name().and_then(|name| name.to_str()) == Some(&format!("kh-wsl-qa-{id}")));
    assert!(path.is_absolute() && matches!(path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))));
    for var in ["TEMP", "TMP"] {
        assert!(std::env::var_os(var).is_some_and(|p| Path::new(&p) == path), "QA TEMP/TMP mismatch");
    }
    super::private_fs::no_links(&path).expect("QA root has aliases or is absent");
    let canonical = path.canonicalize().expect("QA root could not be resolved");
    let plain = canonical.to_str().and_then(|p| p.strip_prefix(r"\\?\"));
    assert!(plain.zip(path.to_str()).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)), "QA root alias");
    assert!(std::env::temp_dir().canonicalize().unwrap() == canonical, "Windows temporary path mismatch");

    let drive: Vec<u16> = canonical.ancestors().last().unwrap().as_os_str().encode_wide().chain([0]).collect();
    let mut format = [0u16; 16];
    // SAFETY: drive is NUL terminated; format is the only requested output.
    assert_eq!(unsafe { GetDriveTypeW(drive.as_ptr()) }, 3 /* DRIVE_FIXED */);
    assert_ne!(unsafe { GetVolumeInformationW(drive.as_ptr(), std::ptr::null_mut(), 0,
        std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), format.as_mut_ptr(),
        format.len() as u32) }, 0);
    assert!(format[..5] == [78, 84, 70, 83, 0], "QA root is not NTFS");

    // Never call a create-capable helper on the unverified input. This
    // handle pins the existing root and validates its owner and DACL.
    assert!(canonical.is_dir());
    let guard = super::private_fs::open_private_directory(&canonical).expect("QA root ACL is not private");
    let marker = super::private_fs::open_backup_file(&canonical.join(".kh-wsl-qa-root"), 1)
        .expect("invalid QA root identity file");
    let mut challenge = Vec::new();
    marker.as_file().take(33).read_to_end(&mut challenge).unwrap();
    assert!(challenge == id.as_bytes(), "Windows QA root identity mismatch");
    (canonical, guard)
}

/// No configuration or user profiles are opened; only the staged isolated
/// controller can complete this test by saving exactly one allowed edit.
#[cfg(windows)]
#[tokio::test]
#[ignore = "requires the staged QA controller and its verified private NTFS root"]
async fn mcp_wsl_disposable_write_fixture() {
    use std::{io::{Read, Write}, os::windows::io::AsRawHandle, path::{Component, Path}};
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};

    for handle in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle()] {
        // SAFETY: the stdio handles are borrowed, not closed or retained.
        assert_eq!(unsafe { GetFileType(handle.cast()) }, FILE_TYPE_PIPE);
    }
    let (key_tx, key_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut digest = [0; 32];
        if input.read_exact(&mut digest).is_ok() && key_tx.send(digest).is_ok() {
            let _ = stop_tx.send(input.read(&mut [0; 1]));
        }
    });
    let digest = timeout(Duration::from_secs(10), key_rx).await.unwrap().expect("expected private digest");
    let (root, actual, _guard) = match std::panic::catch_unwind(|| {
        let (workspace, guard) = checked_wsl_write_root();
        let root = tempfile::Builder::new().prefix("profile-").tempdir_in(&workspace).unwrap();
        let actual = root.path().canonicalize().unwrap();
        assert!(actual.parent() == Some(workspace.as_path()));
        super::private_fs::no_links(&actual).expect("fixture profile is redirected");
        (root, actual, guard)
    }) {
        Ok(isolated) => isolated,
        Err(_) => {
            println!("KH_WSL_WRITE_BLOCKED_ISOLATION");
            std::io::stdout().flush().unwrap();
            panic!("QA isolation could not be established before database creation");
        }
    };

    let mut f = timeout(Duration::from_secs(10), WriteFixture::new_at(root, Some(digest))).await.unwrap();
    let visible = f.visible_target();
    let hidden = super::RecordRef { kind: super::RecordKind::Note, uuid: f.hidden.clone() };
    let (baseline, private) = {
        let conn = f.db.lock_recover();
        (super::get_record(&conn, &visible).unwrap(), super::get_record(&conn, &hidden).unwrap())
    };
    println!("KH_WSL_WRITE_FIXTURE {}", json!({
        "endpoint":f.address, "shown":f.visible, "hidden":f.hidden, "nonce":f.nonce,
    }));
    std::io::stdout().flush().unwrap();
    let ended = timeout(Duration::from_secs(150), stop_rx).await;
    if !matches!(ended, Ok(Ok(Ok(0)))) {
        f.runtime.stop().await;
        if matches!(ended, Ok(Ok(Ok(1)))) {
            println!("KH_WSL_WRITE_REJECTED_EXTRA_INPUT");
            std::io::stdout().flush().unwrap();
        }
        panic!("QA controller did not close its pipe cleanly");
    }
    f.runtime.revoke().await.unwrap();

    let change = f.events.try_recv().expect("ready fixture did not receive an accepted write");
    assert_eq!(change.targets, [visible.clone()]);
    assert!(f.events.try_recv().is_err(), "replay or denial published a second operation");
    {
        let conn = f.db.lock_recover();
        let mut edited = baseline.fields.clone();
        edited["content"] = json!("WSL QA edit 🧪");
        assert!(super::get_record(&conn, &visible).unwrap().fields == edited);
        assert!(super::get_record(&conn, &hidden).unwrap().fields == private.fields);
        let history = super::list_history(&conn, None, None).unwrap();
        assert_eq!(history.entries.len(), 1);
        let detail: Value = serde_json::from_str(&super::journal::detail(&conn, &change.operation_id).unwrap()).unwrap();
        assert!(detail["revisions"][0]["before"]["fields"]["content"] == baseline.fields["content"]);
        assert!(detail["revisions"][0]["current"]["fields"]["content"] == edited["content"]);

        let (directory, filename): (String, String) = conn.query_row(
            "SELECT directory,filename FROM agent_backups", [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        let count: u64 = conn.query_row("SELECT count(*) FROM agent_backups", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1);
        assert!(Path::new(&directory) == actual.join("agent-backups"));
        assert!(matches!(Path::new(&filename).components().collect::<Vec<_>>().as_slice(), [Component::Normal(_)]));
        let backup_path = actual.join("agent-backups").join(filename);
        super::private_fs::no_links(&backup_path).unwrap();
        let _backup_guard = super::private_fs::open_backup_file(&backup_path, 1).unwrap();
        let backup = rusqlite::Connection::open_with_flags(backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert!(super::get_record(&backup, &visible).unwrap().fields == baseline.fields);
        assert!(super::list_history(&backup, None, None).unwrap().entries.is_empty());
    }
    f.runtime.undo(change.operation_id, Some(visible.clone())).await.unwrap();
    assert_eq!(f.events.try_recv().unwrap().targets, [visible.clone()]);
    assert!(f.events.try_recv().is_err());
    {
        let conn = f.db.lock_recover();
        assert!(super::get_record(&conn, &visible).unwrap().fields == baseline.fields);
        assert_eq!(super::list_history(&conn, None, None).unwrap().entries.len(), 2);
    }
    f.runtime.stop().await;
    drop(f);
    assert!(!actual.exists(), "fixture profile was not cleaned up");
    println!("KH_WSL_WRITE_VERIFIED");
}

#[tokio::test]
async fn mcp_trusted_ipc_disconnect_still_dispatches_fresh_commit_and_undo() {
    use super::{dispatch::{sync_once, SyncState}, journal};
    timeout(Duration::from_secs(15), async {
        let mut f = WriteFixture::new().await;
        #[cfg(unix)]
        let mut io = UnixStream::connect(&f.address).await.unwrap();
        #[cfg(windows)]
        let mut io = tokio::net::windows::named_pipe::ClientOptions::new().open(&f.address).unwrap();
        let proof = challenge(&mut io, &f.token, &[42; 32]).await;
        send(&mut io, &proof).await;
        assert!(reply(&mut io).await.is_none());
        request(&mut io, 1, "initialize", json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"qa","version":"1"}})).await;
        send(&mut io, br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(reply(&mut io).await.is_none());
        let tools = request(&mut io, 2, "tools/list", json!({})).await;
        let tool_names: Vec<_> = tools["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(tool_names.len(), 5);
        assert!(tool_names.contains(&"apply_changes"));
        let target = f.visible_target();
        let baseline = super::get_record(&f.db.lock_recover(), &target).unwrap();
        let params = json!({"name":"apply_changes","arguments":{"request_id":uuid::Uuid::new_v4(),"label":"QA",
            "mutations":[{"target":target,"create":false,"expected_revision":baseline.revision,"fields":{"content":"Edited 🧪"}}]}});
        let frame = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":params});
        send(&mut io, frame.to_string().as_bytes()).await;
        // Abandon the response but not the complete accepted request.
        drop(io);
        let commit = f.events.recv().await.unwrap();
        assert_eq!(commit.targets, [target.clone()]);
        assert_eq!(sync_once(&f.db, "fixture-no-sync", || panic!("no pull attempted")).await, SyncState::Pending);
        {
            let mut conn = f.db.lock_recover();
            assert_eq!(journal::unread_count(&conn).unwrap(), 1);
            let detail: Value = serde_json::from_str(&journal::detail(&conn, &commit.operation_id).unwrap()).unwrap();
            assert_eq!(detail["operation"]["sync_status"], "pending");
            let revision = &detail["revisions"][0];
            assert_eq!(revision["undo_status"], "available");
            assert_eq!(revision["before"]["fields"]["content"], "Разрешённая заметка 🧪");
            assert_eq!(revision["current"]["fields"]["content"], "Edited 🧪");
            assert!(revision["current"].get("owner").is_none());
            assert_eq!(journal::mark_seen(&mut conn, detail["operation"]["sequence"].as_i64().unwrap()).unwrap(), 0);
        }
        let undone: Value = serde_json::from_str(&f.runtime.undo(commit.operation_id.clone(), Some(target.clone())).await.unwrap()).unwrap();
        let undo_event = f.events.recv().await.unwrap();
        assert_eq!(undone["operation_id"], undo_event.operation_id);
        assert_eq!(undo_event.targets, [target.clone()]);
        assert_eq!(super::get_record(&f.db.lock_recover(), &target).unwrap().fields, baseline.fields);
        assert_eq!(f.runtime.undo(undo_event.operation_id, None).await.unwrap_err().code, "already_undone");
        assert!(f.events.try_recv().is_err());
        let reopened = rusqlite::Connection::open(f.root.path().join("profile.db")).unwrap();
        assert_eq!(journal::unread_count(&reopened).unwrap(), 0);
        f.runtime.stop().await;
    }).await.expect("isolated trusted IPC verification timed out");
}

#[tokio::test]
#[ignore = "requires absolute KEYBOARD_HELPER_QA_BRIDGE, KEYBOARD_HELPER_QA_CODEX and KEYBOARD_HELPER_QA_PYTHON paths"]
async fn mcp_built_bridge_codex_app_server_trusted_writes_isolated() {
    use std::process::Stdio;
    timeout(Duration::from_secs(95), async {
        let mut f = WriteFixture::new().await;
        let codex = qa_executable("KEYBOARD_HELPER_QA_CODEX");
        let bridge = qa_executable("KEYBOARD_HELPER_QA_BRIDGE");
        let python = qa_executable("KEYBOARD_HELPER_QA_PYTHON");
        let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("scripts");
        let profile: String = f.db.lock_recover().query_row("SELECT profile_uuid FROM agent_local_profile", [], |r| r.get(0)).unwrap();
        let mut process = tokio::process::Command::new(python);
        process.current_dir(scripts).args(["-B", "-c", "from mcp_codex_smoke import _native_write_fixture; _native_write_fixture()"])
            .env_clear().env("KEYBOARD_HELPER_MCP_TOKEN", &f.token).env("PYTHONUTF8", "1")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        for name in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) { process.env(name, value); }
        }
        let mut child = process.spawn().expect("Codex trusted write QA driver failed to start");
        let mut input = child.stdin.take().unwrap();
        let fixture = json!({"codex":codex,"bridge":bridge,"profile":profile,"endpoint":f.address,
            "visible":f.visible,"hidden":f.hidden,"nonce":f.nonce});
        input.write_all(fixture.to_string().as_bytes()).await.unwrap();
        input.write_all(b"\n").await.unwrap();
        drop(input);
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success(), "Codex trusted write QA failed");
        assert!(output.stderr.is_empty(), "Codex write QA emitted unexpected diagnostics");
        assert!(String::from_utf8_lossy(&output.stdout).trim() == "CODEX MCP WRITE QA: PASS (direct calls; isolated profile; no model turn)");

        let first = f.events.try_recv().expect("fresh create/edit did not dispatch");
        let second = f.events.try_recv().expect("fresh follow-up did not dispatch");
        assert_ne!(first.operation_id, second.operation_id);
        assert_eq!(first.targets.len(), 6);
        assert_eq!(second.targets.len(), 5);
        assert!(f.events.try_recv().is_err(), "retry or rejection dispatched a commit");
        let details = super::journal::detail(&f.db.lock_recover(), &first.operation_id).unwrap();
        assert!(!details.contains(&f.token));
        let visible = f.visible_target();
        assert_eq!(super::get_record(&f.db.lock_recover(), &visible).unwrap().fields["content"], "Новое содержимое 🧪");
        let conflict = f.runtime.undo(first.operation_id.clone(), None).await.unwrap_err();
        assert_eq!(conflict.code, "conflict");
        assert_eq!(super::get_record(&f.db.lock_recover(), &visible).unwrap().fields["content"], "Новое содержимое 🧪");
        assert!(f.events.try_recv().is_err());
        f.runtime.undo(first.operation_id, Some(visible.clone())).await.unwrap();
        assert_eq!(f.events.try_recv().unwrap().targets, [visible.clone()]);
        assert_eq!(super::get_record(&f.db.lock_recover(), &visible).unwrap().fields["content"], "Разрешённая заметка 🧪");
        {
            let conn = f.db.lock_recover();
            assert_eq!(super::list_history(&conn, None, None).unwrap().entries.len(), 3);
            let (count, filename): (i64, String) = conn.query_row("SELECT count(*),filename FROM agent_backups", [], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(count, 1);
            let backup = rusqlite::Connection::open_with_flags(f.root.path().join("agent-backups").join(filename), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(super::get_record(&backup, &visible).unwrap().fields["content"], "Разрешённая заметка 🧪");
            assert!(super::list_history(&backup, None, None).unwrap().entries.is_empty());
        }
        f.runtime.stop().await;
    }).await.expect("isolated Codex trusted write QA timed out");
}
