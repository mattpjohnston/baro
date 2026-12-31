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
use baro_core::comparison::peak_pair;
use baro_core::diagnostics::{
    DiagnosticsAccess, LogCategory, LogLevel, MetricDiagnosticStatus, MetricId,
};
use baro_core::history::{
    AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore, compact_snapshot_processes,
};
use baro_core::pairing::AccessScope;
use baro_core::protocol::{
    BackfillContinuity, ClientRequest, CompactedSnapshot, DaemonSessionInfo, DaemonSessionMeta,
    DeltaEncoder, HistoryQuery, HistoryQueryRejection, HistoryReply, HistorySampleSummary,
    MAX_BACKFILL_BATCH_BYTES, MAX_HISTORY_SUMMARY_CHUNK_SAMPLES, PROTOCOL_VERSION, ProtocolError,
    RemoteConfigCommand, RemoteConfigReply, RemoteConfigState, ServerMessage,
    check_protocol_version, chunk_backfill_frames, encode_backfill_message, read_frame_bounded,
    write_frame,
};
use baro_core::settings::DaemonSettings;
use baro_core::types::{HostId, SystemSnapshot};

use crate::diagnostics::{DaemonDiagnosticsLog, DaemonFacts, build_daemon_payload};
use crate::rollup_store::{RollupAggregator, RollupStoreError, RollupWriterHandle};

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
    collector_hints: Vec<(MetricId, MetricDiagnosticStatus, String)>,
}

#[derive(Debug)]
struct RollupRuntime {
    aggregator: RollupAggregator,
    writer: RollupWriterHandle,
    last_ts_ms: Option<u64>,
}

#[derive(Debug)]
struct DaemonShared {
    state: Mutex<DaemonState>,
    rollup: Mutex<Option<RollupRuntime>>,
    changed: Condvar,
    shutdown: AtomicBool,
    restart_requested: AtomicBool,
    #[cfg(unix)]
    shutdown_pipe_rx: io::PipeReader,
    #[cfg(unix)]
    shutdown_pipe_tx: Mutex<Option<io::PipeWriter>>,
    instance_id: u64,
    active_tcp_clients: AtomicUsize,
    active_unix_clients: AtomicUsize,
    tick_ms: u64,
    history_capacity: NonZeroUsize,
    max_backfill_batch_bytes: usize,
    client_idle_timeout: Duration,
    max_tcp_clients: usize,
    remote_config: Option<RemoteConfigRuntime>,
    started_at: Instant,
    diagnostics_log: Mutex<DaemonDiagnosticsLog>,
}

impl DaemonShared {
    fn diag_log(&self) -> std::sync::MutexGuard<'_, DaemonDiagnosticsLog> {
        match self.diagnostics_log.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }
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

/// Thread-safe handle allowing OS signal handlers to trigger graceful daemon shutdown.
#[derive(Clone, Debug)]
pub struct ShutdownHandle {
    shared: Arc<DaemonShared>,
}

impl ShutdownHandle {
    /// Signals the daemon collector loop, accept loops, and rollup writer to flush and stop.
    pub fn request_shutdown(&self) {
        request_shutdown(&self.shared);
    }
}

/// Authorization privilege bound to the transport listener serving a `barod` client stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientPrivilege {
    /// Local OS-protected `0600` Unix domain socket (or owner-only token-authenticated local
    /// loopback TCP on non-Unix builds): allows local diagnostics, `Shutdown`, and telemetry,
    /// while still forbidding `RemoteConfig` and `PairingMutation`.
    LocalUnix,
    /// Capability-gated `baro-admin` Unix socket bridged solely for `BaroRemoteConfig`:
    /// allows `RemoteConfig` inspection/save/reset/restart, still forbids `Shutdown` and pairing admin.
    RemoteAdmin,
    /// Remote TCP, paired `BaroReadOnly` tunnel, or SSH stdio stream: read-only telemetry & backfill.
    RemoteReadOnly,
}

/// Authenticated loopback endpoint and 32-byte secret read from `<stem>-local.auth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTcpAuth {
    pub addr: SocketAddr,
    pub secret: [u8; 32],
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalTcpAuthFile {
    addr: String,
    token: String,
}

const MAX_LOCAL_AUTH_FILE_BYTES: u64 = 512;

