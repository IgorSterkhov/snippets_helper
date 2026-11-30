//! Standalone stdio transport for the Keyboard Helper desktop app.

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::timeout,
};
use zeroize::Zeroizing;

const MAX_FRAME: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);
const FINAL_REPLY_GRACE: Duration = Duration::from_millis(150);
const USAGE: &str = "Usage: keyboard-helper-mcp --endpoint <local application endpoint>";
const ENDPOINT: &str = "Invalid local application endpoint";
const UNAVAILABLE: &str =
    "Desktop MCP endpoint is unavailable; start the desktop app and enable MCP";
const AUTH: &str =
    "Could not authenticate the desktop MCP connection; check the app and credential";
const TOKEN: &str = "Set KEYBOARD_HELPER_MCP_TOKEN to the credential issued by the desktop app";
const DISCONNECTED: &str = "Desktop MCP connection disconnected";
const UNEXPECTED: &str = "Unexpected data from the desktop MCP connection";
const UNKNOWN: &str =
    "No valid reply after sending a desktop request; the outcome is unknown. Do not blindly retry";
const OUTPUT: &str =
    "Could not deliver the desktop reply to stdout; do not blindly retry the request";

type Result<T> = std::result::Result<T, &'static str>;

/// All errors returned to the CLI are static. Never print a platform, JSON,
/// or transport error, since any may quote untrusted input.
pub fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--endpoint")) {
        return Err(USAGE);
    }
    let endpoint = PathBuf::from(args.next().ok_or(USAGE)?);
    if args.next().is_some() {
        return Err(USAGE);
    }
    let key = {
        let secret = Zeroizing::new(env::var("KEYBOARD_HELPER_MCP_TOKEN").map_err(|_| TOKEN)?);
        if secret.len() != 64 || !secret.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(TOKEN);
        }
        Zeroizing::new(<[u8; 32]>::from(Sha256::digest(secret.as_bytes())))
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| "Could not start desktop MCP helper")?;
    runtime.block_on(async move {
        let mut stream = connect(&endpoint).await?;
        timeout(DEADLINE, authenticate(&mut stream, &key))
            .await
            .map_err(|_| AUTH)?
            .map_err(|_| AUTH)?;
        drop(key);
        forward(stream).await
    })
}

#[cfg(unix)]
async fn connect(path: &Path) -> Result<tokio::net::UnixStream> {
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
        path::Component,
    };

    if !path.is_absolute()
        || path.file_name() != Some(std::ffi::OsStr::new("mcp.sock"))
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(ENDPOINT);
    }
    let directory = path.parent().ok_or(ENDPOINT)?;
    // Same ownership constraints as the application's listener. No cross-user
    // writable ancestor except root-owned sticky directories (e.g. /tmp).
    let uid = unsafe { libc::geteuid() };
    for ancestor in directory.ancestors() {
        let meta = fs::symlink_metadata(ancestor).map_err(|_| UNAVAILABLE)?;
        if !meta.is_dir()
            || (meta.uid() != uid && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && !(meta.uid() == 0 && meta.mode() & 0o1000 != 0))
            || (ancestor == directory && (meta.uid() != uid || meta.mode() & 0o777 != 0o700))
        {
            return Err(ENDPOINT);
        }
    }
    let meta = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
    if !meta.file_type().is_socket()
        || meta.uid() != uid
        || meta.mode() & 0o777 != 0o600
        || meta.nlink() != 1
    {
        return Err(ENDPOINT);
    }
    timeout(DEADLINE, tokio::net::UnixStream::connect(path))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)
}

#[cfg(windows)]
async fn connect(path: &Path) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    let name = path.to_str().ok_or(ENDPOINT)?;
    let profile = name
        .strip_prefix(r"\\.\pipe\keyboard-helper-mcp-")
        .ok_or(ENDPOINT)?;
    let uuid = uuid::Uuid::parse_str(profile).map_err(|_| ENDPOINT)?;
    if uuid.hyphenated().to_string() != profile {
        return Err(ENDPOINT);
    }
    // An unverified named-pipe server must not impersonate this process.
    ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)
        .map_err(|_| UNAVAILABLE)
}

