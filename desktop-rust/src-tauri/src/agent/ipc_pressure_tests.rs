use super::{challenge, reply, send, WriteFixture};
use crate::agent::{
    backup, dispatch::CommittedChange, get_record, permissions,
    runtime::{Runtime, SettingsInput},
    ContentRecord, RecordRef,
};
use rusqlite::{params, Connection, ErrorCode, OpenFlags};
use serde_json::{json, Value};
use std::{
    io::ErrorKind,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc::{self as async_mpsc, error::TryRecvError},
    time::timeout,
};

const CASE_DEADLINE: Duration = Duration::from_secs(15);
const NO_PROGRESS: Duration = Duration::from_millis(125);

async fn connect(f: &WriteFixture, address: &str, nonce: u8) -> UnixStream {
    let mut io = UnixStream::connect(address).await.unwrap();
    let proof = challenge(&mut io, &f.token, &[nonce; 32]).await;
    send(&mut io, &proof).await;
    assert!(reply(&mut io).await.is_none());
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                   "clientInfo": {"name": "ipc-pressure-test", "version": "1"}}
    });
    send(&mut io, &serde_json::to_vec(&initialize).unwrap()).await;
    assert!(result(&mut io, 1).await["protocolVersion"] == "2025-11-25");
    send(&mut io, br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
    assert!(reply(&mut io).await.is_none());
    io
}

async fn result(io: &mut UnixStream, id: u64) -> Value {
    let rpc = reply(io).await.expect("expected an IPC response");
    assert!(rpc["id"] == id && rpc.get("error").is_none(), "unexpected IPC response");
    rpc["result"].clone()
}

fn edit_frame(id: u64, before: &ContentRecord, contents: &[&str]) -> Vec<u8> {
    let mutations: Vec<_> = contents
        .iter()
        .map(|content| json!({
            "target": before.target, "create": false, "expected_revision": before.revision,
            "fields": {"content": content}
        }))
        .collect();
    serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "apply_changes", "arguments": {
            "request_id": uuid::Uuid::new_v4(), "label": "IPC recovery regression",
            "mutations": mutations
        }}
    })).unwrap()
}

fn record(f: &WriteFixture, target: &RecordRef) -> ContentRecord {
    get_record(&f.db.lock_recover(), target).unwrap()
}

fn check_receipt(result: &Value, event: &CommittedChange, after: &ContentRecord) -> bool {
    assert!(result["isError"] == false, "expected an accepted write receipt");
    let receipt = &result["structuredContent"];
    assert!(receipt["operation_id"] == event.operation_id, "unexpected operation ID");
    let rows = receipt["records"].as_array().expect("missing receipt records");
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["target"] == json!(after.target) && rows[0]["revision"] == after.revision,
        "receipt did not identify the committed revision");
    receipt["replayed"].as_bool().expect("missing replay status")
}

fn assert_no_event(events: &mut async_mpsc::UnboundedReceiver<CommittedChange>) {
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)), "unexpected commit event or closed channel");
}

fn assert_history_rows(conn: &Connection, count: usize) {
    for sql in ["SELECT count(*) FROM agent_operations", "SELECT count(*) FROM agent_revisions"] {
        assert_eq!(conn.query_row(sql, [], |row| row.get::<_, usize>(0)).unwrap(), count, "{sql}");
    }
}

fn quick_check(conn: &Connection) {
    let status: String = conn.pragma_query_value(None, "quick_check", |row| row.get(0)).unwrap();
    assert!(status == "ok", "SQLite quick_check failed");
}

async fn undo(
    runtime: &Runtime,
    events: &mut async_mpsc::UnboundedReceiver<CommittedChange>,
    commit: CommittedChange,
    target: &RecordRef,
) {
    let receipt = runtime.undo(commit.operation_id, Some(target.clone())).await
        .expect("manual recovery failed");
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    let event = events.recv().await.expect("manual recovery did not publish an event");
    assert!(receipt["operation_id"] == event.operation_id && event.targets == [target.clone()],
        "manual recovery published the wrong change");
    assert_no_event(events);
}