impl DaemonServer {
    /// Spawns a daemon collector loop seeding either `config.preseed` or one immediate live snapshot.
    ///
    /// # Errors
    /// Returns [`CollectError`] when initial OS collection fails without preseeded frames.
    pub fn spawn<C: Collector + Send + 'static>(
        collector: C,
        config: DaemonConfig,
    ) -> Result<Self, CollectError> {
        Self::spawn_seeded(collector, config, 0)
    }

    /// Spawns a daemon collector loop and incrementally seeds `seed_frames` samples directly from
    /// `collector`, compacting each frame as it ages past [`AGED_FULL_RECENT_FRAMES`] (matching
    /// steady-state live tick memory behavior without pre-allocating an uncompacted preseed vector).
    ///
    /// # Errors
    /// Returns [`CollectError`] when initial collection fails.
    pub fn spawn_seeded<C: Collector + Send + 'static>(
        mut collector: C,
        config: DaemonConfig,
        seed_frames: usize,
    ) -> Result<Self, CollectError> {
        let host_id;
        let mut history;
        if config.preseed.is_empty() && seed_frames == 0 {
            history = HistoryStore::new(config.history_capacity);
            if collector.needs_priming() {
                let _ = collector.collect()?;
                thread::sleep(Duration::from_millis(100));
            }
            let first = collector.collect()?;
            host_id = first.host.id.clone();
            history.push(first);
        } else if config.preseed.is_empty() {
            history = HistoryStore::new(config.history_capacity);
            if collector.needs_priming() {
                let _ = collector.collect()?;
                thread::sleep(Duration::from_millis(100));
            }
            for _ in 0..seed_frames {
                let snap = collector.collect()?;
                history.push(snap);
                history.compact_aged_processes(
                    AGED_FULL_RECENT_FRAMES,
                    AGED_COMPACT_MAX_PROCESSES,
                    None,
                );
            }
            host_id = history
                .latest()
                .map_or_else(HostId::localhost, |s| s.host.id.clone());
        } else {
            history = HistoryStore::new(config.history_capacity);
            let keep_start = config.preseed.len().saturating_sub(AGED_FULL_RECENT_FRAMES);
            for (idx, mut snap) in config.preseed.into_iter().enumerate() {
                if idx < keep_start {
                    compact_snapshot_processes(&mut snap, AGED_COMPACT_MAX_PROCESSES);
                }
                history.push(snap);
            }
            history.compact_aged_processes(
                AGED_FULL_RECENT_FRAMES,
                AGED_COMPACT_MAX_PROCESSES,
                None,
            );
            host_id = history
                .latest()
                .map_or_else(HostId::localhost, |s| s.host.id.clone());
        }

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
        let started_at = Instant::now();
        let diagnostics_log =
            DaemonDiagnosticsLog::started(started_at, tick_ms, config.history_capacity.get());
        let shared = Arc::new(DaemonShared {
            state: Mutex::new(DaemonState {
                history,
                seq: 1,
                host_id,
                collector_hints: collector.diagnostic_hints(),
            }),
            rollup: Mutex::new(None),
            changed: Condvar::new(),
            shutdown: AtomicBool::new(false),
            restart_requested: AtomicBool::new(false),
            #[cfg(unix)]
            shutdown_pipe_rx,
            #[cfg(unix)]
            shutdown_pipe_tx: Mutex::new(Some(shutdown_pipe_tx)),
            instance_id,
            active_tcp_clients: AtomicUsize::new(0),
            active_unix_clients: AtomicUsize::new(0),
            tick_ms,
            history_capacity: config.history_capacity,
            max_backfill_batch_bytes: config.max_backfill_batch_bytes,
            client_idle_timeout: config.client_idle_timeout,
            max_tcp_clients: config.max_tcp_clients.get(),
            remote_config: config.remote_config,
            started_at,
            diagnostics_log: Mutex::new(diagnostics_log),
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

    /// Returns a cloneable handle that can trigger graceful shutdown from signal threads.
    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Records a redacted warning about persistent rollup storage in daemon diagnostics.
    pub fn record_rollup_warning(&self, message: &str) {
        self.shared
            .diag_log()
            .record(LogLevel::Warning, LogCategory::Daemon, message);
    }

    /// Enables persistent SQLite WAL rollups for subsequent collected snapshots (and the latest
    /// buffered snapshot if not yet recorded). Call after binding the primary listener so losing
    /// duplicate daemon processes never open or lock the shared database.
    ///
    /// # Errors
    /// Returns [`RollupStoreError`] if opening or validating `path` fails.
    pub fn enable_rollup_store(
        &self,
        path: PathBuf,
        max_bytes: u64,
    ) -> Result<(), RollupStoreError> {
        if self.shared.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let writer = RollupWriterHandle::spawn(path, max_bytes)?;
        let latest = match self.shared.state.lock() {
            Ok(guard) => guard.history.latest().cloned(),
            Err(poisoned) => poisoned.into_inner().history.latest().cloned(),
        };
        let mut aggregator = RollupAggregator::new();
        let mut last_ts_ms = None;
        if let Some(ref snap) = latest {
            last_ts_ms = Some(snap.timestamp_ms);
            if let Some(batch) = aggregator.observe(snap) {
                writer.enqueue(batch);
            }
        }
        let mut guard = match self.shared.rollup.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if self.shared.shutdown.load(Ordering::Acquire) {
            drop(guard);
            let final_batch = aggregator.flush_all();
            let mut writer = writer;
            writer.flush_and_shutdown(final_batch);
            return Ok(());
        }
        *guard = Some(RollupRuntime {
            aggregator,
            writer,
            last_ts_ms,
        });
        Ok(())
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
        if let Err(err) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(token_path);
            return Err(err);
        }

        let shared = Arc::clone(&self.shared);
        let owned_token_path = token_path.to_path_buf();
        let handle = thread::Builder::new()
            .name(String::from("barod-admin-tcp-accept"))
            .spawn(move || {
                accept_authenticated_tcp_loop(
                    &listener,
                    &shared,
                    secret,
                    ClientPrivilege::RemoteAdmin,
                    "barod-admin-tcp-client",
                );
                let _ = fs::remove_file(&owned_token_path);
            })?;
        Ok((bound, handle))
    }

    /// Binds a token-authenticated loopback TCP listener (`ClientPrivilege::LocalUnix`) and
    /// atomically writes `{addr, token}` to `auth_path` for local diagnostics and graceful shutdown.
    ///
    /// # Errors
    /// Returns an `io::Error` if generating the secret, binding loopback TCP, writing `auth_path`,
    /// or spawning the accept thread fails.
    pub fn serve_local_tcp_authenticated(
        &self,
        auth_path: &Path,
    ) -> io::Result<(SocketAddr, JoinHandle<()>)> {
        let auth_lock = Arc::new(acquire_local_auth_lock(auth_path)?);
        ensure_local_auth_path_available(auth_path)?;

        let mut secret = [0_u8; 32];
        getrandom::fill(&mut secret).map_err(|err| io::Error::other(err.to_string()))?;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let bound = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let payload = serde_json::to_string(&LocalTcpAuthFile {
            addr: bound.to_string(),
            token: encode_hex_lower(&secret),
        })
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        write_admin_token_file(auth_path, format!("{payload}\n").as_bytes())?;

        let shared = Arc::clone(&self.shared);
        let owned_auth_path = auth_path.to_path_buf();
        let thread_lock = Arc::clone(&auth_lock);
        let handle = match thread::Builder::new()
            .name(String::from("barod-local-tcp-accept"))
            .spawn(move || {
                // Keep the per-path lock until owned descriptor cleanup finishes so concurrent
                // starts with different TCP ports cannot race on `auth_path`.
                let _auth_lock = thread_lock;
                accept_authenticated_tcp_loop(
                    &listener,
                    &shared,
                    secret,
                    ClientPrivilege::LocalUnix,
                    "barod-local-tcp-client",
                );
                remove_local_auth_if_owned(&owned_auth_path, bound, &secret);
            }) {
            Ok(h) => h,
            Err(err) => {
                remove_local_auth_if_owned(auth_path, bound, &secret);
                return Err(err);
            }
        };
        Ok((bound, handle))
    }

    /// Serves one SSH/CLI client stream directly over standard input and output.
    ///
    /// A direct stdio server exists solely for this SSH session (no persistent background ring),
    /// so session metadata reports `persistent_daemon = false`.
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
            false,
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
        let runtime = match self.shared.rollup.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(mut rt) = runtime {
            let final_batch = rt.aggregator.flush_all();
            rt.writer.flush_and_shutdown(final_batch);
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

/// Companion local authenticated loopback TCP descriptor path placed beside `socket_path`.
#[must_use]
pub fn local_auth_path_for(socket_path: &Path) -> PathBuf {
    let stem = socket_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("barod");
    socket_path.with_file_name(format!("{stem}-local.auth"))
}

/// Reads and strictly validates a `<stem>-local.auth` file written by
/// [`DaemonServer::serve_local_tcp_authenticated`].
///
/// # Errors
/// Returns `PermissionDenied` for symlinks, non-regular files, or loose Unix permissions, and
/// `InvalidData` for oversized files, malformed JSON, non-loopback addresses, or invalid tokens.
pub fn read_local_auth_file(path: &Path) -> io::Result<LocalTcpAuth> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("refusing non-regular local auth file {}", path.display()),
        ));
    }
    #[cfg(unix)]
    if (meta.permissions().mode() & 0o077) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("unsafe permissions on local auth file {}", path.display()),
        ));
    }
    if meta.len() > MAX_LOCAL_AUTH_FILE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "local auth file exceeds maximum size",
        ));
    }

    let file = OpenOptions::new().read(true).open(path)?;
    let mut raw = Vec::new();
    let _ = file
        .take(MAX_LOCAL_AUTH_FILE_BYTES + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_LOCAL_AUTH_FILE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "local auth file exceeds maximum size",
        ));
    }

    let parsed: LocalTcpAuthFile = serde_json::from_slice(&raw).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid local auth JSON: {err}"),
        )
    })?;
    let addr: SocketAddr = parsed.addr.parse().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid local auth addr: {err}"),
        )
    })?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "local auth address must be non-zero loopback",
        ));
    }
    let secret = decode_hex_32(&parsed.token)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid local auth token"))?;
    Ok(LocalTcpAuth { addr, secret })
}

fn decode_hex_32(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim().as_bytes();
    let (pairs, remainder) = trimmed.as_chunks::<2>();
    if !remainder.is_empty() || pairs.len() != 32 {
        return None;
    }
    let mut out = [0_u8; 32];
    for (dst, &[hi_b, lo_b]) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(hi_b)?;
        let lo = hex_nibble(lo_b)?;
        *dst = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn is_tcp_listener_closed_within(addr: SocketAddr, timeout: Duration) -> bool {
    matches!(
        TcpStream::connect_timeout(&addr, timeout),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::AddrNotAvailable | ErrorKind::NotFound
            )
    )
}

