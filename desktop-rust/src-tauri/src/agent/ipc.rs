//! Private, application-owned stream endpoint. This module is not started
//! automatically; the trusted app lifecycle will own its Endpoint handle.
use super::{
    dispatch::CommitHook,
    permissions,
    protocol::{Peer, MAX_FRAME_BYTES},
};
use crate::db::DbState;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{io, sync::{Arc, atomic::{AtomicBool, Ordering}}, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{oneshot, watch, OwnedSemaphorePermit, Semaphore},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const CLIENTS: usize = 4;
const NONCE_BYTES: usize = 32;
const IO_DEADLINE: Duration = Duration::from_secs(5);
const IDLE_DEADLINE: Duration = Duration::from_secs(300);

pub(super) struct Endpoint {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    credential_generation: watch::Sender<u64>,
    accepting: Arc<AtomicBool>,
}

impl Endpoint {
    pub fn is_running(&self) -> bool {
        !self.task.is_finished()
    }

    pub fn revoke_clients(&self) {
        self.credential_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    fn signal_stop(&mut self) {
        self.accepting.store(false, Ordering::Release);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    pub async fn shutdown(mut self) {
        self.signal_stop();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid MCP frame")
}
fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "MCP access denied")
}

// Private bridge wire: u32 big-endian length + payload. Mutual proof first;
// then one UTF-8 JSON response for each request (empty for notifications).
// The stdio bridge must not copy empty frames to stdout.
async fn receive(
    io: &mut (impl AsyncRead + Unpin),
    cap: usize,
    idle: Duration,
) -> io::Result<Vec<u8>> {
    let first = timeout(idle, io.read_u8()).await??;
    timeout(IO_DEADLINE, async {
        let mut header = [first, 0, 0, 0];
        io.read_exact(&mut header[1..]).await?;
        let len = u32::from_be_bytes(header) as usize;
        if len == 0 || len > cap {
            return Err(invalid());
        }
        let mut buf = vec![0; len];
        io.read_exact(&mut buf).await?;
        Ok(buf)
    })
    .await?
}

async fn send(io: &mut (impl AsyncWrite + Unpin), buf: &[u8]) -> io::Result<()> {
    if buf.len() > MAX_FRAME_BYTES {
        return Err(invalid());
    }
    timeout(IO_DEADLINE, async {
        io.write_u32(buf.len() as u32).await?;
        io.write_all(buf).await?;
        io.flush().await
    })
    .await?
}

async fn blocking<T: Send + 'static>(
    permit: &Arc<OwnedSemaphorePermit>,
    f: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    // If the async connection is cancelled, a blocking DB read may still be
    // finishing. Its lease continues to count against the endpoint cap.
    let permit = permit.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|_| invalid())
}

