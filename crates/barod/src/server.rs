use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::fs::DirBuilder;
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, poll};
use subtle::ConstantTimeEq;

use baro_core::collector::{CollectError, Collector};
use baro_core::history::HistoryStore;
use baro_core::pairing::AccessScope;
use baro_core::protocol::{
    ClientRequest, DeltaEncoder, MAX_BACKFILL_BATCH_BYTES, PROTOCOL_VERSION, ProtocolError,
    RemoteConfigCommand, RemoteConfigReply, RemoteConfigState, ServerMessage, StreamFrame,
    check_protocol_version, chunk_backfill_frames, read_frame_bounded, write_frame,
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
static NEXT_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);
static ADMIN_TOKEN_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Runtime configuration enabling authenticated remote daemon administration on `baro-admin`.
#[derive(Debug, Clone)]
pub struct RemoteConfigRuntime {
    pub settings_path: PathBuf,
    pub persistent: bool,
    pub allow_restart: bool,
    pub policy_path: Option<PathBuf>,
}

/// Configuration for [`DaemonServer`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub tick_ms: u64,
    pub history_capacity: NonZeroUsize,
    pub preseed: Vec<SystemSnapshot>,
    pub max_backfill_batch_bytes: usize,
    pub client_idle_timeout: Duration,
    pub max_tcp_clients: NonZeroUsize,
    pub remote_config: Option<RemoteConfigRuntime>,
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
            remote_config: None,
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
    restart_requested: AtomicBool,
    #[cfg(unix)]
    shutdown_pipe_rx: io::PipeReader,
    #[cfg(unix)]
    shutdown_pipe_tx: Mutex<Option<io::PipeWriter>>,
    #[cfg(not(unix))]
    wakeup: WakeupRegistry,
    instance_id: u64,
    active_tcp_clients: AtomicUsize,
    active_unix_clients: AtomicUsize,
    tick_ms: u64,
    history_capacity: NonZeroUsize,
    max_backfill_batch_bytes: usize,
    client_idle_timeout: Duration,
    max_tcp_clients: usize,
    remote_config: Option<RemoteConfigRuntime>,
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
    /// Capability-gated `baro-admin` Unix socket bridged solely for `BaroRemoteConfig`:
    /// allows `RemoteConfig` inspection/save/reset/restart, still forbids `Shutdown` and pairing admin.
    RemoteAdmin,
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
        let seq = NEXT_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let instance_id = (now_nanos ^ (u64::from(std::process::id()) << 32) ^ seq) | 1;
        #[cfg(unix)]
        let (shutdown_pipe_rx, shutdown_pipe_tx) =
            io::pipe().map_err(|err| CollectError::Io(err.to_string()))?;
        let shared = Arc::new(DaemonShared {
            state: Mutex::new(DaemonState {
                history,
                seq: 1,
                host_id,
            }),
            changed: Condvar::new(),
            shutdown: AtomicBool::new(false),
            restart_requested: AtomicBool::new(false),
            #[cfg(unix)]
            shutdown_pipe_rx,
            #[cfg(unix)]
            shutdown_pipe_tx: Mutex::new(Some(shutdown_pipe_tx)),
            #[cfg(not(unix))]
            wakeup: WakeupRegistry::new(),
            instance_id,
            active_tcp_clients: AtomicUsize::new(0),
            active_unix_clients: AtomicUsize::new(0),
            tick_ms,
            history_capacity: config.history_capacity,
            max_backfill_batch_bytes: config.max_backfill_batch_bytes,
            client_idle_timeout: config.client_idle_timeout,
            max_tcp_clients: config.max_tcp_clients.get(),
            remote_config: config.remote_config,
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

    /// Monotonic non-zero instance identifier unique to this daemon process lifetime.
    #[must_use]
    pub fn instance_id(&self) -> u64 {
        self.shared.instance_id
    }

    /// Consumes whether an authorized remote restart request initiated shutdown.
    #[must_use]
    pub fn take_restart_requested(&self) -> bool {
        self.shared.restart_requested.swap(false, Ordering::AcqRel)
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
        #[cfg(unix)]
        listener.set_nonblocking(true)?;
        #[cfg(not(unix))]
        let wakeup_guard = if can_use_loopback_wakeup(bound) {
            Some(WakeupAddrGuard::register(Arc::clone(&self.shared), bound))
        } else {
            listener.set_nonblocking(true)?;
            None
        };
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name(String::from("barod-tcp-accept"))
            .spawn(move || {
                #[cfg(not(unix))]
                let use_blocking_wakeup = wakeup_guard.is_some();
                #[cfg(not(unix))]
                let _wakeup = wakeup_guard;
                accept_tcp_loop(
                    &listener,
                    &shared,
                    #[cfg(not(unix))]
                    use_blocking_wakeup,
                );
            })?;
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
                accept_unix_loop(&listener, &shared, ClientPrivilege::LocalUnix);
                let _ = fs::remove_file(&sock_path);
                let _ = fs::remove_file(&pid_path);
            })
    }

    /// Binds the dedicated `0o600` admin Unix domain socket bridged solely for `BaroRemoteConfig`.
    ///
    /// # Errors
    /// Returns [`ErrorKind::AddrInUse`] if an active listener already serves `path`, or any bind/I/O error.
    #[cfg(unix)]
    pub fn serve_admin_unix(&self, path: &Path) -> io::Result<JoinHandle<()>> {
        prepare_unix_socket_path(path)?;
        let listener = UnixListener::bind(path)?;
        if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(path);
            return Err(err);
        }
        listener.set_nonblocking(true)?;

        let shared = Arc::clone(&self.shared);
        let sock_path = path.to_path_buf();
        thread::Builder::new()
            .name(String::from("barod-admin-accept"))
            .spawn(move || {
                accept_unix_loop(&listener, &shared, ClientPrivilege::RemoteAdmin);
                let _ = fs::remove_file(&sock_path);
            })
    }

    /// Binds a token-authenticated loopback TCP admin listener (`ClientPrivilege::RemoteAdmin`)
    /// and atomically writes the 32-byte hex secret to `token_path` for `baro-net-pair` `tcp-auth:`.
    ///
    /// # Errors
    /// Returns an `io::Error` if writing the secret file, binding loopback TCP, or spawning the thread fails.
    pub fn serve_admin_tcp_authenticated(
        &self,
        token_path: &Path,
    ) -> io::Result<(SocketAddr, JoinHandle<()>)> {
        let mut secret = [0_u8; 32];
        getrandom::fill(&mut secret).map_err(|err| io::Error::other(err.to_string()))?;
        let hex = encode_hex_lower(&secret);
        write_admin_token_file(token_path, format!("{hex}\n").as_bytes())?;

        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) => {
                let _ = fs::remove_file(token_path);
                return Err(err);
            }
        };
        let bound = match listener.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                let _ = fs::remove_file(token_path);
                return Err(err);
            }
        };
        #[cfg(unix)]
        if let Err(err) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(token_path);
            return Err(err);
        }
        #[cfg(not(unix))]
        let wakeup_guard = WakeupAddrGuard::register(Arc::clone(&self.shared), bound);

        let shared = Arc::clone(&self.shared);
        let owned_token_path = token_path.to_path_buf();
        let handle = thread::Builder::new()
            .name(String::from("barod-admin-tcp-accept"))
            .spawn(move || {
                #[cfg(not(unix))]
                let _wakeup = wakeup_guard;
                accept_admin_tcp_loop(&listener, &shared, secret);
                let _ = fs::remove_file(&owned_token_path);
            })?;
        Ok((bound, handle))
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
        .or_else(|_| std::env::var("USERNAME"))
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