fn acquire_local_auth_lock(auth_path: &Path) -> io::Result<fs::File> {
    let mut os = auth_path.as_os_str().to_os_string();
    os.push(".lock");
    let lock_path = PathBuf::from(os);
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing non-regular local auth lock {}",
                    lock_path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut opts = OpenOptions::new();
    let _ = opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.mode(0o600);
    }
    let lock = opts.open(&lock_path)?;
    #[cfg(unix)]
    lock.set_permissions(fs::Permissions::from_mode(0o600))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
            ErrorKind::AddrInUse,
            format!(
                "local auth endpoint already active: {}",
                auth_path.display()
            ),
        )),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

fn ensure_local_auth_path_available(auth_path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(auth_path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing non-regular local auth file {}",
                    auth_path.display()
                ),
            ));
        }
        Ok(_) => {}
    }
    match read_local_auth_file(auth_path) {
        Ok(existing) => {
            let stale_probe = if cfg!(unix) {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(3)
            };
            if is_tcp_listener_closed_within(existing.addr, stale_probe) {
                Ok(())
            } else {
                Err(io::Error::new(
                    ErrorKind::AddrInUse,
                    format!(
                        "local auth endpoint already active: {}",
                        auth_path.display()
                    ),
                ))
            }
        }
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn probe_local_auth_live(path: &Path) -> bool {
    const READY_NONCE: u64 = 0x5245_4144;
    let Ok(auth) = read_local_auth_file(path) else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&auth.addr, Duration::from_millis(100)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    if stream.write_all(&auth.secret).is_err()
        || write_frame(&mut stream, &ClientRequest::Ping { nonce: READY_NONCE }).is_err()
        || stream.flush().is_err()
    {
        return false;
    }
    matches!(
        read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_millis(250), None),
        Ok(Some(ServerMessage::Pong {
            nonce: READY_NONCE,
            ..
        }))
    )
}

fn remove_local_auth_if_owned(path: &Path, expected_addr: SocketAddr, expected_secret: &[u8; 32]) {
    let Ok(current) = read_local_auth_file(path) else {
        return;
    };
    if current.addr == expected_addr && bool::from(current.secret.ct_eq(expected_secret)) {
        let _ = fs::remove_file(path);
    }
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
        match collector.collect() {
            Ok(snap) => {
                // Observe into rollup store before taking `state` lock so lock scopes never nest.
                {
                    let mut rollup = match shared.rollup.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    if let Some(rt) = rollup.as_mut()
                        && rt.last_ts_ms != Some(snap.timestamp_ms)
                    {
                        rt.last_ts_ms = Some(snap.timestamp_ms);
                        if let Some(batch) = rt.aggregator.observe(&snap) {
                            rt.writer.enqueue(batch);
                        }
                    }
                }
                let mut guard = match shared.state.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                guard.host_id = snap.host.id.clone();
                guard.collector_hints = collector.diagnostic_hints();
                guard.history.push(snap);
                guard.history.compact_aged_processes(
                    AGED_FULL_RECENT_FRAMES,
                    AGED_COMPACT_MAX_PROCESSES,
                    None,
                );
                guard.seq = guard.seq.saturating_add(1);
                drop(guard);
                shared.diag_log().note_sample();
                shared.changed.notify_all();
            }
            Err(err) => shared.diag_log().note_collector_error(&err),
        }
    }
    let runtime = match shared.rollup.lock() {
        Ok(mut g) => g.take(),
        Err(p) => p.into_inner().take(),
    };
    if let Some(mut rt) = runtime {
        let final_batch = rt.aggregator.flush_all();
        rt.writer.flush_and_shutdown(final_batch);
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

#[cfg(not(unix))]
const NONBLOCKING_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[cfg(any(test, not(unix)))]
fn wait_nonblocking_accept_backoff(shared: &DaemonShared, wait_for: Duration) {
    let guard = match shared.state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if !shared.shutdown.load(Ordering::Acquire) {
        let _ = shared.changed.wait_timeout(guard, wait_for);
    }
}

#[cfg(not(unix))]
fn run_tcp_accept_loop<OnConn>(
    listener: &TcpListener,
    shared: &Arc<DaemonShared>,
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
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                wait_nonblocking_accept_backoff(shared, NONBLOCKING_ACCEPT_POLL_INTERVAL);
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

fn accept_tcp_loop(listener: &TcpListener, shared: &Arc<DaemonShared>) {
    #[cfg(unix)]
    run_accept_loop(listener, shared, TcpListener::accept, |(stream, _peer)| {
        spawn_tcp_client(stream, Arc::clone(shared));
    });
    #[cfg(not(unix))]
    run_tcp_accept_loop(listener, shared, |(stream, _peer)| {
        spawn_tcp_client(stream, Arc::clone(shared));
    });
}

fn accept_authenticated_tcp_loop(
    listener: &TcpListener,
    shared: &Arc<DaemonShared>,
    secret: [u8; 32],
    privilege: ClientPrivilege,
    thread_name: &'static str,
) {
    let handle_conn = |(stream, peer): (TcpStream, SocketAddr)| {
        if !peer.ip().is_loopback() {
            return;
        }
        spawn_authenticated_tcp_client(stream, Arc::clone(shared), secret, privilege, thread_name);
    };
    #[cfg(unix)]
    run_accept_loop(listener, shared, TcpListener::accept, handle_conn);
    #[cfg(not(unix))]
    run_tcp_accept_loop(listener, shared, handle_conn);
}

fn spawn_authenticated_tcp_client(
    mut stream: TcpStream,
    shared: Arc<DaemonShared>,
    secret: [u8; 32],
    privilege: ClientPrivilege,
    thread_name: &'static str,
) {
    let Some(slot) = ClientSlotGuard::try_acquire(Arc::clone(&shared), true) else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(CLIENT_SOCKET_WRITE_TIMEOUT));
    let _ = thread::Builder::new()
        .name(String::from(thread_name))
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
            let persistent = is_persistent_daemon(&shared);
            let _ = serve_stream(stream, writer, &shared, privilege, persistent, idle);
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
    #[cfg(unix)]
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
            let persistent = is_persistent_daemon(&shared);
            let _ = serve_stream(
                stream,
                writer,
                &shared,
                ClientPrivilege::RemoteReadOnly,
                persistent,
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
            let persistent = is_persistent_daemon(&shared);
            let _ = serve_stream(stream, writer, &shared, privilege, persistent, idle);
        });
}

fn is_persistent_daemon(shared: &DaemonShared) -> bool {
    shared.remote_config.as_ref().is_none_or(|r| r.persistent)
}

