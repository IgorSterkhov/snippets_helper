use std::{
    io::Read,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn spawn(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = &mut command;
    command
}

struct Bridge(Child);

impl Bridge {
    fn start(endpoint: &std::path::Path, token: Option<&str>) -> Self {
        let mut command = spawn(env!("CARGO_BIN_EXE_keyboard-helper-mcp"));
        command
            .arg("--endpoint")
            .arg(endpoint)
            .env_remove("KEYBOARD_HELPER_MCP_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = token {
            command.env("KEYBOARD_HELPER_MCP_TOKEN", token);
        }
        Self(command.spawn().expect("bridge launches"))
    }

    fn wait(&mut self) -> ExitStatus {
        self.wait_for(Duration::from_secs(3))
    }

    fn wait_for(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "bridge did not exit promptly");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn output(&mut self) -> (String, String) {
        let mut out = String::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let mut err = String::new();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (out, err)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn rejects_non_app_endpoint_without_leaking_inputs() {
    let endpoint = std::path::Path::new(r"\\server\pipe\McpPathMustNotBeLogged");
    let mut bridge = Bridge::start(endpoint, Some(TEST_TOKEN));
    assert!(!bridge.wait().success());
    let (out, err) = bridge.output();
    assert!(out.is_empty());
    assert!(!err.is_empty());
    assert!(!err.contains(TEST_TOKEN));
    assert!(!err.contains("McpPathMustNotBeLogged"));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use hmac::{Hmac, Mac};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{
        fs::{self, Permissions},
        io::Write,
        net::Shutdown,
        os::unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
        path::PathBuf,
    };

    const MAX_FRAME: usize = 1024 * 1024;
    const CASE_CONTENT: &str = "PRIVATE_Проверка_📝";

    impl Bridge {
        fn input(&mut self, data: impl AsRef<[u8]>) {
            self.0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(data.as_ref())
                .unwrap();
        }

        fn end_input(&mut self) {
            drop(self.0.stdin.take());
        }
    }

    struct Endpoint {
        _dir: tempfile::TempDir,
        path: PathBuf,
        listener: UnixListener,
    }

    impl Endpoint {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
            let path = dir.path().canonicalize().unwrap().join("mcp.sock");
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
            listener.set_nonblocking(true).unwrap();
            Self {
                _dir: dir,
                path,
                listener,
            }
        }

        fn accept(&self) -> UnixStream {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        return stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "bridge did not connect");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            }
        }

        fn start(&self) -> (Bridge, UnixStream) {
            let bridge = Bridge::start(&self.path, Some(TEST_TOKEN));
            let mut stream = self.accept();
            authenticate(&mut stream);
            (bridge, stream)
        }
    }

    fn frame_in(stream: &mut UnixStream) -> Vec<u8> {
        let mut size = [0; 4];
        stream.read_exact(&mut size).unwrap();
        let size = u32::from_be_bytes(size) as usize;
        assert!(size <= MAX_FRAME);
        let mut bytes = vec![0; size];
        stream.read_exact(&mut bytes).unwrap();
        bytes
    }

    fn frame_out(stream: &mut UnixStream, bytes: &[u8]) {
        stream
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(bytes).unwrap();
    }

    fn mac(role: &[u8], client: &[u8], server: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&Sha256::digest(TEST_TOKEN)).unwrap();
        mac.update(b"keyboard-helper-mcp-ipc-v1\0");
        mac.update(role);
        mac.update(client);
        mac.update(server);
        mac
    }

    fn authenticate(stream: &mut UnixStream) {
        let client_nonce = frame_in(stream);
        assert_eq!(client_nonce.len(), 32);
        let mut challenge = [0xA7; 64];
        let server_mac = mac(b"server\0", &client_nonce, &challenge[..32])
            .finalize()
            .into_bytes();
        challenge[32..].copy_from_slice(&server_mac);
        frame_out(stream, &challenge);
        let proof = frame_in(stream);
        mac(b"client\0", &client_nonce, &challenge[..32])
            .verify_slice(&proof)
            .unwrap();
        frame_out(stream, b"");
    }

    fn request(stream: &mut UnixStream) -> Value {
        serde_json::from_slice(&frame_in(stream)).unwrap()
    }

    fn assert_quiet_failure(bridge: &mut Bridge) -> String {
        assert!(!bridge.wait().success());
        let (out, err) = bridge.output();
        assert!(out.is_empty());
        assert!(!err.is_empty());
        assert!(!err.contains(TEST_TOKEN));
        assert!(!err.contains(CASE_CONTENT));
        err
    }

    #[test]
    fn forwards_initialize_notification_and_ping_then_drains_final_reply() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":CASE_CONTENT,"version":"test"}}});
        let notification = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let ping = json!({"jsonrpc":"2.0","id":"last","method":"ping"});
        bridge.input(format!("{initialize}\r\n{notification}\n{ping}\n"));
        bridge.end_input();
        assert_eq!(request(&mut stream), initialize);
        frame_out(
            &mut stream,
            br#"{
            "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-11-25"}
        }"#,
        );
        assert_eq!(request(&mut stream), notification);
        frame_out(&mut stream, b"");
        assert_eq!(request(&mut stream), ping);
        // EOF has already arrived by the time the final response becomes available.
        frame_out(&mut stream, br#"{"jsonrpc":"2.0","id":"last","result":{}}"#);
        assert!(bridge.wait().success());
        let (out, err) = bridge.output();
        assert!(err.is_empty());
        assert!(out.ends_with('\n'));
        let output: Vec<Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            output,
            vec![
                json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}),
                json!({"jsonrpc":"2.0","id":"last","result":{}})
            ]
        );
        for (line, value) in out.lines().zip(output) {
            assert_eq!(line, value.to_string());
        }
    }

    #[test]
    fn rejects_server_without_valid_proof_before_sending_client_proof_or_content() {
        let endpoint = Endpoint::new();
        let mut bridge = Bridge::start(&endpoint.path, Some(TEST_TOKEN));
        let mut stream = endpoint.accept();
        assert_eq!(frame_in(&mut stream).len(), 32);
        frame_out(&mut stream, &[0xBB; 64]);
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
        assert!(assert_quiet_failure(&mut bridge).contains("authenticate"));
    }

    #[test]
    fn stopped_app_reports_diagnostic_without_creating_an_endpoint() {
        let endpoint = Endpoint::new();
        let missing = endpoint.path.with_file_name("missing").join("mcp.sock");
        let mut bridge = Bridge::start(&missing, Some(TEST_TOKEN));
        assert!(assert_quiet_failure(&mut bridge).contains("unavailable"));
        assert!(!missing.parent().unwrap().exists());
    }

    #[test]
    fn refuses_to_connect_with_missing_token() {
        let endpoint = Endpoint::new();
        let mut bridge = Bridge::start(&endpoint.path, None);
        assert!(assert_quiet_failure(&mut bridge).contains("KEYBOARD_HELPER_MCP_TOKEN"));
        assert_eq!(
            endpoint.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn rejects_socket_path_through_symlink() {
        let endpoint = Endpoint::new();
        let other = tempfile::tempdir().unwrap();
        let link = other.path().canonicalize().unwrap().join("mcp.sock");
        std::os::unix::fs::symlink(&endpoint.path, &link).unwrap();
        let mut bridge = Bridge::start(&link, Some(TEST_TOKEN));
        assert_quiet_failure(&mut bridge);
        assert_eq!(
            endpoint.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn oversized_stdin_line_never_reaches_local_server() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        // No newline: the bridge must stop reading on the first oversized line.
        let _ = bridge
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&vec![b'x'; MAX_FRAME + 2]);
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
        assert!(assert_quiet_failure(&mut bridge).contains("size limit"));
    }

    #[test]
    fn oversized_reply_header_fails_without_waiting_for_payload() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        bridge.input(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n");
        assert_eq!(request(&mut stream)["id"], 7);
        stream
            .write_all(&((MAX_FRAME + 1) as u32).to_be_bytes())
            .unwrap();
        assert!(assert_quiet_failure(&mut bridge).contains("outcome is unknown"));
    }

    #[test]
    fn mismatched_reply_id_is_not_forwarded_and_stops_following_requests() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        let first = json!({"jsonrpc":"2.0","id":"first","method":"ping"});
        let second = json!({"jsonrpc":"2.0","id":"second","method":"ping"});
        bridge.input(format!("{first}\n{second}\n"));
        assert_eq!(request(&mut stream), first);
        frame_out(
            &mut stream,
            br#"{"jsonrpc":"2.0","id":"second","result":{}}"#,
        );
        assert_eq!(
            stream.read(&mut [0; 1]).unwrap(),
            0,
            "invalid reply must stop forwarding"
        );
        assert!(assert_quiet_failure(&mut bridge).contains("outcome is unknown"));
    }

    #[test]
    fn forwards_null_id_error_when_request_id_is_invalid() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        let invalid = json!({"jsonrpc":"2.0","id":CASE_CONTENT.repeat(256),"method":"ping"});
        bridge.input(format!("{invalid}\n"));
        bridge.end_input();
        assert_eq!(request(&mut stream), invalid);
        let error = br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request ID"}}"#;
        frame_out(&mut stream, error);
        assert!(bridge.wait().success());
        let (out, stderr) = bridge.output();
        assert!(stderr.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            serde_json::from_slice::<Value>(error).unwrap()
        );
    }

    fn assert_invalid_response(request: &[u8], response: &[u8]) {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        bridge.input(request);
        bridge.input(b"\n");
        bridge.end_input();
        assert_eq!(frame_in(&mut stream), request);
        frame_out(&mut stream, response);
        assert!(assert_quiet_failure(&mut bridge).contains("outcome is unknown"));
    }

    const PING: &[u8] = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

    #[test]
    fn rejects_response_with_method() {
        assert_invalid_response(
            PING,
            br#"{"jsonrpc":"2.0","id":1,"result":{},"method":"ping"}"#,
        );
    }

    #[test]
    fn rejects_response_with_noninteger_error_code() {
        assert_invalid_response(
            PING,
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-1.5,"message":"Bad code"}}"#,
        );
    }

    #[test]
    fn rejects_response_with_nonstring_error_message() {
        assert_invalid_response(
            PING,
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":{}}}"#,
        );
    }

    #[test]
    fn rejects_success_response_with_null_id() {
        assert_invalid_response(b"bad JSON", br#"{"jsonrpc":"2.0","id":null,"result":{}}"#);
    }

    #[test]
    fn disconnect_with_request_in_flight_does_not_retry() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        let call = json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"mcp_write","arguments":{"note":CASE_CONTENT}}});
        bridge.input(format!("{call}\n{call}\n"));
        assert_eq!(request(&mut stream), call);
        stream.shutdown(Shutdown::Both).unwrap();
        assert!(assert_quiet_failure(&mut bridge).contains("outcome is unknown"));
        assert_eq!(
            endpoint.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn idle_disconnect_exits_with_stdin_still_open() {
        let endpoint = Endpoint::new();
        let (mut bridge, stream) = endpoint.start();
        drop(stream);
        assert!(assert_quiet_failure(&mut bridge).contains("disconnected"));
    }

    #[test]
    fn disconnect_interrupts_stalled_stdout() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        let response =
            json!({"jsonrpc":"2.0","id":1,"result":{"text":"x".repeat(768 * 1024)}}).to_string();
        bridge.input(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        assert_eq!(request(&mut stream)["id"], 1);
        frame_out(&mut stream, response.as_bytes());
        // Leave stdout open but unread. A 768 KiB line fills the child pipe.
        thread::sleep(Duration::from_millis(100));
        assert!(bridge.0.try_wait().unwrap().is_none());
        drop(stream);
        assert!(!bridge.wait().success());
        let (out, err) = bridge.output();
        assert!(out.len() < response.len());
        assert!(err.contains("disconnected"));
    }

    #[test]
    fn absent_stdout_reader_cannot_hold_bridge_open_indefinitely() {
        let endpoint = Endpoint::new();
        let (mut bridge, mut stream) = endpoint.start();
        let response =
            json!({"jsonrpc":"2.0","id":1,"result":{"text":"x".repeat(768 * 1024)}}).to_string();
        bridge.input(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        assert_eq!(request(&mut stream)["id"], 1);
        frame_out(&mut stream, response.as_bytes());
        assert!(!bridge.wait_for(Duration::from_secs(8)).success());
        let (out, err) = bridge.output();
        assert!(out.len() < response.len());
        assert!(err.contains("stdout"));
    }
}