async fn authenticate(
    io: &mut (impl AsyncRead + AsyncWrite + Unpin),
    key: &[u8; 32],
) -> io::Result<()> {
    let mut client = [0; 32];
    getrandom::fill(&mut client).map_err(|_| io::ErrorKind::Other)?;
    write_frame(io, &client).await?;
    let challenge = read_frame(io, 64).await?;
    if challenge.len() != 64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (server, proof) = challenge.split_at(32);
    handshake_mac(key, b"server\0", &client, server)
        .verify_slice(proof)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    let proof = handshake_mac(key, b"client\0", &client, server)
        .finalize()
        .into_bytes();
    write_frame(io, &proof).await?;
    if !read_frame(io, 0).await?.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn handshake_mac(key: &[u8; 32], role: &[u8], client: &[u8], server: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a 32-byte key");
    mac.update(b"keyboard-helper-mcp-ipc-v1\0");
    mac.update(role);
    mac.update(client);
    mac.update(server);
    mac
}

async fn read_frame(io: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let len = io.read_u32().await? as usize;
    if len > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    io.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn write_frame(io: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    io.write_u32(bytes.len() as u32).await?;
    io.write_all(bytes).await?;
    io.flush().await
}

async fn forward(stream: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut input = stdin_worker()?;
    let output = stdout_worker()?;
    loop {
        let next = tokio::select! {
            biased;
            error = watch_peer(&mut reader) => return Err(error),
            next = input.recv() => next,
        };
        let request = match next {
            None => return Ok(()),
            Some(request) => request?,
        };
        let expected = expected_reply(&request);
        // Once we start transmitting, even failure to finish the write does
        // not prove the app failed to receive/process it. No reconnect/replay.
        timeout(DEADLINE, write_frame(&mut writer, &request))
            .await
            .map_err(|_| UNKNOWN)?
            .map_err(|_| UNKNOWN)?;
        let reply = timeout(DEADLINE, read_frame(&mut reader, MAX_FRAME))
            .await
            .map_err(|_| UNKNOWN)?
            .map_err(|_| UNKNOWN)?;
        let line = match expected {
            ExpectedReply::Notification if reply.is_empty() => continue,
            ExpectedReply::Notification => return Err(UNKNOWN),
            ExpectedReply::Id(id) => response_line(&reply, &id)?,
        };
        let (done, mut delivered) = oneshot::channel();
        output.try_send((line, done)).map_err(|_| OUTPUT)?;
        tokio::select! {
            biased;
            result = &mut delivered => result.map_err(|_| OUTPUT)?.map_err(|_| OUTPUT)?,
            error = watch_peer(&mut reader) => {
                // The app can intentionally close after a final response (e.g.
                // revocation). Give a healthy stdout a bounded chance to flush.
                let _ = timeout(FINAL_REPLY_GRACE, &mut delivered).await;
                return Err(error);
            }
            _ = tokio::time::sleep(DEADLINE) => return Err(OUTPUT),
        }
    }
}

async fn watch_peer(io: &mut (impl AsyncRead + Unpin)) -> &'static str {
    // No data is legal until after a request. Read is cancellation-safe when
    // the other select branch wins (stdin arrives or stdout has flushed).
    match io.read(&mut [0]).await {
        Ok(0) | Err(_) => DISCONNECTED,
        Ok(_) => UNEXPECTED,
    }
}

enum ExpectedReply {
    Notification,
    Id(Value),
}

fn expected_reply(bytes: &[u8]) -> ExpectedReply {
    // Match the app's ID and notification rules without changing the wire
    // payload. Invalid messages without a valid ID receive a null-ID error.
    let Ok(Value::Object(mut request)) = serde_json::from_slice(bytes) else {
        return ExpectedReply::Id(Value::Null);
    };
    match request.remove("id") {
        Some(id) if id.is_i64() || id.is_u64() || id.as_str().is_some_and(|s| s.len() <= 256) => {
            ExpectedReply::Id(id)
        }
        None if request.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && request.get("method").is_some_and(Value::is_string) =>
        {
            ExpectedReply::Notification
        }
        _ => ExpectedReply::Id(Value::Null),
    }
}

fn response_line(bytes: &[u8], id: &Value) -> Result<Vec<u8>> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| UNKNOWN)?;
    let valid_payload = match (value.get("result"), value.get("error")) {
        (Some(_), None) => !id.is_null(),
        (None, Some(error)) => {
            error
                .get("code")
                .is_some_and(|code| code.is_i64() || code.is_u64())
                && error.get("message").is_some_and(Value::is_string)
        }
        _ => false,
    };
    if value["jsonrpc"] != "2.0"
        || value.get("id") != Some(id)
        || value.get("method").is_some()
        || !valid_payload
    {
        return Err(UNKNOWN);
    }
    let mut line = serde_json::to_vec(&value).map_err(|_| UNKNOWN)?;
    if line.len() > MAX_FRAME {
        return Err(UNKNOWN);
    }
    line.push(b'\n');
    Ok(line)
}

// OS stdio can block indefinitely and Tokio's stdin uses an uninterruptible
// blocking read. Dedicated process-owned threads keep both handles off the
// runtime; the CLI exits without joining them if the connection goes away.
fn stdin_worker() -> Result<mpsc::Receiver<Result<Vec<u8>>>> {
    let (send, receive) = mpsc::channel(1);
    thread::Builder::new()
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                match bounded_line(&mut stdin) {
                    Ok(Some(line)) if line.is_empty() => continue,
                    Ok(Some(line)) => {
                        if send.blocking_send(Ok(line)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(error) => {
                        let _ = send.blocking_send(Err(error));
                        return;
                    }
                }
            }
        })
        .map_err(|_| "Could not start stdin worker")?;
    Ok(receive)
}

fn bounded_line(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    // Read at most the payload plus CRLF; never buffer an unbounded line.
    let size = reader
        .take((MAX_FRAME + 2) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| "Could not read stdin")?;
    if size == 0 {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.len() > MAX_FRAME {
        return Err("MCP input exceeds the size limit");
    }
    Ok(Some(bytes))
}

type OutputJob = (Vec<u8>, oneshot::Sender<io::Result<()>>);

fn stdout_worker() -> Result<mpsc::Sender<OutputJob>> {
    let (send, mut receive) = mpsc::channel::<OutputJob>(1);
    thread::Builder::new()
        .spawn(move || {
            let mut stdout = io::stdout().lock();
            while let Some((line, done)) = receive.blocking_recv() {
                let result = stdout.write_all(&line).and_then(|()| stdout.flush());
                let failed = result.is_err();
                if done.send(result).is_err() || failed {
                    return;
                }
            }
        })
        .map_err(|_| "Could not start stdout worker")?;
    Ok(send)
}