fn serve_stream<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    shared: &Arc<DaemonShared>,
    privilege: ClientPrivilege,
    persistent_daemon: bool,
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
            ClientRequest::Ping { nonce } => write_pong(&mut writer, nonce)?,
            ClientRequest::Shutdown => {
                return handle_shutdown_request(&mut writer, shared, privilege);
            }
            ClientRequest::PairingMutation { .. } | ClientRequest::RemoteConfigMutation { .. } => {
                let message = String::from(restricted_mutation_error(&req, privilege));
                write_frame(&mut writer, &ServerMessage::Error { message })?;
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
            ClientRequest::RequestHistory {
                protocol_version,
                query,
            } => {
                check_request_protocol_version(&mut writer, protocol_version)?;
                handle_history_query(&mut writer, shared, persistent_daemon, &query)?;
            }
            ClientRequest::Subscribe { .. }
            | ClientRequest::SubscribeSession { .. }
            | ClientRequest::SubscribeSessionCompressed { .. } => {
                handle_subscribe_request(&mut writer, shared, persistent_daemon, &req)?;
                return Ok(());
            }
            ClientRequest::RequestDiagnostics { .. }
            | ClientRequest::RequestRemoteDiagnostics { .. } => {
                send_diagnostics(&mut writer, shared, privilege, persistent_daemon, &req)?;
            }
        }
    }
    Ok(())
}

fn handle_subscribe_request<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    persistent_daemon: bool,
    req: &ClientRequest,
) -> Result<(), ProtocolError> {
    let (protocol_version, since_ts_ms, session_opts, compress) = match *req {
        ClientRequest::Subscribe {
            protocol_version,
            since_ts_ms,
        } => (protocol_version, since_ts_ms, None, false),
        ClientRequest::SubscribeSession {
            protocol_version,
            since_ts_ms,
            expected_instance_id,
        } => (
            protocol_version,
            since_ts_ms,
            Some(SessionBackfillOpts {
                persistent_daemon,
                expected_instance_id,
            }),
            false,
        ),
        ClientRequest::SubscribeSessionCompressed {
            protocol_version,
            since_ts_ms,
            expected_instance_id,
        } => (
            protocol_version,
            since_ts_ms,
            Some(SessionBackfillOpts {
                persistent_daemon,
                expected_instance_id,
            }),
            true,
        ),
        _ => return Ok(()),
    };
    check_request_protocol_version(writer, protocol_version)?;
    stream_subscription(writer, shared, since_ts_ms, session_opts, compress)
}

fn write_pong<W: Write>(writer: &mut W, nonce: u64) -> Result<(), ProtocolError> {
    let server_ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    write_frame(
        writer,
        &ServerMessage::Pong {
            nonce,
            server_ts_ms,
        },
    )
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
        shared.diag_log().record(
            LogLevel::Warning,
            LogCategory::Access,
            "Refused a shutdown request from a remote client",
        );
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

/// Remote policy gate for diagnostics: local sockets always pass; remote read-only and admin
/// peers need device policy to allow their scope, failing closed on any policy error.
fn diagnostics_access(
    shared: &DaemonShared,
    privilege: ClientPrivilege,
) -> Result<DiagnosticsAccess, &'static str> {
    let (access, scope) = match privilege {
        ClientPrivilege::LocalUnix => return Ok(DiagnosticsAccess::Local),
        ClientPrivilege::RemoteReadOnly => (
            DiagnosticsAccess::MonitoringReadOnly,
            AccessScope::MonitoringReadOnly,
        ),
        ClientPrivilege::RemoteAdmin => {
            (DiagnosticsAccess::RemoteConfig, AccessScope::RemoteConfig)
        }
    };
    let policy_path = shared
        .remote_config
        .as_ref()
        .and_then(|r| r.policy_path.clone())
        .unwrap_or_else(crate::pairing::default_policy_path);
    let policy = crate::pairing::evaluate_policy_file(&policy_path);
    if policy.effective.allows_scope(scope) {
        Ok(access)
    } else {
        Err("permission_denied: device policy does not allow remote diagnostics")
    }
}

fn send_diagnostics<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    privilege: ClientPrivilege,
    persistent_daemon: bool,
    req: &ClientRequest,
) -> Result<(), ProtocolError> {
    let (protocol_version, max_log_entries, effective_privilege) = match *req {
        ClientRequest::RequestDiagnostics {
            protocol_version,
            max_log_entries,
        } => (protocol_version, max_log_entries, privilege),
        ClientRequest::RequestRemoteDiagnostics {
            protocol_version,
            max_log_entries,
        } => (
            protocol_version,
            max_log_entries,
            ClientPrivilege::RemoteReadOnly,
        ),
        _ => return Ok(()),
    };
    check_request_protocol_version(writer, protocol_version)?;
    let access = match diagnostics_access(shared, effective_privilege) {
        Ok(access) => access,
        Err(message) => {
            shared.diag_log().record(
                LogLevel::Warning,
                LogCategory::Access,
                "Refused diagnostics for a remote client not allowed by device policy",
            );
            return write_frame(
                writer,
                &ServerMessage::Error {
                    message: String::from(message),
                },
            );
        }
    };
    let facts = {
        let guard = match shared.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        DaemonFacts {
            host_id: guard.host_id.clone(),
            instance_id: shared.instance_id,
            persistent_daemon,
            tick_ms: shared.tick_ms,
            history_len: guard.history.len(),
            history_capacity: guard.history.capacity(),
            uptime_secs: shared.started_at.elapsed().as_secs(),
            latest: guard.history.latest().cloned(),
            collector_hints: guard.collector_hints.clone(),
            access,
        }
    };
    let payload = build_daemon_payload(&facts, &shared.diag_log(), max_log_entries);
    write_frame(writer, &ServerMessage::Diagnostics(Box::new(payload)))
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

    let frames = latest_snap.map_or_default(|snap| {
        let mut encoder = DeltaEncoder::new();
        vec![encoder.encode(&snap)]
    });
    write_frame(writer, &ServerMessage::Backfill { frames, done: true })
}

fn validate_single_host(history: &HistoryStore) -> Result<HostId, HistoryQueryRejection> {
    let Some(first) = history.frame(0) else {
        return Err(HistoryQueryRejection::Empty);
    };
    let host_id = first.host_id().clone();
    if history.frames().all(|s| s.host_id() == &host_id) {
        Ok(host_id)
    } else {
        Err(HistoryQueryRejection::MixedHosts)
    }
}

fn handle_history_query<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    persistent_daemon: bool,
    query: &HistoryQuery,
) -> Result<(), ProtocolError> {
    match *query {
        HistoryQuery::SessionInfo => {
            let info = {
                let guard = match shared.state.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                DaemonSessionInfo {
                    host_id: guard.host_id.clone(),
                    instance_id: shared.instance_id,
                    persistent_daemon,
                    tick_ms: shared.tick_ms,
                    history_len: guard.history.len(),
                    history_capacity: guard.history.capacity(),
                    oldest_ts_ms: guard.history.oldest_timestamp_ms(),
                    latest_ts_ms: guard.history.latest().map(|s| s.timestamp_ms),
                    last_evicted_ts_ms: guard.history.last_evicted_ts(),
                }
            };
            write_frame(
                writer,
                &ServerMessage::History(HistoryReply::SessionInfo(info)),
            )
        }
        HistoryQuery::Summary { from_ms, to_ms } => {
            send_history_summary(writer, shared, from_ms, to_ms)
        }
        HistoryQuery::PeakPair => send_history_peak_pair(writer, shared),
        HistoryQuery::ExactPair { from_ms, to_ms } => {
            send_history_exact_pair(writer, shared, from_ms, to_ms)
        }
        HistoryQuery::Window {
            from_ms,
            to_ms,
            max_frames,
        } => send_history_window(
            writer,
            shared,
            persistent_daemon,
            from_ms,
            to_ms,
            max_frames,
            false,
        ),
        HistoryQuery::WindowCompressed {
            from_ms,
            to_ms,
            max_frames,
        } => send_history_window(
            writer,
            shared,
            persistent_daemon,
            from_ms,
            to_ms,
            max_frames,
            true,
        ),
    }
}

