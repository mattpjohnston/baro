use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::fs::{self, DirBuilder};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

use baro_core::collector::{CollectError, Collector};
use baro_core::history::HistoryStore;
use baro_core::protocol::{
    ClientRequest, DeltaEncoder, MAX_BACKFILL_BATCH_BYTES, PROTOCOL_VERSION, ProtocolError,
    ServerMessage, check_protocol_version, chunk_backfill_frames, read_frame_bounded, write_frame,
};
use baro_core::settings::DaemonSettings;
use baro_core::types::{HostId, SystemSnapshot};

/// Default loopback TCP port used when explicit TCP serving is requested.
pub const DEFAULT_TCP_PORT: u16 = 47_621;

const DEFAULT_MAX_TCP_CLIENTS: NonZeroUsize = NonZeroUsize::MIN.saturating_add(63);
const MAX_UNIX_CLIENTS: usize = 32;
const CLIENT_SOCKET_READ_TIMEOUT: Duration = Duration::from_millis(150);
const MIN_CLIENT_READ_TIMEOUT: Duration = Duration::from_millis(25);
const CLIENT_SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_MID_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`DaemonServer`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub tick_ms: u64,
    pub history_capacity: NonZeroUsize,
    pub preseed: Vec<SystemSnapshot>,
    pub max_backfill_batch_bytes: usize,
    pub client_idle_timeout: Duration,
    pub max_tcp_clients: NonZeroUsize,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            tick_ms: DaemonSettings::default().tick_ms(),
            history_capacity: DaemonSettings::default().capacity(),
            preseed: Vec::new(),
            max_backfill_batch_bytes: MAX_BACKFILL_BATCH_BYTES,
            client_idle_timeout: Duration::from_secs(10),
            max_tcp_clients: DEFAULT_MAX_TCP_CLIENTS,
        }
    }
}

#[derive(Debug)]
struct DaemonState {
    history: HistoryStore,
    seq: u64,
    host_id: HostId,
}

#[derive(Debug)]
struct DaemonShared {
    state: Mutex<DaemonState>,
    changed: Condvar,
    shutdown: AtomicBool,
    active_tcp_clients: AtomicUsize,
    active_unix_clients: AtomicUsize,
    tick_ms: u64,
    max_backfill_batch_bytes: usize,
    client_idle_timeout: Duration,
    max_tcp_clients: usize,
}

struct ClientSlotGuard {
    shared: Arc<DaemonShared>,
    is_unix: bool,
}

impl ClientSlotGuard {
    fn try_acquire(shared: Arc<DaemonShared>, is_unix: bool) -> Option<Self> {
        let (counter, limit) = if is_unix {
            (&shared.active_unix_clients, MAX_UNIX_CLIENTS)
        } else {
            (&shared.active_tcp_clients, shared.max_tcp_clients)
        };
        let mut cur = counter.load(Ordering::Acquire);
        while cur < limit {
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self { shared, is_unix }),
                Err(observed) => cur = observed,
            }
        }
        None
    }
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        let counter = if self.is_unix {
            &self.shared.active_unix_clients
        } else {
            &self.shared.active_tcp_clients
        };
        let _ = counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Persistent in-memory telemetry recorder serving multiple local and remote clients cleanly.
#[derive(Debug)]
pub struct DaemonServer {
    shared: Arc<DaemonShared>,
    collector_thread: Option<JoinHandle<()>>,
}

/// Authorization privilege bound to the transport listener serving a `barod` client stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientPrivilege {
    /// Local OS-protected `0600` Unix domain socket: allows local `Shutdown` and telemetry.
    LocalUnix,
    /// Remote TCP, paired `BaroReadOnly` tunnel, or SSH stdio stream: read-only telemetry & backfill.
    RemoteReadOnly,
}