/// Default per-user Unix socket location for `baro-admin`.
#[cfg(unix)]
#[must_use]
pub fn default_admin_socket_path() -> PathBuf {
    admin_socket_path_for(&default_socket_path())
}

/// Companion `baro-admin` Unix socket path placed beside `socket_path` in the same private directory.
#[must_use]
pub fn admin_socket_path_for(socket_path: &Path) -> PathBuf {
    let stem = socket_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("barod");
    socket_path.with_file_name(format!("{stem}-admin.sock"))
}

/// Companion `baro-admin` secret token file path placed beside `socket_path` for `tcp-auth:`.
#[must_use]
pub fn admin_token_path_for(socket_path: &Path) -> PathBuf {
    let stem = socket_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("barod");
    socket_path.with_file_name(format!("{stem}-admin.token"))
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

#[cfg(unix)]
fn wait_listener_or_shutdown<Fd: AsFd>(listener: &Fd, shared: &DaemonShared) -> bool {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return false;
        }
        let mut fds = [
            PollFd::new(listener, PollFlags::IN),
            PollFd::new(&shared.shutdown_pipe_rx, PollFlags::IN | PollFlags::HUP),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    return false;
                }
                if fds.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
                    return false;
                }
                if let Some(listener_fd) = fds.first() {
                    let revents = listener_fd.revents();
                    if revents.intersects(PollFlags::ERR | PollFlags::NVAL) {
                        return false;
                    }
                    if !revents.is_empty() {
                        return true;
                    }
                }
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