/// Clones the compact ring buffer under the collector mutex so read-only history analysis
/// (`Summary`, `PeakPair`, `ExactPair`) runs lock-free without materializing every frame.
fn snapshot_history_view(shared: &Arc<DaemonShared>) -> HistoryStore {
    let guard = match shared.state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.history.clone()
}

fn send_history_summary<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
) -> Result<(), ProtocolError> {
    if let (Some(f), Some(t)) = (from_ms, to_ms)
        && f > t
    {
        return write_frame(
            writer,
            &ServerMessage::History(HistoryReply::Rejected(
                HistoryQueryRejection::InvalidRange {
                    from_ms: f,
                    to_ms: t,
                },
            )),
        );
    }

    let history = snapshot_history_view(shared);
    let extracted = match validate_single_host(&history) {
        Err(rej) => Err(rej),
        Ok(host_id) => {
            let retained_first = history.oldest_timestamp_ms().unwrap_or(0);
            let retained_last = history.latest_timestamp_ms().unwrap_or(0);
            let samples: Vec<HistorySampleSummary> = history
                .iter_window_frames(from_ms, to_ms)
                .map(|s| HistorySampleSummary {
                    timestamp_ms: s.timestamp_ms(),
                    health: s.default_health(),
                    partial: s.is_partial_processes(),
                })
                .collect();
            let first_ms = samples.first().map_or(retained_first, |s| s.timestamp_ms);
            let last_ms = samples.last().map_or(retained_last, |s| s.timestamp_ms);
            Ok((host_id, first_ms, last_ms, samples))
        }
    };

    let (host_id, first_ms, last_ms, samples) = match extracted {
        Ok(data) => data,
        Err(rej) => {
            return write_frame(writer, &ServerMessage::History(HistoryReply::Rejected(rej)));
        }
    };

    let total_count = samples.len();
    if samples.is_empty() {
        return write_frame(
            writer,
            &ServerMessage::History(HistoryReply::SummaryChunk {
                host_id,
                first_ms,
                last_ms,
                total_count: 0,
                samples: Vec::new(),
                done: true,
            }),
        );
    }

    let chunk_count = total_count.div_ceil(MAX_HISTORY_SUMMARY_CHUNK_SAMPLES);
    for (idx, chunk) in samples
        .chunks(MAX_HISTORY_SUMMARY_CHUNK_SAMPLES)
        .enumerate()
    {
        write_frame(
            writer,
            &ServerMessage::History(HistoryReply::SummaryChunk {
                host_id: host_id.clone(),
                first_ms,
                last_ms,
                total_count,
                samples: chunk.to_vec(),
                done: idx + 1 == chunk_count,
            }),
        )?;
    }
    Ok(())
}

fn send_history_peak_pair<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
) -> Result<(), ProtocolError> {
    let history = snapshot_history_view(shared);
    let reply = match validate_single_host(&history) {
        Err(rej) => HistoryReply::Rejected(rej),
        Ok(_) => {
            if let Some((before_sel, after_idx)) = peak_pair(&history) {
                match (history.get(before_sel.index), history.get(after_idx)) {
                    (Some(before), Some(after)) => HistoryReply::Pair {
                        before: CompactedSnapshot::from_snapshot(before.into_owned()),
                        after: CompactedSnapshot::from_snapshot(after.into_owned()),
                        baseline_period: Some(before_sel.period.into()),
                    },
                    _ => HistoryReply::Rejected(HistoryQueryRejection::Empty),
                }
            } else {
                let rej = if history.find_peak_spike_index().is_some() {
                    HistoryQueryRejection::NoBaselineBeforePeak
                } else {
                    HistoryQueryRejection::NoPressureSpike
                };
                HistoryReply::Rejected(rej)
            }
        }
    };
    write_frame(writer, &ServerMessage::History(reply))
}

fn send_history_exact_pair<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    from_ms: u64,
    to_ms: u64,
) -> Result<(), ProtocolError> {
    if from_ms >= to_ms {
        return write_frame(
            writer,
            &ServerMessage::History(HistoryReply::Rejected(
                HistoryQueryRejection::InvalidRange { from_ms, to_ms },
            )),
        );
    }

    let history = snapshot_history_view(shared);
    let reply = match validate_single_host(&history) {
        Err(rej) => HistoryReply::Rejected(rej),
        Ok(host_id) => {
            let first_ms = history.oldest_timestamp_ms().unwrap_or(0);
            let last_ms = history.latest_timestamp_ms().unwrap_or(0);
            let before = history
                .exact_index(from_ms)
                .and_then(|idx| history.get(idx))
                .map(std::borrow::Cow::into_owned);
            let after = history
                .exact_index(to_ms)
                .and_then(|idx| history.get(idx))
                .map(std::borrow::Cow::into_owned);
            match (before, after) {
                (Some(before), Some(after)) => HistoryReply::Pair {
                    before: CompactedSnapshot::from_snapshot(before),
                    after: CompactedSnapshot::from_snapshot(after),
                    baseline_period: None,
                },
                (None, _) => HistoryReply::Rejected(HistoryQueryRejection::SampleNotFound {
                    host_id,
                    first_ms,
                    last_ms,
                    missing_ms: from_ms,
                }),
                (Some(_), None) => HistoryReply::Rejected(HistoryQueryRejection::SampleNotFound {
                    host_id,
                    first_ms,
                    last_ms,
                    missing_ms: to_ms,
                }),
            }
        }
    };
    write_frame(writer, &ServerMessage::History(reply))
}

fn send_history_window<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    persistent_daemon: bool,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    compress: bool,
) -> Result<(), ProtocolError> {
    if let (Some(f), Some(t)) = (from_ms, to_ms)
        && f > t
    {
        return write_frame(
            writer,
            &ServerMessage::History(HistoryReply::Rejected(
                HistoryQueryRejection::InvalidRange {
                    from_ms: f,
                    to_ms: t,
                },
            )),
        );
    }

    let (host_id, history_len, capacity, mut snaps, meta) = {
        let guard = match shared.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let oldest_ts_ms = guard.history.oldest_timestamp_ms();
        let latest_ts_ms = guard.history.latest_timestamp_ms();
        let last_evicted_ts_ms = guard.history.last_evicted_ts();
        let backfill_continuity = match (from_ms, last_evicted_ts_ms) {
            (Some(req_from), Some(evicted)) if req_from <= evicted => {
                BackfillContinuity::RingOverflow {
                    requested_since_ms: req_from,
                    daemon_oldest_ms: oldest_ts_ms,
                    last_evicted_ms: evicted,
                }
            }
            _ => BackfillContinuity::Contiguous,
        };
        let snaps = guard.history.backfill_window(from_ms, to_ms);
        let meta = DaemonSessionMeta {
            host_id: guard.host_id.clone(),
            instance_id: shared.instance_id,
            persistent_daemon,
            oldest_ts_ms,
            latest_ts_ms,
            last_evicted_ts_ms,
            backfill_continuity,
        };
        (
            guard.host_id.clone(),
            guard.history.len(),
            guard.history.capacity(),
            snaps,
            meta,
        )
    };

    if let Some(limit) = max_frames {
        if limit == 0 {
            snaps.clear();
        } else if snaps.len() > limit {
            let drop_count = snaps.len() - limit;
            let _ = snaps.drain(..drop_count);
        }
    }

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
    write_frame(writer, &ServerMessage::SessionMeta(meta))?;

    let mut encoder = DeltaEncoder::with_compacted_metadata();
    write_backfill_batches(writer, shared, snaps, &mut encoder, compress)
}