impl DaemonServer {
    /// Spawns a daemon collector loop seeding either `config.preseed` or one immediate live snapshot.
    ///
    /// # Errors
    /// Returns [`CollectError`] when initial OS collection fails without preseeded frames.
    pub fn spawn<C: Collector + Send + 'static>(
        mut collector: C,
        config: DaemonConfig,
    ) -> Result<Self, CollectError> {
        let mut history = HistoryStore::new(config.history_capacity);
        let host_id = if config.preseed.is_empty() {
            if collector.needs_priming() {
                let _ = collector.collect()?;
                thread::sleep(Duration::from_millis(100));
            }
            let first = collector.collect()?;
            let id = first.host.id.clone();
            history.push(first);
            id
        } else {
            for snap in config.preseed {
                history.push(snap);
            }
            history
                .latest()
                .map_or_else(HostId::localhost, |s| s.host.id.clone())
        };

        let tick_ms = config.tick_ms.max(DaemonSettings::MIN_TICK_MS);
        let shared = Arc::new(DaemonShared {
            state: Mutex::new(DaemonState {
                history,
                seq: 1,
                host_id,
            }),
            changed: Condvar::new(),
            shutdown: AtomicBool::new(false),
            active_tcp_clients: AtomicUsize::new(0),
            active_unix_clients: AtomicUsize::new(0),
            tick_ms,
            max_backfill_batch_bytes: config.max_backfill_batch_bytes,
            client_idle_timeout: config.client_idle_timeout,
            max_tcp_clients: config.max_tcp_clients.get(),
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name(String::from("barod-collector"))
            .spawn(move || collector_loop(&mut collector, &thread_shared))
            .map_err(|err| CollectError::Io(err.to_string()))?;

        Ok(Self {
            shared,
            collector_thread: Some(handle),
        })
    }

    /// Active host identifier reported by the collector.
    #[must_use]
    pub fn host_id(&self) -> HostId {
        match self.shared.state.lock() {
            Ok(guard) => guard.host_id.clone(),
            Err(poisoned) => poisoned.into_inner().host_id.clone(),
        }
    }

    /// Number of retained frames currently buffered in memory.
    #[must_use]
    pub fn snapshot_count(&self) -> usize {
        match self.shared.state.lock() {
            Ok(guard) => guard.history.len(),
            Err(poisoned) => poisoned.into_inner().history.len(),
        }
    }

    /// Requests graceful shutdown and notifies blocked subscribers.
    pub fn shutdown(&self) {
        request_shutdown(&self.shared);
    }

    /// Binds a local TCP listener (returning its actual port for `127.0.0.1:0` test servers).
    ///
    /// # Errors
    /// Returns an `io::Error` if binding or spawning the accept thread fails.
    pub fn serve_tcp(&self, addr: &str) -> io::Result<(SocketAddr, JoinHandle<()>)> {
        let listener = TcpListener::bind(addr)?;
        let bound = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name(String::from("barod-tcp-accept"))
            .spawn(move || accept_tcp_loop(&listener, &shared))?;
        Ok((bound, handle))
    }

    /// Binds a Unix domain socket (`0o600` permissions) after checking for an already-live daemon.
    ///
    /// # Errors
    /// Returns [`ErrorKind::AddrInUse`] if an active daemon already serves `path`, or any bind/I/O error.
    #[cfg(unix)]
    pub fn serve_unix(&self, path: &Path) -> io::Result<JoinHandle<()>> {
        prepare_unix_socket_path(path)?;
        let listener = UnixListener::bind(path)?;
        if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(path);
            return Err(err);
        }
        listener.set_nonblocking(true)?;

        let pid_path = pid_path_for_socket(path);
        let pid_tmp = pid_path.with_extension("pid.tmp");
        if fs::write(&pid_tmp, format!("{}\n", std::process::id())).is_ok() {
            let _ = fs::rename(&pid_tmp, &pid_path);
        }

        let shared = Arc::clone(&self.shared);
        let sock_path = path.to_path_buf();
        thread::Builder::new()
            .name(String::from("barod-unix-accept"))
            .spawn(move || {
                accept_unix_loop(&listener, &shared);
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_file(&pid_path);
            })
    }

    /// Serves one SSH/CLI client stream directly over standard input and output.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if reading or writing frames fails abnormally.
    pub fn serve_stdio(&self) -> Result<(), ProtocolError> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        serve_stream(
            stdin.lock(),
            stdout.lock(),
            &self.shared,
            ClientPrivilege::RemoteReadOnly,
            None,
        )
    }
}