#[cfg(unix)]
fn run_accept_loop<Fd, Conn, Accept, OnConn>(
    listener: &Fd,
    shared: &Arc<DaemonShared>,
    mut accept: Accept,
    mut on_conn: OnConn,
) where
    Fd: AsFd,
    Accept: FnMut(&Fd) -> io::Result<Conn>,
    OnConn: FnMut(Conn),
{
    while wait_listener_or_shutdown(listener, shared) {
        while !shared.shutdown.load(Ordering::Acquire) {
            match accept(listener) {
                Ok(conn) => on_conn(conn),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::Interrupted
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionReset
                    ) => {}
                Err(_) => return,
            }
        }
    }
}

#[cfg(any(test, not(unix)))]
#[derive(Debug)]
struct WakeupRegistry {
    addrs: Mutex<Vec<(u64, SocketAddr)>>,
    changed: Condvar,
    next_id: AtomicU64,
}

#[cfg(any(test, not(unix)))]
impl WakeupRegistry {
    const fn new() -> Self {
        Self {
            addrs: Mutex::new(Vec::new()),
            changed: Condvar::new(),
            next_id: AtomicU64::new(1),
        }
    }

    fn register(&self, shutdown: &AtomicBool, bound: SocketAddr) -> Option<u64> {
        let addr = wakeup_addr_for(bound);
        let mut guard = match self.addrs.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if shutdown.load(Ordering::Acquire) {
            None
        } else {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            guard.push((id, addr));
            Some(id)
        }
    }

    fn unregister(&self, id: u64) {
        let mut guard = match self.addrs.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.retain(|(entry_id, _)| *entry_id != id);
        drop(guard);
        self.changed.notify_all();
    }

    /// Retains registered addresses until each accept loop exits and unregisters itself,
    /// retrying self-connect wakeups within `total_budget` so transient failures cannot hang shutdown.
    fn signal_all_with(
        &self,
        total_budget: Duration,
        mut connect: impl FnMut(SocketAddr, Duration) -> io::Result<()>,
    ) -> bool {
        let deadline = Instant::now() + total_budget;
        loop {
            let snapshot: Vec<SocketAddr> = {
                let guard = match self.addrs.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if guard.is_empty() {
                    return true;
                }
                guard.iter().map(|(_, addr)| *addr).collect()
            };

            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let connect_cap = rem.min(Duration::from_millis(100));
            for addr in snapshot {
                let _ = connect(addr, connect_cap);
            }

            let wait_for = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(15));
            let guard = match self.addrs.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if guard.is_empty() {
                return true;
            }
            if wait_for.is_zero() {
                return false;
            }
            let _ = self.changed.wait_timeout(guard, wait_for);
        }
    }
}

