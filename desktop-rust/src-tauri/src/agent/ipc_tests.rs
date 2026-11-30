use super::{ipc::Endpoint, permissions};
use crate::db::{init_test_db, DbState};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{sync::Arc, time::Duration};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

async fn send(io: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) {
    io.write_u32(bytes.len() as u32).await.unwrap();
    io.write_all(bytes).await.unwrap();
}

async fn reply(io: &mut (impl AsyncRead + Unpin)) -> Option<Value> {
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

async fn challenge(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    token: &str,
    client: &[u8; 32],
) -> Vec<u8> {
    send(stream, client).await;
    let response = bytes_reply(stream).await;
    assert_eq!(response.len(), 64);
    let (nonce, server_proof) = response.split_at(32);
    assert_eq!(server_proof, proof(token, b"server\0", client, nonce));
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