impl Drop for DaemonServer {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(handle) = self.collector_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Default per-user Unix socket location (`$XDG_RUNTIME_DIR/baro/barod.sock` or per-user temp subdir).
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime.trim().is_empty()
    {
        return PathBuf::from(runtime).join("baro/barod.sock");
    }
    let raw_user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| String::from("user"));
    let sanitized: String = raw_user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let user_dir = if sanitized.is_empty() {
        String::from("baro-user")
    } else {
        format!("baro-{sanitized}")
    };
    std::env::temp_dir().join(user_dir).join("barod.sock")
}

/// PID file path corresponding to `socket_path`.
#[must_use]
pub fn pid_path_for_socket(socket_path: &Path) -> PathBuf {
    socket_path.with_extension("pid")
}

/// Default loopback TCP address string.
#[must_use]
pub fn default_tcp_addr() -> String {
    format!("127.0.0.1:{DEFAULT_TCP_PORT}")
}

fn client_read_timeout(idle_timeout: Duration) -> Duration {
    CLIENT_SOCKET_READ_TIMEOUT.min(idle_timeout.max(MIN_CLIENT_READ_TIMEOUT))
}

fn collector_loop<C: Collector>(collector: &mut C, shared: &Arc<DaemonShared>) {
    let tick_interval = Duration::from_millis(shared.tick_ms);
    while !shared.shutdown.load(Ordering::Acquire) {
        wait_tick_or_shutdown(shared, tick_interval);
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        if let Ok(snap) = collector.collect() {
            let mut guard = match shared.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.host_id = snap.host.id.clone();
            guard.history.push(snap);
            guard.seq = guard.seq.saturating_add(1);
            drop(guard);
            shared.changed.notify_all();
        }
    }
}

fn wait_tick_or_shutdown(shared: &Arc<DaemonShared>, interval: Duration) {
    let deadline = Instant::now().checked_add(interval);
    let mut guard = match shared.state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    while !shared.shutdown.load(Ordering::Acquire) {
        let wait_for = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                remaining
            }
            None => Duration::from_secs(60),
        };
        let (next_guard, wait_res) = match shared.changed.wait_timeout(guard, wait_for) {
            Ok(pair) => pair,
            Err(p) => p.into_inner(),
        };
        guard = next_guard;
        if deadline.is_some() && wait_res.timed_out() {
            break;
        }
    }
}

fn accept_tcp_loop(listener: &TcpListener, shared: &Arc<DaemonShared>) {
    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => spawn_tcp_client(stream, Arc::clone(shared)),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::Interrupted
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                ) => {}
            Err(_) => break,
        }
    }
}

fn request_shutdown(shared: &Arc<DaemonShared>) {
    let guard = match shared.state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    shared.shutdown.store(true, Ordering::Release);
    drop(guard);
    shared.changed.notify_all();
}

fn spawn_tcp_client(mut stream: TcpStream, shared: Arc<DaemonShared>) {
    let Some(slot) = ClientSlotGuard::try_acquire(Arc::clone(&shared), false) else {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = write_frame(
            &mut stream,
            &ServerMessage::Error {
                message: String::from("too many active subscribers"),
            },
        );
        return;
    };
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = writer.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(client_read_timeout(shared.client_idle_timeout)));
    let _ = writer.set_write_timeout(Some(CLIENT_SOCKET_WRITE_TIMEOUT));
    let idle = Some(shared.client_idle_timeout);
    let _ = thread::Builder::new()
        .name(String::from("barod-tcp-client"))
        .spawn(move || {
            let _guard = slot;
            let _ = serve_stream(
                stream,
                writer,
                &shared,
                ClientPrivilege::RemoteReadOnly,
                idle,
            );
        });
}

#[cfg(unix)]
fn prepare_unix_socket_path(path: &Path) -> io::Result<()> {
    prepare_unix_socket_path_with_default(path, default_socket_path().parent())
}

#[cfg(unix)]
fn prepare_unix_socket_path_with_default(
    path: &Path,
    default_parent: Option<&Path>,
) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        match fs::metadata(parent) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("socket parent is not a directory: {}", parent.display()),
                    ));
                }
                if default_parent == Some(parent) {
                    let sym = fs::symlink_metadata(parent)?;
                    if !sym.file_type().is_dir() || (sym.permissions().mode() & 0o077) != 0 {
                        return Err(io::Error::new(
                            ErrorKind::PermissionDenied,
                            format!(
                                "unsafe file type or permissions on socket directory: {}",
                                parent.display()
                            ),
                        ));
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
            Err(err) => return Err(err),
        }
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!("refusing to unlink non-socket path {}", path.display()),
                ));
            }
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    ErrorKind::AddrInUse,
                    format!("daemon already listening at {}", path.display()),
                ));
            }
            fs::remove_file(path)?;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(())
}