#[cfg(not(unix))]
struct WakeupAddrGuard {
    shared: Arc<DaemonShared>,
    id: Option<u64>,
}

#[cfg(not(unix))]
impl WakeupAddrGuard {
    fn register(shared: Arc<DaemonShared>, bound: SocketAddr) -> Self {
        let id = shared.wakeup.register(&shared.shutdown, bound);
        Self { shared, id }
    }
}

#[cfg(not(unix))]
impl Drop for WakeupAddrGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.shared.wakeup.unregister(id);
        }
    }
}

#[cfg(any(test, not(unix)))]
const fn can_use_loopback_wakeup(bound: SocketAddr) -> bool {
    bound.ip().is_loopback() || bound.ip().is_unspecified()
}

#[cfg(any(test, not(unix)))]
const fn wakeup_addr_for(bound: SocketAddr) -> SocketAddr {
    match bound {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => SocketAddr::V4(
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, v4.port()),
        ),
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => SocketAddr::V6(
            std::net::SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, v6.port(), 0, 0),
        ),
        other => other,
    }
}

#[cfg(not(unix))]
fn run_tcp_accept_loop<OnConn>(
    listener: &TcpListener,
    shared: &Arc<DaemonShared>,
    use_blocking_wakeup: bool,
    mut on_conn: OnConn,
) where
    OnConn: FnMut((TcpStream, SocketAddr)),
{
    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok(conn) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                on_conn(conn);
            }
            Err(err) if !use_blocking_wakeup && err.kind() == ErrorKind::WouldBlock => {
                let guard = match shared.state.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if !shared.shutdown.load(Ordering::Acquire) {
                    let _ = shared
                        .changed
                        .wait_timeout(guard, Duration::from_millis(50));
                }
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

fn accept_tcp_loop(
    listener: &TcpListener,
    shared: &Arc<DaemonShared>,
    #[cfg(not(unix))] use_blocking_wakeup: bool,
) {
    #[cfg(unix)]
    run_accept_loop(listener, shared, TcpListener::accept, |(stream, _peer)| {
        spawn_tcp_client(stream, Arc::clone(shared));
    });
    #[cfg(not(unix))]
    run_tcp_accept_loop(listener, shared, use_blocking_wakeup, |(stream, _peer)| {
        spawn_tcp_client(stream, Arc::clone(shared));
    });
}

fn accept_admin_tcp_loop(listener: &TcpListener, shared: &Arc<DaemonShared>, secret: [u8; 32]) {
    let handle_conn = |(stream, peer): (TcpStream, SocketAddr)| {
        if !peer.ip().is_loopback() {
            return;
        }
        spawn_admin_tcp_client(stream, Arc::clone(shared), secret);
    };
    #[cfg(unix)]
    run_accept_loop(listener, shared, TcpListener::accept, handle_conn);
    #[cfg(not(unix))]
    run_tcp_accept_loop(listener, shared, true, handle_conn);
}

fn spawn_admin_tcp_client(mut stream: TcpStream, shared: Arc<DaemonShared>, secret: [u8; 32]) {
    let Some(slot) = ClientSlotGuard::try_acquire(Arc::clone(&shared), true) else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(CLIENT_SOCKET_WRITE_TIMEOUT));
    let _ = thread::Builder::new()
        .name(String::from("barod-admin-tcp-client"))
        .spawn(move || {
            let _guard = slot;
            let mut provided = [0_u8; 32];
            if stream.read_exact(&mut provided).is_err() {
                return;
            }
            if !bool::from(provided.ct_eq(&secret)) {
                return;
            }
            let Ok(writer) = stream.try_clone() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(client_read_timeout(shared.client_idle_timeout)));
            let idle = Some(shared.client_idle_timeout);
            let _ = serve_stream(stream, writer, &shared, ClientPrivilege::RemoteAdmin, idle);
        });
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        let hi = usize::from(byte >> 4);
        let lo = usize::from(byte & 0x0f);
        if let (Some(&hc), Some(&lc)) = (HEX.get(hi), HEX.get(lo)) {
            out.push(char::from(hc));
            out.push(char::from(lc));
        }
    }
    out
}