#[tokio::test]
async fn mcp_ipc_sqlite_full_recovers_same_request() {
    for mode in ["DELETE", "WAL"] {
        timeout(CASE_DEADLINE, sqlite_full_case(mode)).await
            .unwrap_or_else(|_| panic!("SQLite FULL regression timed out in {mode} mode"));
    }
}

async fn sqlite_full_case(mode: &str) {
    let mut f = WriteFixture::new().await;
    let target = f.visible_target();
    let original = record(&f, &target);
    let mut io = connect(&f, &f.address, 7).await;
    let payload = "🧪База".repeat(16_000);
    // The small first mutation must also roll back if the following one cannot fit.
    let frame = edit_frame(2, &original, &["Small edit", &payload]);
    let (backup_path, original_limit) = {
        let db = f.db.lock_recover();
        let actual: String = db.query_row(&format!("PRAGMA journal_mode={mode}"), [], |row| row.get(0)).unwrap();
        assert!(actual.eq_ignore_ascii_case(mode), "could not enable {mode} journal mode");
        let backup_path = backup::ensure_daily_backup(&db, &f.root.path().canonicalize().unwrap().join("agent-backups"))
            .expect("could not create verified recovery backup");
        let pages: usize = db.pragma_query_value(None, "page_count", |row| row.get(0)).unwrap();
        let free: usize = db.pragma_query_value(None, "freelist_count", |row| row.get(0)).unwrap();
        let page_size: usize = db.pragma_query_value(None, "page_size", |row| row.get(0)).unwrap();
        let original_limit: i64 = db.pragma_query_value(None, "max_page_count", |row| row.get(0)).unwrap();
        // Leave room for another small backup registration if UTC midnight intervenes,
        // while still making it impossible to store the edit.
        let headroom = 4;
        assert!(payload.len() > (free + headroom + 1) * page_size, "fixture cannot force SQLite FULL");
        let limit: usize = db.query_row(&format!("PRAGMA max_page_count={}", pages + headroom), [], |row| row.get(0)).unwrap();
        assert_eq!(limit, pages + headroom);
        (backup_path, original_limit)
    };

    send(&mut io, &frame).await;
    let denied = result(&mut io, 2).await;
    assert!(denied["isError"] == true && denied["structuredContent"]["code"] == "storage",
        "SQLite FULL did not return a storage error in {mode} mode");
    assert_no_event(&mut f.events);
    {
        let db = f.db.lock_recover();
        assert!(db.is_autocommit(), "failed IPC write left a transaction open");
        assert!(get_record(&db, &target).unwrap() == original, "failed IPC write changed content or revision");
        assert_history_rows(&db, 0);
        quick_check(&db);
        // IPC deliberately hides SQLite result codes; confirm this ceiling caused SQLITE_FULL.
        let probe = db.execute("UPDATE notes SET content=?1 WHERE uuid=?2", params![payload, target.uuid]);
        assert!(matches!(probe, Err(e) if e.sqlite_error_code() == Some(ErrorCode::DiskFull)),
            "fixture did not produce SQLITE_FULL in {mode} mode");
        assert!(db.is_autocommit());
        let restored: i64 = db.query_row(&format!("PRAGMA max_page_count={original_limit}"), [], |row| row.get(0)).unwrap();
        assert_eq!(restored, original_limit);
    }
    {
        let backup = Connection::open_with_flags(backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert!(get_record(&backup, &target).unwrap() == original, "backup did not preserve the pre-write record");
        quick_check(&backup);
    }

    send(&mut io, &frame).await;
    let accepted = result(&mut io, 2).await;
    let committed = f.events.recv().await.expect("retry did not publish a commit");
    assert!(committed.targets == [target.clone()], "unexpected retry event target");
    let updated = record(&f, &target);
    assert!(updated.fields["content"] == payload && updated.revision != original.revision,
        "successful retry did not persist the edit");
    assert!(!check_receipt(&accepted, &committed, &updated));

    send(&mut io, &frame).await;
    assert!(check_receipt(&result(&mut io, 2).await, &committed, &updated));
    assert_no_event(&mut f.events);
    assert_history_rows(&f.db.lock_recover(), 1);
    assert!(record(&f, &target) == updated, "replay changed the committed revision");

    undo(&f.runtime, &mut f.events, committed, &target).await;
    f.runtime.stop().await;
    drop(io);
    let WriteFixture { root, runtime, db, .. } = f;
    drop(runtime);
    drop(db);
    let reopened = Connection::open_with_flags(root.path().join("profile.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(get_record(&reopened, &target).unwrap().fields == original.fields, "reopened record did not reflect the undo");
    assert_history_rows(&reopened, 2);
    quick_check(&reopened);
}

#[derive(Clone, Copy, Debug)]
enum Shutdown {
    Revoke,
    Disable,
    Exit,
}

impl Shutdown {
    async fn apply(self, runtime: &Runtime) {
        match self {
            Self::Revoke => { runtime.revoke().await.expect("revoke failed"); }
            Self::Disable => {
                runtime.configure(SettingsInput {
                    enabled: false, modules: vec!["notes".into()], note_folder_uuids: Vec::new(),
                }).await.expect("disable failed");
            }
            Self::Exit => runtime.stop().await,
        }
    }

    async fn wait_until_fenced(self, f: &WriteFixture, runtime: &Runtime) {
        let closing = runtime.close_flag();
        loop {
            let fenced = match self {
                Self::Revoke | Self::Disable => !permissions::settings(&f.db.lock_recover()).unwrap().has_credential,
                Self::Exit => closing.load(Ordering::Acquire),
            };
            if fenced {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
}

fn peer_closed(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted)
}

async fn assert_late_write_denied(io: &mut UnixStream, id: u64) {
    let mut bytes = Vec::new();
    let read = io.take((crate::agent::protocol::MAX_FRAME_BYTES + 5) as u64).read_to_end(&mut bytes).await;
    assert!(read.is_ok() || read.as_ref().is_err_and(peer_closed), "unexpected IPC read failure");
    // Cancellation can also close the stream part way through sending a denial.
    if let Some(header) = bytes.get(..4) {
        let len = u32::from_be_bytes(header.try_into().unwrap()) as usize;
        if bytes.len() - 4 >= len {
            let rpc: Value = serde_json::from_slice(&bytes[4..]).expect("invalid terminal IPC frame");
            assert!(bytes.len() - 4 == len && rpc["id"] == id && rpc["error"]["code"] == -32001,
                "late write received something other than denial");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn mcp_ipc_concurrent_replay_and_shutdown() {
    for shutdown in [Shutdown::Revoke, Shutdown::Disable, Shutdown::Exit] {
        timeout(CASE_DEADLINE, concurrent_case(shutdown)).await
            .unwrap_or_else(|_| panic!("IPC concurrency regression timed out during {shutdown:?}"));
    }
}

async fn concurrent_case(shutdown: Shutdown) {
    let f = WriteFixture::new().await;
    f.runtime.stop().await;
    // Reuse the reviewed fixture DB and credential with a listener whose hook we can gate.
    let runtime = Runtime::new(f.db.clone(), Some(f.root.path().canonicalize().unwrap().join("pressure")));
    let (publish, mut events) = async_mpsc::unbounded_channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(Some(wait));
    let published = AtomicUsize::new(0);
    runtime.set_commit_hook(Arc::new(move |event| {
        let gate = (published.fetch_add(1, Ordering::Relaxed) == 1)
            .then(|| wait.lock().unwrap().take().unwrap());
        let _ = publish.send(event);
        if let Some(gate) = gate {
            // Dropping the test future closes the channel even on panic or timeout.
            assert!(!matches!(gate.recv_timeout(CASE_DEADLINE), Err(mpsc::RecvTimeoutError::Timeout)),
                "test did not release its post-commit hook");
        }
    }));
    let address = runtime.reconcile().await.unwrap().endpoint.expect("no IPC endpoint");
    let mut peers = [
        connect(&f, &address, 0).await, connect(&f, &address, 1).await,
        connect(&f, &address, 2).await, connect(&f, &address, 3).await,
    ];
    let mut fifth = UnixStream::connect(&address).await.unwrap();
    send(&mut fifth, &[8; 32]).await;
    assert!(timeout(NO_PROGRESS, fifth.read_u8()).await.is_err(), "fifth client was served above the limit");

    let target = f.visible_target();
    let before = record(&f, &target);
    let first = edit_frame(2, &before, &["First edit"]);
    let [a, b, c, d] = &mut peers;
    tokio::join!(send(a, &first), send(b, &first), send(c, &first), send(d, &first));
    let first_event = events.recv().await.expect("first operation did not commit");
    let first_record = record(&f, &target);
    assert!(first_record.fields["content"] == "First edit" && first_record.revision != before.revision,
        "first operation did not persist its edit");
    let mut replays = 0;
    for peer in &mut peers {
        if check_receipt(&result(peer, 2).await, &first_event, &first_record) {
            replays += 1;
        }
    }
    assert_eq!(replays, 3);
    assert!(first_event.targets == [target.clone()], "unexpected first event target");
    assert_no_event(&mut events);
    assert_history_rows(&f.db.lock_recover(), 1);

    // Show that the fifth client really was queued: release a permit and read its challenge.
    let [mut writer, mut late_a, mut late_b, extra] = peers;
    drop(extra);
    assert_eq!(super::bytes_reply(&mut fifth).await.len(), 64);
    drop(fifth);

    let second = edit_frame(3, &first_record, &["Second edit"]);
    send(&mut writer, &second).await;
    let second_event = events.recv().await.expect("second operation did not reach publication");
    assert!(second_event.operation_id != first_event.operation_id && second_event.targets == [target.clone()],
        "unexpected second event");
    let second_record = record(&f, &target);
    assert!(second_record.fields["content"] == "Second edit" && second_record.revision != first_record.revision,
        "second edit was not durable before publication");
    assert_history_rows(&f.db.lock_recover(), 2);

    // Send all but the last byte of a new, otherwise valid edit of the current revision.
    let late = edit_frame(4, &second_record, &["Late edit"]);
    let (last, prefix) = late.split_last().unwrap();
    for peer in [&mut late_a, &mut late_b] {
        peer.write_u32(late.len() as u32).await.unwrap();
        peer.write_all(prefix).await.unwrap();
    }
    let mut control = std::pin::pin!(shutdown.apply(&runtime));
    tokio::select! { biased;
        _ = &mut control => panic!("{shutdown:?} returned before the commit hook was released"),
        _ = shutdown.wait_until_fenced(&f, &runtime) => {},
    }
    for peer in [&mut late_a, &mut late_b] {
        let write = peer.write_all(&[*last]).await;
        assert!(write.is_ok() || write.as_ref().is_err_and(peer_closed), "unexpected late-write transport error");
    }
    assert!(timeout(NO_PROGRESS, &mut control).await.is_err(), "{shutdown:?} did not drain the commit hook");
    release.send(()).expect("commit hook ended before shutdown could drain it");
    control.await;

    for peer in [&mut late_a, &mut late_b] {
        assert_late_write_denied(peer, 4).await;
    }
    drop(writer); // Its operation was already committed; the response may have been lost.
    assert!(UnixStream::connect(&address).await.is_err(), "listener still reachable after {shutdown:?}");
    let status = runtime.status().await.unwrap();
    assert!(status.endpoint.is_none());
    assert_eq!(status.enabled, !matches!(shutdown, Shutdown::Disable));
    assert_eq!(status.has_credential, matches!(shutdown, Shutdown::Exit));
    assert_no_event(&mut events);
    assert_history_rows(&f.db.lock_recover(), 2);
    assert!(record(&f, &target) == second_record, "late edit changed the accepted revision");

    if !matches!(shutdown, Shutdown::Exit) {
        undo(&runtime, &mut events, second_event, &target).await;
        assert!(record(&f, &target).fields == first_record.fields, "manual undo did not recover the preceding text");
        assert_history_rows(&f.db.lock_recover(), 3);
        runtime.stop().await;
    }
}