#[cfg(unix)]
fn accept_unix_loop(listener: &UnixListener, shared: &Arc<DaemonShared>) {
    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _addr)) => spawn_unix_client(stream, Arc::clone(shared)),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::Interrupted
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                ) => {}
            Err(_) => break,
        }
    }
}

#[cfg(unix)]
fn spawn_unix_client(mut stream: UnixStream, shared: Arc<DaemonShared>) {
    let Some(slot) = ClientSlotGuard::try_acquire(Arc::clone(&shared), true) else {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = write_frame(
            &mut stream,
            &ServerMessage::Error {
                message: String::from("too many active subscribers"),
            },
        );
        return;
    };
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = writer.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(client_read_timeout(shared.client_idle_timeout)));
    let _ = writer.set_write_timeout(Some(CLIENT_SOCKET_WRITE_TIMEOUT));
    let idle = Some(shared.client_idle_timeout);
    let _ = thread::Builder::new()
        .name(String::from("barod-unix-client"))
        .spawn(move || {
            let _guard = slot;
            let _ = serve_stream(stream, writer, &shared, ClientPrivilege::LocalUnix, idle);
        });
}

fn serve_stream<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    shared: &Arc<DaemonShared>,
    privilege: ClientPrivilege,
    idle_timeout: Option<Duration>,
) -> Result<(), ProtocolError> {
    let mut last_activity = Instant::now();
    while !shared.shutdown.load(Ordering::Acquire) {
        let req = match read_frame_bounded::<_, ClientRequest>(
            &mut reader,
            SERVER_MID_FRAME_TIMEOUT,
            Some(&shared.shutdown),
        ) {
            Ok(Some(req)) => {
                last_activity = Instant::now();
                req
            }
            Ok(None) => return Ok(()),
            Err(ProtocolError::TimedOut) => {
                if idle_timeout.is_some_and(|limit| last_activity.elapsed() >= limit) {
                    return Ok(());
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        match req {
            ClientRequest::Ping { nonce } => {
                let server_ts_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                write_frame(
                    &mut writer,
                    &ServerMessage::Pong {
                        nonce,
                        server_ts_ms,
                    },
                )?;
            }
            ClientRequest::Shutdown => {
                return handle_shutdown_request(&mut writer, shared, privilege);
            }
            ClientRequest::PairingMutation { .. } | ClientRequest::RemoteConfigMutation { .. } => {
                let msg = restricted_mutation_error(&req, privilege);
                write_frame(
                    &mut writer,
                    &ServerMessage::Error {
                        message: String::from(msg),
                    },
                )?;
                return Ok(());
            }
            ClientRequest::RequestBackfill {
                protocol_version,
                since_ts_ms,
            } => {
                if let Err(err) = check_protocol_version(protocol_version) {
                    write_frame(
                        &mut writer,
                        &ServerMessage::Error {
                            message: err.to_string(),
                        },
                    )?;
                    return Err(err);
                }
                let mut encoder = DeltaEncoder::new();
                let _ = send_hello_and_backfill(&mut writer, shared, since_ts_ms, &mut encoder)?;
            }
            ClientRequest::Subscribe {
                protocol_version,
                since_ts_ms,
            } => {
                if let Err(err) = check_protocol_version(protocol_version) {
                    write_frame(
                        &mut writer,
                        &ServerMessage::Error {
                            message: err.to_string(),
                        },
                    )?;
                    return Err(err);
                }
                stream_subscription(&mut writer, shared, since_ts_ms)?;
                return Ok(());
            }
        }
    }
    Ok(())
}

fn handle_shutdown_request<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    privilege: ClientPrivilege,
) -> Result<(), ProtocolError> {
    if privilege != ClientPrivilege::LocalUnix {
        write_frame(
            writer,
            &ServerMessage::Error {
                message: String::from("shutdown requires local unix socket"),
            },
        )?;
        return Ok(());
    }
    write_frame(
        writer,
        &ServerMessage::ShutdownAck {
            pid: std::process::id(),
        },
    )?;
    request_shutdown(shared);
    Ok(())
}

const fn restricted_mutation_error(
    req: &ClientRequest,
    privilege: ClientPrivilege,
) -> &'static str {
    match (req, privilege) {
        (ClientRequest::PairingMutation { .. }, ClientPrivilege::LocalUnix) => {
            "pairing mutations are handled via local baro-net-pair UDS"
        }
        (ClientRequest::PairingMutation { .. }, ClientPrivilege::RemoteReadOnly) => {
            "permission_denied: pairing and grant mutations require local unix socket"
        }
        (ClientRequest::RemoteConfigMutation { .. }, ClientPrivilege::LocalUnix) => {
            "local daemon configuration is managed via daemon.json"
        }
        (_, ClientPrivilege::RemoteReadOnly) => {
            "permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations"
        }
        (_, ClientPrivilege::LocalUnix) => "unsupported local request",
    }
}

fn send_hello_and_backfill<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    since_ts_ms: Option<u64>,
    encoder: &mut DeltaEncoder,
) -> Result<(u64, Option<u64>), ProtocolError> {
    let (host_id, history_len, capacity, seq, backfill_snaps, latest_ts) = {
        let guard = match shared.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let srv_latest = guard.history.latest().map(|s| s.timestamp_ms);
        let effective_since = match (since_ts_ms, srv_latest) {
            (Some(req_ts), Some(latest)) if req_ts != u64::MAX && req_ts > latest => None,
            _ => since_ts_ms,
        };
        let snaps = guard.history.backfill_since(effective_since);
        (
            guard.host_id.clone(),
            guard.history.len(),
            guard.history.capacity(),
            guard.seq,
            snaps,
            srv_latest,
        )
    };

    write_frame(
        writer,
        &ServerMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_id,
            history_len,
            history_capacity: capacity,
            tick_ms: shared.tick_ms,
        },
    )?;

    let last_sent_ts = backfill_snaps.last().map(|s| s.timestamp_ms).or(latest_ts);
    let encoded_frames = backfill_snaps
        .into_iter()
        .map(|snapshot| encoder.encode(&snapshot))
        .collect();
    let batches = chunk_backfill_frames(encoded_frames, shared.max_backfill_batch_bytes)?;
    let last_idx = batches.len().saturating_sub(1);
    for (idx, frames) in batches.into_iter().enumerate() {
        write_frame(
            writer,
            &ServerMessage::Backfill {
                frames,
                done: idx == last_idx,
            },
        )?;
    }
    Ok((seq, last_sent_ts))
}