fn compute_backfill_continuity(
    history: &HistoryStore,
    current_instance_id: u64,
    since_ts_ms: Option<u64>,
    expected_instance_id: Option<u64>,
) -> (BackfillContinuity, Option<u64>) {
    let oldest_ts = history.oldest_timestamp_ms();
    let latest_ts = history.latest_timestamp_ms();
    let last_evicted_ts = history.last_evicted_ts();

    if let Some(prev_id) = expected_instance_id
        && prev_id != current_instance_id
    {
        let effective_since = match (since_ts_ms, latest_ts) {
            (Some(u64::MAX), _) => Some(u64::MAX),
            (Some(req_ts), Some(latest)) if req_ts > latest => None,
            (Some(req_ts), _) if oldest_ts.is_some_and(|oldest| req_ts < oldest) => None,
            _ => since_ts_ms,
        };
        return (
            BackfillContinuity::DaemonRestarted {
                previous_instance_id: prev_id,
                current_instance_id,
            },
            effective_since,
        );
    }

    match since_ts_ms {
        None | Some(u64::MAX) => (BackfillContinuity::Contiguous, since_ts_ms),
        Some(req_ts) => {
            if let Some(latest) = latest_ts
                && req_ts > latest
            {
                return (
                    BackfillContinuity::TimestampDiscontinuity {
                        requested_since_ms: req_ts,
                        daemon_oldest_ms: oldest_ts,
                        daemon_latest_ms: latest_ts,
                    },
                    None,
                );
            }
            if let Some(evicted) = last_evicted_ts
                && req_ts < evicted
            {
                return (
                    BackfillContinuity::RingOverflow {
                        requested_since_ms: req_ts,
                        daemon_oldest_ms: oldest_ts,
                        last_evicted_ms: evicted,
                    },
                    Some(req_ts),
                );
            }
            (BackfillContinuity::Contiguous, Some(req_ts))
        }
    }
}