async fn serve(
    mut io: impl AsyncRead + AsyncWrite + Unpin,
    db: Arc<DbState>,
    permit: OwnedSemaphorePermit,
    dispatch: Dispatch,
) -> io::Result<()> {
    let permit = Arc::new(permit);
    let client_nonce: [u8; NONCE_BYTES] = receive(&mut io, NONCE_BYTES, IO_DEADLINE)
        .await?
        .try_into()
        .map_err(|_| denied())?;
    let (session, key) = blocking(&permit, {
        let db = db.clone();
        move || permissions::active_key(&db.lock_recover()).map_err(|_| denied())
    })
    .await??;
    let mut server_nonce = [0u8; NONCE_BYTES];
    server_nonce[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    server_nonce[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let mut challenge = [0u8; NONCE_BYTES * 2];
    challenge[..NONCE_BYTES].copy_from_slice(&server_nonce);
    challenge[NONCE_BYTES..].copy_from_slice(
        &handshake_mac(&key, b"server\0", &client_nonce, &server_nonce)
            .finalize()
            .into_bytes(),
    );
    send(&mut io, &challenge).await?;
    let answer = receive(&mut io, NONCE_BYTES, IO_DEADLINE).await?;
    handshake_mac(&key, b"client\0", &client_nonce, &server_nonce)
        .verify_slice(&answer)
        .map_err(|_| denied())?;
    let mut peer = blocking(&permit, {
        let db = db.clone();
        let (accepting, closing) = (dispatch.accepting, dispatch.closing);
        move || {
            // Revocation while the client computes its proof still denies the session.
            permissions::resolve_read(&db.lock_recover(), &session).map_err(|_| denied())?;
            Ok::<_, io::Error>(Peer::from_session(session).with_liveness(accepting, closing))
        }
    })
    .await??;
    send(&mut io, b"").await?;
    loop {
        let request = receive(&mut io, MAX_FRAME_BYTES, IDLE_DEADLINE).await?;
        let db = db.clone();
        let hook = dispatch.hook.clone();
        let (next, reply) = blocking(&permit, move || {
            let reply = match hook {
                Some(hook) => peer.handle_with_commit(&db, &request, |change| hook(change)),
                None => peer.handle(&db, &request),
            };
            (peer, reply)
        })
        .await?;
        peer = next;
        if let Some(reply) = reply {
            let revoked = reply["error"]["code"] == -32001;
            let payload = serde_json::to_vec(&reply).map_err(|_| invalid())?;
            send(&mut io, &payload).await?;
            if revoked {
                return Ok(());
            }
        } else {
            send(&mut io, b"").await?;
        }
    }
}

#[derive(Clone)]
struct Dispatch {
    accepting: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    hook: Option<CommitHook>,
}

fn spawn_client<I: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    clients: &mut JoinSet<()>,
    io: I,
    db: Arc<DbState>,
    permit: OwnedSemaphorePermit,
    generation: &watch::Receiver<u64>,
    dispatch: Dispatch,
) {
    let mut generation = generation.clone();
    let _ = generation.borrow_and_update();
    clients.spawn(async move {
        // Don't rebind Windows pipes on rotation. Connection closure also
        // wakes an idle bridge and frees permits held by abandoned clients.
        tokio::select! { biased;
            _ = generation.changed() => {},
            _ = serve(io,db,permit,dispatch) => {},
        }
    });
}

fn handshake_mac(
    key: &[u8; 32],
    role: &[u8],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a 32-byte key");
    mac.update(b"keyboard-helper-mcp-ipc-v1\0");
    mac.update(role);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac
}

#[cfg(unix)]
mod unix {
    use super::*;
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::{
        fs,
        io::{Read, Seek, SeekFrom, Write},
        os::{
            fd::AsRawFd,
            unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
        path::{Path, PathBuf},
    };
    use tokio::net::UnixListener;

    struct SocketPath {
        path: PathBuf,
        dev: u64,
        ino: u64,
    }

    fn lock_dir(dir: &Path, uid: u32) -> io::Result<fs::File> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(dir.join("endpoint.lock"))?;
        let m = lock.metadata()?;
        if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o077 != 0 {
            return Err(denied());
        }
        // The private lock file is never unlinked. Every application bind holds
        // this lease until after its listener and socket path are released.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(lock)
    }

    fn stamp(m: &fs::Metadata) -> String {
        format!(
            "KH-MCP-1 {} {} {} {}\n",
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec()
        )
    }

    fn read_stamp(lock: &mut fs::File) -> io::Result<String> {
        let mut s = String::new();
        lock.take(129).read_to_string(&mut s)?;
        if s.is_empty() {
            return Ok(s);
        }
        let fields: Vec<_> = s.split_whitespace().collect();
        if s.len() > 128
            || fields.len() != 5
            || fields[0] != "KH-MCP-1"
            || fields[1..3]
                .iter()
                .any(|value| value.parse::<u64>().is_err())
            || fields[3..]
                .iter()
                .any(|value| value.parse::<i64>().is_err())
        {
            return Err(denied());
        }
        Ok(s)
    }

    fn record_stamp(lock: &mut fs::File, path: &Path) -> io::Result<()> {
        let m = fs::symlink_metadata(path)?;
        lock.seek(SeekFrom::Start(0))?;
        lock.set_len(0)?;
        lock.write_all(stamp(&m).as_bytes())?;
        lock.sync_data()
    }

    fn reclaim_stale(path: &Path, uid: u32, registered: &str) -> io::Result<()> {
        let m = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if !m.file_type().is_socket() || m.uid() != uid || stamp(&m) != registered {
            return Err(denied());
        }
        let probe = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        probe.set_nonblocking(true)?;
        match probe.connect(&SockAddr::unix(path)?) {
            // Only an unequivocal refused connection qualifies. A live or
            // saturated unrelated listener, a link and a different inode do not.
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "Local MCP endpoint is in use",
                ))
            }
        }
        let now = fs::symlink_metadata(path)?;
        if !now.file_type().is_socket() || now.uid() != uid || stamp(&now) != registered {
            return Err(denied());
        }
        fs::remove_file(path)
    }

    impl Drop for SocketPath {
        fn drop(&mut self) {
            // Never unlink a pre-existing endpoint or one replaced by another process.
            if fs::symlink_metadata(&self.path).is_ok_and(|m| {
                m.file_type().is_socket() && m.dev() == self.dev && m.ino() == self.ino
            }) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    impl Endpoint {
        pub fn unix_path(dir: &Path) -> PathBuf {
            dir.join("mcp.sock")
        }

        #[cfg(test)]
        pub fn unix(dir: &Path, db: Arc<DbState>) -> io::Result<Self> {
            Self::unix_with_hook(dir, db, None, Arc::default())
        }

        pub fn unix_with_hook(dir: &Path, db: Arc<DbState>, hook: Option<CommitHook>, closing: Arc<AtomicBool>) -> io::Result<Self> {
            let parent = dir.parent().ok_or_else(denied)?;
            super::super::private_fs::no_links(parent)?;
            let uid = unsafe { libc::geteuid() };
            for ancestor in parent.ancestors() {
                let m = fs::symlink_metadata(ancestor)?;
                // Root-owned sticky directories (such as /tmp) are allowed;
                // non-sticky writable ancestors allow cross-user renames.
                if !m.is_dir()
                    || (m.uid() != uid && m.uid() != 0)
                    || (m.mode() & 0o022 != 0 && !(m.uid() == 0 && m.mode() & 0o1000 != 0))
                {
                    return Err(denied());
                }
            }
            super::super::private_fs::private_directory(dir)?;
            let mut lock = lock_dir(dir, uid)?;
            let path = Self::unix_path(dir);
            let registered = read_stamp(&mut lock)?;
            reclaim_stale(&path, uid, &registered)?;
            let listener = UnixListener::bind(&path)?;
            let m = fs::symlink_metadata(&path)?;
            let socket_path = SocketPath {
                path,
                dev: m.dev(),
                ino: m.ino(),
            };
            fs::set_permissions(&socket_path.path, fs::Permissions::from_mode(0o600))?;
            record_stamp(&mut lock, &socket_path.path)?;
            let (stop, stopped) = oneshot::channel();
            let (credential_generation, generation) = watch::channel(0);
            let accepting = Arc::new(AtomicBool::new(true));
            let dispatch = Dispatch { accepting: accepting.clone(), closing, hook };
            let task = tokio::spawn(async move {
                // Declaration order also keeps the lock held through cleanup
                // if the asynchronous runtime cancels us during shutdown.
                let lock = lock;
                let socket_path = socket_path;
                let permits = Arc::new(Semaphore::new(CLIENTS));
                let mut clients = JoinSet::new();
                tokio::select! { biased; _ = stopped => {}, _ = async { loop {
                    while clients.try_join_next().is_some() {}
                    let Ok(permit) = permits.clone().acquire_owned().await else {
                        break;
                    };
                    let (io, _) = match listener.accept().await {
                        Ok(pair) => pair,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                            ) =>
                        {
                            continue
                        }
                        Err(_) => break,
                    };
                    if !io
                        .peer_cred()
                        .is_ok_and(|p| p.uid() == unsafe { libc::geteuid() })
                    {
                        continue;
                    }
                    spawn_client(&mut clients,io,db.clone(),permit,&generation,dispatch.clone());
                } } => {} }
                dispatch.accepting.store(false, Ordering::Release);
                clients.shutdown().await;
                // Blocking workers can outlive closed streams. Drain their
                // permits after fencing admission, including post-commit hooks.
                let _drained = permits.acquire_many(CLIENTS as u32).await;
                drop(listener);
                let path = socket_path.path.clone();
                drop(socket_path);
                if fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                    let _ = lock.set_len(0).and_then(|_| lock.sync_data());
                }
            });
            Ok(Self {
                stop: Some(stop),
                task,
                credential_generation,
                accepting,
            })
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ptr;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SECURITY_ATTRIBUTES,
        },
    };

    fn server(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        // Protected DACL: owner and local SYSTEM only. Explicitly reject remote
        // clients as a separate OS restriction; the secret is still mandatory.
        let sddl: Vec<_> = "D:P(A;;GA;;;OW)(A;;GA;;;SY)"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            let mut descriptor = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut attrs = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let result = ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .max_instances(CLIENTS + 1)
                .create_with_security_attributes_raw(
                    name,
                    (&mut attrs as *mut SECURITY_ATTRIBUTES).cast(),
                );
            LocalFree(descriptor);
            result
        }
    }

    impl Endpoint {
        pub fn windows_name(profile: uuid::Uuid) -> String {
            format!(r"\\.\pipe\keyboard-helper-mcp-{profile}")
        }

        #[cfg(test)]
        pub fn windows(profile: uuid::Uuid, db: Arc<DbState>) -> io::Result<Self> {
            Self::windows_with_hook(profile, db, None, Arc::default())
        }

        pub fn windows_with_hook(profile: uuid::Uuid, db: Arc<DbState>, hook: Option<CommitHook>, closing: Arc<AtomicBool>) -> io::Result<Self> {
            let name = Self::windows_name(profile);
            let mut waiting = server(&name, true)?;
            let (stop, stopped) = oneshot::channel();
            let (credential_generation, generation) = watch::channel(0);
            let accepting = Arc::new(AtomicBool::new(true));
            let dispatch = Dispatch { accepting: accepting.clone(), closing, hook };
            let task = tokio::spawn(async move {
                let permits = Arc::new(Semaphore::new(CLIENTS));
                let mut clients = JoinSet::new();
                tokio::select! { biased; _ = stopped => {}, _ = async { loop {
                    while clients.try_join_next().is_some() {}
                    let Ok(permit) = permits.clone().acquire_owned().await else {
                        break;
                    };
                    if waiting.connect().await.is_err() {
                        break;
                    }
                    // Keep a live instance at all times so a second app cannot
                    // claim first-instance ownership during accept handoff.
                    let Ok(next) = server(&name, false) else {
                        break;
                    };
                    let io = std::mem::replace(&mut waiting, next);
                    spawn_client(&mut clients,io,db.clone(),permit,&generation,dispatch.clone());
                } } => {} }
                dispatch.accepting.store(false, Ordering::Release);
                clients.shutdown().await;
                let _drained = permits.acquire_many(CLIENTS as u32).await;
                drop(waiting);
            });
            Ok(Self {
                stop: Some(stop),
                task,
                credential_generation,
                accepting,
            })
        }
    }
}