fn stream_subscription<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    since_ts_ms: Option<u64>,
) -> Result<(), ProtocolError> {
    let mut encoder = DeltaEncoder::new();
    let (mut last_seq, mut last_ts) =
        send_hello_and_backfill(writer, shared, since_ts_ms, &mut encoder)?;

    while !shared.shutdown.load(Ordering::Acquire) {
        let next_batch = {
            let mut guard = match shared.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            while guard.seq == last_seq && !shared.shutdown.load(Ordering::Acquire) {
                let (next_guard, _) = match shared
                    .changed
                    .wait_timeout(guard, Duration::from_millis(200))
                {
                    Ok(pair) => pair,
                    Err(p) => p.into_inner(),
                };
                guard = next_guard;
            }
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            last_seq = guard.seq;
            guard.history.backfill_since(last_ts)
        };

        for snap in next_batch {
            last_ts = Some(snap.timestamp_ms);
            let packet = encoder.encode(&snap);
            write_frame(writer, &ServerMessage::Tick(packet))?;
        }
    }
    Ok(())
}

/// Proxies stdin/stdout over an already-connected local Unix socket with explicit flushes after every read chunk.
///
/// # Errors
/// Returns an `io::Error` if cloning the socket or reading/writing fails (cleanly returns `Ok(())` on EOF / `BrokenPipe`).
#[cfg(unix)]
pub fn proxy_stdio_to_unix_stream(mut read_sock: UnixStream) -> io::Result<()> {
    let mut write_sock = read_sock.try_clone()?;
    let stdout_lock = Arc::new(Mutex::new(()));
    let in_stdout_lock = Arc::clone(&stdout_lock);
    let stdout_broken = Arc::new(AtomicBool::new(false));
    let in_stdout_broken = Arc::clone(&stdout_broken);
    let _in_thread = thread::Builder::new()
        .name(String::from("barod-stdio-in"))
        .spawn(move || {
            use baro_core::protocol::read_frame;
            let mut stdin = io::stdin().lock();
            while let Ok(Some(req)) = read_frame::<_, ClientRequest>(&mut stdin) {
                let blocked_msg = match req {
                    ClientRequest::Shutdown => Some("shutdown is disabled over stdio proxy"),
                    ClientRequest::PairingMutation { .. } => {
                        Some("permission_denied: pairing and grant mutations are disabled over stdio proxy")
                    }
                    ClientRequest::RemoteConfigMutation { .. } => {
                        Some("permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations over stdio proxy")
                    }
                    ClientRequest::Ping { .. }
                    | ClientRequest::RequestBackfill { .. }
                    | ClientRequest::Subscribe { .. } => None,
                };
                if let Some(message) = blocked_msg {
                    let _guard = in_stdout_lock.lock();
                    let mut stdout = io::stdout().lock();
                    let write_res = write_frame(
                        &mut stdout,
                        &ServerMessage::Error {
                            message: String::from(message),
                        },
                    );
                    if write_res.is_err() {
                        in_stdout_broken.store(true, Ordering::Release);
                        break;
                    }
                    continue;
                }
                if write_frame(&mut write_sock, &req).is_err() {
                    break;
                }
            }
            let shutdown_mode = if in_stdout_broken.load(Ordering::Acquire) {
                std::net::Shutdown::Both
            } else {
                std::net::Shutdown::Write
            };
            let _ = write_sock.shutdown(shutdown_mode);
        })?;

    loop {
        let (header, payload) = match read_raw_frame(&mut read_sock) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) if stdout_broken.load(Ordering::Acquire) => break,
            Err(err) => return Err(err),
        };
        let _guard = stdout_lock.lock();
        let mut stdout = io::stdout().lock();
        match stdout
            .write_all(&header)
            .and_then(|()| stdout.write_all(&payload))
            .and_then(|()| stdout.flush())
        {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::BrokenPipe => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_raw_frame<R: Read>(reader: &mut R) -> io::Result<Option<([u8; 4], Vec<u8>)>> {
    use baro_core::protocol::MAX_FRAME_BYTES;

    let mut header = [0_u8; 4];
    let mut filled = 0_usize;
    while filled < header.len() {
        let Some(slice) = header.get_mut(filled..) else {
            break;
        };
        match reader.read(slice) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }

    let len = usize::try_from(u32::from_be_bytes(header)).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            "frame length overflows pointer width",
        )
    })?;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame length {len} exceeds {MAX_FRAME_BYTES}"),
        ));
    }

    let mut payload = vec![0_u8; len];
    let mut offset = 0_usize;
    while offset < payload.len() {
        let Some(rest) = payload.get_mut(offset..) else {
            break;
        };
        match reader.read(rest) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame payload",
                ));
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(Some((header, payload)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn default_socket_parent_rejects_broad_mode_and_symlink_dirs() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("b_def_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let broad_dir = base.join("broad");
        fs::create_dir_all(&broad_dir).expect("create broad dir");
        fs::set_permissions(&broad_dir, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        let broad_err =
            prepare_unix_socket_path_with_default(&broad_dir.join("b.sock"), Some(&broad_dir))
                .expect_err("broad default socket parent must fail");
        assert_eq!(broad_err.kind(), ErrorKind::PermissionDenied);

        let real_dir = base.join("real");
        fs::create_dir_all(&real_dir).expect("create real dir");
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700)).expect("chmod 700");
        let sym_dir = base.join("sym");
        symlink(&real_dir, &sym_dir).expect("create symlink parent");
        let sym_err =
            prepare_unix_socket_path_with_default(&sym_dir.join("b.sock"), Some(&sym_dir))
                .expect_err("symlinked default socket parent must fail");
        assert_eq!(sym_err.kind(), ErrorKind::PermissionDenied);

        prepare_unix_socket_path_with_default(&real_dir.join("b.sock"), Some(&real_dir))
            .expect("private directory default socket parent should succeed");

        let _ = fs::remove_dir_all(&base);
    }
}