fn write_admin_token_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(existing) = fs::symlink_metadata(path)
        && existing.file_type().is_symlink()
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "refusing to write admin token on symlink {}",
                path.display()
            ),
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let seq = ADMIN_TOKEN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{seq}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("admin.token"),
        std::process::id(),
    );
    let tmp = path.with_file_name(tmp_name);
    let mut opts = OpenOptions::new();
    let _ = opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let write_res = {
        #[cfg(unix)]
        let perm_res = file.set_permissions(fs::Permissions::from_mode(0o600));
        #[cfg(not(unix))]
        let perm_res: io::Result<()> = Ok(());
        perm_res
            .and_then(|()| file.write_all(bytes))
            .and_then(|()| file.sync_all())
    };
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn request_shutdown(shared: &Arc<DaemonShared>) {
    let guard = match shared.state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    shared.shutdown.store(true, Ordering::Release);
    drop(guard);
    shared.changed.notify_all();
    signal_accept_shutdown(shared);
}

#[cfg(unix)]
fn signal_accept_shutdown(shared: &DaemonShared) {
    let writer = match shared.shutdown_pipe_tx.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    if let Some(mut tx) = writer {
        let _ = tx.write_all(&[1_u8]);
        // Dropping `tx` closes the write end so every poll(2) accept loop wakes immediately.
    }
}

#[cfg(not(unix))]
fn signal_accept_shutdown(shared: &DaemonShared) {
    let _ = shared
        .wakeup
        .signal_all_with(Duration::from_millis(1500), |addr, timeout| {
            TcpStream::connect_timeout(&addr, timeout).map(|_| ())
        });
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
fn accept_unix_loop(
    listener: &UnixListener,
    shared: &Arc<DaemonShared>,
    privilege: ClientPrivilege,
) {
    run_accept_loop(listener, shared, UnixListener::accept, |(stream, _addr)| {
        spawn_unix_client(stream, Arc::clone(shared), privilege);
    });
}

#[cfg(unix)]
fn spawn_unix_client(
    mut stream: UnixStream,
    shared: Arc<DaemonShared>,
    privilege: ClientPrivilege,
) {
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
            let _ = serve_stream(stream, writer, &shared, privilege, idle);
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
            ClientRequest::RemoteConfig {
                protocol_version,
                command,
            } => {
                let should_shutdown = handle_remote_config_request(
                    &mut writer,
                    shared,
                    privilege,
                    protocol_version,
                    &command,
                )?;
                if should_shutdown {
                    return Ok(());
                }
            }
            ClientRequest::RequestBackfill {
                protocol_version,
                since_ts_ms,
            } => {
                check_request_protocol_version(&mut writer, protocol_version)?;
                let mut encoder = DeltaEncoder::new();
                let _ = send_hello_and_backfill(&mut writer, shared, since_ts_ms, &mut encoder)?;
            }
            ClientRequest::RequestLatest { protocol_version } => {
                check_request_protocol_version(&mut writer, protocol_version)?;
                send_hello_and_latest(&mut writer, shared)?;
            }
            ClientRequest::Subscribe {
                protocol_version,
                since_ts_ms,
            } => {
                check_request_protocol_version(&mut writer, protocol_version)?;
                stream_subscription(&mut writer, shared, since_ts_ms)?;
                return Ok(());
            }
        }
    }
    Ok(())
}

