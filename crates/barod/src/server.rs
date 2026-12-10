use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

use baro_core::collector::{CollectError, Collector};
use baro_core::history::HistoryStore;
use baro_core::protocol::{
    ClientRequest, DeltaEncoder, PROTOCOL_VERSION, ProtocolError, ServerMessage,
    check_protocol_version, read_frame, write_frame,
};
use baro_core::types::{HostId, SystemSnapshot};

/// Default loopback TCP port used when explicit TCP serving is requested.
pub const DEFAULT_TCP_PORT: u16 = 47_621;

/// Configuration for [`DaemonServer`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub tick_ms: u64,
    pub history_capacity: NonZeroUsize,
    pub preseed: Vec<SystemSnapshot>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            tick_ms: 1_000,
            history_capacity: NonZeroUsize::MIN.saturating_add(899),
            preseed: Vec::new(),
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
    tick_ms: u64,
}

/// Persistent in-memory telemetry recorder serving multiple local and remote clients cleanly.
#[derive(Debug)]
pub struct DaemonServer {
    shared: Arc<DaemonShared>,
    collector_thread: Option<JoinHandle<()>>,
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

        let tick_ms = config.tick_ms.max(50);
        let shared = Arc::new(DaemonShared {
            state: Mutex::new(DaemonState {
                history,
                seq: 1,
                host_id,
            }),
            changed: Condvar::new(),
            shutdown: AtomicBool::new(false),
            tick_ms,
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
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.changed.notify_all();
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
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;
        let shared = Arc::clone(&self.shared);
        let sock_path = path.to_path_buf();
        thread::Builder::new()
            .name(String::from("barod-unix-accept"))
            .spawn(move || {
                accept_unix_loop(&listener, &shared);
                let _ = fs::remove_file(&sock_path);
            })
    }

    /// Serves one SSH/CLI client stream directly over standard input and output.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if reading or writing frames fails abnormally.
    pub fn serve_stdio(&self) -> Result<(), ProtocolError> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        serve_stream(stdin.lock(), stdout.lock(), &self.shared)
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

/// Default per-user Unix socket location (`$XDG_RUNTIME_DIR/baro/barod.sock` or temp fallback).
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime.trim().is_empty()
    {
        return PathBuf::from(runtime).join("baro/barod.sock");
    }
    std::env::temp_dir().join("baro/barod.sock")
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

fn collector_loop<C: Collector>(collector: &mut C, shared: &Arc<DaemonShared>) {
    while !shared.shutdown.load(Ordering::Acquire) {
        sleep_interruptible(Duration::from_millis(shared.tick_ms), &shared.shutdown);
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

fn accept_tcp_loop(listener: &TcpListener, shared: &Arc<DaemonShared>) {
    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => spawn_tcp_client(stream, Arc::clone(shared)),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
}

fn spawn_tcp_client(stream: TcpStream, shared: Arc<DaemonShared>) {
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = writer.set_nonblocking(false);
    let _ = thread::Builder::new()
        .name(String::from("barod-tcp-client"))
        .spawn(move || {
            let _ = serve_stream(stream, writer, &shared);
        });
}

#[cfg(unix)]
fn prepare_unix_socket_path(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                ErrorKind::AddrInUse,
                format!("daemon already listening at {}", path.display()),
            ));
        }
        fs::remove_file(path)?;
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
            Err(_) => break,
        }
    }
}

#[cfg(unix)]
fn spawn_unix_client(stream: UnixStream, shared: Arc<DaemonShared>) {
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let _ = stream.set_nonblocking(false);
    let _ = writer.set_nonblocking(false);
    let _ = thread::Builder::new()
        .name(String::from("barod-unix-client"))
        .spawn(move || {
            let _ = serve_stream(stream, writer, &shared);
        });
}

fn serve_stream<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    shared: &Arc<DaemonShared>,
) -> Result<(), ProtocolError> {
    while !shared.shutdown.load(Ordering::Acquire) {
        let Some(req) = read_frame::<_, ClientRequest>(&mut reader)? else {
            return Ok(());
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

fn send_hello_and_backfill<W: Write>(
    writer: &mut W,
    shared: &Arc<DaemonShared>,
    since_ts_ms: Option<u64>,
    encoder: &mut DeltaEncoder,
) -> Result<(u64, Option<u64>), ProtocolError> {
    let (host_id, history_len, capacity, seq, backfill_snaps) = {
        let guard = match shared.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let snaps = guard.history.backfill_since(since_ts_ms);
        (
            guard.host_id.clone(),
            guard.history.len(),
            guard.history.capacity(),
            guard.seq,
            snaps,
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

    let last_sent_ts = backfill_snaps
        .last()
        .map(|s| s.timestamp_ms)
        .or(since_ts_ms);
    let frames = encoder.encode_batch(&backfill_snaps);
    write_frame(writer, &ServerMessage::Backfill { frames })?;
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
        let next_batch: Vec<SystemSnapshot> = {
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

/// Proxies stdin/stdout directly to a live Unix socket daemon when one is already warm.
///
/// # Errors
/// Returns an `io::Error` if connecting fails or stream forwarding aborts unexpectedly.
#[cfg(unix)]
pub fn proxy_stdio_to_unix(path: &Path) -> io::Result<()> {
    let mut read_sock = UnixStream::connect(path)?;
    let mut write_sock = read_sock.try_clone()?;

    let in_thread = thread::Builder::new()
        .name(String::from("barod-stdio-in"))
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let _ = io::copy(&mut stdin, &mut write_sock);
            let _ = write_sock.shutdown(std::net::Shutdown::Write);
        })?;

    let mut stdout = io::stdout().lock();
    let copy_res = io::copy(&mut read_sock, &mut stdout);
    let _ = stdout.flush();
    let _ = in_thread.join();
    copy_res.map(|_| ())
}

fn sleep_interruptible(duration: Duration, shutdown: &AtomicBool) {
    let step = Duration::from_millis(50);
    let mut elapsed = Duration::ZERO;
    while elapsed < duration && !shutdown.load(Ordering::Acquire) {
        let chunk = step.min(duration.saturating_sub(elapsed));
        thread::sleep(chunk);
        elapsed += chunk;
    }
}