fn write_backfill_batches<W: Write>(
    writer: &mut W,
    shared: &DaemonShared,
    backfill_snaps: Vec<Arc<SystemSnapshot>>,
    encoder: &mut DeltaEncoder,
    compress: bool,
) -> Result<(), ProtocolError> {
    // Keep inner frames uncompressed during backfill so `encode_backfill_message` compresses the
    // whole batch once rather than double-compressing individual `Full` frames.
    encoder.set_compress_full(false);
    let encoded_frames = backfill_snaps
        .into_iter()
        .map(|snapshot| encoder.encode(&snapshot))
        .collect();
    let batches = chunk_backfill_frames(encoded_frames, shared.max_backfill_batch_bytes)?;
    let last_idx = batches.len().saturating_sub(1);
    for (idx, frames) in batches.into_iter().enumerate() {
        let msg = encode_backfill_message(frames, idx == last_idx, compress)?;
        write_frame(writer, &msg)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct SessionBackfillOpts {
    persistent_daemon: bool,
    expected_instance_id: Option<u64>,
}

fn send_hello_and_backfill<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    since_ts_ms: Option<u64>,
    encoder: &mut DeltaEncoder,
) -> Result<(u64, Option<u64>), ProtocolError> {
    send_hello_and_backfill_with_meta(writer, shared, since_ts_ms, None, encoder, false)
}

fn send_hello_and_backfill_with_meta<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    since_ts_ms: Option<u64>,
    session_opts: Option<SessionBackfillOpts>,
    encoder: &mut DeltaEncoder,
    compress: bool,
) -> Result<(u64, Option<u64>), ProtocolError> {
    let (host_id, history_len, capacity, seq, backfill_snaps, latest_ts, session_meta) = {
        let guard = match shared.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let srv_latest = guard.history.latest().map(|s| s.timestamp_ms);
        let (continuity, effective_since) = compute_backfill_continuity(
            &guard.history,
            shared.instance_id,
            since_ts_ms,
            session_opts.and_then(|o| o.expected_instance_id),
        );
        let snaps = guard.history.backfill_since(effective_since);
        let meta = session_opts.map(|opts| DaemonSessionMeta {
            host_id: guard.host_id.clone(),
            instance_id: shared.instance_id,
            persistent_daemon: opts.persistent_daemon,
            oldest_ts_ms: guard.history.oldest_timestamp_ms(),
            latest_ts_ms: srv_latest,
            last_evicted_ts_ms: guard.history.last_evicted_ts(),
            backfill_continuity: continuity,
        });
        (
            guard.host_id.clone(),
            guard.history.len(),
            guard.history.capacity(),
            guard.seq,
            snaps,
            srv_latest,
            meta,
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

    if let Some(meta) = session_meta {
        write_frame(writer, &ServerMessage::SessionMeta(meta))?;
    }

    let last_sent_ts = backfill_snaps.last().map(|s| s.timestamp_ms).or(latest_ts);
    write_backfill_batches(writer, shared, backfill_snaps, encoder, compress)?;
    Ok((seq, last_sent_ts))
}

fn stream_subscription<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    since_ts_ms: Option<u64>,
    session_opts: Option<SessionBackfillOpts>,
    compress: bool,
) -> Result<(), ProtocolError> {
    let mut encoder = if session_opts.is_some() {
        DeltaEncoder::with_compacted_metadata()
    } else {
        DeltaEncoder::new()
    };
    let (mut last_seq, mut last_ts) = send_hello_and_backfill_with_meta(
        writer,
        shared,
        since_ts_ms,
        session_opts,
        &mut encoder,
        compress,
    )?;
    encoder.set_compress_full(compress);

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

/// Checks whether a client request forwarded over an SSH stdio proxy must be refused.
#[cfg(unix)]
fn stdio_proxy_blocked_reason(req: &ClientRequest) -> Option<&'static str> {
    match req {
        ClientRequest::Shutdown => Some("shutdown is disabled over stdio proxy"),
        ClientRequest::PairingMutation { .. } => {
            Some("permission_denied: pairing and grant mutations are disabled over stdio proxy")
        }
        ClientRequest::RemoteConfigMutation { .. } | ClientRequest::RemoteConfig { .. } => Some(
            "permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations over stdio proxy",
        ),
        ClientRequest::RequestDiagnostics { .. }
        | ClientRequest::RequestRemoteDiagnostics { .. } => {
            let policy =
                crate::pairing::evaluate_policy_file(&crate::pairing::default_policy_path());
            if policy
                .effective
                .allows_scope(AccessScope::MonitoringReadOnly)
            {
                None
            } else {
                Some("permission_denied: device policy does not allow remote diagnostics")
            }
        }
        ClientRequest::Ping { .. }
        | ClientRequest::RequestBackfill { .. }
        | ClientRequest::RequestLatest { .. }
        | ClientRequest::RequestHistory { .. }
        | ClientRequest::Subscribe { .. }
        | ClientRequest::SubscribeSession { .. }
        | ClientRequest::SubscribeSessionCompressed { .. } => None,
    }
}

/// Outcome of verifying a server frame while at least one proxied diagnostics request is pending.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum ProxiedFrameAction {
    /// Non-diagnostics control reply (such as pipelined `Pong`); forward unchanged without decrementing.
    Passthrough,
    /// Terminal server error reply to the diagnostics request; forward unchanged and decrement pending.
    ConsumedPassthrough,
    /// Verified and downgraded `Diagnostics` frame; forward rewritten bytes and decrement pending.
    Rewritten([u8; 4], Vec<u8>),
    /// Malformed, un-encodable, or unexpected frame; fail closed and emit an error frame instead.
    Deny(&'static str),
}

/// Verifies and downgrades frames received while proxying diagnostics over SSH stdio.
///
/// Fails closed (returns [`ProxiedFrameAction::Deny`]) whenever decoding or re-encoding fails or
/// an unexpected frame arrives so an unverified local diagnostics frame can never pass through.
#[cfg(unix)]
fn verify_proxied_diagnostics_frame(payload: &[u8]) -> ProxiedFrameAction {
    let Ok(msg) = baro_core::protocol::decode_message::<ServerMessage>(payload) else {
        return ProxiedFrameAction::Deny(
            "permission_denied: refused unverified proxied diagnostics response",
        );
    };
    match msg {
        ServerMessage::Pong { .. } => ProxiedFrameAction::Passthrough,
        ServerMessage::Error { .. } => ProxiedFrameAction::ConsumedPassthrough,
        ServerMessage::Diagnostics(mut diag) => {
            diag.health.access = DiagnosticsAccess::MonitoringReadOnly;
            let before = diag.logs.len();
            diag.logs
                .retain(|entry| entry.category != LogCategory::Access);
            diag.logs_omitted = diag
                .logs_omitted
                .saturating_add((before - diag.logs.len()) as u64);
            let Ok(encoded) =
                baro_core::protocol::encode_message(&ServerMessage::Diagnostics(diag))
            else {
                return ProxiedFrameAction::Deny(
                    "permission_denied: failed to encode filtered diagnostics response",
                );
            };
            let Ok(len) = u32::try_from(encoded.len()) else {
                return ProxiedFrameAction::Deny(
                    "permission_denied: filtered diagnostics response exceeds wire limit",
                );
            };
            ProxiedFrameAction::Rewritten(len.to_be_bytes(), encoded)
        }
        _ => ProxiedFrameAction::Deny(
            "permission_denied: unexpected response to proxied diagnostics request",
        ),
    }
}

#[cfg(unix)]
fn rewrite_stdio_proxy_request(req: ClientRequest) -> (ClientRequest, bool) {
    match req {
        ClientRequest::RequestDiagnostics {
            protocol_version,
            max_log_entries,
        }
        | ClientRequest::RequestRemoteDiagnostics {
            protocol_version,
            max_log_entries,
        } => (
            ClientRequest::RequestRemoteDiagnostics {
                protocol_version,
                max_log_entries,
            },
            true,
        ),
        other => (other, false),
    }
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
    let pending_diagnostics = Arc::new(AtomicUsize::new(0));
    let in_pending_diagnostics = Arc::clone(&pending_diagnostics);
    let _in_thread = thread::Builder::new()
        .name(String::from("barod-stdio-in"))
        .spawn(move || {
            use baro_core::protocol::read_frame;
            let mut stdin = io::stdin().lock();
            while let Ok(Some(req)) = read_frame::<_, ClientRequest>(&mut stdin) {
                if let Some(message) = stdio_proxy_blocked_reason(&req) {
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
                let (forwarded, is_diag) = rewrite_stdio_proxy_request(req);
                if is_diag {
                    let _ = in_pending_diagnostics.fetch_add(1, Ordering::AcqRel);
                }
                if write_frame(&mut write_sock, &forwarded).is_err() {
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
        let (mut header, mut payload) = match read_raw_frame(&mut read_sock) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) if stdout_broken.load(Ordering::Acquire) => break,
            Err(err) => return Err(err),
        };
        let mut fail_closed = false;
        if pending_diagnostics.load(Ordering::Acquire) > 0 {
            match verify_proxied_diagnostics_frame(&payload) {
                ProxiedFrameAction::Passthrough => {}
                ProxiedFrameAction::ConsumedPassthrough => {
                    let _ = pending_diagnostics.fetch_sub(1, Ordering::AcqRel);
                }
                ProxiedFrameAction::Rewritten(new_header, new_payload) => {
                    let _ = pending_diagnostics.fetch_sub(1, Ordering::AcqRel);
                    header = new_header;
                    payload = new_payload;
                }
                ProxiedFrameAction::Deny(message) => {
                    let _ = pending_diagnostics.fetch_sub(1, Ordering::AcqRel);
                    fail_closed = true;
                    let _guard = stdout_lock.lock();
                    let mut stdout = io::stdout().lock();
                    let _ = write_frame(
                        &mut stdout,
                        &ServerMessage::Error {
                            message: String::from(message),
                        },
                    );
                }
            }
        }
        if fail_closed {
            break;
        }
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
    fn nonblocking_accept_backoff_wakes_immediately_on_shutdown() {
        use baro_core::sim::SimCollector;

        let mut sim = SimCollector::new(7);
        let preseed = sim.preseed_history(1);
        let srv = DaemonServer::spawn(
            SimCollector::new(7),
            DaemonConfig {
                tick_ms: 500,
                preseed,
                ..DaemonConfig::default()
            },
        )
        .expect("spawn server");
        let shared = Arc::clone(&srv.shared);
        let entered = Arc::new(AtomicBool::new(false));
        let entered_w = Arc::clone(&entered);
        let waiter = thread::spawn(move || {
            entered_w.store(true, Ordering::Release);
            let t0 = Instant::now();
            wait_nonblocking_accept_backoff(&shared, Duration::from_secs(5));
            t0.elapsed()
        });
        while !entered.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(Duration::from_millis(15));
        srv.shutdown();
        let elapsed = waiter.join().expect("waiter joined");
        assert!(
            elapsed < Duration::from_millis(500),
            "shutdown must wake nonblocking accept condvar immediately: {elapsed:?}"
        );

        // Once shutdown is already set, backoff returns immediately without waiting.
        let t_after = Instant::now();
        wait_nonblocking_accept_backoff(&srv.shared, Duration::from_secs(5));
        assert!(t_after.elapsed() < Duration::from_millis(100));
    }

    #[cfg(unix)]
    #[test]
    fn stdio_proxy_downgrades_diagnostics_access_and_strips_access_logs() {
        use baro_core::diagnostics::{
            DaemonDiagnosticsPayload, DaemonHealthSummary, DiagnosticLogEntry, FactSource,
        };

        let payload = DaemonDiagnosticsPayload {
            health: DaemonHealthSummary {
                observed_at_ms: 1000,
                source: FactSource::DaemonReported,
                host_label: String::from("linux-ml"),
                daemon_version: String::from(env!("CARGO_PKG_VERSION")),
                protocol_version: PROTOCOL_VERSION,
                instance_id: 1,
                uptime_secs: 60,
                persistent_daemon: true,
                tick_ms: 1000,
                history_len: 10,
                history_capacity: 900,
                last_sample_ms: Some(900),
                collector_error_count: 0,
                last_collector_error_ms: None,
                access: DiagnosticsAccess::Local,
            },
            metrics: Vec::new(),
            logs: vec![
                DiagnosticLogEntry::new(900, LogLevel::Info, LogCategory::Daemon, "Daemon started"),
                DiagnosticLogEntry::new(
                    950,
                    LogLevel::Warning,
                    LogCategory::Access,
                    "Refused remote shutdown",
                ),
            ],
            logs_omitted: 2,
        };
        let raw =
            baro_core::protocol::encode_message(&ServerMessage::Diagnostics(Box::new(payload)))
                .expect("encode");
        let (hdr, downgraded) = match verify_proxied_diagnostics_frame(&raw) {
            ProxiedFrameAction::Rewritten(hdr, bytes) => (hdr, bytes),
            other => {
                assert!(matches!(other, ProxiedFrameAction::Rewritten(_, _)));
                return;
            }
        };
        assert_eq!(u32::from_be_bytes(hdr) as usize, downgraded.len());
        let decoded: ServerMessage =
            baro_core::protocol::decode_message(&downgraded).expect("decode");
        let diag = match decoded {
            ServerMessage::Diagnostics(diag) => diag,
            other => {
                assert!(matches!(other, ServerMessage::Diagnostics(_)));
                return;
            }
        };
        assert_eq!(diag.health.access, DiagnosticsAccess::MonitoringReadOnly);
        assert_eq!(diag.logs.len(), 1);
        assert_eq!(
            diag.logs.first().map(|e| e.category),
            Some(LogCategory::Daemon)
        );
        assert_eq!(diag.logs_omitted, 3);

        // Pipelined Pong passes through; Error consumes pending; malformed or unexpected frames fail closed.
        let pong = baro_core::protocol::encode_message(&ServerMessage::Pong {
            nonce: 7,
            server_ts_ms: 1,
        })
        .expect("pong");
        assert_eq!(
            verify_proxied_diagnostics_frame(&pong),
            ProxiedFrameAction::Passthrough
        );
        let err = baro_core::protocol::encode_message(&ServerMessage::Error {
            message: String::from("denied"),
        })
        .expect("err");
        assert_eq!(
            verify_proxied_diagnostics_frame(&err),
            ProxiedFrameAction::ConsumedPassthrough
        );
        assert!(matches!(
            verify_proxied_diagnostics_frame(&[0xff, 0xff, 0xff]),
            ProxiedFrameAction::Deny(_)
        ));
        let ack = baro_core::protocol::encode_message(&ServerMessage::ShutdownAck { pid: 1 })
            .expect("ack");
        assert!(matches!(
            verify_proxied_diagnostics_frame(&ack),
            ProxiedFrameAction::Deny(_)
        ));
        let (rewritten, is_diag) = rewrite_stdio_proxy_request(ClientRequest::RequestDiagnostics {
            protocol_version: PROTOCOL_VERSION,
            max_log_entries: 8,
        });
        assert!(is_diag);
        assert_eq!(
            rewritten,
            ClientRequest::RequestRemoteDiagnostics {
                protocol_version: PROTOCOL_VERSION,
                max_log_entries: 8,
            }
        );
    }

    #[test]
    fn local_auth_rejects_active_overwrite_and_preserves_replacement_on_cleanup() {
        let dir = std::env::temp_dir().join(format!("bauthown_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let auth_path = dir.join("barod-local.auth");

        let sim1 = baro_core::sim::SimCollector::with_scenario(
            1,
            baro_core::sim::SimScenario::MlDataloader,
        );
        let srv1 = DaemonServer::spawn(sim1, DaemonConfig::default()).expect("srv1");
        let (addr1, h1) = srv1
            .serve_local_tcp_authenticated(&auth_path)
            .expect("first local auth");
        let orig = fs::read_to_string(&auth_path).expect("orig");
        let orig_auth = read_local_auth_file(&auth_path).expect("orig parsed");

        // Second daemon targeting the same auth path must fail with AddrInUse without clobbering.
        let sim2 = baro_core::sim::SimCollector::with_scenario(
            2,
            baro_core::sim::SimScenario::MlDataloader,
        );
        let srv2 = DaemonServer::spawn(sim2, DaemonConfig::default()).expect("srv2");
        let err = srv2
            .serve_local_tcp_authenticated(&auth_path)
            .expect_err("active overwrite rejected");
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        assert_eq!(fs::read_to_string(&auth_path).expect("intact"), orig);

        // Cleanup from an earlier generation must not remove a replacement descriptor.
        let wrong_secret = [0xaa_u8; 32];
        remove_local_auth_if_owned(&auth_path, addr1, &wrong_secret);
        assert!(auth_path.exists());
        let other_addr = SocketAddr::from(([127, 0, 0, 1], addr1.port().wrapping_add(1).max(1)));
        remove_local_auth_if_owned(&auth_path, other_addr, &orig_auth.secret);
        assert!(auth_path.exists());

        // Even when all MAX_UNIX_CLIENTS local slots are saturated (so ping probe fails),
        // srv2 must still refuse to overwrite srv1's active descriptor.
        let mut held_slots = Vec::with_capacity(MAX_UNIX_CLIENTS);
        for _ in 0..MAX_UNIX_CLIENTS {
            let mut s = TcpStream::connect(addr1).expect("saturate local auth slot");
            s.write_all(&orig_auth.secret).expect("write secret");
            s.flush().expect("flush secret");
            held_slots.push(s);
        }
        let sat_deadline = Instant::now() + Duration::from_secs(2);
        while probe_local_auth_live(&auth_path) && Instant::now() < sat_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !probe_local_auth_live(&auth_path),
            "expected readiness probe to fail while local slots are saturated"
        );
        let sat_err = srv2
            .serve_local_tcp_authenticated(&auth_path)
            .expect_err("saturated active daemon must not be overwritten");
        assert_eq!(sat_err.kind(), ErrorKind::AddrInUse);
        assert_eq!(
            fs::read_to_string(&auth_path).expect("intact saturated"),
            orig
        );
        drop(held_slots);

        // Matching owner removes it cleanly.
        remove_local_auth_if_owned(&auth_path, addr1, &orig_auth.secret);
        assert!(!auth_path.exists());

        srv2.shutdown();
        srv1.shutdown();
        let _ = h1.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_local_auth_starts_allow_exactly_one_winner() {
        let dir = std::env::temp_dir().join(format!("bauthrace_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let auth_path = dir.join("barod-local.auth");

        let sim1 = baro_core::sim::SimCollector::with_scenario(
            1,
            baro_core::sim::SimScenario::MlDataloader,
        );
        let sim2 = baro_core::sim::SimCollector::with_scenario(
            2,
            baro_core::sim::SimScenario::MlDataloader,
        );
        let srv1 = Arc::new(DaemonServer::spawn(sim1, DaemonConfig::default()).expect("srv1"));
        let srv2 = Arc::new(DaemonServer::spawn(sim2, DaemonConfig::default()).expect("srv2"));
        let barrier = Arc::new(std::sync::Barrier::new(2));

        let spawn_attempt = |srv: Arc<DaemonServer>, path: PathBuf, b: Arc<std::sync::Barrier>| {
            thread::spawn(move || {
                b.wait();
                srv.serve_local_tcp_authenticated(&path)
            })
        };
        let t1 = spawn_attempt(Arc::clone(&srv1), auth_path.clone(), Arc::clone(&barrier));
        let t2 = spawn_attempt(Arc::clone(&srv2), auth_path.clone(), Arc::clone(&barrier));
        let r1 = t1.join().expect("t1");
        let r2 = t2.join().expect("t2");

        let mut ok_handles = Vec::new();
        let mut addr_in_use = 0_usize;
        for res in [r1, r2] {
            match res {
                Ok((_addr, h)) => ok_handles.push(h),
                Err(err) => {
                    assert_eq!(err.kind(), ErrorKind::AddrInUse, "unexpected error: {err}");
                    addr_in_use += 1;
                }
            }
        }
        assert_eq!(ok_handles.len(), 1);
        assert_eq!(addr_in_use, 1);
        assert!(probe_local_auth_live(&auth_path));

        srv1.shutdown();
        srv2.shutdown();
        for h in ok_handles {
            let _ = h.join();
        }
        assert!(!auth_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