fn check_request_protocol_version<W: Write>(
    writer: &mut W,
    protocol_version: u32,
) -> Result<(), ProtocolError> {
    if let Err(err) = check_protocol_version(protocol_version) {
        write_frame(
            writer,
            &ServerMessage::Error {
                message: err.to_string(),
            },
        )?;
        return Err(err);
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
        (
            ClientRequest::PairingMutation { .. },
            ClientPrivilege::RemoteAdmin | ClientPrivilege::RemoteReadOnly,
        ) => "permission_denied: pairing and grant mutations require local unix socket",
        (ClientRequest::RemoteConfigMutation { .. }, ClientPrivilege::LocalUnix) => {
            "local daemon configuration is managed via daemon.json"
        }
        (_, ClientPrivilege::RemoteAdmin) => {
            "permission_denied: use RemoteConfig over baro-admin for daemon settings"
        }
        (_, ClientPrivilege::RemoteReadOnly) => {
            "permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations"
        }
        (_, ClientPrivilege::LocalUnix) => "unsupported local request",
    }
}

fn current_active_settings(shared: &DaemonShared) -> Result<DaemonSettings, String> {
    DaemonSettings::new(shared.tick_ms, shared.history_capacity.get()).map_err(String::from)
}

fn current_host_id(shared: &DaemonShared) -> HostId {
    match shared.state.lock() {
        Ok(guard) => guard.host_id.clone(),
        Err(poisoned) => poisoned.into_inner().host_id.clone(),
    }
}

fn build_remote_config_state(
    shared: &DaemonShared,
    runtime: &RemoteConfigRuntime,
) -> Result<RemoteConfigState, String> {
    let saved = crate::settings::load(&runtime.settings_path)
        .map_err(|err| format!("failed to read daemon settings: {err}"))?;
    let active = current_active_settings(shared)?;
    let mut supported_operations = vec![
        String::from("inspect"),
        String::from("save"),
        String::from("reset"),
    ];
    if runtime.allow_restart {
        supported_operations.push(String::from("restart"));
    }
    Ok(RemoteConfigState {
        host_id: current_host_id(shared),
        instance_id: shared.instance_id,
        protocol_version: PROTOCOL_VERSION,
        access_scope: AccessScope::RemoteConfig,
        persistent_daemon: runtime.persistent,
        saved,
        active,
        restart_required: active != saved,
        supported_operations,
    })
}

fn handle_remote_config_request<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    privilege: ClientPrivilege,
    protocol_version: u32,
    command: &RemoteConfigCommand,
) -> Result<bool, ProtocolError> {
    if privilege != ClientPrivilege::RemoteAdmin {
        let msg = match privilege {
            ClientPrivilege::LocalUnix => "local daemon configuration is managed via daemon.json",
            ClientPrivilege::RemoteReadOnly => {
                "permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations"
            }
            ClientPrivilege::RemoteAdmin => "permission_denied",
        };
        write_frame(
            writer,
            &ServerMessage::RemoteConfig(RemoteConfigReply::Denied {
                message: String::from(msg),
            }),
        )?;
        return Ok(false);
    }

    if let Err(err) = check_protocol_version(protocol_version) {
        write_frame(
            writer,
            &ServerMessage::RemoteConfig(RemoteConfigReply::Rejected {
                message: err.to_string(),
            }),
        )?;
        return Ok(false);
    }

    let Some(runtime) = shared.remote_config.as_ref().filter(|r| r.persistent) else {
        write_frame(
            writer,
            &ServerMessage::RemoteConfig(RemoteConfigReply::Denied {
                message: String::from("remote configuration requires a persistent daemon"),
            }),
        )?;
        return Ok(false);
    };

    let policy_path = runtime
        .policy_path
        .clone()
        .unwrap_or_else(crate::pairing::default_policy_path);
    let policy = crate::pairing::evaluate_policy_file(&policy_path);
    if !policy.effective.remote_pairing_enabled
        || !policy.effective.allows_scope(AccessScope::RemoteConfig)
    {
        write_frame(
            writer,
            &ServerMessage::RemoteConfig(RemoteConfigReply::Denied {
                message: String::from(
                    "permission_denied: remote_config is disabled by device-policy.jsonc",
                ),
            }),
        )?;
        return Ok(false);
    }

    match *command {
        RemoteConfigCommand::Inspect => {
            let reply = match build_remote_config_state(shared, runtime) {
                Ok(state) => RemoteConfigReply::State(state),
                Err(message) => RemoteConfigReply::Rejected { message },
            };
            write_frame(writer, &ServerMessage::RemoteConfig(reply))?;
            Ok(false)
        }
        RemoteConfigCommand::Save { expected, updated } => {
            let reply = apply_remote_config_save(shared, runtime, expected, updated);
            write_frame(writer, &ServerMessage::RemoteConfig(reply))?;
            Ok(false)
        }
        RemoteConfigCommand::Reset { expected } => {
            let reply =
                apply_remote_config_save(shared, runtime, expected, DaemonSettings::default());
            write_frame(writer, &ServerMessage::RemoteConfig(reply))?;
            Ok(false)
        }
        RemoteConfigCommand::Restart { expected } => {
            handle_remote_restart(writer, shared, runtime, expected)
        }
    }
}

fn apply_remote_config_save(
    shared: &DaemonShared,
    runtime: &RemoteConfigRuntime,
    expected: DaemonSettings,
    updated: DaemonSettings,
) -> RemoteConfigReply {
    match crate::settings::save(&runtime.settings_path, expected, updated) {
        Ok(()) => match build_remote_config_state(shared, runtime) {
            Ok(state) => RemoteConfigReply::State(state),
            Err(message) => RemoteConfigReply::Rejected { message },
        },
        Err(err) if err.kind() == ErrorKind::WouldBlock => {
            match build_remote_config_state(shared, runtime) {
                Ok(current) => RemoteConfigReply::Conflict {
                    message: err.to_string(),
                    current,
                },
                Err(message) => RemoteConfigReply::Rejected { message },
            }
        }
        Err(err) => RemoteConfigReply::Rejected {
            message: err.to_string(),
        },
    }
}

fn handle_remote_restart<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    runtime: &RemoteConfigRuntime,
    expected: DaemonSettings,
) -> Result<bool, ProtocolError> {
    if !runtime.allow_restart {
        write_frame(
            writer,
            &ServerMessage::RemoteConfig(RemoteConfigReply::Rejected {
                message: String::from("remote restart is disabled on this daemon"),
            }),
        )?;
        return Ok(false);
    }

    let lock = match crate::client::lock_config(&runtime.settings_path, "lock") {
        Ok(lock) => lock,
        Err(err) => {
            write_frame(
                writer,
                &ServerMessage::RemoteConfig(RemoteConfigReply::Rejected {
                    message: format!("failed to lock daemon settings: {err}"),
                }),
            )?;
            return Ok(false);
        }
    };
    let latest = match crate::settings::load(&runtime.settings_path) {
        Ok(saved) => saved,
        Err(err) => {
            write_frame(
                writer,
                &ServerMessage::RemoteConfig(RemoteConfigReply::Rejected {
                    message: format!("failed to read daemon settings: {err}"),
                }),
            )?;
            return Ok(false);
        }
    };
    if latest != expected {
        let reply = match build_remote_config_state(shared, runtime) {
            Ok(current) => RemoteConfigReply::Conflict {
                message: String::from(
                    "daemon settings changed in another client, reload before restarting",
                ),
                current,
            },
            Err(message) => RemoteConfigReply::Rejected { message },
        };
        drop(lock);
        write_frame(writer, &ServerMessage::RemoteConfig(reply))?;
        return Ok(false);
    }

    let exe_ok = std::env::current_exe().is_ok_and(|path| path.is_file());
    if !exe_ok {
        drop(lock);
        write_frame(
            writer,
            &ServerMessage::RemoteConfig(RemoteConfigReply::Rejected {
                message: String::from(
                    "cannot restart daemon: current executable path is unavailable",
                ),
            }),
        )?;
        return Ok(false);
    }
    drop(lock);

    write_frame(
        writer,
        &ServerMessage::RemoteConfig(RemoteConfigReply::Restarting {
            host_id: current_host_id(shared),
            previous_instance_id: shared.instance_id,
            expected,
            history_discarded: true,
        }),
    )?;
    let _ = writer.flush();
    shared.restart_requested.store(true, Ordering::Release);
    request_shutdown(shared);
    Ok(true)
}

fn send_hello_and_latest<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
) -> Result<(), ProtocolError> {
    let (host_id, history_len, capacity, latest_snap) = {
        let guard = match shared.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        (
            guard.host_id.clone(),
            guard.history.len(),
            guard.history.capacity(),
            guard.history.latest().cloned(),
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

    let frames = latest_snap.map_or_default(|snap| vec![StreamFrame::Full(Box::new(snap))]);
    write_frame(writer, &ServerMessage::Backfill { frames, done: true })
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
                    ClientRequest::RemoteConfigMutation { .. }
                    | ClientRequest::RemoteConfig { .. } => {
                        Some("permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations over stdio proxy")
                    }
                    ClientRequest::Ping { .. }
                    | ClientRequest::RequestBackfill { .. }
                    | ClientRequest::RequestLatest { .. }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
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

    #[test]
    fn wakeup_registry_retains_addresses_retries_transient_errors_and_bounds_unreachable() {
        use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

        let unspec_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 47621));
        assert!(can_use_loopback_wakeup(unspec_v4));
        assert_eq!(
            wakeup_addr_for(unspec_v4),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47621))
        );
        let unspec_v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 47621, 0, 0));
        assert!(can_use_loopback_wakeup(unspec_v6));
        assert_eq!(
            wakeup_addr_for(unspec_v6),
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 47621, 0, 0))
        );
        let lan_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 50), 47621));
        assert!(!can_use_loopback_wakeup(lan_v4));
        assert_eq!(wakeup_addr_for(lan_v4), lan_v4);

        // 1. Transient connect failures retain the registered address and succeed on retry.
        let reg = Arc::new(WakeupRegistry::new());
        let shutdown = AtomicBool::new(false);
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 55_123));
        let id = reg.register(&shutdown, addr).expect("registered");
        let reg_drop = Arc::clone(&reg);
        let mut attempts = 0_u32;
        let drained = reg.signal_all_with(Duration::from_millis(500), |seen, _cap| {
            assert_eq!(seen, addr);
            attempts += 1;
            if attempts < 3 {
                return Err(io::Error::new(ErrorKind::WouldBlock, "transient failure"));
            }
            reg_drop.unregister(id);
            Ok(())
        });
        assert!(drained, "retry loop must succeed once listener unregisters");
        assert_eq!(attempts, 3);

        // 2. Unreachable listener terminates cleanly at total_budget without draining prematurely.
        let reg2 = WakeupRegistry::new();
        let id2 = reg2.register(&shutdown, addr).expect("registered 2");
        let t0 = Instant::now();
        let mut fail_attempts = 0_u32;
        let drained2 = reg2.signal_all_with(Duration::from_millis(80), |_, _| {
            fail_attempts += 1;
            Err(io::Error::new(ErrorKind::ConnectionRefused, "blocked"))
        });
        assert!(!drained2);
        assert!(fail_attempts >= 2);
        assert!(t0.elapsed() < Duration::from_millis(400));
        // Address remains retained for any subsequent shutdown signal until accept exits.
        let still_present = reg2.addrs.lock().expect("lock").len();
        assert_eq!(still_present, 1);
        reg2.unregister(id2);
        assert!(reg2.signal_all_with(Duration::from_millis(50), |_, _| Ok(())));

        // 3. Registration after shutdown returns None immediately.
        shutdown.store(true, Ordering::Release);
        assert!(reg2.register(&shutdown, addr).is_none());
    }
}
