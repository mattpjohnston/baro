use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
};

use baro_collectors::NativeCollector;
use baro_core::collector::{CollectError, Collector};
use baro_core::comparison::{BaselinePeriod, peak_pair};
use baro_core::diagnostics::DaemonDiagnosticsPayload;
use baro_core::history::{
    AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore, compact_snapshot_processes,
};
use baro_core::hosts::{Endpoint, HostRegistry, PeerOrigin, PeerStatus, validate_ssh_components};
use baro_core::pairing::{
    ConnectionSupervisorState, GapReason, RouteKind, StaleGapMarker, SupervisorAction,
    SupervisorConfig, SupervisorEvent,
};
use baro_core::profiles::{LensBook, LensConfig};
use baro_core::protocol::{
    BackfillContinuity, ClientRequest, DaemonSessionMeta, DeltaDecoder, HistoryQuery,
    HistoryQueryRejection, HistoryReply, HistorySampleSummary, MAX_HISTORY_SUMMARY_CHUNK_SAMPLES,
    PROTOCOL_VERSION, ProtocolError, ServerMessage, decode_backfill_frames, read_frame_bounded,
    read_frame_until, write_frame,
};
use baro_core::report::ReplaySourceKind;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};

use crate::server::{default_socket_path, default_tcp_addr};

const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_READ_TIMEOUT: Duration = Duration::from_millis(250);
const MID_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_LIVE_IDLE_TIMEOUT_MS: u64 = 15_000;
const MAX_LIVE_IDLE_TIMEOUT_MS: u64 = 300_000;

static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

type ChildSlot = Arc<Mutex<Option<Child>>>;
type ChildRegistry = Arc<Mutex<Vec<ChildSlot>>>;

/// Bidirectional transport stream over Unix socket, TCP socket, `baro-net-pair` tunnel, or SSH stdio.
#[derive(Debug)]
pub enum BarodStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
    Pair(crate::pairing::PairTransportStream),
    Ssh(SshStream),
}

/// Child SSH tunnel stream carrying `barod --stdio` packets, cleaned up on drop.
#[derive(Debug)]
pub struct SshStream {
    child: ChildSlot,
    stdin: ChildStdin,
    rx: Option<mpsc::Receiver<io::Result<Vec<u8>>>>,
    pending: Vec<u8>,
    pending_pos: usize,
    read_timeout: Mutex<Option<Duration>>,
    reader_handle: Option<JoinHandle<()>>,
}

impl SshStream {
    fn new(child: ChildSlot, stdin: ChildStdin, mut stdout: ChildStdout) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(32);
        let reader_handle = thread::Builder::new()
            .name(String::from("barod-ssh-stdout"))
            .spawn(move || {
                let mut buf = [0_u8; 16_384];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let Some(slice) = buf.get(..n) else {
                                break;
                            };
                            if tx.send(Ok(slice.to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => {}
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            child,
            stdin,
            rx: Some(rx),
            pending: Vec::new(),
            pending_pos: 0,
            read_timeout: Mutex::new(None),
            reader_handle: Some(reader_handle),
        })
    }

    fn read_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        if let Some(remaining) = self.pending.get(self.pending_pos..)
            && !remaining.is_empty()
        {
            let count = buf.len().min(remaining.len());
            if let (Some(dst), Some(src)) = (buf.get_mut(..count), remaining.get(..count)) {
                dst.copy_from_slice(src);
                self.pending_pos += count;
                if self.pending_pos >= self.pending.len() {
                    self.pending.clear();
                    self.pending_pos = 0;
                }
                return Ok(count);
            }
        }

        let Some(rx) = self.rx.as_ref() else {
            return Ok(0);
        };
        let timeout = *match self.read_timeout.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let recv_res = match timeout {
            Some(dur) => rx.recv_timeout(dur),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match recv_res {
            Ok(Ok(chunk)) => {
                if chunk.is_empty() {
                    return Ok(0);
                }
                let count = buf.len().min(chunk.len());
                let (Some(dst), Some(src)) = (buf.get_mut(..count), chunk.get(..count)) else {
                    return Ok(0);
                };
                dst.copy_from_slice(src);
                if count < chunk.len() {
                    self.pending = chunk;
                    self.pending_pos = count;
                }
                Ok(count)
            }
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                ErrorKind::TimedOut,
                "ssh stream read timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(0),
        }
    }
}

impl Drop for SshStream {
    fn drop(&mut self) {
        drop(self.rx.take());
        kill_child_slot(&self.child);
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Read for BarodStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Pair(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
            Self::Ssh(s) => s.read_chunk(buf),
        }
    }
}

impl Write for BarodStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Pair(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
            Self::Ssh(s) => s.stdin.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Pair(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
            Self::Ssh(s) => s.stdin.flush(),
        }
    }
}

impl BarodStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(timeout),
            Self::Pair(s) => s.set_read_timeout(timeout),
            Self::Tcp(s) => s.set_read_timeout(timeout),
            Self::Ssh(s) => {
                let mut guard = match s.read_timeout.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                *guard = timeout;
                Ok(())
            }
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(timeout),
            Self::Pair(s) => s.set_write_timeout(timeout),
            Self::Tcp(s) => s.set_write_timeout(timeout),
            Self::Ssh(_) => Ok(()),
        }
    }
}

/// Metadata returned when probing an endpoint (`baro hosts check` / `baro server status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointProbe {
    pub host_id: HostId,
    pub transport: String,
    pub rtt_ms: u32,
    /// Active sampling interval reported by the responding daemon, in milliseconds.
    pub tick_ms: u64,
    pub history_len: usize,
    pub history_capacity: usize,
    /// Monotonic daemon instance identifier when supported by the responding daemon.
    pub instance_id: Option<u64>,
    /// Whether the responding server is a persistent daemon (`Some(true)`) versus an ephemeral
    /// SSH session-only collector (`Some(false)`), or `None` for legacy daemons.
    pub persistent_daemon: Option<bool>,
}

/// Connects to the first reachable endpoint in declared preference order (`unix://` -> `tcp://` -> `pair://` -> `ssh://`).
///
/// # Errors
/// Returns [`CollectError`] summarizing attempted failures if no endpoint connects.
pub fn connect_ordered(endpoints: &[Endpoint]) -> Result<(BarodStream, String), CollectError> {
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }

    let mut last_err = String::from("no endpoint succeeded");
    for ep in endpoints {
        match connect_single(ep, None, None) {
            Ok((stream, label)) => return Ok((stream, label)),
            Err(err) => last_err = format!("{}: {err}", ep.transport_name()),
        }
    }
    Err(CollectError::Io(last_err))
}

fn connect_single(
    endpoint: &Endpoint,
    children: Option<&ChildRegistry>,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
    match endpoint {
        Endpoint::Unix(path) => connect_unix(path),
        Endpoint::Tcp { host, port } => {
            connect_tcp_with_deadline(host, *port, Instant::now() + CONNECT_TIMEOUT)
        }
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id: _,
            direct_addrs,
        } => connect_pair(
            endpoint_id,
            relay_url.as_deref(),
            direct_addrs,
            shutdown,
            None,
        ),
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => connect_ssh(target, *port, remote_bin.as_deref(), children, shutdown),
    }
}

fn connect_latest_endpoint(
    endpoint: &Endpoint,
    resolved_tcp_addrs: Option<&[SocketAddr]>,
    deadline: Instant,
) -> io::Result<(BarodStream, String)> {
    match endpoint {
        Endpoint::Unix(path) => connect_unix(path),
        Endpoint::Tcp { host, port } => {
            let tcp_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
            if let Some(addrs) = resolved_tcp_addrs {
                connect_tcp_addrs_with_deadline(host, *port, addrs, tcp_deadline)
            } else {
                connect_tcp_with_deadline(host, *port, tcp_deadline)
            }
        }
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => connect_ssh(target, *port, remote_bin.as_deref(), None, None),
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id: _,
            direct_addrs,
        } => connect_pair(
            endpoint_id,
            relay_url.as_deref(),
            direct_addrs,
            None,
            Some(deadline),
        ),
    }
}

fn connect_pair_existing_only(
    endpoint_id: &str,
    relay_url: Option<&str>,
    direct_addrs: &[String],
    shutdown: Option<&AtomicBool>,
    deadline: Option<Instant>,
) -> io::Result<(BarodStream, String)> {
    let stream = crate::pairing::connect_existing_pair_endpoint(
        endpoint_id,
        relay_url,
        direct_addrs,
        shutdown,
        deadline,
    )?;
    let label = if relay_url.is_some() {
        String::from("pair-relay")
    } else {
        String::from("pair")
    };
    Ok((BarodStream::Pair(stream), label))
}

fn connect_pair(
    endpoint_id: &str,
    relay_url: Option<&str>,
    direct_addrs: &[String],
    shutdown: Option<&AtomicBool>,
    deadline: Option<Instant>,
) -> io::Result<(BarodStream, String)> {
    let stream = crate::pairing::connect_pair_endpoint(
        endpoint_id,
        relay_url,
        direct_addrs,
        shutdown,
        deadline,
    )?;
    let label = if relay_url.is_some() {
        String::from("pair-relay")
    } else {
        String::from("pair")
    };
    Ok((BarodStream::Pair(stream), label))
}

const MAX_CONCURRENT_DNS_LOOKUPS: usize = 8;
static ACTIVE_DNS_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
const MAX_CONCURRENT_TCP_CONNECTS: usize = 8;
static ACTIVE_TCP_CONNECTS: AtomicUsize = AtomicUsize::new(0);

struct BoundedSlot {
    counter: &'static AtomicUsize,
}

impl BoundedSlot {
    fn try_acquire(counter: &'static AtomicUsize, limit: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        while cur < limit {
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self { counter }),
                Err(observed) => cur = observed,
            }
        }
        None
    }

    fn acquire_until(
        counter: &'static AtomicUsize,
        limit: usize,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
        label: &str,
    ) -> io::Result<Self> {
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    ErrorKind::Interrupted,
                    "diagnostics cancelled",
                ));
            }
            if let Some(slot) = Self::try_acquire(counter, limit) {
                return Ok(slot);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("timed out waiting for {label} capacity"),
                ));
            }
            thread::sleep(rem.min(Duration::from_millis(20)));
        }
    }
}

impl Drop for BoundedSlot {
    fn drop(&mut self) {
        let _ = self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn resolve_tcp_addrs_with_deadline_cancel(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> io::Result<Vec<SocketAddr>> {
    resolve_tcp_addrs_with_limits_cancel(
        host,
        port,
        deadline,
        cancel,
        &ACTIVE_DNS_LOOKUPS,
        MAX_CONCURRENT_DNS_LOOKUPS,
        |target| target.to_socket_addrs().map(Iterator::collect),
    )
}

fn resolve_tcp_addrs_with_limits_cancel<F>(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    slot_counter: &'static AtomicUsize,
    slot_limit: usize,
    resolver: F,
) -> io::Result<Vec<SocketAddr>>
where
    F: FnOnce(String) -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "diagnostics cancelled",
        ));
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            format!("timed out resolving {host}:{port}"),
        ));
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if let Some(unbracketed) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        && let Ok(ip) = unbracketed.parse::<std::net::IpAddr>()
    {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let Some(slot) = BoundedSlot::try_acquire(slot_counter, slot_limit) else {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            format!("timed out resolving {host}:{port}: DNS lookup capacity reached"),
        ));
    };
    let target = format!("{host}:{port}");
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(String::from("barod-dns-resolve"))
        .spawn(move || {
            let _slot = slot;
            let _ = tx.send(resolver(target));
        })?;
    let addrs = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "diagnostics cancelled",
            ));
        }
        let rem_wait = deadline.saturating_duration_since(Instant::now());
        if rem_wait.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("timed out resolving {host}:{port}"),
            ));
        }
        match rx.recv_timeout(rem_wait.min(CANCEL_POLL_SLICE)) {
            Ok(res) => break res?,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(format!(
                    "DNS resolver exited unexpectedly for {host}:{port}"
                )));
            }
        }
    };
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("could not resolve {host}:{port}"),
        ));
    }
    Ok(addrs)
}

#[cfg(test)]
fn resolve_tcp_addrs_with_limits<F>(
    host: &str,
    port: u16,
    deadline: Instant,
    slot_counter: &'static AtomicUsize,
    slot_limit: usize,
    resolver: F,
) -> io::Result<Vec<SocketAddr>>
where
    F: FnOnce(String) -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    resolve_tcp_addrs_with_limits_cancel(
        host,
        port,
        deadline,
        None,
        slot_counter,
        slot_limit,
        resolver,
    )
}

// REASON(2026-12-29): internal helper threads cancel flag, bounded pool state, and injectable connector for tests.
#[expect(clippy::too_many_arguments)]
fn connect_tcp_addr_with_connector_cancel<F>(
    host: &str,
    port: u16,
    addr: SocketAddr,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    slot_counter: &'static AtomicUsize,
    slot_limit: usize,
    connector: F,
) -> io::Result<TcpStream>
where
    F: FnOnce(&SocketAddr, Duration) -> io::Result<TcpStream> + Send + 'static,
{
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "diagnostics cancelled",
        ));
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            format!("timed out connecting to {host}:{port}"),
        ));
    }
    if cancel.is_none() {
        return connector(&addr, rem);
    }
    let slot =
        BoundedSlot::acquire_until(slot_counter, slot_limit, deadline, cancel, "TCP connect")?;
    let rem_after_slot = deadline.saturating_duration_since(Instant::now());
    if rem_after_slot.is_zero() {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            format!("timed out connecting to {host}:{port}"),
        ));
    }
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(String::from("barod-tcp-connect"))
        .spawn(move || {
            let _slot = slot;
            let _ = tx.send(connector(&addr, rem_after_slot));
        })?;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "diagnostics cancelled",
            ));
        }
        let rem_wait = deadline.saturating_duration_since(Instant::now());
        if rem_wait.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("timed out connecting to {host}:{port}"),
            ));
        }
        match rx.recv_timeout(rem_wait.min(CANCEL_POLL_SLICE)) {
            Ok(res) => return res,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(format!(
                    "TCP connector exited unexpectedly for {host}:{port}"
                )));
            }
        }
    }
}

fn connect_tcp_addrs_with_deadline(
    host: &str,
    port: u16,
    addrs: &[SocketAddr],
    deadline: Instant,
) -> io::Result<(BarodStream, String)> {
    connect_tcp_addrs_with_deadline_cancel(host, port, addrs, deadline, None)
}

fn connect_tcp_addrs_with_deadline_cancel(
    host: &str,
    port: u16,
    addrs: &[SocketAddr],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("could not resolve {host}:{port}"),
        ));
    }
    let mut last_err = io::Error::new(ErrorKind::NotFound, "no resolved addresses");
    for &addr in addrs {
        match connect_tcp_addr_with_connector_cancel(
            host,
            port,
            addr,
            deadline,
            cancel,
            &ACTIVE_TCP_CONNECTS,
            MAX_CONCURRENT_TCP_CONNECTS,
            TcpStream::connect_timeout,
        ) {
            Ok(stream) => return Ok((BarodStream::Tcp(stream), String::from("tcp"))),
            Err(err) => {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(io::Error::new(
                        ErrorKind::Interrupted,
                        "diagnostics cancelled",
                    ));
                }
                last_err = err;
            }
        }
    }
    Err(last_err)
}

fn connect_tcp_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
) -> io::Result<(BarodStream, String)> {
    connect_tcp_with_deadline_cancel(host, port, deadline, None)
}

fn connect_tcp_with_deadline_cancel(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
    let addrs = resolve_tcp_addrs_with_deadline_cancel(host, port, deadline, cancel)?;
    connect_tcp_addrs_with_deadline_cancel(host, port, &addrs, deadline, cancel)
}

fn connect_ssh(
    target: &str,
    port: Option<u16>,
    remote_bin: Option<&str>,
    children: Option<&ChildRegistry>,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
    if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(io::Error::new(ErrorKind::Interrupted, "shutting down"));
    }
    let bin = remote_bin.unwrap_or("barod");
    validate_ssh_components(target, Some(bin))
        .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err.to_string()))?;

    let mut child = spawn_ssh_stdio_command(target, port, bin)?;
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("ssh stdin unavailable"));
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("ssh stdout unavailable"));
    };

    let slot = Arc::new(Mutex::new(Some(child)));
    if let Some(reg) = children
        && let Ok(mut list) = reg.lock()
    {
        list.retain(|entry| entry.lock().is_ok_and(|guard| guard.is_some()));
        list.push(Arc::clone(&slot));
    }
    if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        kill_child_slot(&slot);
        return Err(io::Error::new(ErrorKind::Interrupted, "shutting down"));
    }

    let ssh_stream = match SshStream::new(Arc::clone(&slot), stdin, stdout) {
        Ok(stream) => stream,
        Err(err) => {
            kill_child_slot(&slot);
            return Err(err);
        }
    };
    Ok((BarodStream::Ssh(ssh_stream), String::from("ssh")))
}

fn kill_child_slot(slot: &ChildSlot) {
    // Take the child out first so the slot lock is never held across `wait()`, which would stall
    // `signal_kill_registry_children` on the UI thread.
    let child = slot.lock().ok().and_then(|mut guard| guard.take());
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(unix)]
fn connect_unix(path: &Path) -> io::Result<(BarodStream, String)> {
    let stream = UnixStream::connect(path)?;
    Ok((BarodStream::Unix(stream), String::from("unix")))
}

#[cfg(not(unix))]
fn connect_unix(_path: &Path) -> io::Result<(BarodStream, String)> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "unix sockets unavailable on this platform",
    ))
}

// REASON(2026-12-10): Explicit SSH transport invokes `barod --stdio` remotely without opening TCP ports.
#[allow(clippy::disallowed_types)]
fn spawn_ssh_stdio_command(target: &str, port: Option<u16>, remote_bin: &str) -> io::Result<Child> {
    let mut cmd = std::process::Command::new("ssh");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=5")
        .arg("-o")
        .arg("ServerAliveInterval=5")
        .arg("-o")
        .arg("ServerAliveCountMax=2")
        .arg("-T");
    if let Some(p) = port {
        cmd.arg("-p").arg(p.to_string());
    }
    cmd.arg("--").arg(target).arg(remote_bin).arg("--stdio");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

/// Spawns a detached Windows child without inheriting redirected pipe or disk-file stdio handles.
///
/// Clears `HANDLE_FLAG_INHERIT` on redirected `FILE_TYPE_PIPE` and `FILE_TYPE_DISK` standard handles
/// (`stdin`/`stdout`/`stderr`). Non-standard inheritable handles leaked from an outer wrapper
/// remain governed by stable Rust's `CreateProcessW(..., bInheritHandles = TRUE)`.
///
/// Attempts `CREATE_BREAKAWAY_FROM_JOB` when permitted by the caller's Job Object, falling back to
/// `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` on `PermissionDenied`. Wrappers enforcing a
/// non-breakaway Job Object (such as Windows PowerShell `Start-Process -Wait`) still wait for the
/// job by design, while redirected stdio handles are released as soon as the launcher exits.
///
/// # Errors
/// Returns an `io::Error` if clearing handle inheritance or spawning the child fails.
#[cfg(windows)]
// REASON(2026-12-29): Shared detached Windows spawn helper isolates daemon and pairing helpers from caller stdio and Job Objects.
#[allow(clippy::disallowed_types)]
pub fn spawn_detached_windows_command(command: &mut std::process::Command) -> io::Result<Child> {
    baro_collectors::windows::prevent_stdio_handle_inheritance()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let base_flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match command
        .creation_flags(base_flags | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        Ok(child) => Ok(child),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            command.creation_flags(base_flags).spawn()
        }
        Err(err) => Err(err),
    }
}

// REASON(2026-12-10): `--autostart` spawns a detached sibling `barod` daemon on first TUI launch.
#[allow(clippy::disallowed_types)]
fn spawn_local_daemon_command(bin: &Path, socket_path: &Path) -> io::Result<Child> {
    // The detached child cannot report a malformed configuration to the caller.
    crate::settings::load(&crate::settings::default_path())?;
    let mut command = std::process::Command::new(bin);
    command.arg("--socket").arg(socket_path);
    #[cfg(unix)]
    {
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }
    #[cfg(windows)]
    {
        spawn_detached_windows_command(&mut command)
    }
}

#[cfg(windows)]
// REASON(2026-12-18): Windows loopback TCP does not accept daemon shutdown requests.
#[expect(clippy::disallowed_types)]
fn stop_pid_signal(pid: NonZeroU32) -> io::Result<()> {
    let status = std::process::Command::new("taskkill")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/FI", "IMAGENAME eq barod.exe", "/PID"])
        .arg(pid.get().to_string())
        .arg("/F")
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("taskkill {pid} exited {status}")));
    }
    Ok(())
}

#[cfg(any(test, not(unix)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsPidLiveness {
    Running,
    Exited,
    Unknown,
}

#[cfg(any(test, not(unix)))]
fn parse_csv_first_two_quoted(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('"')?;
    let (first, after_first) = rest.split_once('"')?;
    let after_comma = after_first.strip_prefix(',')?;
    let pid_rest = after_comma.strip_prefix('"')?;
    let (second, _) = pid_rest.split_once('"')?;
    Some((first, second))
}

#[cfg(any(test, not(unix)))]
fn parse_windows_tasklist_barod_liveness(
    stdout: &str,
    pid: NonZeroU32,
    self_pid: u32,
) -> WindowsPidLiveness {
    let pid_str = pid.get().to_string();
    let self_pid_str = self_pid.to_string();
    let mut saw_self = false;
    for line in stdout.lines() {
        let row = line.trim();
        if let Some((image, row_pid)) = parse_csv_first_two_quoted(row) {
            if row_pid == self_pid_str {
                saw_self = true;
            }
            if row_pid == pid_str {
                return if image.eq_ignore_ascii_case("barod.exe") {
                    WindowsPidLiveness::Running
                } else {
                    WindowsPidLiveness::Exited
                };
            }
        }
    }
    if saw_self {
        WindowsPidLiveness::Exited
    } else {
        WindowsPidLiveness::Unknown
    }
}

#[cfg(windows)]
// REASON(2026-12-29): Confirms whether a recorded Windows barod.exe PID exited before removing stale PID/auth files.
#[expect(clippy::disallowed_types)]
fn windows_barod_pid_liveness(pid: NonZeroU32) -> WindowsPidLiveness {
    let Ok(output) = std::process::Command::new("tasklist")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/FO", "CSV", "/NH"])
        .output()
    else {
        return WindowsPidLiveness::Unknown;
    };
    if !output.status.success() || !output.stderr.is_empty() {
        return WindowsPidLiveness::Unknown;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_windows_tasklist_barod_liveness(&stdout, pid, std::process::id())
}

/// Checks whether `<stem>-local.auth` points at a live authenticated local `barod` listener.
#[must_use]
pub fn local_auth_ready(auth_path: &Path) -> bool {
    crate::server::probe_local_auth_live(auth_path)
}

#[cfg(not(unix))]
fn wait_for_ready_within(ready: &impl Fn() -> bool, budget: Duration) -> bool {
    let started = Instant::now();
    loop {
        if ready() {
            return true;
        }
        if started.elapsed() >= budget {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Ensures a local `barod` daemon is running (`socket_path` on Unix or default TCP on Windows) when `autostart` is enabled.
///
/// # Errors
/// Returns an `io::Error` if connecting and starting the daemon both fail.
pub fn ensure_local_daemon(socket_path: &Path, autostart: bool) -> io::Result<()> {
    #[cfg(unix)]
    let listening = || UnixStream::connect(socket_path).is_ok();
    #[cfg(not(unix))]
    let address = default_tcp_addr()
        .parse::<SocketAddr>()
        .map_err(io::Error::other)?;
    #[cfg(not(unix))]
    let listening = || TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok();
    #[cfg(not(unix))]
    let auth_path = crate::server::local_auth_path_for(socket_path);
    #[cfg(not(unix))]
    let ready = || listening() && local_auth_ready(&auth_path);

    #[cfg(unix)]
    if listening() {
        return Ok(());
    }
    #[cfg(not(unix))]
    if listening() {
        let started = Instant::now();
        loop {
            if ready() {
                return Ok(());
            }
            if !listening() {
                break;
            }
            if started.elapsed() >= DAEMON_START_TIMEOUT {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "barod is listening on TCP but its local auth endpoint is not ready",
                ));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    if !autostart {
        #[cfg(unix)]
        let address = socket_path.display();
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("no daemon at {address}"),
        ));
    }

    if socket_path == crate::server::default_socket_path()
        && let Some(res) = crate::service::try_start_via_service()
    {
        return res;
    }

    // The listener opens only after the first sample. A cold collector and
    // Windows TCP connection attempts both contribute to the elapsed time.
    let mut child = spawn_local_daemon_command(&resolve_barod_binary(), socket_path)?;
    let started = Instant::now();
    loop {
        #[cfg(unix)]
        let is_ready = listening();
        #[cfg(not(unix))]
        let is_ready = ready();
        if is_ready {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            #[cfg(not(unix))]
            if wait_for_ready_within(&ready, Duration::from_secs(2)) {
                return Ok(());
            }
            return Err(io::Error::other(format!(
                "barod exited prematurely during startup ({status})"
            )));
        }
        if started.elapsed() >= DAEMON_START_TIMEOUT {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "barod has not started listening after {DAEMON_START_TIMEOUT:?}. Check its status before retrying."
                ),
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

const LOCAL_SHUTDOWN_WAIT_TIMEOUT: Duration = if cfg!(unix) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(5)
};

/// Stops the local daemon. On Unix only the listener may remove its own socket.
///
/// # Errors
/// Returns an error if the daemon cannot confirm shutdown or remains reachable.
pub fn stop_local_daemon(socket_path: &Path) -> io::Result<u32> {
    #[cfg(unix)]
    {
        let mut stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        write_frame(&mut stream, &ClientRequest::Shutdown).map_err(io::Error::other)?;
        let ack_pid =
            match read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_secs(2), None)
            {
                Ok(Some(ServerMessage::ShutdownAck { pid })) => parse_nonzero_u32(pid)?,
                Ok(Some(ServerMessage::Error { message })) => {
                    return Err(io::Error::other(message));
                }
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "missing daemon shutdown acknowledgement",
                    ));
                }
            };
        drop(stream);
        for _ in 0..100 {
            if !socket_path.try_exists()? {
                return Ok(ack_pid.get());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::new(
            ErrorKind::TimedOut,
            "local socket still present after shutdown",
        ))
    }

    #[cfg(not(unix))]
    {
        let pid_file = crate::server::pid_path_for_socket(socket_path);
        let auth_path = crate::server::local_auth_path_for(socket_path);
        let companion_tcp = (socket_path == crate::server::default_socket_path())
            .then(|| crate::server::default_tcp_addr().parse::<SocketAddr>())
            .transpose()
            .map_err(io::Error::other)?;
        match stop_authenticated_local_tcp_and_wait(
            &auth_path,
            companion_tcp,
            LOCAL_SHUTDOWN_WAIT_TIMEOUT,
        ) {
            Ok(pid) => {
                let _ = remove_pid_file_if_matches(&pid_file, pid);
                return Ok(pid);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::InvalidData | ErrorKind::TimedOut
                ) =>
            {
                return Err(err);
            }
            Err(_) => {}
        }

        let raw = fs::read_to_string(&pid_file)?;
        let pid = parse_nonzero_pid(&raw)?;
        let ep = Endpoint::parse(&format!("tcp://{}", crate::server::default_tcp_addr()))
            .map_err(|err| io::Error::other(err.to_string()))?;
        if let Err(probe_err) = probe_endpoints(&[ep]) {
            #[cfg(windows)]
            let liveness = windows_barod_pid_liveness(pid);
            #[cfg(not(windows))]
            let liveness = WindowsPidLiveness::Unknown;
            if liveness == WindowsPidLiveness::Exited {
                let removed_pid = remove_pid_file_if_matches(&pid_file, pid.get())?;
                let removed_auth = if local_auth_ready(&auth_path) {
                    false
                } else {
                    remove_regular_checked(&auth_path)?
                };
                let msg = match (removed_pid, removed_auth) {
                    (true, true) => "local barod is not running (removed stale pid and auth files)",
                    (true, false) => "local barod is not running (removed stale pid file)",
                    (false, true) => "local barod is not running (removed stale local auth file)",
                    (false, false) => "local barod is not running",
                };
                return Err(io::Error::new(ErrorKind::NotFound, msg));
            }
            return Err(io::Error::other(format!(
                "local TCP barod probe failed while daemon state is uncertain: {probe_err}"
            )));
        }
        stop_pid_signal(pid)?;
        for _ in 0..100 {
            if TcpStream::connect(crate::server::default_tcp_addr()).is_err() {
                let _ = remove_pid_file_if_matches(&pid_file, pid.get());
                return Ok(pid.get());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::new(
            ErrorKind::TimedOut,
            "local daemon still listening after shutdown",
        ))
    }
}

/// Requests graceful shutdown of a local daemon via its owner-only `<stem>-local.auth` endpoint.
///
/// # Errors
/// Returns an `io::Error` if reading or validating `auth_path` fails, the daemon rejects shutdown
/// or omits `ShutdownAck`, or `auth_path`/listeners remain open after waiting.
pub fn stop_authenticated_local_tcp(auth_path: &Path) -> io::Result<u32> {
    stop_authenticated_local_tcp_and_wait(auth_path, None, LOCAL_SHUTDOWN_WAIT_TIMEOUT)
}

/// Requests graceful shutdown over `<stem>-local.auth` and waits until the auth file, auth
/// listener, and optional `companion_tcp` listener have all closed before `timeout`.
///
/// # Errors
/// Returns `TimedOut` if any listener or `auth_path` remains reachable/present after `timeout`.
pub fn stop_authenticated_local_tcp_and_wait(
    auth_path: &Path,
    companion_tcp: Option<SocketAddr>,
    timeout: Duration,
) -> io::Result<u32> {
    let auth = crate::server::read_local_auth_file(auth_path)?;
    let mut stream = TcpStream::connect_timeout(&auth.addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(&auth.secret)?;
    write_frame(&mut stream, &ClientRequest::Shutdown).map_err(io::Error::other)?;
    stream.flush()?;
    let ack_pid =
        match read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_secs(2), None) {
            Ok(Some(ServerMessage::ShutdownAck { pid })) => parse_nonzero_u32(pid)?,
            Ok(Some(ServerMessage::Error { message })) => {
                return Err(io::Error::other(message));
            }
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "missing daemon shutdown acknowledgement",
                ));
            }
        };
    drop(stream);
    let deadline = Instant::now() + timeout;
    loop {
        if !auth_path.try_exists()? {
            break;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "local auth file still present after shutdown",
            ));
        };
        if rem.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "local auth file still present after shutdown",
            ));
        }
        thread::sleep(Duration::from_millis(20).min(rem));
    }
    let closed = if let Some(comp) = companion_tcp {
        thread::scope(|s| {
            let auth_task = s.spawn(|| wait_tcp_closed_until(auth.addr, deadline));
            let comp_closed = wait_tcp_closed_until(comp, deadline);
            let auth_closed = auth_task.join().unwrap_or(false);
            auth_closed && comp_closed
        })
    } else {
        wait_tcp_closed_until(auth.addr, deadline)
    };
    if !closed {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            "local daemon still listening after shutdown",
        ));
    }
    Ok(ack_pid.get())
}

fn wait_tcp_closed_until(addr: SocketAddr, deadline: Instant) -> bool {
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if rem.is_zero() {
            return false;
        }
        if crate::server::is_tcp_listener_closed_within(addr, rem) {
            return true;
        }
        let Some(after) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if after.is_zero() {
            return false;
        }
        thread::sleep(Duration::from_millis(20).min(after));
    }
}

#[cfg(any(test, not(unix)))]
fn remove_pid_file_if_matches(pid_file: &Path, expected_pid: u32) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(pid_file) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("refusing to remove non-regular file {}", pid_file.display()),
        ));
    }
    let raw = match fs::read_to_string(pid_file) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let Ok(file_pid) = parse_nonzero_pid(&raw) else {
        return Ok(false);
    };
    if file_pid.get() != expected_pid {
        return Ok(false);
    }
    remove_regular_checked(pid_file)
}

#[cfg(any(test, not(unix)))]
fn remove_regular_checked(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("refusing to remove non-regular file {}", path.display()),
        ));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn collect_error_detail(err: &CollectError) -> &str {
    match err {
        CollectError::Io(msg) | CollectError::Parse(msg) | CollectError::Unsupported(msg) => msg,
    }
}

fn format_transport_error(transport_label: &str, err: &CollectError) -> String {
    format!("{transport_label}: {}", collect_error_detail(err))
}

fn protocol_error_to_collect_error(err: ProtocolError) -> CollectError {
    match err {
        ProtocolError::Io(msg) => CollectError::Io(msg),
        other => CollectError::Io(other.to_string()),
    }
}

#[cfg(any(test, not(unix)))]
fn parse_nonzero_pid(raw: &str) -> io::Result<NonZeroU32> {
    let val = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid pid file"))?;
    parse_nonzero_u32(val)
}

fn parse_nonzero_u32(val: u32) -> io::Result<NonZeroU32> {
    NonZeroU32::new(val).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "pid 0 is invalid"))
}

pub(crate) fn resolve_barod_binary() -> PathBuf {
    let exe_name = if cfg!(windows) { "barod.exe" } else { "barod" };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(exe_name);
            if sibling.exists() {
                return sibling;
            }
        }
        if let Ok(canon) = fs::canonicalize(&cur)
            && let Some(dir) = canon.parent()
        {
            let sibling = dir.join(exe_name);
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from(exe_name)
}

fn try_endpoints_rpc<T>(
    endpoints: &[Endpoint],
    mut action: impl FnMut(&mut BarodStream, &str, Option<Instant>) -> Result<T, RpcStreamError>,
) -> Result<T, CollectError> {
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }
    let mut last_err = String::from("no endpoint succeeded");
    for ep in endpoints {
        let transport_label = ep.transport_name();
        let deadline = Instant::now() + RPC_TIMEOUT;
        match connect_latest_endpoint(ep, None, deadline) {
            Err(err) => {
                let msg = format!("{transport_label}: {err}");
                if is_terminal_io_error(&err) {
                    return Err(CollectError::Io(msg));
                }
                last_err = msg;
            }
            Ok((mut stream, transport)) => {
                let _ = stream.set_read_timeout(Some(RPC_TIMEOUT));
                let _ = stream.set_write_timeout(Some(RPC_TIMEOUT));
                match action(&mut stream, &transport, Some(deadline)) {
                    Ok(res) => return Ok(res),
                    Err(RpcStreamError::Terminal(err)) => {
                        return Err(CollectError::Io(format_transport_error(
                            transport_label,
                            &err,
                        )));
                    }
                    Err(RpcStreamError::Retryable(err)) => {
                        last_err = format_transport_error(transport_label, &err);
                    }
                }
            }
        }
    }
    Err(CollectError::Io(last_err))
}

/// Lightweight chronological sample listing returned by [`fetch_history_summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySummaryResult {
    pub host_id: HostId,
    pub first_ms: u64,
    pub last_ms: u64,
    pub sample_count: usize,
    pub samples: Vec<HistorySampleSummary>,
}

/// Two-sample history comparison payload returned by [`fetch_history_peak_pair`] or [`fetch_history_exact_pair`].
#[derive(Debug, Clone)]
pub struct HistoryPairResult {
    pub before: SystemSnapshot,
    pub after: SystemSnapshot,
    pub baseline_period: Option<BaselinePeriod>,
}

/// Time-windowed backfill batch paired with optional daemon session metadata.
#[derive(Debug, Clone)]
pub struct WindowedBackfillBatch {
    pub frames: Vec<SystemSnapshot>,
    pub history_capacity: usize,
    pub tick_ms: u64,
    pub session_meta: Option<DaemonSessionMeta>,
}

/// Structured error distinguishing transport failures from authoritative daemon query rejections.
#[derive(Debug, Clone)]
pub enum HistoryFetchError {
    Transport(CollectError),
    Rejected(HistoryQueryRejection),
    DuplicateOrOutOfOrderTimestamps,
}

impl std::fmt::Display for HistoryFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(err) => err.fmt(f),
            Self::Rejected(HistoryQueryRejection::Empty) => {
                f.write_str("No samples retained by the selected daemon")
            }
            Self::Rejected(HistoryQueryRejection::MixedHosts) => {
                f.write_str("History contains samples from different hosts")
            }
            Self::Rejected(HistoryQueryRejection::NoPressureSpike) => {
                f.write_str("No pressure spike in retained history")
            }
            Self::Rejected(HistoryQueryRejection::NoBaselineBeforePeak) => {
                f.write_str("No clear baseline retained before the peak")
            }
            Self::Rejected(HistoryQueryRejection::InvalidRange { .. }) => {
                f.write_str("--from must be earlier than --to")
            }
            Self::Rejected(HistoryQueryRejection::SampleNotFound {
                host_id,
                first_ms,
                last_ms,
                missing_ms,
            }) => {
                let reason = if *missing_ms < *first_ms {
                    "Requested time precedes retained history"
                } else if *missing_ms > *last_ms {
                    "Requested time follows the latest sample"
                } else {
                    "No exact reading within this interval"
                };
                write!(
                    f,
                    "No sample at {missing_ms} ms on {}. {reason}. Retained range {first_ms} to {last_ms} ms. Omit --from and --to to list available samples.",
                    host_id.as_str(),
                )
            }
            Self::DuplicateOrOutOfOrderTimestamps => {
                f.write_str("History timestamps are duplicated or out of order")
            }
        }
    }
}

impl std::error::Error for HistoryFetchError {}

const MAX_CLIENT_HISTORY_SUMMARY_SAMPLES: usize = 65_536;
const MAX_CLIENT_BACKFILL_FRAMES: usize = 16_384;
const MAX_CLIENT_BACKFILL_ESTIMATED_BYTES: usize = 128 * 1024 * 1024;
const LEGACY_SUBSCRIBE_RECHECK_INTERVAL: Duration = Duration::from_secs(300);

fn estimate_snapshot_bytes(snap: &SystemSnapshot) -> usize {
    let gpu_bytes = snap.gpus.iter().fold(0_usize, |acc, g| {
        acc.saturating_add(std::mem::size_of::<baro_core::types::GpuMetrics>())
            .saturating_add(g.name.len())
    });
    let proc_bytes = snap.processes.iter().fold(0_usize, |acc, p| {
        acc.saturating_add(std::mem::size_of::<baro_core::types::ProcessSample>())
            .saturating_add(p.name.len())
            .saturating_add(p.cmdline.len())
            .saturating_add(p.cwd.as_ref().map_or(0, |s| s.len()))
            .saturating_add(p.session_tag.as_ref().map_or(0, |s| s.len()))
    });
    let net_evidence_bytes = snap
        .network
        .evidence
        .as_ref()
        .map_or(0, |ev| ev.interval.interface.len());
    let frame_bytes = snap.frame.as_ref().map_or(0, |f| f.target_name.len());
    std::mem::size_of::<SystemSnapshot>()
        .saturating_add(snap.host.id.as_str().len())
        .saturating_add(snap.host.os_name.len())
        .saturating_add(snap.host.hardware_summary.len())
        .saturating_add(
            snap.cpu
                .per_core_pct
                .len()
                .saturating_mul(std::mem::size_of::<baro_core::types::Percent>()),
        )
        .saturating_add(gpu_bytes)
        .saturating_add(net_evidence_bytes)
        .saturating_add(frame_bytes)
        .saturating_add(proc_bytes)
}

#[derive(Debug)]
enum RpcStreamError {
    Retryable(CollectError),
    Terminal(CollectError),
}

impl RpcStreamError {
    fn from_server_error(message: String) -> Self {
        if is_terminal_policy_or_auth_error(&message) {
            Self::Terminal(CollectError::Io(message))
        } else {
            Self::Retryable(CollectError::Io(message))
        }
    }

    fn into_pipelined_attempt<T>(self) -> PipelinedRpcAttempt<T> {
        match self {
            Self::Retryable(err) => PipelinedRpcAttempt::Failed(err),
            Self::Terminal(err) => PipelinedRpcAttempt::Terminal(err),
        }
    }
}

fn is_terminal_io_error(err: &io::Error) -> bool {
    err.kind() == ErrorKind::PermissionDenied || is_terminal_policy_or_auth_error(&err.to_string())
}

fn format_connect_error(transport_label: &str, err: &io::Error) -> String {
    let text = err.to_string();
    if err.kind() == ErrorKind::PermissionDenied && !is_terminal_policy_or_auth_error(&text) {
        format!("{transport_label}: permission denied: {text}")
    } else {
        format!("{transport_label}: {text}")
    }
}

enum PipelinedRpcAttempt<T> {
    Ok(T),
    FallbackNeeded(CollectError),
    Failed(CollectError),
    Terminal(CollectError),
}

fn remaining_deadline(deadline: Instant) -> Result<Duration, CollectError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        Err(CollectError::Io(ProtocolError::TimedOut.to_string()))
    } else {
        Ok(rem)
    }
}

fn is_legacy_unsupported_request_error(message: &str) -> bool {
    let trimmed = message.trim();
    trimmed.eq_ignore_ascii_case("unsupported request")
        || trimmed.eq_ignore_ascii_case("unsupported local request")
}

fn is_terminal_policy_or_auth_error(message: &str) -> bool {
    crate::diagnostics::classify_connection_error(message)
        != baro_core::diagnostics::ConnectionState::Unreachable
}

fn classify_server_error<T>(message: String) -> PipelinedRpcAttempt<T> {
    if is_terminal_policy_or_auth_error(&message) {
        PipelinedRpcAttempt::Terminal(CollectError::Io(message))
    } else {
        PipelinedRpcAttempt::Failed(CollectError::Io(message))
    }
}

const CANCEL_POLL_SLICE: Duration = Duration::from_millis(50);

struct StreamDeadlineReader<'a> {
    stream: &'a mut BarodStream,
    deadline: Instant,
    cancel: Option<&'a AtomicBool>,
}

impl Read for StreamDeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "diagnostics cancelled",
                ));
            }
            let rem = self.deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(ErrorKind::TimedOut, "RPC deadline exceeded"));
            }
            let slice = if self.cancel.is_some() {
                rem.min(CANCEL_POLL_SLICE)
            } else {
                rem
            };
            let _ = self.stream.set_read_timeout(Some(slice));
            match self.stream.read(buf) {
                Err(err)
                    if self.cancel.is_some()
                        && matches!(
                            err.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) => {}
                other => return other,
            }
        }
    }
}

fn read_server_msg_with_deadline(
    stream: &mut BarodStream,
    deadline: Instant,
) -> Result<Option<ServerMessage>, ProtocolError> {
    read_server_msg_with_deadline_cancel(stream, deadline, None)
}

fn read_server_msg_with_deadline_cancel(
    stream: &mut BarodStream,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Option<ServerMessage>, ProtocolError> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(ProtocolError::Io(String::from("diagnostics cancelled")));
    }
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(ProtocolError::TimedOut);
    }
    let mut reader = StreamDeadlineReader {
        stream,
        deadline,
        cancel,
    };
    read_frame_until::<_, ServerMessage>(&mut reader, deadline, cancel)
}

/// Pipelines `Ping` + `request` in one round trip so a verified `Pong` distinguishes a live
/// legacy `barod` (which closes cleanly at frame boundary on unknown variants) from SSH auth
/// failures, unreachable sockets, or policy/auth rejections.
fn send_pipelined_probe_and_read_first(
    stream: &mut BarodStream,
    nonce: u64,
    request: &ClientRequest,
    deadline: Instant,
) -> PipelinedRpcAttempt<(ServerMessage, u32)> {
    send_pipelined_probe_and_read_first_cancel(stream, nonce, request, deadline, None)
}

fn send_pipelined_probe_and_read_first_cancel(
    stream: &mut BarodStream,
    nonce: u64,
    request: &ClientRequest,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> PipelinedRpcAttempt<(ServerMessage, u32)> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return PipelinedRpcAttempt::Failed(CollectError::Io(String::from(
            "diagnostics cancelled",
        )));
    }
    let Ok(rem) = remaining_deadline(deadline) else {
        return PipelinedRpcAttempt::Failed(protocol_error_to_collect_error(
            ProtocolError::TimedOut,
        ));
    };
    let _ = stream.set_write_timeout(Some(rem));

    let t0 = Instant::now();
    if let Err(err) = write_frame(stream, &ClientRequest::Ping { nonce }) {
        return PipelinedRpcAttempt::Failed(protocol_error_to_collect_error(err));
    }
    if let Err(err) = write_frame(stream, request) {
        return PipelinedRpcAttempt::Failed(protocol_error_to_collect_error(err));
    }

    match read_server_msg_with_deadline_cancel(stream, deadline, cancel) {
        Ok(Some(ServerMessage::Pong {
            nonce: got_nonce, ..
        })) if got_nonce == nonce => {}
        Ok(Some(ServerMessage::Error { message })) => {
            return classify_server_error(message);
        }
        Ok(Some(_)) => {
            return PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                "unexpected ping response",
            )));
        }
        Ok(None) => {
            return PipelinedRpcAttempt::Failed(CollectError::Io(String::from(
                "peer closed before ping acknowledgement",
            )));
        }
        Err(err) => return PipelinedRpcAttempt::Failed(protocol_error_to_collect_error(err)),
    }
    let rtt_ms = t0.elapsed().as_millis() as u32;

    match read_server_msg_with_deadline_cancel(stream, deadline, cancel) {
        Ok(Some(ServerMessage::Error { message })) => {
            if is_legacy_unsupported_request_error(&message) {
                PipelinedRpcAttempt::FallbackNeeded(CollectError::Io(message))
            } else {
                classify_server_error(message)
            }
        }
        Ok(Some(msg)) => PipelinedRpcAttempt::Ok((msg, rtt_ms)),
        Ok(None) => PipelinedRpcAttempt::FallbackNeeded(CollectError::Io(String::from(
            "legacy daemon closed on extended request",
        ))),
        Err(err) => PipelinedRpcAttempt::Failed(protocol_error_to_collect_error(err)),
    }
}

fn run_pipelined_rpc_with_fallback<T>(
    endpoints: &[Endpoint],
    timeout: Duration,
    primary_action: impl FnMut(&mut BarodStream, &str, Instant) -> PipelinedRpcAttempt<T>,
    fallback_action: impl FnMut(&mut BarodStream, &str, Option<Instant>) -> Result<T, RpcStreamError>,
) -> Result<T, CollectError> {
    run_pipelined_rpc_with_connector_cancellable(
        endpoints,
        timeout,
        None,
        connect_latest_endpoint,
        primary_action,
        fallback_action,
    )
}

fn run_pipelined_rpc_with_connector<T>(
    endpoints: &[Endpoint],
    timeout: Duration,
    connect_ep: impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
    primary_action: impl FnMut(&mut BarodStream, &str, Instant) -> PipelinedRpcAttempt<T>,
    fallback_action: impl FnMut(&mut BarodStream, &str, Option<Instant>) -> Result<T, RpcStreamError>,
) -> Result<T, CollectError> {
    run_pipelined_rpc_with_connector_cancellable(
        endpoints,
        timeout,
        None,
        connect_ep,
        primary_action,
        fallback_action,
    )
}

enum FallbackOutcome<T> {
    Done(Result<T, CollectError>),
    RetryNext(String),
}

// REASON(2026-12-29): Extracted fallback reconnect helper keeps `run_pipelined_rpc_with_connector_cancellable` readable under clippy::too_many_lines.
#[expect(clippy::too_many_arguments)]
fn run_pipelined_fallback_attempt<T>(
    ep: &Endpoint,
    transport_label: &str,
    resolved_tcp: Option<&[SocketAddr]>,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    primary_err: &CollectError,
    connect_ep: &mut impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
    fallback_action: &mut impl FnMut(
        &mut BarodStream,
        &str,
        Option<Instant>,
    ) -> Result<T, RpcStreamError>,
) -> FallbackOutcome<T> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return FallbackOutcome::Done(Err(CollectError::Io(String::from("diagnostics cancelled"))));
    }
    if let Err(err) = remaining_deadline(deadline) {
        return FallbackOutcome::RetryNext(format_transport_error(transport_label, &err));
    }
    match connect_ep(ep, resolved_tcp, deadline) {
        Err(err) => {
            let base = format_connect_error(transport_label, &err);
            let msg = format!("{base} ({})", collect_error_detail(primary_err));
            if is_terminal_io_error(&err) || cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                FallbackOutcome::Done(Err(CollectError::Io(base)))
            } else {
                FallbackOutcome::RetryNext(msg)
            }
        }
        Ok((mut fallback_stream, fb_transport)) => {
            match fallback_action(&mut fallback_stream, &fb_transport, Some(deadline)) {
                Ok(val) => FallbackOutcome::Done(Ok(val)),
                Err(RpcStreamError::Terminal(err)) => FallbackOutcome::Done(Err(CollectError::Io(
                    format_transport_error(transport_label, &err),
                ))),
                Err(RpcStreamError::Retryable(err)) => {
                    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                        FallbackOutcome::Done(Err(CollectError::Io(String::from(
                            "diagnostics cancelled",
                        ))))
                    } else {
                        FallbackOutcome::RetryNext(format_transport_error(transport_label, &err))
                    }
                }
            }
        }
    }
}

fn run_pipelined_rpc_with_connector_cancellable<T>(
    endpoints: &[Endpoint],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    mut connect_ep: impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
    mut primary_action: impl FnMut(&mut BarodStream, &str, Instant) -> PipelinedRpcAttempt<T>,
    mut fallback_action: impl FnMut(
        &mut BarodStream,
        &str,
        Option<Instant>,
    ) -> Result<T, RpcStreamError>,
) -> Result<T, CollectError> {
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }

    let mut last_err = String::from("no endpoint succeeded");
    for ep in endpoints {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(CollectError::Io(String::from("diagnostics cancelled")));
        }
        let transport_label = ep.transport_name();
        let deadline = Instant::now() + timeout;
        if remaining_deadline(deadline).is_err() {
            last_err = format!("{transport_label}: {}", ProtocolError::TimedOut);
            continue;
        }
        let resolved_tcp = match ep {
            Endpoint::Tcp { host, port } => {
                let dns_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
                match resolve_tcp_addrs_with_deadline_cancel(host, *port, dns_deadline, cancel) {
                    Ok(addrs) => Some(addrs),
                    Err(err) => {
                        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                            return Err(CollectError::Io(String::from("diagnostics cancelled")));
                        }
                        last_err = format!("{transport_label}: {err}");
                        continue;
                    }
                }
            }
            _ => None,
        };
        match connect_ep(ep, resolved_tcp.as_deref(), deadline) {
            Err(err) => {
                let msg = format_connect_error(transport_label, &err);
                if is_terminal_io_error(&err) || cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(CollectError::Io(msg));
                }
                last_err = msg;
            }
            Ok((mut stream, transport)) => {
                match primary_action(&mut stream, &transport, deadline) {
                    PipelinedRpcAttempt::Ok(val) => return Ok(val),
                    PipelinedRpcAttempt::Terminal(err) => {
                        return Err(CollectError::Io(format_transport_error(
                            transport_label,
                            &err,
                        )));
                    }
                    PipelinedRpcAttempt::Failed(err) => {
                        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                            return Err(CollectError::Io(String::from("diagnostics cancelled")));
                        }
                        last_err = format_transport_error(transport_label, &err);
                    }
                    PipelinedRpcAttempt::FallbackNeeded(primary_err) => {
                        // Drop the primary stream before opening the legacy fallback stream so
                        // `pair://` helper locks never contend across two live streams.
                        drop(stream);
                        match run_pipelined_fallback_attempt(
                            ep,
                            transport_label,
                            resolved_tcp.as_deref(),
                            deadline,
                            cancel,
                            &primary_err,
                            &mut connect_ep,
                            &mut fallback_action,
                        ) {
                            FallbackOutcome::Done(res) => return res,
                            FallbackOutcome::RetryNext(err) => last_err = err,
                        }
                    }
                }
            }
        }
    }
    Err(CollectError::Io(last_err))
}

fn legacy_probe_on_stream(
    stream: &mut BarodStream,
    transport: &str,
    deadline: Option<Instant>,
) -> Result<EndpointProbe, RpcStreamError> {
    if let Some(dl) = deadline {
        let rem = remaining_deadline(dl).map_err(RpcStreamError::Retryable)?;
        let _ = stream.set_write_timeout(Some(rem));
        let _ = stream.set_read_timeout(Some(rem));
    }
    let t0 = Instant::now();
    write_frame(stream, &ClientRequest::Ping { nonce: 1 })
        .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?;
    let pong = match deadline {
        Some(dl) => read_server_msg_with_deadline(stream, dl)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?,
        None => read_frame_bounded::<_, ServerMessage>(stream, RPC_TIMEOUT, None)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?,
    };
    match pong {
        Some(ServerMessage::Pong { nonce: 1, .. }) => {}
        Some(ServerMessage::Error { message }) => {
            return Err(RpcStreamError::from_server_error(message));
        }
        _ => {
            return Err(RpcStreamError::Retryable(CollectError::Parse(
                String::from("unexpected ping response"),
            )));
        }
    }
    let rtt_ms = t0.elapsed().as_millis() as u32;

    write_frame(
        stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: Some(u64::MAX),
        },
    )
    .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?;

    let details = read_hello_rpc_with_deadline(stream, deadline)?;
    drain_backfill_chunks_with_deadline(stream, deadline)?;
    Ok(EndpointProbe {
        host_id: details.host_id,
        transport: transport.to_string(),
        rtt_ms,
        tick_ms: details.tick_ms,
        history_len: details.history_len,
        history_capacity: details.history_capacity,
        instance_id: None,
        persistent_daemon: None,
    })
}

/// Probes an ordered endpoint list for latency, active sampling interval, history capacity,
/// daemon instance identity, and persistent-daemon vs SSH session-only mode.
///
/// # Errors
/// Returns [`CollectError`] on connection, protocol, or server error.
pub fn probe_endpoints(endpoints: &[Endpoint]) -> Result<EndpointProbe, CollectError> {
    probe_endpoints_with_timeout(endpoints, RPC_TIMEOUT)
}

fn probe_endpoints_with_timeout(
    endpoints: &[Endpoint],
    timeout: Duration,
) -> Result<EndpointProbe, CollectError> {
    const PROBE_NONCE: u64 = 1;
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query: HistoryQuery::SessionInfo,
    };
    run_pipelined_rpc_with_fallback(
        endpoints,
        timeout,
        |stream, transport, deadline| {
            let (first_msg, rtt_ms) =
                match send_pipelined_probe_and_read_first(stream, PROBE_NONCE, &req, deadline) {
                    PipelinedRpcAttempt::Ok(pair) => pair,
                    PipelinedRpcAttempt::FallbackNeeded(err) => {
                        return PipelinedRpcAttempt::FallbackNeeded(err);
                    }
                    PipelinedRpcAttempt::Failed(err) => return PipelinedRpcAttempt::Failed(err),
                    PipelinedRpcAttempt::Terminal(err) => {
                        return PipelinedRpcAttempt::Terminal(err);
                    }
                };
            match first_msg {
                ServerMessage::History(HistoryReply::SessionInfo(info)) => {
                    PipelinedRpcAttempt::Ok(EndpointProbe {
                        host_id: info.host_id,
                        transport: transport.to_string(),
                        rtt_ms,
                        tick_ms: info.tick_ms,
                        history_len: info.history_len,
                        history_capacity: info.history_capacity,
                        instance_id: Some(info.instance_id),
                        persistent_daemon: Some(info.persistent_daemon),
                    })
                }
                _ => PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                    "expected session info reply",
                ))),
            }
        },
        legacy_probe_on_stream,
    )
}

/// Fetches the latest full snapshot (`--host ... --once`), using `RequestLatest` when supported
/// and falling back cleanly to `RequestBackfill` when speaking to an older daemon.
///
/// # Errors
/// Returns [`CollectError`] if no snapshot could be retrieved.
pub fn fetch_latest_snapshot(endpoints: &[Endpoint]) -> Result<SystemSnapshot, CollectError> {
    fetch_latest_snapshot_with_timeout(endpoints, RPC_TIMEOUT)
}

fn fetch_latest_snapshot_with_timeout(
    endpoints: &[Endpoint],
    timeout: Duration,
) -> Result<SystemSnapshot, CollectError> {
    const LATEST_PROBE_NONCE: u64 = 0x4C41_5445;
    let req = ClientRequest::RequestLatest {
        protocol_version: PROTOCOL_VERSION,
    };
    run_pipelined_rpc_with_fallback(
        endpoints,
        timeout,
        |stream, _, deadline| {
            let (first_msg, _) = match send_pipelined_probe_and_read_first(
                stream,
                LATEST_PROBE_NONCE,
                &req,
                deadline,
            ) {
                PipelinedRpcAttempt::Ok(pair) => pair,
                PipelinedRpcAttempt::FallbackNeeded(err) => {
                    return PipelinedRpcAttempt::FallbackNeeded(err);
                }
                PipelinedRpcAttempt::Failed(err) => return PipelinedRpcAttempt::Failed(err),
                PipelinedRpcAttempt::Terminal(err) => return PipelinedRpcAttempt::Terminal(err),
            };
            match first_msg {
                ServerMessage::Hello {
                    protocol_version, ..
                } => {
                    if protocol_version != PROTOCOL_VERSION {
                        return PipelinedRpcAttempt::Failed(CollectError::Parse(format!(
                            "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                        )));
                    }
                    match read_backfill_frames_with_deadline(stream, Some(deadline), Some(1)) {
                        Ok((frames, _)) => {
                            PipelinedRpcAttempt::Ok(frames.into_iter().last().ok_or_else(|| {
                                CollectError::Parse(String::from("peer buffered zero snapshots"))
                            }))
                        }
                        Err(err) => err.into_pipelined_attempt(),
                    }
                }
                _ => PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                    "expected server hello",
                ))),
            }
        },
        |stream, _, deadline| {
            let batch = fetch_backfill_on_stream_with_deadline(stream, None, deadline)?;
            Ok(batch
                .frames
                .into_iter()
                .last()
                .ok_or_else(|| CollectError::Parse(String::from("peer buffered zero snapshots"))))
        },
    )?
}

/// Outcome of [`fetch_diagnostics`].
#[derive(Debug, Clone)]
pub enum DiagnosticsFetch {
    /// The daemon answered with a native `baro.diagnostics.v1` payload.
    Supported {
        payload: Box<DaemonDiagnosticsPayload>,
        transport: String,
        rtt_ms: u32,
    },
    /// A live legacy daemon that predates diagnostics; both probe metadata and the latest
    /// snapshot come from the same legacy connection.
    Legacy {
        probe: EndpointProbe,
        latest_snapshot: Option<Box<SystemSnapshot>>,
    },
}

fn connect_diagnostics_endpoint(
    endpoint: &Endpoint,
    resolved_tcp_addrs: Option<&[SocketAddr]>,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "diagnostics cancelled",
        ));
    }
    match endpoint {
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id: _,
            direct_addrs,
        } => connect_pair_existing_only(
            endpoint_id,
            relay_url.as_deref(),
            direct_addrs,
            cancel,
            Some(deadline),
        ),
        Endpoint::Tcp { host, port } => {
            let tcp_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
            if let Some(addrs) = resolved_tcp_addrs {
                connect_tcp_addrs_with_deadline_cancel(host, *port, addrs, tcp_deadline, cancel)
            } else {
                connect_tcp_with_deadline_cancel(host, *port, tcp_deadline, cancel)
            }
        }
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => connect_ssh(target, *port, remote_bin.as_deref(), None, cancel),
        Endpoint::Unix(_) => connect_latest_endpoint(endpoint, resolved_tcp_addrs, deadline),
    }
}

/// Streams backfill messages keeping only the newest decoded snapshot in O(1) memory while
/// enforcing the client's frame-count and decoded-memory limits so an ultra-old
/// pre-`RequestLatest` daemon cannot exhaust client memory.
fn read_streaming_latest_backfill(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<Box<SystemSnapshot>>, RpcStreamError> {
    read_streaming_latest_backfill_with_limits(
        stream,
        deadline,
        cancel,
        MAX_CLIENT_BACKFILL_FRAMES,
        MAX_CLIENT_BACKFILL_ESTIMATED_BYTES,
    )
}

fn read_streaming_latest_backfill_with_limits(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    max_frames: usize,
    max_bytes: usize,
) -> Result<Option<Box<SystemSnapshot>>, RpcStreamError> {
    let mut decoder = DeltaDecoder::new();
    let mut latest: Option<SystemSnapshot> = None;
    let mut decoded_total = 0_usize;
    loop {
        let msg = read_backfill_msg_with_deadline_cancel(stream, deadline, cancel)?;
        match decode_backfill_msg(msg)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?
        {
            BackfillMsg::Other(ServerMessage::SessionMeta(_)) => {}
            BackfillMsg::Batch { frames, done } => {
                for frame in frames {
                    if decoded_total >= max_frames {
                        return Err(RpcStreamError::Retryable(CollectError::Parse(format!(
                            "backfill frame count exceeds client limit ({max_frames})"
                        ))));
                    }
                    decoded_total = decoded_total.saturating_add(1);
                    // Drop the previous snapshot before decoding its replacement so only `decoder`
                    // and `snap` are live at once (never three copies of full process state).
                    drop(latest.take());
                    let snap = decoder.decode(frame).map_err(|e| {
                        RpcStreamError::Retryable(CollectError::Parse(e.to_string()))
                    })?;
                    let snap_bytes = estimate_snapshot_bytes(&snap);
                    if snap_bytes.saturating_mul(2) > max_bytes {
                        return Err(RpcStreamError::Retryable(CollectError::Parse(
                            String::from("backfill decoded payload exceeds client memory limit"),
                        )));
                    }
                    latest = Some(snap);
                }
                if done {
                    break;
                }
            }
            BackfillMsg::Other(ServerMessage::Error { message }) => {
                return Err(RpcStreamError::from_server_error(message));
            }
            BackfillMsg::Other(_) => {
                return Err(RpcStreamError::Retryable(CollectError::Parse(
                    String::from("expected backfill batch"),
                )));
            }
        }
    }
    Ok(latest.map(Box::new))
}

fn legacy_backfill_only_on_stream(
    stream: &mut BarodStream,
    transport: &str,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<DiagnosticsFetch, RpcStreamError> {
    let rem = remaining_deadline(deadline).map_err(RpcStreamError::Retryable)?;
    let _ = stream.set_write_timeout(Some(rem));
    let t0 = Instant::now();
    write_frame(stream, &ClientRequest::Ping { nonce: 1 })
        .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?;
    match read_server_msg_with_deadline_cancel(stream, deadline, cancel)
        .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?
    {
        Some(ServerMessage::Pong { nonce: 1, .. }) => {}
        Some(ServerMessage::Error { message }) => {
            return Err(RpcStreamError::from_server_error(message));
        }
        _ => {
            return Err(RpcStreamError::Retryable(CollectError::Parse(
                String::from("unexpected ping response"),
            )));
        }
    }
    let rtt_ms = t0.elapsed().as_millis() as u32;
    write_frame(
        stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
    )
    .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?;
    let details = read_hello_rpc_with_deadline_cancel(stream, Some(deadline), cancel)?;
    let latest_snapshot = read_streaming_latest_backfill(stream, Some(deadline), cancel)?;
    Ok(DiagnosticsFetch::Legacy {
        probe: EndpointProbe {
            host_id: details.host_id,
            transport: transport.to_string(),
            rtt_ms,
            tick_ms: details.tick_ms,
            history_len: details.history_len,
            history_capacity: details.history_capacity,
            instance_id: None,
            persistent_daemon: None,
        },
        latest_snapshot,
    })
}

/// Queries a legacy daemon's probe metadata and newest snapshot over ONE connection using
/// `RequestLatest` first (1 frame, never downloading retained history), falling back to
/// streaming O(1)-memory `RequestBackfill` only if the daemon predates `RequestLatest`.
fn legacy_diagnostics_on_stream(
    stream: &mut BarodStream,
    transport: &str,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    reconnect_backfill: impl FnOnce() -> io::Result<(BarodStream, String)>,
) -> Result<DiagnosticsFetch, RpcStreamError> {
    let dl = deadline.unwrap_or_else(|| Instant::now() + RPC_TIMEOUT);
    let latest_req = ClientRequest::RequestLatest {
        protocol_version: PROTOCOL_VERSION,
    };
    match send_pipelined_probe_and_read_first_cancel(stream, 1, &latest_req, dl, cancel) {
        PipelinedRpcAttempt::Ok((
            ServerMessage::Hello {
                protocol_version,
                host_id,
                tick_ms,
                history_len,
                history_capacity,
            },
            rtt_ms,
        )) => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(RpcStreamError::Retryable(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                ))));
            }
            let (frames, _) =
                read_backfill_frames_with_deadline_cancel(stream, Some(dl), Some(1), cancel)?;
            Ok(DiagnosticsFetch::Legacy {
                probe: EndpointProbe {
                    host_id,
                    transport: transport.to_string(),
                    rtt_ms,
                    tick_ms,
                    history_len,
                    history_capacity,
                    instance_id: None,
                    persistent_daemon: None,
                },
                latest_snapshot: frames.into_iter().last().map(Box::new),
            })
        }
        PipelinedRpcAttempt::Ok(_) => Err(RpcStreamError::Retryable(CollectError::Parse(
            String::from("expected server hello"),
        ))),
        PipelinedRpcAttempt::Terminal(err) => Err(RpcStreamError::Terminal(err)),
        PipelinedRpcAttempt::Failed(err) => Err(RpcStreamError::Retryable(err)),
        PipelinedRpcAttempt::FallbackNeeded(_) => {
            // Ultra-old daemon predating `RequestLatest`: reconnect once and stream `RequestBackfill`.
            let (mut fb_stream, fb_transport) = reconnect_backfill().map_err(|err| {
                if is_terminal_io_error(&err) {
                    RpcStreamError::Terminal(CollectError::Io(err.to_string()))
                } else {
                    RpcStreamError::Retryable(CollectError::Io(err.to_string()))
                }
            })?;
            legacy_backfill_only_on_stream(&mut fb_stream, &fb_transport, dl, cancel)
        }
    }
}

/// Requests read-only daemon diagnostics, falling back to a legacy probe (`RequestLatest` first,
/// never downloading unbounded history) when the daemon predates `RequestDiagnostics`. Never
/// starts or restarts `baro-net-pair`.
///
/// # Errors
/// Returns [`CollectError`] on connection failure, timeout, cancellation, or a denial/revocation reply.
pub fn fetch_diagnostics(
    endpoints: &[Endpoint],
    max_log_entries: u16,
) -> Result<DiagnosticsFetch, CollectError> {
    fetch_diagnostics_cancellable(endpoints, max_log_entries, None)
}

/// Like [`fetch_diagnostics`], stopping promptly whenever `cancel` becomes `true`.
///
/// # Errors
/// Returns [`CollectError`] on connection failure, timeout, cancellation, or a denial/revocation reply.
pub fn fetch_diagnostics_cancellable(
    endpoints: &[Endpoint],
    max_log_entries: u16,
    cancel: Option<&AtomicBool>,
) -> Result<DiagnosticsFetch, CollectError> {
    const DIAGNOSTICS_NONCE: u64 = 0x4449_4147;
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }
    let req = ClientRequest::RequestDiagnostics {
        protocol_version: PROTOCOL_VERSION,
        max_log_entries,
    };
    let active_ep: std::cell::RefCell<Option<(Endpoint, Option<Vec<SocketAddr>>)>> =
        std::cell::RefCell::new(None);
    run_pipelined_rpc_with_connector_cancellable(
        endpoints,
        RPC_TIMEOUT,
        cancel,
        |ep, resolved_tcp, deadline| {
            *active_ep.borrow_mut() = Some((ep.clone(), resolved_tcp.map(<[SocketAddr]>::to_vec)));
            connect_diagnostics_endpoint(ep, resolved_tcp, deadline, cancel)
        },
        |stream, transport, deadline| match send_pipelined_probe_and_read_first_cancel(
            stream,
            DIAGNOSTICS_NONCE,
            &req,
            deadline,
            cancel,
        ) {
            PipelinedRpcAttempt::Ok((ServerMessage::Diagnostics(payload), rtt_ms)) => {
                PipelinedRpcAttempt::Ok(DiagnosticsFetch::Supported {
                    payload,
                    transport: transport.to_string(),
                    rtt_ms,
                })
            }
            PipelinedRpcAttempt::Ok(_) => PipelinedRpcAttempt::Failed(CollectError::Parse(
                String::from("expected diagnostics reply"),
            )),
            PipelinedRpcAttempt::FallbackNeeded(err) => PipelinedRpcAttempt::FallbackNeeded(err),
            PipelinedRpcAttempt::Failed(err) => PipelinedRpcAttempt::Failed(err),
            PipelinedRpcAttempt::Terminal(err) => PipelinedRpcAttempt::Terminal(err),
        },
        |stream, transport, deadline| {
            let saved = active_ep.borrow().clone();
            let dl = deadline.unwrap_or_else(|| Instant::now() + RPC_TIMEOUT);
            legacy_diagnostics_on_stream(stream, transport, deadline, cancel, move || {
                let (ep, addrs) = saved
                    .ok_or_else(|| io::Error::other("missing endpoint for legacy fallback"))?;
                connect_diagnostics_endpoint(&ep, addrs.as_deref(), dl, cancel)
            })
        },
    )
}

#[derive(Debug)]
pub(crate) enum LocalAuthFetchError {
    ConnectUnreachable(CollectError),
    Substantive(CollectError),
}

impl LocalAuthFetchError {
    fn into_collect_error(self) -> CollectError {
        match self {
            Self::ConnectUnreachable(err) | Self::Substantive(err) => err,
        }
    }
}

/// Requests read-only local diagnostics over the daemon's owner-only `<stem>-local.auth`
/// loopback endpoint so local diagnostics succeed even when remote pairing policy is disabled.
///
/// # Errors
/// Returns [`CollectError`] on auth-file validation, connection, timeout, cancellation, or server errors.
pub fn fetch_local_authenticated_diagnostics_cancellable(
    auth_path: &Path,
    max_log_entries: u16,
    cancel: Option<&AtomicBool>,
) -> Result<DiagnosticsFetch, CollectError> {
    let auth = crate::server::read_local_auth_file(auth_path)
        .map_err(|err| CollectError::Io(format!("tcp: {err}")))?;
    fetch_local_authenticated_diagnostics_with_auth(&auth, max_log_entries, cancel)
        .map_err(LocalAuthFetchError::into_collect_error)
}

pub(crate) fn fetch_local_authenticated_diagnostics_with_auth(
    auth: &crate::server::LocalTcpAuth,
    max_log_entries: u16,
    cancel: Option<&AtomicBool>,
) -> Result<DiagnosticsFetch, LocalAuthFetchError> {
    const DIAGNOSTICS_NONCE: u64 = 0x4449_4147;
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(LocalAuthFetchError::Substantive(CollectError::Io(
            String::from("diagnostics cancelled"),
        )));
    }
    let deadline = Instant::now() + RPC_TIMEOUT;
    let tcp_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
    let (mut stream, _transport) = connect_tcp_addrs_with_deadline_cancel(
        "127.0.0.1",
        auth.addr.port(),
        &[auth.addr],
        tcp_deadline,
        cancel,
    )
    .map_err(|err| {
        let msg = CollectError::Io(format_connect_error("tcp", &err));
        if !cancel.is_some_and(|c| c.load(Ordering::Acquire))
            && matches!(
                err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::AddrNotAvailable | ErrorKind::NotFound
            )
        {
            LocalAuthFetchError::ConnectUnreachable(msg)
        } else {
            LocalAuthFetchError::Substantive(msg)
        }
    })?;

    let rem = remaining_deadline(deadline).map_err(|err| {
        LocalAuthFetchError::Substantive(CollectError::Io(format_transport_error("tcp", &err)))
    })?;
    let _ = stream.set_write_timeout(Some(rem));
    stream
        .write_all(&auth.secret)
        .and_then(|()| stream.flush())
        .map_err(|err| LocalAuthFetchError::Substantive(CollectError::Io(format!("tcp: {err}"))))?;

    let req = ClientRequest::RequestDiagnostics {
        protocol_version: PROTOCOL_VERSION,
        max_log_entries,
    };
    match send_pipelined_probe_and_read_first_cancel(
        &mut stream,
        DIAGNOSTICS_NONCE,
        &req,
        deadline,
        cancel,
    ) {
        PipelinedRpcAttempt::Ok((ServerMessage::Diagnostics(payload), rtt_ms)) => {
            Ok(DiagnosticsFetch::Supported {
                payload,
                transport: String::from("tcp"),
                rtt_ms,
            })
        }
        PipelinedRpcAttempt::Ok(_) => Err(LocalAuthFetchError::Substantive(CollectError::Parse(
            String::from("expected diagnostics reply"),
        ))),
        PipelinedRpcAttempt::FallbackNeeded(err)
        | PipelinedRpcAttempt::Failed(err)
        | PipelinedRpcAttempt::Terminal(err) => Err(LocalAuthFetchError::Substantive(
            CollectError::Io(format_transport_error("tcp", &err)),
        )),
    }
}

fn build_validated_history(frames: Vec<SystemSnapshot>) -> Result<HistoryStore, HistoryFetchError> {
    let Some(capacity) = NonZeroUsize::new(frames.len()) else {
        return Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty));
    };
    let mut history = HistoryStore::new(capacity);
    for sample in frames {
        if let Some(previous) = history.latest() {
            if previous.host.id != sample.host.id {
                return Err(HistoryFetchError::Rejected(
                    HistoryQueryRejection::MixedHosts,
                ));
            }
            if previous.timestamp_ms >= sample.timestamp_ms {
                return Err(HistoryFetchError::DuplicateOrOutOfOrderTimestamps);
            }
        }
        history.push(sample);
    }
    Ok(history)
}

fn summarize_legacy_frames(
    frames: Vec<SystemSnapshot>,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
) -> Result<HistorySummaryResult, HistoryFetchError> {
    if let (Some(f), Some(t)) = (from_ms, to_ms)
        && f > t
    {
        return Err(HistoryFetchError::Rejected(
            HistoryQueryRejection::InvalidRange {
                from_ms: f,
                to_ms: t,
            },
        ));
    }
    let history = build_validated_history(frames)?;
    let Some(first) = history.frame(0) else {
        return Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty));
    };
    let Some(last_ms) = history.latest_timestamp_ms() else {
        return Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty));
    };
    let samples: Vec<HistorySampleSummary> = history
        .iter_window_frames(from_ms, to_ms)
        .map(|s| HistorySampleSummary {
            timestamp_ms: s.timestamp_ms(),
            health: s.default_health(),
            partial: s.is_partial_processes(),
        })
        .collect();
    let first_ms = samples
        .first()
        .map_or(first.timestamp_ms(), |s| s.timestamp_ms);
    let last_ms = samples.last().map_or(last_ms, |s| s.timestamp_ms);
    Ok(HistorySummaryResult {
        host_id: first.host_id().clone(),
        first_ms,
        last_ms,
        sample_count: samples.len(),
        samples,
    })
}

fn peak_pair_from_legacy_frames(
    frames: Vec<SystemSnapshot>,
) -> Result<HistoryPairResult, HistoryFetchError> {
    let history = build_validated_history(frames)?;
    let Some((before_sel, after_idx)) = peak_pair(&history) else {
        let rej = if history.find_peak_spike_index().is_some() {
            HistoryQueryRejection::NoBaselineBeforePeak
        } else {
            HistoryQueryRejection::NoPressureSpike
        };
        return Err(HistoryFetchError::Rejected(rej));
    };
    let (Some(before), Some(after)) = (history.get(before_sel.index), history.get(after_idx))
    else {
        return Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty));
    };
    Ok(HistoryPairResult {
        before: before.into_owned(),
        after: after.into_owned(),
        baseline_period: Some(before_sel.period),
    })
}

fn exact_pair_from_legacy_frames(
    frames: Vec<SystemSnapshot>,
    from_ms: u64,
    to_ms: u64,
) -> Result<HistoryPairResult, HistoryFetchError> {
    if from_ms >= to_ms {
        return Err(HistoryFetchError::Rejected(
            HistoryQueryRejection::InvalidRange { from_ms, to_ms },
        ));
    }
    let history = build_validated_history(frames)?;
    let (Some(first), Some(last)) = (history.oldest(), history.latest()) else {
        return Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty));
    };
    let Some(before) = history.exact_index(from_ms).and_then(|i| history.get(i)) else {
        return Err(HistoryFetchError::Rejected(
            HistoryQueryRejection::SampleNotFound {
                host_id: first.host.id.clone(),
                first_ms: first.timestamp_ms,
                last_ms: last.timestamp_ms,
                missing_ms: from_ms,
            },
        ));
    };
    let Some(after) = history.exact_index(to_ms).and_then(|i| history.get(i)) else {
        return Err(HistoryFetchError::Rejected(
            HistoryQueryRejection::SampleNotFound {
                host_id: first.host.id.clone(),
                first_ms: first.timestamp_ms,
                last_ms: last.timestamp_ms,
                missing_ms: to_ms,
            },
        ));
    };
    Ok(HistoryPairResult {
        before: before.into_owned(),
        after: after.into_owned(),
        baseline_period: None,
    })
}

/// Fetches a lightweight chronological sample summary (`baro history [--json]`), using
/// `RequestHistory(Summary)` and falling back to `RequestBackfill` on legacy daemons under one deadline.
///
/// # Errors
/// Returns [`HistoryFetchError`] on transport errors or authoritative daemon rejections.
pub fn fetch_history_summary(
    endpoints: &[Endpoint],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
) -> Result<HistorySummaryResult, HistoryFetchError> {
    fetch_history_summary_with_timeout(endpoints, from_ms, to_ms, RPC_TIMEOUT)
}

struct SummaryChunkPayload {
    host_id: HostId,
    first_ms: u64,
    last_ms: u64,
    total_count: usize,
    samples: Vec<HistorySampleSummary>,
    done: bool,
}

fn validate_and_append_summary_chunk(
    out: &mut Option<HistorySummaryResult>,
    prev_ts: &mut Option<u64>,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    chunk: SummaryChunkPayload,
) -> Result<(), CollectError> {
    let SummaryChunkPayload {
        host_id,
        first_ms,
        last_ms,
        total_count,
        samples,
        done,
    } = chunk;
    if samples.len() > MAX_HISTORY_SUMMARY_CHUNK_SAMPLES {
        return Err(CollectError::Parse(format!(
            "history summary chunk exceeds {MAX_HISTORY_SUMMARY_CHUNK_SAMPLES} samples"
        )));
    }
    if total_count > MAX_CLIENT_HISTORY_SUMMARY_SAMPLES {
        return Err(CollectError::Parse(format!(
            "history summary total {total_count} exceeds client limit {MAX_CLIENT_HISTORY_SUMMARY_SAMPLES}"
        )));
    }
    if total_count == 0 && (!samples.is_empty() || !done) {
        return Err(CollectError::Parse(String::from(
            "malformed empty history summary chunk",
        )));
    }
    if total_count > 0 && first_ms > last_ms {
        return Err(CollectError::Parse(String::from(
            "malformed history summary range",
        )));
    }

    let summary = if let Some(existing) = out.as_mut() {
        if existing.host_id != host_id
            || existing.first_ms != first_ms
            || existing.last_ms != last_ms
            || existing.sample_count != total_count
        {
            return Err(CollectError::Parse(String::from(
                "inconsistent metadata across history summary chunks",
            )));
        }
        existing
    } else {
        out.insert(HistorySummaryResult {
            host_id,
            first_ms,
            last_ms,
            sample_count: total_count,
            samples: Vec::with_capacity(total_count.min(MAX_HISTORY_SUMMARY_CHUNK_SAMPLES)),
        })
    };

    if summary.samples.len().saturating_add(samples.len()) > summary.sample_count {
        return Err(CollectError::Parse(String::from(
            "history summary samples exceed advertised total count",
        )));
    }
    for row in &samples {
        if prev_ts.is_some_and(|prev| row.timestamp_ms <= prev) {
            return Err(CollectError::Parse(String::from(
                "history summary timestamps are not strictly increasing",
            )));
        }
        if row.timestamp_ms < summary.first_ms || row.timestamp_ms > summary.last_ms {
            return Err(CollectError::Parse(String::from(
                "history summary sample outside advertised range",
            )));
        }
        if from_ms.is_some_and(|f| row.timestamp_ms < f)
            || to_ms.is_some_and(|t| row.timestamp_ms > t)
        {
            return Err(CollectError::Parse(String::from(
                "history summary sample outside requested window",
            )));
        }
        *prev_ts = Some(row.timestamp_ms);
    }
    summary.samples.extend(samples);

    if done {
        if summary.samples.len() != summary.sample_count {
            return Err(CollectError::Parse(String::from(
                "history summary final count does not match advertised total",
            )));
        }
        if let (Some(first), Some(last)) = (summary.samples.first(), summary.samples.last())
            && (first.timestamp_ms != summary.first_ms || last.timestamp_ms != summary.last_ms)
        {
            return Err(CollectError::Parse(String::from(
                "history summary bounds do not match delivered samples",
            )));
        }
    }
    Ok(())
}

fn read_history_summary_chunks(
    stream: &mut BarodStream,
    first_msg: ServerMessage,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    deadline: Instant,
) -> PipelinedRpcAttempt<Result<HistorySummaryResult, HistoryFetchError>> {
    let mut next_msg = Some(first_msg);
    let mut out: Option<HistorySummaryResult> = None;
    let mut prev_ts: Option<u64> = None;
    loop {
        let msg = match next_msg.take() {
            Some(m) => m,
            None => match read_server_msg_with_deadline(stream, deadline) {
                Ok(Some(m)) => m,
                Ok(None) => {
                    return PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                        "closed before history summary finished",
                    )));
                }
                Err(err) => {
                    return PipelinedRpcAttempt::Failed(CollectError::Io(err.to_string()));
                }
            },
        };
        match msg {
            ServerMessage::History(HistoryReply::SummaryChunk {
                host_id,
                first_ms,
                last_ms,
                total_count,
                samples,
                done,
            }) => {
                if let Err(err) = validate_and_append_summary_chunk(
                    &mut out,
                    &mut prev_ts,
                    from_ms,
                    to_ms,
                    SummaryChunkPayload {
                        host_id,
                        first_ms,
                        last_ms,
                        total_count,
                        samples,
                        done,
                    },
                ) {
                    return PipelinedRpcAttempt::Failed(err);
                }
                if done {
                    return match out.take() {
                        Some(summary) => PipelinedRpcAttempt::Ok(Ok(summary)),
                        None => PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                            "missing history summary payload",
                        ))),
                    };
                }
            }
            ServerMessage::History(HistoryReply::Rejected(rej)) => {
                return PipelinedRpcAttempt::Ok(Err(HistoryFetchError::Rejected(rej)));
            }
            ServerMessage::Error { message } => {
                return classify_server_error(message);
            }
            _ => {
                return PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                    "expected history summary chunk",
                )));
            }
        }
    }
}

fn fetch_history_summary_with_timeout(
    endpoints: &[Endpoint],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    timeout: Duration,
) -> Result<HistorySummaryResult, HistoryFetchError> {
    fetch_history_summary_with_connector(
        endpoints,
        from_ms,
        to_ms,
        timeout,
        connect_latest_endpoint,
    )
}

fn fetch_history_summary_with_connector(
    endpoints: &[Endpoint],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    timeout: Duration,
    connect_ep: impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
) -> Result<HistorySummaryResult, HistoryFetchError> {
    const SUMMARY_NONCE: u64 = 0x4853_554D;
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query: HistoryQuery::Summary { from_ms, to_ms },
    };
    run_pipelined_rpc_with_connector(
        endpoints,
        timeout,
        connect_ep,
        |stream, _, deadline| {
            let (first_msg, _) =
                match send_pipelined_probe_and_read_first(stream, SUMMARY_NONCE, &req, deadline) {
                    PipelinedRpcAttempt::Ok(pair) => pair,
                    PipelinedRpcAttempt::FallbackNeeded(err) => {
                        return PipelinedRpcAttempt::FallbackNeeded(err);
                    }
                    PipelinedRpcAttempt::Failed(err) => return PipelinedRpcAttempt::Failed(err),
                    PipelinedRpcAttempt::Terminal(err) => {
                        return PipelinedRpcAttempt::Terminal(err);
                    }
                };
            read_history_summary_chunks(stream, first_msg, from_ms, to_ms, deadline)
        },
        |stream, _, deadline| {
            let batch = fetch_backfill_on_stream_with_deadline(stream, None, deadline)?;
            Ok(summarize_legacy_frames(batch.frames, from_ms, to_ms))
        },
    )
    .map_err(HistoryFetchError::Transport)?
}

fn validate_history_pair_reply(
    query: &HistoryQuery,
    before: SystemSnapshot,
    after: SystemSnapshot,
    baseline_period: Option<BaselinePeriod>,
) -> Result<HistoryPairResult, CollectError> {
    if before.host.id != after.host.id {
        return Err(CollectError::Parse(String::from(
            "history pair samples belong to different hosts",
        )));
    }
    if before.timestamp_ms >= after.timestamp_ms {
        return Err(CollectError::Parse(String::from(
            "history pair timestamps are not strictly increasing",
        )));
    }
    match *query {
        HistoryQuery::ExactPair { from_ms, to_ms } => {
            if before.timestamp_ms != from_ms || after.timestamp_ms != to_ms {
                return Err(CollectError::Parse(format!(
                    "history exact pair returned ({}, {}) instead of requested ({from_ms}, {to_ms})",
                    before.timestamp_ms, after.timestamp_ms
                )));
            }
            if baseline_period.is_some() {
                return Err(CollectError::Parse(String::from(
                    "history exact pair must not attach a peak baseline period",
                )));
            }
        }
        HistoryQuery::PeakPair if baseline_period.is_none() => {
            return Err(CollectError::Parse(String::from(
                "history peak pair missing baseline period",
            )));
        }
        _ => {}
    }
    Ok(HistoryPairResult {
        before,
        after,
        baseline_period,
    })
}

fn fetch_history_pair_with_timeout(
    endpoints: &[Endpoint],
    nonce: u64,
    query: HistoryQuery,
    timeout: Duration,
    legacy_resolve: impl FnMut(Vec<SystemSnapshot>) -> Result<HistoryPairResult, HistoryFetchError>,
) -> Result<HistoryPairResult, HistoryFetchError> {
    fetch_history_pair_with_connector(
        endpoints,
        nonce,
        query,
        timeout,
        connect_latest_endpoint,
        legacy_resolve,
    )
}

fn fetch_history_pair_with_connector(
    endpoints: &[Endpoint],
    nonce: u64,
    query: HistoryQuery,
    timeout: Duration,
    connect_ep: impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
    mut legacy_resolve: impl FnMut(Vec<SystemSnapshot>) -> Result<HistoryPairResult, HistoryFetchError>,
) -> Result<HistoryPairResult, HistoryFetchError> {
    let expected_query = query.clone();
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query,
    };
    run_pipelined_rpc_with_connector(
        endpoints,
        timeout,
        connect_ep,
        |stream, _, deadline| {
            let (first_msg, _) =
                match send_pipelined_probe_and_read_first(stream, nonce, &req, deadline) {
                    PipelinedRpcAttempt::Ok(pair) => pair,
                    PipelinedRpcAttempt::FallbackNeeded(err) => {
                        return PipelinedRpcAttempt::FallbackNeeded(err);
                    }
                    PipelinedRpcAttempt::Failed(err) => return PipelinedRpcAttempt::Failed(err),
                    PipelinedRpcAttempt::Terminal(err) => {
                        return PipelinedRpcAttempt::Terminal(err);
                    }
                };
            match first_msg {
                ServerMessage::History(HistoryReply::Pair {
                    before,
                    after,
                    baseline_period,
                }) => match validate_history_pair_reply(
                    &expected_query,
                    before.into_snapshot(),
                    after.into_snapshot(),
                    baseline_period.map(BaselinePeriod::from),
                ) {
                    Ok(pair) => PipelinedRpcAttempt::Ok(Ok(pair)),
                    Err(err) => PipelinedRpcAttempt::Failed(err),
                },
                ServerMessage::History(HistoryReply::Rejected(rej)) => {
                    PipelinedRpcAttempt::Ok(Err(HistoryFetchError::Rejected(rej)))
                }
                _ => PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                    "expected history pair reply",
                ))),
            }
        },
        |stream, _, deadline| {
            let batch = fetch_backfill_on_stream_with_deadline(stream, None, deadline)?;
            Ok(legacy_resolve(batch.frames))
        },
    )
    .map_err(HistoryFetchError::Transport)?
}

/// Fetches only the peak incident and preceding unconstrained baseline pair (`baro history --peak`),
/// falling back cleanly to `RequestBackfill` on legacy daemons under one shared deadline.
///
/// # Errors
/// Returns [`HistoryFetchError`] on transport errors or authoritative daemon rejections.
pub fn fetch_history_peak_pair(
    endpoints: &[Endpoint],
) -> Result<HistoryPairResult, HistoryFetchError> {
    fetch_history_peak_pair_with_timeout(endpoints, RPC_TIMEOUT)
}

fn fetch_history_peak_pair_with_timeout(
    endpoints: &[Endpoint],
    timeout: Duration,
) -> Result<HistoryPairResult, HistoryFetchError> {
    const PEAK_NONCE: u64 = 0x4850_454B;
    fetch_history_pair_with_timeout(
        endpoints,
        PEAK_NONCE,
        HistoryQuery::PeakPair,
        timeout,
        peak_pair_from_legacy_frames,
    )
}

/// Fetches only the exact two snapshots for `from_ms` and `to_ms` (`baro history --from/--to`),
/// falling back cleanly to `RequestBackfill` on legacy daemons under one shared deadline.
///
/// # Errors
/// Returns [`HistoryFetchError`] on transport errors or authoritative daemon rejections.
pub fn fetch_history_exact_pair(
    endpoints: &[Endpoint],
    from_ms: u64,
    to_ms: u64,
) -> Result<HistoryPairResult, HistoryFetchError> {
    fetch_history_exact_pair_with_timeout(endpoints, from_ms, to_ms, RPC_TIMEOUT)
}

fn fetch_history_exact_pair_with_timeout(
    endpoints: &[Endpoint],
    from_ms: u64,
    to_ms: u64,
    timeout: Duration,
) -> Result<HistoryPairResult, HistoryFetchError> {
    const EXACT_NONCE: u64 = 0x4845_5854;
    fetch_history_pair_with_timeout(
        endpoints,
        EXACT_NONCE,
        HistoryQuery::ExactPair { from_ms, to_ms },
        timeout,
        |frames| exact_pair_from_legacy_frames(frames, from_ms, to_ms),
    )
}

/// Fetches a time-windowed, optionally capped backfill slice (`[from_ms, to_ms]` inclusive) using
/// `RequestHistory(Window)` with strict single-deadline legacy `RequestBackfill` fallback.
///
/// # Errors
/// Returns [`CollectError`] on transport, protocol, or range validation failures.
pub fn fetch_backfill_window(
    endpoints: &[Endpoint],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
) -> Result<WindowedBackfillBatch, CollectError> {
    fetch_backfill_window_with_timeout(endpoints, from_ms, to_ms, max_frames, RPC_TIMEOUT)
}

fn fetch_backfill_window_with_timeout(
    endpoints: &[Endpoint],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    timeout: Duration,
) -> Result<WindowedBackfillBatch, CollectError> {
    fetch_backfill_window_with_connector(
        endpoints,
        from_ms,
        to_ms,
        max_frames,
        timeout,
        connect_latest_endpoint,
    )
}

fn fetch_backfill_window_with_connector(
    endpoints: &[Endpoint],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    timeout: Duration,
    mut connect_ep: impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
) -> Result<WindowedBackfillBatch, CollectError> {
    const WINDOW_NONCE: u64 = 0x4857_494E;
    if let (Some(f), Some(t)) = (from_ms, to_ms)
        && f > t
    {
        return Err(CollectError::Parse(format!(
            "invalid history window: from_ms ({f}) > to_ms ({t})"
        )));
    }
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }

    let queries = [
        HistoryQuery::WindowCompressed {
            from_ms,
            to_ms,
            max_frames,
        },
        HistoryQuery::Window {
            from_ms,
            to_ms,
            max_frames,
        },
    ];
    let mut last_err = String::from("no endpoint succeeded");
    for ep in endpoints {
        let transport_label = ep.transport_name();
        let deadline = Instant::now() + timeout;
        if remaining_deadline(deadline).is_err() {
            last_err = format!("{transport_label}: {}", ProtocolError::TimedOut);
            continue;
        }
        let resolved_tcp = match ep {
            Endpoint::Tcp { host, port } => {
                let dns_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
                match resolve_tcp_addrs_with_deadline_cancel(host, *port, dns_deadline, None) {
                    Ok(addrs) => Some(addrs),
                    Err(err) => {
                        last_err = format!("{transport_label}: {err}");
                        continue;
                    }
                }
            }
            _ => None,
        };

        // Step down WindowCompressed -> Window -> RequestBackfill on the same endpoint and
        // deadline so released daemons that reject only the compressed tag keep SessionMeta
        // and compacted_omitted_procs intact.
        match run_window_queries_on_endpoint(
            ep,
            transport_label,
            resolved_tcp.as_deref(),
            &queries,
            from_ms,
            to_ms,
            max_frames,
            deadline,
            WINDOW_NONCE,
            &mut connect_ep,
        ) {
            WindowEndpointStep::Done(res) => return res,
            WindowEndpointStep::RetryNext(err) => last_err = err,
            WindowEndpointStep::NeedsLegacy(primary_err) => {
                let mut legacy_action = |stream: &mut BarodStream, _: &str, dl: Option<Instant>| {
                    fetch_legacy_window_on_stream_with_deadline(
                        stream, from_ms, to_ms, max_frames, dl,
                    )
                };
                match run_pipelined_fallback_attempt(
                    ep,
                    transport_label,
                    resolved_tcp.as_deref(),
                    deadline,
                    None,
                    &primary_err,
                    &mut connect_ep,
                    &mut legacy_action,
                ) {
                    FallbackOutcome::Done(res) => return res,
                    FallbackOutcome::RetryNext(err) => last_err = err,
                }
            }
        }
    }
    Err(CollectError::Io(last_err))
}

enum WindowEndpointStep {
    Done(Result<WindowedBackfillBatch, CollectError>),
    RetryNext(String),
    NeedsLegacy(CollectError),
}

// REASON(2026-12-31): Window step-down coordinates endpoint dialing, per-query fallback, and legacy handoff explicitly.
#[expect(clippy::too_many_arguments)]
fn run_window_queries_on_endpoint(
    ep: &Endpoint,
    transport_label: &str,
    resolved_tcp: Option<&[SocketAddr]>,
    queries: &[HistoryQuery],
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    deadline: Instant,
    nonce: u64,
    connect_ep: &mut impl FnMut(
        &Endpoint,
        Option<&[SocketAddr]>,
        Instant,
    ) -> io::Result<(BarodStream, String)>,
) -> WindowEndpointStep {
    let mut fallback_err: Option<CollectError> = None;
    for query in queries {
        if let Err(err) = remaining_deadline(deadline) {
            return WindowEndpointStep::RetryNext(format_transport_error(transport_label, &err));
        }
        let (mut stream, _) = match connect_ep(ep, resolved_tcp, deadline) {
            Ok(pair) => pair,
            Err(err) => {
                let base = format_connect_error(transport_label, &err);
                if is_terminal_io_error(&err) {
                    return WindowEndpointStep::Done(Err(CollectError::Io(base)));
                }
                let msg = match fallback_err {
                    Some(ref prev) => format!("{base} ({})", collect_error_detail(prev)),
                    None => base,
                };
                return WindowEndpointStep::RetryNext(msg);
            }
        };
        let attempt = try_window_query_on_stream(
            &mut stream,
            nonce,
            query.clone(),
            from_ms,
            to_ms,
            max_frames,
            deadline,
        );
        // Drop the previous stream before any retry dial so `pair://` locks never contend.
        drop(stream);
        match attempt {
            PipelinedRpcAttempt::Ok(val) => return WindowEndpointStep::Done(Ok(val)),
            PipelinedRpcAttempt::Terminal(err) => {
                return WindowEndpointStep::Done(Err(CollectError::Io(format_transport_error(
                    transport_label,
                    &err,
                ))));
            }
            PipelinedRpcAttempt::Failed(err) => {
                return WindowEndpointStep::RetryNext(format_transport_error(
                    transport_label,
                    &err,
                ));
            }
            PipelinedRpcAttempt::FallbackNeeded(err) => {
                fallback_err = Some(err);
            }
        }
    }
    match fallback_err {
        Some(err) => WindowEndpointStep::NeedsLegacy(err),
        None => WindowEndpointStep::RetryNext(String::from("no endpoint succeeded")),
    }
}

fn try_window_query_on_stream(
    stream: &mut BarodStream,
    nonce: u64,
    query: HistoryQuery,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    deadline: Instant,
) -> PipelinedRpcAttempt<WindowedBackfillBatch> {
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query,
    };
    let (first_msg, _) = match send_pipelined_probe_and_read_first(stream, nonce, &req, deadline) {
        PipelinedRpcAttempt::Ok(pair) => pair,
        PipelinedRpcAttempt::FallbackNeeded(err) => {
            return PipelinedRpcAttempt::FallbackNeeded(err);
        }
        PipelinedRpcAttempt::Failed(err) => return PipelinedRpcAttempt::Failed(err),
        PipelinedRpcAttempt::Terminal(err) => return PipelinedRpcAttempt::Terminal(err),
    };
    match first_msg {
        ServerMessage::Hello {
            protocol_version,
            history_capacity,
            tick_ms,
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return PipelinedRpcAttempt::Failed(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                )));
            }
            match read_backfill_frames_with_deadline(stream, Some(deadline), max_frames) {
                Ok((frames, session_meta)) => {
                    if frames.iter().any(|snap| {
                        from_ms.is_some_and(|f| snap.timestamp_ms < f)
                            || to_ms.is_some_and(|t| snap.timestamp_ms > t)
                    }) {
                        return PipelinedRpcAttempt::Failed(CollectError::Parse(String::from(
                            "history window returned sample outside requested bounds",
                        )));
                    }
                    PipelinedRpcAttempt::Ok(WindowedBackfillBatch {
                        frames,
                        history_capacity,
                        tick_ms,
                        session_meta,
                    })
                }
                Err(err) => err.into_pipelined_attempt(),
            }
        }
        ServerMessage::History(HistoryReply::Rejected(rej)) => PipelinedRpcAttempt::Failed(
            CollectError::Parse(format!("history window rejected: {rej:?}")),
        ),
        _ => {
            PipelinedRpcAttempt::Failed(CollectError::Parse(String::from("expected server hello")))
        }
    }
}

/// Retained backfill snapshots paired with the daemon's advertised capacity and cadence.
#[derive(Debug, Clone)]
pub struct BackfillBatch {
    pub frames: Vec<SystemSnapshot>,
    pub history_capacity: usize,
    pub tick_ms: u64,
}

/// Fetches all buffered snapshots newer than `since_ts_ms` via chunked `RequestBackfill`.
///
/// # Errors
/// Returns [`CollectError`] if transport, protocol handshake, or decoding fails.
pub fn fetch_backfill_snapshots(
    endpoints: &[Endpoint],
    since_ts_ms: Option<u64>,
) -> Result<Vec<SystemSnapshot>, CollectError> {
    fetch_backfill_batch(endpoints, since_ts_ms).map(|batch| batch.frames)
}

/// Fetches all buffered snapshots newer than `since_ts_ms` along with handshake capacity metadata.
///
/// # Errors
/// Returns [`CollectError`] if transport, protocol handshake, or decoding fails.
pub fn fetch_backfill_batch(
    endpoints: &[Endpoint],
    since_ts_ms: Option<u64>,
) -> Result<BackfillBatch, CollectError> {
    if since_ts_ms.is_none() {
        let win = fetch_backfill_window(endpoints, None, None, None)?;
        return Ok(BackfillBatch {
            frames: win.frames,
            history_capacity: win.history_capacity,
            tick_ms: win.tick_ms,
        });
    }
    try_endpoints_rpc(endpoints, |stream, _, deadline| {
        fetch_backfill_on_stream_with_deadline(stream, since_ts_ms, deadline)
    })
}

fn fetch_backfill_on_stream_with_deadline(
    stream: &mut BarodStream,
    since_ts_ms: Option<u64>,
    deadline: Option<Instant>,
) -> Result<BackfillBatch, RpcStreamError> {
    if let Some(dl) = deadline {
        let rem = remaining_deadline(dl).map_err(RpcStreamError::Retryable)?;
        let _ = stream.set_write_timeout(Some(rem));
        let _ = stream.set_read_timeout(Some(rem));
    }
    write_frame(
        stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms,
        },
    )
    .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?;

    let hello = read_hello_rpc_with_deadline(stream, deadline)?;
    let (frames, _) = read_backfill_frames_with_deadline(stream, deadline, None)?;
    Ok(BackfillBatch {
        frames,
        history_capacity: hello.history_capacity,
        tick_ms: hello.tick_ms,
    })
}

fn fetch_legacy_window_on_stream_with_deadline(
    stream: &mut BarodStream,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    deadline: Option<Instant>,
) -> Result<WindowedBackfillBatch, RpcStreamError> {
    if let Some(dl) = deadline {
        let rem = remaining_deadline(dl).map_err(RpcStreamError::Retryable)?;
        let _ = stream.set_write_timeout(Some(rem));
        let _ = stream.set_read_timeout(Some(rem));
    }
    write_frame(
        stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
    )
    .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?;

    let hello = read_hello_rpc_with_deadline(stream, deadline)?;
    let retained_cap = max_frames.map_or(MAX_CLIENT_BACKFILL_FRAMES, |limit| {
        limit.min(MAX_CLIENT_BACKFILL_FRAMES)
    });
    let mut decoder = DeltaDecoder::new();
    let mut ring: VecDeque<SystemSnapshot> = VecDeque::with_capacity(retained_cap.min(64));
    let mut retained_bytes = 0_usize;
    let mut decoded_total = 0_usize;
    loop {
        let msg = read_backfill_msg_with_deadline(stream, deadline)?;
        match decode_backfill_msg(msg)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?
        {
            BackfillMsg::Other(ServerMessage::SessionMeta(_)) => {}
            BackfillMsg::Batch { frames, done } => {
                for frame in frames {
                    if decoded_total >= MAX_CLIENT_BACKFILL_FRAMES {
                        return Err(RpcStreamError::Retryable(CollectError::Parse(format!(
                            "backfill frame count exceeds client limit ({MAX_CLIENT_BACKFILL_FRAMES})"
                        ))));
                    }
                    decoded_total = decoded_total.saturating_add(1);
                    let snap = decoder.decode(frame).map_err(|e| {
                        RpcStreamError::Retryable(CollectError::Parse(e.to_string()))
                    })?;
                    // The decoder holds this frame's full process state even when the frame falls
                    // outside the window, so enforce the budget before filtering.
                    let snap_bytes = estimate_snapshot_bytes(&snap);
                    if retained_bytes.saturating_add(snap_bytes)
                        > MAX_CLIENT_BACKFILL_ESTIMATED_BYTES
                    {
                        return Err(RpcStreamError::Retryable(CollectError::Parse(
                            String::from("backfill decoded payload exceeds client memory limit"),
                        )));
                    }
                    if retained_cap == 0
                        || from_ms.is_some_and(|f| snap.timestamp_ms < f)
                        || to_ms.is_some_and(|t| snap.timestamp_ms > t)
                    {
                        continue;
                    }
                    if ring.len() >= retained_cap
                        && let Some(evicted) = ring.pop_front()
                    {
                        retained_bytes =
                            retained_bytes.saturating_sub(estimate_snapshot_bytes(&evicted));
                    }
                    retained_bytes = retained_bytes.saturating_add(snap_bytes);
                    ring.push_back(snap);
                }
                if done {
                    break;
                }
            }
            BackfillMsg::Other(ServerMessage::Error { message }) => {
                return Err(RpcStreamError::from_server_error(message));
            }
            BackfillMsg::Other(_) => {
                return Err(RpcStreamError::Retryable(CollectError::Parse(
                    String::from("expected backfill batch"),
                )));
            }
        }
    }
    Ok(WindowedBackfillBatch {
        frames: Vec::from(ring),
        history_capacity: hello.history_capacity,
        tick_ms: hello.tick_ms,
        session_meta: None,
    })
}

fn read_backfill_msg_with_deadline(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
) -> Result<ServerMessage, RpcStreamError> {
    read_backfill_msg_with_deadline_cancel(stream, deadline, None)
}

fn read_backfill_msg_with_deadline_cancel(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<ServerMessage, RpcStreamError> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(RpcStreamError::Retryable(CollectError::Io(String::from(
            "diagnostics cancelled",
        ))));
    }
    let msg_opt = match deadline {
        Some(dl) => {
            let _ = remaining_deadline(dl).map_err(RpcStreamError::Retryable)?;
            let mut reader = StreamDeadlineReader {
                stream,
                deadline: dl,
                cancel,
            };
            read_frame_until::<_, ServerMessage>(&mut reader, dl, cancel)
                .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?
        }
        None => read_frame_bounded::<_, ServerMessage>(stream, MID_FRAME_TIMEOUT, cancel)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?,
    };
    msg_opt.ok_or_else(|| {
        RpcStreamError::Retryable(CollectError::Parse(String::from(
            "closed before backfill finished",
        )))
    })
}

fn read_backfill_frames_with_deadline(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
    max_frames_cap: Option<usize>,
) -> Result<(Vec<SystemSnapshot>, Option<DaemonSessionMeta>), RpcStreamError> {
    read_backfill_frames_with_deadline_cancel(stream, deadline, max_frames_cap, None)
}

enum BackfillMsg {
    Batch {
        frames: Vec<baro_core::protocol::StreamFrame>,
        done: bool,
    },
    Other(ServerMessage),
}

fn decode_backfill_msg(msg: ServerMessage) -> Result<BackfillMsg, ProtocolError> {
    match msg {
        ServerMessage::Backfill { frames, done } => Ok(BackfillMsg::Batch { frames, done }),
        ServerMessage::CompressedBackfill { payload, done } => Ok(BackfillMsg::Batch {
            frames: decode_backfill_frames(&payload)?,
            done,
        }),
        other => Ok(BackfillMsg::Other(other)),
    }
}

fn read_backfill_frames_with_deadline_cancel(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
    max_frames_cap: Option<usize>,
    cancel: Option<&AtomicBool>,
) -> Result<(Vec<SystemSnapshot>, Option<DaemonSessionMeta>), RpcStreamError> {
    let frame_cap = max_frames_cap.map_or(MAX_CLIENT_BACKFILL_FRAMES, |limit| {
        limit.min(MAX_CLIENT_BACKFILL_FRAMES)
    });
    let mut decoder = DeltaDecoder::new();
    let mut out = Vec::new();
    let mut estimated_bytes = 0_usize;
    let mut session_meta = None;
    loop {
        let msg = read_backfill_msg_with_deadline_cancel(stream, deadline, cancel)?;
        match decode_backfill_msg(msg)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?
        {
            BackfillMsg::Other(ServerMessage::SessionMeta(meta)) => {
                session_meta = Some(meta);
            }
            BackfillMsg::Batch { frames, done } => {
                for frame in frames {
                    if out.len() >= frame_cap {
                        return Err(RpcStreamError::Retryable(CollectError::Parse(format!(
                            "backfill frame count exceeds client limit ({frame_cap})"
                        ))));
                    }
                    let snap = decoder.decode(frame).map_err(|e| {
                        RpcStreamError::Retryable(CollectError::Parse(e.to_string()))
                    })?;
                    estimated_bytes =
                        estimated_bytes.saturating_add(estimate_snapshot_bytes(&snap));
                    if estimated_bytes > MAX_CLIENT_BACKFILL_ESTIMATED_BYTES {
                        return Err(RpcStreamError::Retryable(CollectError::Parse(
                            String::from("backfill decoded payload exceeds client memory limit"),
                        )));
                    }
                    out.push(snap);
                }
                if done {
                    break;
                }
            }
            BackfillMsg::Other(ServerMessage::Error { message }) => {
                return Err(RpcStreamError::from_server_error(message));
            }
            BackfillMsg::Other(_) => {
                return Err(RpcStreamError::Retryable(CollectError::Parse(
                    String::from("expected backfill batch"),
                )));
            }
        }
    }
    Ok((out, session_meta))
}

struct HelloDetails {
    host_id: HostId,
    tick_ms: u64,
    history_len: usize,
    history_capacity: usize,
}

fn read_hello_rpc_with_deadline(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
) -> Result<HelloDetails, RpcStreamError> {
    read_hello_rpc_with_deadline_cancel(stream, deadline, None)
}

fn read_hello_rpc_with_deadline_cancel(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<HelloDetails, RpcStreamError> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(RpcStreamError::Retryable(CollectError::Io(String::from(
            "diagnostics cancelled",
        ))));
    }
    let msg_opt = match deadline {
        Some(dl) => {
            let _ = remaining_deadline(dl).map_err(RpcStreamError::Retryable)?;
            let mut reader = StreamDeadlineReader {
                stream,
                deadline: dl,
                cancel,
            };
            read_frame_until::<_, ServerMessage>(&mut reader, dl, cancel)
                .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?
        }
        None => read_frame_bounded::<_, ServerMessage>(stream, RPC_TIMEOUT, cancel)
            .map_err(|e| RpcStreamError::Retryable(CollectError::Io(e.to_string())))?,
    };
    let Some(msg) = msg_opt else {
        return Err(RpcStreamError::Retryable(CollectError::Io(String::from(
            "peer closed during handshake",
        ))));
    };
    match msg {
        ServerMessage::Hello {
            protocol_version,
            host_id,
            tick_ms,
            history_len,
            history_capacity,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(RpcStreamError::Retryable(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                ))));
            }
            Ok(HelloDetails {
                host_id,
                tick_ms,
                history_len,
                history_capacity,
            })
        }
        ServerMessage::Error { message } => Err(RpcStreamError::from_server_error(message)),
        _ => Err(RpcStreamError::Retryable(CollectError::Parse(
            String::from("expected server hello"),
        ))),
    }
}

fn drain_backfill_chunks_with_deadline(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
) -> Result<(), RpcStreamError> {
    loop {
        let msg = match deadline {
            Some(dl) => read_server_msg_with_deadline(stream, dl)
                .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?,
            None => read_frame_bounded::<_, ServerMessage>(stream, RPC_TIMEOUT, None)
                .map_err(|e| RpcStreamError::Retryable(CollectError::Parse(e.to_string())))?,
        };
        match msg {
            Some(
                ServerMessage::Backfill { done: false, .. }
                | ServerMessage::CompressedBackfill { done: false, .. }
                | ServerMessage::SessionMeta(_),
            ) => {}
            Some(ServerMessage::Error { message }) => {
                return Err(RpcStreamError::from_server_error(message));
            }
            _ => break,
        }
    }
    Ok(())
}

/// Default config path (`BARO_HOSTS_PATH`, `$XDG_CONFIG_HOME/baro/hosts.json`, or `~/.config/baro/hosts.json`).
#[must_use]
pub fn default_hosts_registry_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("BARO_HOSTS_PATH")
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }
    config_dir().join("hosts.json")
}

pub(crate) fn config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("baro");
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("baro");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config/baro");
    }
    std::env::temp_dir().join("baro")
}

pub(crate) fn lenses_path() -> PathBuf {
    std::env::var_os("BARO_LENSES_PATH")
        .filter(|p| !p.is_empty())
        .map_or_else(|| config_dir().join("lenses.json"), PathBuf::from)
}

/// Reads the shared client lens configuration from `path`, using presets when absent.
///
/// # Errors
/// Returns an error for unreadable, invalid or ambiguous profiles.
pub fn load_lenses_from(path: &Path) -> io::Result<LensBook> {
    load_config(path)
}

/// Reads the shared client lens configuration, using presets on first launch.
///
/// # Errors
/// Returns an error for unreadable, invalid or ambiguous profiles.
pub fn load_lenses() -> io::Result<LensBook> {
    load_lenses_from(&lenses_path())
}

/// Serializes concurrent CLI edits and validates before replacing the previous file.
///
/// # Errors
/// Returns an error if loading, editing, validation or atomic replacement fails.
pub fn edit_lenses(edit: impl FnOnce(&mut LensConfig) -> Result<(), String>) -> io::Result<()> {
    update_lenses(None, edit).map(|_| ())
}

pub(crate) fn update_lenses(
    expected: Option<&LensBook>,
    edit: impl FnOnce(&mut LensConfig) -> Result<(), String>,
) -> io::Result<LensBook> {
    update_lenses_io(expected, |config| edit(config).map_err(io::Error::other))
}

pub(crate) fn update_lenses_io(
    expected: Option<&LensBook>,
    edit: impl FnOnce(&mut LensConfig) -> io::Result<()>,
) -> io::Result<LensBook> {
    update_lenses_io_with_commit_hook(expected, edit, || {})
}

pub(crate) fn update_lenses_io_with_commit_hook(
    expected: Option<&LensBook>,
    edit: impl FnOnce(&mut LensConfig) -> io::Result<()>,
    before_commit: impl FnOnce(),
) -> io::Result<LensBook> {
    let path = lenses_path();
    let _lock = lock_config(&path, "lenses.lock")?;
    let current = load_lenses()?;
    if let Some(expected) = expected {
        crate::preferences::check_current(&current, expected, "Lenses")?;
    }
    let mut config = current.config().clone();
    edit(&mut config)?;
    let book = LensBook::try_from(config).map_err(io::Error::other)?;
    before_commit();
    save_config(&path, &book)?;
    Ok(book)
}

/// Loads [`HostRegistry`] from disk, returning empty default when absent.
///
/// Parse and validation errors are sanitized so raw field values (such as private direct socket
/// addresses, Unix socket paths, or SSH targets) are never echoed into UI notices or CLI stderr.
///
/// # Errors
/// Returns an `io::Error` if the file exists and cannot be read or parsed.
pub fn load_host_registry(path: &Path) -> io::Result<HostRegistry> {
    match fs::read(path) {
        Ok(json) => serde_json::from_slice(&json).map_err(|e| {
            let reason = sanitize_hosts_parse_error(&e);
            io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{}: {reason}. Repair this file or move it aside to use defaults",
                    path.display()
                ),
            )
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(HostRegistry::default()),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

fn sanitize_hosts_parse_error(err: &serde_json::Error) -> String {
    if err.is_syntax() || err.is_eof() {
        return format!(
            "invalid JSON syntax at line {}, column {}",
            err.line(),
            err.column()
        );
    }
    let raw = err.to_string();
    // Never inspect or echo Serde type/value/variant errors, which quote raw JSON field values.
    if raw.starts_with("invalid type:")
        || raw.starts_with("invalid value:")
        || raw.starts_with("invalid length:")
        || raw.starts_with("unknown variant ")
        || raw.starts_with("unknown field `")
    {
        return format!(
            "invalid host registry format at line {}, column {}",
            err.line(),
            err.column()
        );
    }
    static_hosts_validation_message(&raw).map_or_else(
        || {
            format!(
                "invalid host registry format at line {}, column {}",
                err.line(),
                err.column()
            )
        },
        String::from,
    )
}

fn static_hosts_validation_message(raw: &str) -> Option<&'static str> {
    if raw.starts_with("duplicate field `hosts`") {
        return Some("duplicate field `hosts` in host registry");
    }
    if raw.starts_with("missing field `hosts`") {
        return Some("missing required `hosts` field in host registry");
    }
    if raw.starts_with("unknown field in host registry object") {
        return Some("unknown field in host registry object; expected only `hosts`");
    }
    if raw.starts_with("duplicate host label `") {
        return Some("duplicate host label in host registry");
    }
    if let Some(rest) = raw.strip_prefix("host `")
        && let Some((label, suffix)) = rest.split_once('`')
        && HostId::new(label).is_ok()
    {
        if suffix.starts_with(" must specify at least one endpoint") {
            return Some("host entry must specify at least one endpoint");
        }
        if suffix.starts_with(" icon cannot contain control characters") {
            return Some("host icon cannot contain control characters");
        }
        if let Some(ep_err) = suffix.strip_prefix(": ") {
            return static_endpoint_validation_message(ep_err);
        }
    }
    static_endpoint_validation_message(raw)
}

fn static_endpoint_validation_message(raw: &str) -> Option<&'static str> {
    if raw.starts_with("endpoint cannot be empty") {
        return Some("endpoint cannot be empty");
    }
    if raw.starts_with("endpoint must specify a scheme") {
        return Some(
            "endpoint must specify a scheme (`unix://`, `tcp://`, `pair://`, or `ssh://`)",
        );
    }
    if raw.starts_with("invalid port `0`") {
        return Some("invalid endpoint port `0`");
    }
    let target = raw.strip_prefix("invalid endpoint target: ")?;
    if target.starts_with("unix socket path ") {
        return Some("unix socket path cannot be empty or contain control characters");
    }
    if target.starts_with("invalid tcp host") {
        return Some("invalid tcp host");
    }
    if target.starts_with("invalid direct socket address on pair:// endpoint") {
        return Some("invalid direct socket address on pair:// endpoint (expected ip:port)");
    }
    if target.starts_with("pair endpoint_id ") || target.starts_with("endpoint_id ") {
        return Some("invalid pair:// endpoint_id");
    }
    if target.starts_with("relay url ") || target.starts_with("relay ") {
        return Some("invalid relay URL on pair:// endpoint");
    }
    if target.starts_with("invalid remote barod binary path") {
        return Some("invalid remote barod binary path");
    }
    if target.starts_with("ssh ")
        || target.starts_with("malformed user@host ssh target")
        || target.starts_with("malformed ssh host")
        || target.starts_with("invalid IPv6 ssh host")
    {
        return Some("invalid ssh:// endpoint target");
    }
    Some("invalid endpoint target")
}

pub(crate) fn load_config<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match fs::read(path) {
        Ok(json) => serde_json::from_slice(&json).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{}: {e}. Repair this file or move it aside to use defaults",
                    path.display()
                ),
            )
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// Atomically persists [`HostRegistry`] via process-unique temporary file rename.
///
/// # Errors
/// Returns an `io::Error` if directory creation, serialization, or rename fails.
pub fn save_host_registry(path: &Path, registry: &HostRegistry) -> io::Result<()> {
    save_config(path, registry)
}

fn open_lock_file(path: &Path, extension: &str) -> io::Result<fs::File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension(extension))
}

/// Acquires the lock by polling, so a contended wait ends at `deadline` ([`ErrorKind::TimedOut`])
/// or when `shutdown` is set ([`ErrorKind::Interrupted`]). Both are checked before every attempt,
/// so a caller cancelled while waiting does not take a lock released in the meantime.
pub(crate) fn lock_config_with_deadline(
    path: &Path,
    extension: &str,
    deadline: Option<Instant>,
    shutdown: Option<&AtomicBool>,
) -> io::Result<fs::File> {
    const LOCK_POLL: Duration = Duration::from_millis(25);
    let lock = open_lock_file(path, extension)?;
    loop {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "lock wait cancelled",
            ));
        }
        let wait = match deadline {
            Some(dl) => dl.saturating_duration_since(Instant::now()).min(LOCK_POLL),
            None => LOCK_POLL,
        };
        if wait.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "timed out waiting for lock",
            ));
        }
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        thread::sleep(wait);
    }
}

pub(crate) fn lock_config(path: &Path, extension: &str) -> io::Result<fs::File> {
    lock_config_with_contention_hook(path, extension, || {})
}

pub(crate) fn lock_config_with_contention_hook(
    path: &Path,
    extension: &str,
    on_contended: impl FnOnce(),
) -> io::Result<fs::File> {
    let lock = open_lock_file(path, extension)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => {
            on_contended();
            lock.lock()?;
            Ok(lock)
        }
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

#[cfg(test)]
pub(crate) fn try_lock_config(path: &Path, extension: &str) -> io::Result<Option<fs::File>> {
    let lock = open_lock_file(path, extension)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

pub(crate) fn save_config(path: &Path, value: &impl serde::Serialize) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    let mut file = fs::File::create_new(&tmp)?;
    let result = writeln!(file, "{json}").and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Peer stream specification passed to [`MultiHostManager::start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerSpec {
    Remote {
        label: HostId,
        endpoints: Vec<Endpoint>,
    },
    LocalDaemonOrFallback {
        label: HostId,
        socket_path: PathBuf,
        tcp_fallback: Option<String>,
        autostart: bool,
        tick_ms: u64,
    },
    DemoSimulated {
        label: HostId,
        seed: u64,
        scenario: SimScenario,
        preseed_count: usize,
        tick_ms: u64,
        status: PeerStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchPeerInput {
    ExplicitAlias {
        label: HostId,
        endpoints: Vec<Endpoint>,
    },
    RegistryRef {
        key: String,
    },
    DerivedUri {
        label: HostId,
        endpoints: Vec<Endpoint>,
    },
}

/// Launch-time session targeting parameters retained so live clients can reconcile `hosts.json`
/// changes without losing slot 0 (`local`) or ad-hoc literal-URI CLI peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSessionConfig {
    host: Option<String>,
    peers: Vec<String>,
    autostart: bool,
    tick_ms: u64,
    launch_peers: OnceLock<Vec<LaunchPeerInput>>,
}

impl LiveSessionConfig {
    /// Creates a live session configuration preserving launch-time `--peer` classifications across
    /// later `hosts.json` reloads.
    #[must_use]
    pub fn new(host: Option<String>, peers: Vec<String>, autostart: bool, tick_ms: u64) -> Self {
        Self {
            host,
            peers,
            autostart,
            tick_ms,
            launch_peers: OnceLock::new(),
        }
    }

    /// Builds the initial launch plan, rejecting unknown host or peer labels and freezing each
    /// `--peer` argument's launch-time classification (explicit alias vs registry lookup vs
    /// literal URI) for subsequent reloads.
    ///
    /// # Errors
    /// Returns an error if any label or endpoint fails validation.
    pub fn build_initial_plan(&self, registry: &HostRegistry) -> Result<LivePeerPlan, String> {
        let mut parsed_peers = Vec::with_capacity(self.peers.len());
        let mut classified = Vec::with_capacity(self.peers.len());
        for raw in &self.peers {
            let parsed = parse_peer_input(raw, registry)?;
            classified.push(match parsed.kind {
                PeerInputKind::ExplicitAlias => LaunchPeerInput::ExplicitAlias {
                    label: parsed.label.clone(),
                    endpoints: parsed.endpoints.clone(),
                },
                PeerInputKind::RegistryEntry => LaunchPeerInput::RegistryRef {
                    key: parsed.label.as_str().to_owned(),
                },
                PeerInputKind::DerivedUri => LaunchPeerInput::DerivedUri {
                    label: parsed.label.clone(),
                    endpoints: parsed.endpoints.clone(),
                },
            });
            parsed_peers.push(parsed);
        }
        let plan = build_live_peer_plan_from_parsed(
            self.host.as_deref(),
            parsed_peers,
            self.autostart,
            self.tick_ms,
            registry,
            false,
        )?;
        let _ = self.launch_peers.set(classified);
        Ok(plan)
    }

    /// Rebuilds the live peer plan after `hosts.json` changes externally or via Manage hosts.
    ///
    /// Uses the launch-time `--peer` classification captured during [`Self::build_initial_plan`]
    /// so a literal URI peer always stays `CliAdHoc` even if a saved host later uses the same
    /// literal string as its label, while plain-label registry references track registry edits or
    /// disappear cleanly when removed.
    ///
    /// # Errors
    /// Returns an error if any remaining explicit alias or literal endpoint is invalid.
    pub fn rebuild_plan_for_reload(&self, registry: &HostRegistry) -> Result<LivePeerPlan, String> {
        if let Some(classified) = self.launch_peers.get() {
            let mut parsed_peers = Vec::with_capacity(classified.len());
            for item in classified {
                match item {
                    LaunchPeerInput::ExplicitAlias { label, endpoints } => {
                        parsed_peers.push(ParsedPeerInput {
                            label: label.clone(),
                            endpoints: endpoints.clone(),
                            kind: PeerInputKind::ExplicitAlias,
                        });
                    }
                    LaunchPeerInput::DerivedUri { label, endpoints } => {
                        parsed_peers.push(ParsedPeerInput {
                            label: label.clone(),
                            endpoints: endpoints.clone(),
                            kind: PeerInputKind::DerivedUri,
                        });
                    }
                    LaunchPeerInput::RegistryRef { key } => {
                        if let Some(entry) = registry.get(key) {
                            parsed_peers.push(ParsedPeerInput {
                                label: entry.label.clone(),
                                endpoints: entry.endpoints.clone(),
                                kind: PeerInputKind::RegistryEntry,
                            });
                        }
                    }
                }
            }
            return build_live_peer_plan_from_parsed(
                self.host.as_deref(),
                parsed_peers,
                self.autostart,
                self.tick_ms,
                registry,
                true,
            );
        }
        build_live_peer_plan_inner(
            self.host.as_deref(),
            &self.peers,
            self.autostart,
            self.tick_ms,
            registry,
            true,
        )
    }
}

/// Resolved host slots, active focus index, stable origins, and worker specs for live multi-host UIs.
#[derive(Debug, Clone)]
pub struct LivePeerPlan {
    pub specs: Vec<PeerSpec>,
    pub initial_slots: Vec<(HostId, PeerStatus)>,
    pub origins: Vec<PeerOrigin>,
    pub active_idx: usize,
}

impl LivePeerPlan {
    /// Returns the resolved endpoint list for each peer slot (empty for local or demo slots).
    #[must_use]
    pub fn peer_endpoints(&self) -> Vec<Vec<Endpoint>> {
        self.specs.iter().map(endpoints_for_spec).collect()
    }
}

struct PlanDraft {
    labels: Vec<HostId>,
    specs: Vec<PeerSpec>,
    statuses: Vec<PeerStatus>,
    origins: Vec<PeerOrigin>,
}

impl PlanDraft {
    fn update_remote_at(&mut self, idx: usize, endpoints: Vec<Endpoint>, origin: PeerOrigin) {
        if let Some(PeerSpec::Remote {
            endpoints: slot_eps,
            ..
        }) = self.specs.get_mut(idx)
        {
            *slot_eps = endpoints;
        }
        if let Some(st) = self.statuses.get_mut(idx) {
            *st = PeerStatus::Connecting;
        }
        if let Some(slot_origin) = self.origins.get_mut(idx) {
            *slot_origin = origin;
        }
    }

    fn push_or_update_remote(
        &mut self,
        label: &HostId,
        endpoints: Vec<Endpoint>,
        origin: PeerOrigin,
        allow_overwrite_remote: bool,
    ) -> Result<usize, String> {
        if allow_overwrite_remote
            && let Some(rel) = self.labels.iter().skip(1).position(|id| id == label)
        {
            let idx = rel + 1;
            self.update_remote_at(idx, endpoints, origin);
            return Ok(idx);
        }
        let final_label = disambiguate_label(&self.labels, label)?;
        self.labels.push(final_label.clone());
        self.specs.push(PeerSpec::Remote {
            label: final_label,
            endpoints,
        });
        self.statuses.push(PeerStatus::Connecting);
        self.origins.push(origin);
        Ok(self.labels.len().saturating_sub(1))
    }
}

/// Builds deduplicated peer slots and worker specs shared by `baro` TUI and `baro-gui`.
///
/// Slot `0` (`local`) is always preserved; unlabeled derived-label collisions are disambiguated
/// rather than silently overwriting localhost or earlier peers.
///
/// # Errors
/// Returns an error when a `--peer`, `-S`/`--host`, or registry endpoint fails validation or
/// explicitly reserves the `local` alias.
pub fn build_live_peer_plan(
    host: Option<&str>,
    peers: &[String],
    autostart: bool,
    tick_ms: u64,
    registry: &HostRegistry,
) -> Result<LivePeerPlan, String> {
    build_live_peer_plan_inner(host, peers, autostart, tick_ms, registry, false)
}

fn build_live_peer_plan_inner(
    host: Option<&str>,
    peers: &[String],
    autostart: bool,
    tick_ms: u64,
    registry: &HostRegistry,
    allow_missing_registry_refs: bool,
) -> Result<LivePeerPlan, String> {
    let mut parsed_peers = Vec::with_capacity(peers.len());
    for raw in peers {
        match parse_peer_input(raw, registry) {
            Ok(parsed) => parsed_peers.push(parsed),
            Err(_) if allow_missing_registry_refs && !raw.contains("://") && !raw.contains('=') => {
            }
            Err(err) => return Err(err),
        }
    }
    build_live_peer_plan_from_parsed(
        host,
        parsed_peers,
        autostart,
        tick_ms,
        registry,
        allow_missing_registry_refs,
    )
}

fn build_live_peer_plan_from_parsed(
    host: Option<&str>,
    parsed_peers: Vec<ParsedPeerInput>,
    autostart: bool,
    tick_ms: u64,
    registry: &HostRegistry,
    allow_missing_registry_refs: bool,
) -> Result<LivePeerPlan, String> {
    let clamped_tick = tick_ms.max(100);
    let local_label = HostId::new("local").map_err(|err| err.to_string())?;
    let mut draft = PlanDraft {
        labels: vec![local_label.clone()],
        specs: vec![PeerSpec::LocalDaemonOrFallback {
            label: local_label,
            socket_path: default_socket_path(),
            tcp_fallback: Some(format!("tcp://{}", default_tcp_addr())),
            autostart,
            tick_ms: clamped_tick,
        }],
        statuses: vec![PeerStatus::Local],
        origins: vec![PeerOrigin::Local],
    };

    let mut registry_slots: HashMap<String, usize> = HashMap::new();
    let mut reserved_labels = collect_reserved_labels(&draft.labels, registry, &parsed_peers)?;

    for entry in registry.list() {
        let origin = PeerOrigin::Registry {
            key: entry.label.clone(),
        };
        if let Some(&slot_idx) = registry_slots.get(entry.label.as_str()) {
            draft.update_remote_at(slot_idx, entry.endpoints.clone(), origin);
            continue;
        }
        let label = if entry.label.as_str() == "local" {
            let disambiguated = disambiguate_label(&reserved_labels, &entry.label)?;
            reserved_labels.push(disambiguated.clone());
            disambiguated
        } else {
            entry.label.clone()
        };
        let slot_idx =
            draft.push_or_update_remote(&label, entry.endpoints.clone(), origin, false)?;
        registry_slots.insert(entry.label.as_str().to_string(), slot_idx);
    }

    for parsed in parsed_peers {
        let (label, origin, allow_overwrite) = match parsed.kind {
            PeerInputKind::ExplicitAlias => (
                parsed.label.clone(),
                PeerOrigin::CliAlias {
                    label: parsed.label,
                },
                true,
            ),
            PeerInputKind::RegistryEntry => {
                let origin = PeerOrigin::Registry {
                    key: parsed.label.clone(),
                };
                if let Some(&slot_idx) = registry_slots.get(parsed.label.as_str()) {
                    draft.update_remote_at(slot_idx, parsed.endpoints, origin);
                    continue;
                }
                (parsed.label, origin, true)
            }
            PeerInputKind::DerivedUri => {
                if find_cli_adhoc_by_endpoints(&draft.specs, &draft.origins, &parsed.endpoints)
                    .is_some()
                {
                    continue;
                }
                let label = disambiguate_label(&reserved_labels, &parsed.label)?;
                reserved_labels.push(label.clone());
                let origin = PeerOrigin::CliAdHoc {
                    endpoints: parsed.endpoints.clone(),
                };
                (label, origin, false)
            }
        };
        let _ = draft.push_or_update_remote(&label, parsed.endpoints, origin, allow_overwrite)?;
    }

    let active_idx = apply_host_target(host, &mut draft, allow_missing_registry_refs)?;
    let initial_slots = draft.labels.into_iter().zip(draft.statuses).collect();
    Ok(LivePeerPlan {
        specs: draft.specs,
        initial_slots,
        origins: draft.origins,
        active_idx,
    })
}

fn collect_reserved_labels(
    base: &[HostId],
    registry: &HostRegistry,
    parsed_peers: &[ParsedPeerInput],
) -> Result<Vec<HostId>, String> {
    let mut reserved = base.to_vec();
    for entry in registry.list() {
        if entry.label.as_str() != "local" {
            reserved.push(entry.label.clone());
        }
    }
    for parsed in parsed_peers {
        if matches!(parsed.kind, PeerInputKind::ExplicitAlias) {
            if parsed.label.as_str() == "local" {
                return Err(String::from(
                    "peer label `local` is reserved for localhost monitoring",
                ));
            }
            reserved.push(parsed.label.clone());
        }
    }
    Ok(reserved)
}

/// Parses one `--peer` string (`label=uri1,uri2`, configured label, or plain endpoint URI).
///
/// # Errors
/// Returns an error when the label, URI, or registry host reference is invalid or unknown.
pub fn parse_peer_spec(
    raw: &str,
    registry: &HostRegistry,
) -> Result<(HostId, Vec<Endpoint>), String> {
    let parsed = parse_peer_input(raw, registry)?;
    Ok((parsed.label, parsed.endpoints))
}

/// Resolves a configured registry label or URI (`unix://`, `tcp://`, `ssh://`) into endpoints.
///
/// # Errors
/// Returns an error when the label is unknown or endpoint syntax fails validation.
pub fn resolve_target_endpoints(
    raw: &str,
    registry: &HostRegistry,
) -> Result<(HostId, Vec<Endpoint>), String> {
    if let Some(entry) = registry.get(raw) {
        return Ok((entry.label.clone(), entry.endpoints.clone()));
    }
    if raw.contains("://") {
        let ep = Endpoint::parse(raw).map_err(|err| err.to_string())?;
        let label = derive_label_from_endpoint(&ep)?;
        return Ok((label, vec![ep]));
    }
    Err(format!(
        "unknown host `{raw}` (add via `baro hosts add` or pass a URI)"
    ))
}

#[derive(Clone, Copy)]
enum PeerInputKind {
    ExplicitAlias,
    RegistryEntry,
    DerivedUri,
}

struct ParsedPeerInput {
    label: HostId,
    endpoints: Vec<Endpoint>,
    kind: PeerInputKind,
}

fn parse_peer_input(raw: &str, registry: &HostRegistry) -> Result<ParsedPeerInput, String> {
    if let Some((raw_label, rest)) = raw.split_once('=')
        && !raw_label.contains("://")
    {
        let label = HostId::new(raw_label).map_err(|err| err.to_string())?;
        let mut endpoints = Vec::new();
        for part in rest.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                endpoints.push(Endpoint::parse(trimmed).map_err(|err| err.to_string())?);
            }
        }
        if endpoints.is_empty() {
            return Err(format!("peer `{raw}` specifies no endpoints"));
        }
        return Ok(ParsedPeerInput {
            label,
            endpoints,
            kind: PeerInputKind::ExplicitAlias,
        });
    }
    if let Some(entry) = registry.get(raw) {
        return Ok(ParsedPeerInput {
            label: entry.label.clone(),
            endpoints: entry.endpoints.clone(),
            kind: PeerInputKind::RegistryEntry,
        });
    }
    if raw.contains("://") {
        let ep = Endpoint::parse(raw).map_err(|err| err.to_string())?;
        let label = derive_label_from_endpoint(&ep)?;
        return Ok(ParsedPeerInput {
            label,
            endpoints: vec![ep],
            kind: PeerInputKind::DerivedUri,
        });
    }
    Err(format!(
        "unknown host `{raw}` (add via `baro hosts add` or pass a URI)"
    ))
}

fn apply_host_target(
    host: Option<&str>,
    draft: &mut PlanDraft,
    allow_missing_registry_refs: bool,
) -> Result<usize, String> {
    let Some(target) = host else {
        return Ok(0);
    };
    if target.contains("://") {
        let ep = Endpoint::parse(target).map_err(|err| err.to_string())?;
        // Only deduplicate against an existing `CliAdHoc` slot (never a saved `Registry` slot)
        // so editing or removing a saved host that happened to share the same endpoint cannot
        // silently redirect an explicit `-S <uri>` session.
        if let Some(existing_idx) =
            find_cli_adhoc_by_endpoints(&draft.specs, &draft.origins, std::slice::from_ref(&ep))
        {
            return Ok(existing_idx);
        }
        let derived = derive_label_from_endpoint(&ep)?;
        let label = disambiguate_label(&draft.labels, &derived)?;
        let origin = PeerOrigin::CliAdHoc {
            endpoints: vec![ep.clone()],
        };
        return draft.push_or_update_remote(&label, vec![ep], origin, false);
    }
    if let Some(pos) = draft.labels.iter().position(|id| id.as_str() == target) {
        return Ok(pos);
    }
    if allow_missing_registry_refs {
        return Ok(0);
    }
    Err(format!(
        "unknown host `{target}` (add via `baro hosts add` or pass a URI)"
    ))
}

fn find_cli_adhoc_by_endpoints(
    specs: &[PeerSpec],
    origins: &[PeerOrigin],
    target: &[Endpoint],
) -> Option<usize> {
    specs
        .iter()
        .zip(origins)
        .enumerate()
        .skip(1)
        .find_map(|(idx, (spec, origin))| {
            (matches!(origin, PeerOrigin::CliAdHoc { .. })
                && matches!(spec, PeerSpec::Remote { endpoints, .. } if endpoints == target))
            .then_some(idx)
        })
}

fn disambiguate_label(labels: &[HostId], base: &HostId) -> Result<HostId, String> {
    if !labels.iter().any(|id| id == base) {
        return Ok(base.clone());
    }
    for suffix in 2_u32..10_000 {
        let candidate =
            HostId::new(format!("{}-{suffix}", base.as_str())).map_err(|err| err.to_string())?;
        if !labels.iter().any(|id| id == &candidate) {
            return Ok(candidate);
        }
    }
    Err(format!(
        "too many duplicate peers derived from label `{}`",
        base.as_str()
    ))
}

fn derive_label_from_endpoint(endpoint: &Endpoint) -> Result<HostId, String> {
    let owned: String;
    let raw = match endpoint {
        Endpoint::Tcp { host, .. } => host.as_str(),
        Endpoint::Pair {
            endpoint_id,
            host_id,
            ..
        } => {
            if let Some(hid) = host_id.as_deref() {
                hid
            } else {
                let short = endpoint_id.get(..10).unwrap_or(endpoint_id.as_str());
                owned = format!("pair-{short}");
                owned.as_str()
            }
        }
        Endpoint::Ssh { target, .. } => target.rsplit_once('@').map_or(target.as_str(), |(_, h)| h),
        Endpoint::Unix(path) => path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unix-peer"),
    };
    HostId::new(raw).map_err(|err| err.to_string())
}

/// Incremental update delivered by background peer workers to the UI thread.
#[derive(Debug)]
pub enum PeerUpdate {
    Backfill {
        host_idx: usize,
        frames: Vec<SystemSnapshot>,
        status: PeerStatus,
    },
    Tick {
        host_idx: usize,
        snapshot: Box<SystemSnapshot>,
        status: PeerStatus,
    },
    Status {
        host_idx: usize,
        status: PeerStatus,
    },
    Provenance {
        host_idx: usize,
        source_kind: ReplaySourceKind,
        history_capacity: Option<usize>,
        tick_ms: Option<u64>,
    },
    /// Explicit unbridged telemetry gap emitted by [`ConnectionSupervisorState`] across disconnect/wake.
    StaleGap {
        host_idx: usize,
        gap: StaleGapMarker,
    },
}

/// Shared suspend/wake, consumer-attachment, and network-change signals broadcast to all peer
/// supervisor threads (`#24`).
#[derive(Debug)]
struct SupervisorSignals {
    suspended: AtomicBool,
    consumer_active: AtomicBool,
    network_epoch: AtomicU64,
}

impl Default for SupervisorSignals {
    fn default() -> Self {
        Self {
            suspended: AtomicBool::new(false),
            consumer_active: AtomicBool::new(true),
            network_epoch: AtomicU64::new(0),
        }
    }
}

impl SupervisorSignals {
    fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }

    fn is_consumer_active(&self) -> bool {
        self.consumer_active.load(Ordering::Acquire)
    }

    fn network_epoch(&self) -> u64 {
        self.network_epoch.load(Ordering::Acquire)
    }
}

/// Timeout configuration for [`MultiHostManager`] peer streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagerConfig {
    pub handshake_timeout: Duration,
    pub stream_read_timeout: Duration,
    /// Minimum interval between make-before-break route upgrade probes while on a suboptimal route.
    pub upgrade_probe_interval: Duration,
    /// Minimum sample timestamp delta across disconnect/wake that records an explicit stale-gap marker.
    pub gap_threshold_ms: u64,
    /// Whether peers remain connected without an active local consumer (`false` = laptop-friendly quiet sleep).
    pub always_on: bool,
    /// When `true`, decode backfill frames to preserve delta continuity while retaining only the
    /// latest snapshot (intended for scalar status consumers such as `baro-tray` that ignore
    /// `StaleGap` markers across contiguous reconnects).
    pub latest_only: bool,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: HANDSHAKE_TIMEOUT,
            stream_read_timeout: STREAM_READ_TIMEOUT,
            upgrade_probe_interval: Duration::from_secs(15),
            gap_threshold_ms: 3_000,
            always_on: false,
            latest_only: false,
        }
    }
}

impl ManagerConfig {
    /// Builds default [`ManagerConfig`] honoring `BARO_SUPERVISOR_ALWAYS_ON` (`1`/`true`/`yes`).
    #[must_use]
    pub fn from_env() -> Self {
        let always_on = std::env::var("BARO_SUPERVISOR_ALWAYS_ON")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        Self {
            always_on,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
struct WorkerTx {
    slot_id: u64,
    tx: mpsc::Sender<(u64, PeerUpdate)>,
}

impl WorkerTx {
    fn send(&self, update: PeerUpdate) -> Result<(), mpsc::SendError<(u64, PeerUpdate)>> {
        self.tx.send((self.slot_id, update))
    }
}

const WORKER_RECOVERY_UPTIME: Duration = Duration::from_secs(30);

/// Observed daemon session identity and persistence mode reported by a live peer worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerSessionInfo {
    pub instance_id: u64,
    pub persistent_daemon: bool,
}

struct WorkerRuntime {
    tx: WorkerTx,
    stop: Arc<AtomicBool>,
    recovered: Arc<AtomicBool>,
    session_info: Arc<Mutex<Option<PeerSessionInfo>>>,
    signals: Arc<SupervisorSignals>,
    children: ChildRegistry,
    config: ManagerConfig,
}

#[derive(Debug)]
struct WorkerEntry {
    slot_id: u64,
    spec: PeerSpec,
    origin: PeerOrigin,
    stop: Arc<AtomicBool>,
    recovered: Arc<AtomicBool>,
    session_info: Arc<Mutex<Option<PeerSessionInfo>>>,
    children: ChildRegistry,
    handle: Option<JoinHandle<()>>,
    spawned_at: Instant,
    spawn_attempts: u32,
    next_retry_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerLifecycle {
    Alive,
    InBackoff,
    ReadyToRespawn,
}

impl WorkerEntry {
    fn is_alive(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    fn demonstrated_recovery(&self) -> bool {
        self.recovered.load(Ordering::Acquire)
            || self.spawned_at.elapsed() >= WORKER_RECOVERY_UPTIME
    }

    /// Snapshots worker liveness once, reaping any finished handle and transitioning prematurely
    /// exited workers into bounded exponential backoff without re-polling `is_alive()`.
    fn snapshot_lifecycle(&mut self, now: Instant) -> WorkerLifecycle {
        if self.is_alive() {
            return WorkerLifecycle::Alive;
        }
        if let Some(handle) = self.handle.take() {
            self.stop.store(true, Ordering::Release);
            kill_registry_children(&self.children);
            if handle.is_finished() {
                let _ = handle.join();
            }
            if self.demonstrated_recovery() {
                self.spawn_attempts = 0;
                self.next_retry_at = None;
            } else if self.next_retry_at.is_none() {
                self.spawn_attempts = self.spawn_attempts.saturating_add(1);
                self.next_retry_at = Some(now + worker_retry_backoff(self.spawn_attempts));
            }
        }
        if self.next_retry_at.is_some_and(|at| now < at) {
            WorkerLifecycle::InBackoff
        } else {
            WorkerLifecycle::ReadyToRespawn
        }
    }
}

fn default_origin_for_spec(spec: &PeerSpec) -> PeerOrigin {
    match spec {
        PeerSpec::LocalDaemonOrFallback { .. } => PeerOrigin::Local,
        PeerSpec::DemoSimulated { label, status, .. } => {
            if matches!(status, PeerStatus::Local | PeerStatus::LocalFallback { .. }) {
                PeerOrigin::Local
            } else {
                PeerOrigin::Registry { key: label.clone() }
            }
        }
        PeerSpec::Remote { label, .. } => PeerOrigin::Registry { key: label.clone() },
    }
}

fn worker_retry_backoff(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(5);
    Duration::from_secs((1_u64 << shift).min(30))
}

fn spec_matches_connection(a: &PeerSpec, b: &PeerSpec) -> bool {
    match (a, b) {
        (PeerSpec::Remote { endpoints: lhs, .. }, PeerSpec::Remote { endpoints: rhs, .. }) => {
            lhs == rhs
        }
        _ => a == b,
    }
}

fn emit_worker_spawn_failure(tx: &WorkerTx, host_idx: usize, err: &io::Error) {
    let _ = tx.send(PeerUpdate::Status {
        host_idx,
        status: PeerStatus::Reconnecting {
            last_error: Some(format!("failed to start peer worker: {err}")),
        },
    });
}

#[derive(Debug)]
struct RetiredWorker {
    stop: Arc<AtomicBool>,
    children: ChildRegistry,
    handle: JoinHandle<()>,
}

/// Sends a kill to every registered child without reaping, leaving each one registered so its
/// owner or [`kill_registry_children`] can `wait()` on it off the UI thread.
fn signal_kill_registry_children(children: &ChildRegistry) {
    let slots = children
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in slots.iter() {
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }
}

/// Kills, drains and reaps every registered child, blocking until each one has exited.
fn kill_registry_children(children: &ChildRegistry) {
    let slots: Vec<ChildSlot> = match children.lock() {
        Ok(mut guard) => guard.drain(..).collect(),
        Err(poisoned) => poisoned.into_inner().drain(..).collect(),
    };
    let mut to_reap = Vec::new();
    for slot in slots {
        if let Ok(mut guard) = slot.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            to_reap.push(child);
        }
    }
    for mut child in to_reap {
        let _ = child.wait();
    }
}

fn remap_update_host_idx(update: PeerUpdate, host_idx: usize) -> PeerUpdate {
    match update {
        PeerUpdate::Backfill { frames, status, .. } => PeerUpdate::Backfill {
            host_idx,
            frames,
            status,
        },
        PeerUpdate::Tick {
            snapshot, status, ..
        } => PeerUpdate::Tick {
            host_idx,
            snapshot,
            status,
        },
        PeerUpdate::Status { status, .. } => PeerUpdate::Status { host_idx, status },
        PeerUpdate::Provenance {
            source_kind,
            history_capacity,
            tick_ms,
            ..
        } => PeerUpdate::Provenance {
            host_idx,
            source_kind,
            history_capacity,
            tick_ms,
        },
        PeerUpdate::StaleGap { gap, .. } => PeerUpdate::StaleGap { host_idx, gap },
    }
}

fn endpoints_for_spec(spec: &PeerSpec) -> Vec<Endpoint> {
    match spec {
        PeerSpec::Remote { endpoints, .. } => endpoints.clone(),
        PeerSpec::LocalDaemonOrFallback { .. } | PeerSpec::DemoSimulated { .. } => Vec::new(),
    }
}

/// Background multi-host worker supervisor funneling delta streams into one non-blocking channel.
#[derive(Debug)]
pub struct MultiHostManager {
    signals: Arc<SupervisorSignals>,
    config: ManagerConfig,
    tx: mpsc::Sender<(u64, PeerUpdate)>,
    rx: mpsc::Receiver<(u64, PeerUpdate)>,
    next_slot_id: u64,
    workers: Vec<WorkerEntry>,
    retired: Vec<RetiredWorker>,
    peer_endpoints: Vec<Vec<Endpoint>>,
}

impl MultiHostManager {
    /// Launches one background worker thread per host in `specs` using default/env timeouts.
    #[must_use]
    pub fn start(specs: Vec<PeerSpec>) -> Self {
        Self::start_with_config(specs, ManagerConfig::from_env())
    }

    /// Launches one background worker thread per host in `specs` with custom [`ManagerConfig`].
    #[must_use]
    pub fn start_with_config(specs: Vec<PeerSpec>, config: ManagerConfig) -> Self {
        let origins = specs.iter().map(default_origin_for_spec).collect();
        Self::start_with_origins(specs, origins, config)
    }

    /// Launches background workers for a resolved [`LivePeerPlan`], preserving exact peer origins.
    #[must_use]
    pub fn start_plan(plan: &LivePeerPlan) -> Self {
        Self::start_plan_with_config(plan, ManagerConfig::from_env())
    }

    /// Launches background workers for a resolved [`LivePeerPlan`] with custom [`ManagerConfig`].
    #[must_use]
    pub fn start_plan_with_config(plan: &LivePeerPlan, config: ManagerConfig) -> Self {
        Self::start_with_origins(plan.specs.clone(), plan.origins.clone(), config)
    }

    fn start_with_origins(
        specs: Vec<PeerSpec>,
        origins: Vec<PeerOrigin>,
        config: ManagerConfig,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let signals = Arc::new(SupervisorSignals::default());
        let mut manager = Self {
            signals,
            config,
            tx,
            rx,
            next_slot_id: 1,
            workers: Vec::with_capacity(specs.len()),
            retired: Vec::new(),
            peer_endpoints: Vec::with_capacity(specs.len()),
        };
        manager.reconcile_peers_with_origins(specs, origins);
        manager
    }

    fn spawn_worker(
        &mut self,
        host_idx: usize,
        spec: PeerSpec,
        origin: PeerOrigin,
        prev_attempts: u32,
    ) -> WorkerEntry {
        let slot_id = self.next_slot_id;
        self.next_slot_id = self.next_slot_id.saturating_add(1);
        let stop = Arc::new(AtomicBool::new(false));
        let recovered = Arc::new(AtomicBool::new(false));
        let session_info = Arc::new(Mutex::new(None));
        let children: ChildRegistry = Arc::default();
        let failure_tx = WorkerTx {
            slot_id,
            tx: self.tx.clone(),
        };
        let rt = WorkerRuntime {
            tx: WorkerTx {
                slot_id,
                tx: self.tx.clone(),
            },
            stop: Arc::clone(&stop),
            recovered: Arc::clone(&recovered),
            session_info: Arc::clone(&session_info),
            signals: Arc::clone(&self.signals),
            children: Arc::clone(&children),
            config: self.config,
        };
        let worker_spec = spec.clone();
        let spawned_at = Instant::now();
        let (handle, spawn_attempts, next_retry_at) = match thread::Builder::new()
            .name(format!("baro-peer-{slot_id}"))
            .spawn(move || {
                run_peer_worker(host_idx, worker_spec, &rt);
            }) {
            Ok(handle) => (Some(handle), prev_attempts, None),
            Err(err) => {
                emit_worker_spawn_failure(&failure_tx, host_idx, &err);
                let attempts = prev_attempts.saturating_add(1);
                (
                    None,
                    attempts,
                    Some(Instant::now() + worker_retry_backoff(attempts)),
                )
            }
        };
        WorkerEntry {
            slot_id,
            spec,
            origin,
            stop,
            recovered,
            session_info,
            children,
            handle,
            spawned_at,
            spawn_attempts,
            next_retry_at,
        }
    }

    fn prune_retired(&mut self) {
        let mut remaining = Vec::with_capacity(self.retired.len());
        for worker in self.retired.drain(..) {
            if worker.handle.is_finished() {
                let _ = worker.handle.join();
            } else {
                remaining.push(worker);
            }
        }
        self.retired = remaining;
    }

    /// Dynamically reconciles running peer workers against `next_specs` without disconnecting
    /// unchanged peers or blocking the UI thread on stopped workers.
    pub fn reconcile_peers(&mut self, next_specs: Vec<PeerSpec>) {
        let origins = next_specs.iter().map(default_origin_for_spec).collect();
        self.reconcile_peers_with_origins(next_specs, origins);
    }

    /// Dynamically reconciles running peer workers against `next_specs` and `next_origins`.
    ///
    /// A running worker is reused strictly when both its stable [`PeerOrigin`] and connection
    /// endpoints match, keeping worker backfill/provenance lifecycle aligned with UI slot reuse.
    pub fn reconcile_peers_with_origins(
        &mut self,
        next_specs: Vec<PeerSpec>,
        next_origins: Vec<PeerOrigin>,
    ) {
        self.prune_retired();
        let now = Instant::now();
        let old_workers: Vec<Option<(WorkerEntry, WorkerLifecycle)>> = self
            .workers
            .drain(..)
            .map(|mut w| {
                let state = w.snapshot_lifecycle(now);
                Some((w, state))
            })
            .collect();
        self.reconcile_peers_with_snapshots(next_specs, next_origins, old_workers);
    }

    fn reconcile_peers_with_snapshots(
        &mut self,
        next_specs: Vec<PeerSpec>,
        next_origins: Vec<PeerOrigin>,
        mut old_workers: Vec<Option<(WorkerEntry, WorkerLifecycle)>>,
    ) {
        let mut next_workers = Vec::with_capacity(next_specs.len());
        let mut next_endpoints = Vec::with_capacity(next_specs.len());

        for (host_idx, (spec, origin)) in next_specs.into_iter().zip(next_origins).enumerate() {
            next_endpoints.push(endpoints_for_spec(&spec));
            if let Some((mut slot, _)) = old_workers
                .iter_mut()
                .find(|entry| {
                    entry.as_ref().is_some_and(|(w, state)| {
                        matches!(state, WorkerLifecycle::Alive | WorkerLifecycle::InBackoff)
                            && w.origin == origin
                            && spec_matches_connection(&w.spec, &spec)
                    })
                })
                .and_then(Option::take)
            {
                slot.spec = spec;
                next_workers.push(slot);
            } else {
                let prev_attempts = old_workers
                    .iter_mut()
                    .find(|entry| {
                        entry.as_ref().is_some_and(|(w, state)| {
                            *state == WorkerLifecycle::ReadyToRespawn
                                && w.origin == origin
                                && spec_matches_connection(&w.spec, &spec)
                        })
                    })
                    .and_then(Option::take)
                    .map_or(0, |(w, _)| w.spawn_attempts);
                next_workers.push(self.spawn_worker(host_idx, spec, origin, prev_attempts));
            }
        }

        for (worker, _) in old_workers.into_iter().flatten() {
            worker.stop.store(true, Ordering::Release);
            kill_registry_children(&worker.children);
            if let Some(handle) = worker.handle {
                if handle.is_finished() {
                    let _ = handle.join();
                } else {
                    self.retired.push(RetiredWorker {
                        stop: worker.stop,
                        children: worker.children,
                        handle,
                    });
                }
            }
        }

        self.workers = next_workers;
        self.peer_endpoints = next_endpoints;
    }

    /// Reconciles running workers against an updated [`HostRegistry`] using `session`.
    ///
    /// Returns `Ok(Some(plan))` when the live peer list, peer origins, or endpoints changed or
    /// when a failed/finished worker needs respawning; returns `Ok(None)` when running workers
    /// already match `registry` (including workers waiting on retry backoff deadlines).
    ///
    /// # Errors
    /// Returns an error if rebuilding the live peer plan fails.
    pub fn reconcile_registry(
        &mut self,
        session: &LiveSessionConfig,
        registry: &HostRegistry,
    ) -> Result<Option<LivePeerPlan>, String> {
        let plan = session.rebuild_plan_for_reload(registry)?;
        let now = Instant::now();
        let states: Vec<WorkerLifecycle> = self
            .workers
            .iter_mut()
            .map(|worker| worker.snapshot_lifecycle(now))
            .collect();
        let unchanged = self.workers.len() == plan.specs.len()
            && self
                .workers
                .iter()
                .zip(&states)
                .zip(plan.specs.iter().zip(&plan.origins))
                .all(|((worker, &state), (spec, origin))| {
                    matches!(state, WorkerLifecycle::Alive | WorkerLifecycle::InBackoff)
                        && &worker.spec == spec
                        && &worker.origin == origin
                });
        if unchanged {
            return Ok(None);
        }
        self.prune_retired();
        let old_workers: Vec<Option<(WorkerEntry, WorkerLifecycle)>> =
            self.workers.drain(..).zip(states).map(Some).collect();
        self.reconcile_peers_with_snapshots(plan.specs.clone(), plan.origins.clone(), old_workers);
        Ok(Some(plan))
    }

    /// Retries any missing or finished worker threads whose bounded backoff deadline has elapsed,
    /// without touching healthy workers or requiring an external `hosts.json` change.
    ///
    /// Prematurely exited workers that never demonstrated recovery (successful connect/frame or
    /// sustained uptime) enter bounded exponential backoff before respawning so a crash-looping
    /// worker cannot tight-loop thread creation.
    pub fn retry_dead_workers(&mut self) -> bool {
        self.prune_retired();
        let now = Instant::now();
        let mut due: Vec<usize> = Vec::new();
        for (idx, worker) in self.workers.iter_mut().enumerate() {
            if worker.snapshot_lifecycle(now) == WorkerLifecycle::ReadyToRespawn {
                due.push(idx);
            }
        }
        if due.is_empty() {
            return false;
        }
        for idx in due {
            let Some(old) = self.workers.get_mut(idx) else {
                continue;
            };
            let spec = old.spec.clone();
            let origin = old.origin.clone();
            let prev_attempts = old.spawn_attempts;
            old.stop.store(true, Ordering::Release);
            kill_registry_children(&old.children);
            let replacement = self.spawn_worker(idx, spec, origin, prev_attempts);
            if let Some(slot) = self.workers.get_mut(idx) {
                *slot = replacement;
            }
        }
        true
    }

    /// Configured endpoints for the peer slot at `host_idx` (empty for local or demo slots).
    #[must_use]
    pub fn peer_endpoints(&self, host_idx: usize) -> &[Endpoint] {
        self.peer_endpoints.get(host_idx).map_or(&[], Vec::as_slice)
    }

    /// Latest daemon instance identity and persistence mode reported by the peer at `host_idx`.
    #[must_use]
    pub fn peer_session_info(&self, host_idx: usize) -> Option<PeerSessionInfo> {
        let entry = self.workers.get(host_idx)?;
        *match entry.session_info.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Notifies all peer supervisors that the local host is entering sleep/suspend (`#24`),
    /// disconnecting cleanly to avoid reconnect storms on sleeping laptops.
    pub fn notify_system_suspend(&self) {
        self.signals.suspended.store(true, Ordering::Release);
    }

    /// Notifies all peer supervisors that the local host woke from sleep (`#24`),
    /// forwarding `network.change` to any running `baro-net-pair` helper and triggering
    /// probe-before-reconnect (last working route first).
    pub fn notify_system_wake(&self) {
        self.signals.suspended.store(false, Ordering::Release);
        let _ = self.signals.network_epoch.fetch_add(1, Ordering::AcqRel);
        crate::pairing::PairHelperClient::from_env().notify_network_change();
    }

    /// Notifies peer supervisors whether a local viewer/consumer is actively attached (`#24`).
    /// When `active == false` and `always_on == false`, workers disconnect cleanly and stay idle
    /// with zero outbound network until a viewer attaches again.
    pub fn set_consumer_active(&self, active: bool) {
        self.signals
            .consumer_active
            .store(active, Ordering::Release);
        if active {
            let _ = self.signals.network_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Notifies all peer supervisors of an OS network interface change so suboptimal routes
    /// can probe and make-before-break upgrade cleanly.
    pub fn notify_network_change(&self) {
        let _ = self.signals.network_epoch.fetch_add(1, Ordering::AcqRel);
        crate::pairing::PairHelperClient::from_env().notify_network_change();
    }

    /// Drains all currently queued updates without blocking the UI thread.
    ///
    /// Updates from stopped or removed workers are discarded automatically, and updates from
    /// reordered workers are remapped to their current slot index.
    #[must_use]
    pub fn drain_updates(&self) -> Vec<PeerUpdate> {
        let mut out = Vec::new();
        while let Ok((slot_id, upd)) = self.rx.try_recv() {
            if let Some(host_idx) = self.workers.iter().position(|w| w.slot_id == slot_id) {
                out.push(remap_update_host_idx(upd, host_idx));
            }
        }
        out
    }
}

impl MultiHostManager {
    /// Signals all active and retired peer workers to stop and kills helper children without
    /// waiting for either to exit. Reaping happens in `Drop`.
    pub fn signal_shutdown(&self) {
        for worker in &self.workers {
            worker.stop.store(true, Ordering::Release);
        }
        for worker in &self.retired {
            worker.stop.store(true, Ordering::Release);
        }
        for worker in &self.workers {
            signal_kill_registry_children(&worker.children);
        }
        for worker in &self.retired {
            signal_kill_registry_children(&worker.children);
        }
    }

    /// Signals shutdown and drops worker join handles without joining threads or reaping children.
    pub fn detach_without_joining(mut self) {
        self.signal_shutdown();
        // Emptying both lists leaves `Drop` nothing to wait on.
        self.workers.clear();
        self.retired.clear();
    }
}

impl Drop for MultiHostManager {
    fn drop(&mut self) {
        self.signal_shutdown();
        for worker in &self.workers {
            kill_registry_children(&worker.children);
        }
        for worker in &self.retired {
            kill_registry_children(&worker.children);
        }
        for mut worker in self.workers.drain(..) {
            if let Some(handle) = worker.handle.take() {
                let _ = handle.join();
            }
        }
        for worker in self.retired.drain(..) {
            let _ = worker.handle.join();
        }
    }
}

fn run_peer_worker(host_idx: usize, spec: PeerSpec, rt: &WorkerRuntime) {
    match spec {
        PeerSpec::DemoSimulated {
            label,
            seed,
            scenario,
            preseed_count,
            tick_ms,
            status,
        } => {
            let ctx = DemoContext {
                host_idx,
                label: &label,
                seed,
                scenario,
                preseed_count,
                tick_ms,
                status: &status,
            };
            run_demo_worker(&ctx, &rt.tx, &rt.stop, &rt.recovered);
        }
        PeerSpec::Remote {
            label: _,
            endpoints,
        } => {
            run_remote_worker(host_idx, &endpoints, rt, None);
        }
        PeerSpec::LocalDaemonOrFallback {
            label: _,
            socket_path,
            tcp_fallback,
            autostart,
            tick_ms,
        } => {
            let mut endpoints = if cfg!(unix) {
                vec![Endpoint::Unix(socket_path.clone())]
            } else {
                Vec::new()
            };
            if let Some(tcp_ep) = tcp_fallback.and_then(|raw| Endpoint::parse(&raw).ok()) {
                endpoints.push(tcp_ep);
            }
            let fallback = match ensure_local_daemon(&socket_path, autostart) {
                Err(err) if autostart => PeerStatus::LocalFallback {
                    reason: if err.kind() == ErrorKind::InvalidData {
                        String::from("invalid daemon.json")
                    } else {
                        String::from("daemon unavailable")
                    },
                },
                _ => PeerStatus::Local,
            };
            run_remote_worker(host_idx, &endpoints, rt, Some((tick_ms, &fallback)));
        }
    }
}

struct DemoContext<'a> {
    host_idx: usize,
    label: &'a HostId,
    seed: u64,
    scenario: SimScenario,
    preseed_count: usize,
    tick_ms: u64,
    status: &'a PeerStatus,
}

fn run_demo_worker(
    ctx: &DemoContext<'_>,
    tx: &WorkerTx,
    shutdown: &AtomicBool,
    recovered: &AtomicBool,
) {
    let mut sim = SimCollector::with_scenario(ctx.seed, ctx.scenario);
    let mut preseed = sim.preseed_history(ctx.preseed_count.max(1));
    for frame in &mut preseed {
        frame.host.id = ctx.label.clone();
    }
    if tx
        .send(PeerUpdate::Provenance {
            host_idx: ctx.host_idx,
            source_kind: ReplaySourceKind::DemoSimulation,
            history_capacity: None,
            tick_ms: Some(ctx.tick_ms.max(100)),
        })
        .is_err()
    {
        return;
    }
    if tx
        .send(PeerUpdate::Backfill {
            host_idx: ctx.host_idx,
            frames: preseed,
            status: ctx.status.clone(),
        })
        .is_err()
    {
        return;
    }
    recovered.store(true, Ordering::Release);

    let sleep_dur = Duration::from_millis(ctx.tick_ms.max(100));
    while !shutdown.load(Ordering::Acquire) {
        sleep_with_stop(sleep_dur, shutdown);
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if let Ok(mut snap) = sim.collect() {
            snap.host.id = ctx.label.clone();
            if tx
                .send(PeerUpdate::Tick {
                    host_idx: ctx.host_idx,
                    snapshot: Box::new(snap),
                    status: ctx.status.clone(),
                })
                .is_err()
            {
                break;
            }
        }
    }
}

fn collect_until_retry(
    ctx: &StreamCtx<'_>,
    collector: &mut Option<NativeCollector>,
    last_seen_ts: &mut Option<u64>,
    tick_ms: u64,
    status: &PeerStatus,
    backoff_ms: u64,
) {
    let effective_tick_ms = tick_ms.max(100);
    let mut first = collector.is_none();
    if first {
        if ctx
            .tx
            .send(PeerUpdate::Provenance {
                host_idx: ctx.host_idx,
                source_kind: ReplaySourceKind::LocalCollector,
                history_capacity: None,
                tick_ms: Some(effective_tick_ms),
            })
            .is_err()
        {
            return;
        }
        let native = collector.insert(NativeCollector::new());
        // Discard the priming sample before publishing so live local sessions never retain a 0% delta frame.
        if native.needs_priming() {
            let _ = native.collect();
            sleep_with_stop(Duration::from_millis(150), ctx.shutdown);
            if ctx.shutdown.load(Ordering::Acquire) {
                return;
            }
            first = false;
        }
    }
    let native = collector.get_or_insert_with(NativeCollector::new);
    let start = Instant::now();
    while !ctx.shutdown.load(Ordering::Acquire)
        && start.elapsed() < Duration::from_millis(backoff_ms)
    {
        let (update, collected_ok) = match native.collect() {
            Ok(snapshot) => {
                // The daemon may still be behind these samples. Subscribe live without replaying older history.
                *last_seen_ts = Some(u64::MAX);
                (
                    PeerUpdate::Tick {
                        host_idx: ctx.host_idx,
                        snapshot: Box::new(snapshot),
                        status: status.clone(),
                    },
                    true,
                )
            }
            Err(err) => (
                PeerUpdate::Status {
                    host_idx: ctx.host_idx,
                    status: PeerStatus::Reconnecting {
                        last_error: Some(err.to_string()),
                    },
                },
                false,
            ),
        };
        if ctx.tx.send(update).is_err() {
            return;
        }
        if collected_ok {
            ctx.recovered.store(true, Ordering::Release);
        }
        // A short first interval gives CPU, disk and network counters a second sample.
        let wait = if first { 150 } else { effective_tick_ms };
        first = false;
        sleep_with_stop(Duration::from_millis(wait), ctx.shutdown);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubscribeMode {
    SessionCompressed,
    Session,
    Legacy,
}

impl SubscribeMode {
    const fn next_fallback(self) -> Option<Self> {
        match self {
            Self::SessionCompressed => Some(Self::Session),
            Self::Session => Some(Self::Legacy),
            Self::Legacy => None,
        }
    }
}

enum StreamOutcome {
    ChannelClosed,
    Suspended,
    SubscribeFallback {
        next_mode: SubscribeMode,
        confirmed: bool,
    },
    Upgraded {
        endpoint_idx: usize,
        stream: BarodStream,
        transport: String,
    },
    HandshakeFailed(CollectError),
    Disconnected(CollectError),
}

struct StreamCtx<'a> {
    host_idx: usize,
    tx: &'a WorkerTx,
    shutdown_arc: &'a Arc<AtomicBool>,
    shutdown: &'a AtomicBool,
    recovered: &'a AtomicBool,
    session_info: &'a Mutex<Option<PeerSessionInfo>>,
    signals: &'a SupervisorSignals,
    children: &'a ChildRegistry,
    endpoints: &'a [Endpoint],
    is_local: bool,
    handshake_timeout: Duration,
    stream_read_timeout: Duration,
    upgrade_probe_interval: Duration,
    latest_only: bool,
}

const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(10);
const MAX_UPGRADE_BACKOFF_MULT: u32 = 8;

/// Cross-platform OS sleep/wake detector comparing wall-clock vs monotonic elapsed duration.
struct WallClockWatch {
    last_mono: Instant,
    last_wall: SystemTime,
}

impl WallClockWatch {
    fn now() -> Self {
        Self {
            last_mono: Instant::now(),
            last_wall: SystemTime::now(),
        }
    }

    /// Returns `true` if wall-clock jumped ahead of monotonic time by at least [`SLEEP_JUMP_THRESHOLD`],
    /// indicating an OS sleep/suspend-wake transition.
    fn detect_sleep_wake(&mut self) -> bool {
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();
        let mono_elapsed = now_mono.saturating_duration_since(self.last_mono);
        let wall_elapsed = now_wall
            .duration_since(self.last_wall)
            .unwrap_or(Duration::ZERO);
        self.last_mono = now_mono;
        self.last_wall = now_wall;
        wall_elapsed.saturating_sub(mono_elapsed) >= SLEEP_JUMP_THRESHOLD
    }
}

enum UpgradeProbeResult {
    Ready {
        endpoint_idx: usize,
        route: RouteKind,
        stream: BarodStream,
        transport: String,
    },
    Failed {
        routes: Vec<RouteKind>,
    },
}

struct UpgradeProbeSlot {
    in_flight: Option<mpsc::Receiver<UpgradeProbeResult>>,
    backoff_mult: u32,
    next_allowed_probe: Instant,
}

impl UpgradeProbeSlot {
    fn new() -> Self {
        Self {
            in_flight: None,
            backoff_mult: 1,
            next_allowed_probe: Instant::now(),
        }
    }

    fn reset_backoff(&mut self) {
        self.backoff_mult = 1;
        self.next_allowed_probe = Instant::now();
    }

    fn poll_ready(
        &mut self,
        supervisor: &mut ConnectionSupervisorState,
        base_interval: Duration,
    ) -> Option<StreamOutcome> {
        let rx = self.in_flight.as_ref()?;
        match rx.try_recv() {
            Ok(UpgradeProbeResult::Ready {
                endpoint_idx,
                route,
                stream,
                transport,
            }) => {
                self.in_flight = None;
                self.reset_backoff();
                let _ = supervisor.step(SupervisorEvent::ProbeResult {
                    route,
                    reachable: true,
                });
                let _ = supervisor.step(SupervisorEvent::StandbyReady { route });
                Some(StreamOutcome::Upgraded {
                    endpoint_idx,
                    stream,
                    transport,
                })
            }
            Ok(UpgradeProbeResult::Failed { routes }) => {
                self.in_flight = None;
                for route in routes {
                    let _ = supervisor.step(SupervisorEvent::ProbeResult {
                        route,
                        reachable: false,
                    });
                    let _ = supervisor.step(SupervisorEvent::StandbyFailed { route });
                }
                self.backoff_mult = self
                    .backoff_mult
                    .saturating_mul(2)
                    .min(MAX_UPGRADE_BACKOFF_MULT);
                self.next_allowed_probe =
                    Instant::now() + base_interval.saturating_mul(self.backoff_mult);
                None
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.in_flight = None;
                None
            }
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }

    fn maybe_spawn(
        &mut self,
        ctx: &StreamCtx<'_>,
        current_idx: usize,
        active_route: RouteKind,
        actions: &[SupervisorAction],
    ) {
        if self.in_flight.is_some() || Instant::now() < self.next_allowed_probe {
            return;
        }
        let Some(probe_routes) = actions.iter().find_map(|action| match action {
            SupervisorAction::ProbeRoutes(routes) => Some(routes.as_slice()),
            _ => None,
        }) else {
            return;
        };
        let mut candidates: Vec<(usize, RouteKind, Endpoint)> = Vec::new();
        for &candidate_route in probe_routes {
            if !candidate_route.is_better_than(active_route) {
                continue;
            }
            for (idx, ep) in ctx.endpoints.iter().enumerate() {
                if idx != current_idx && RouteKind::from_endpoint(ep) == candidate_route {
                    candidates.push((idx, candidate_route, ep.clone()));
                }
            }
        }
        if candidates.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::clone(ctx.shutdown_arc);
        let children = Arc::clone(ctx.children);
        let probe_timeout = ctx.handshake_timeout.min(Duration::from_secs(3));
        if thread::Builder::new()
            .name(format!("baro-probe-{}", ctx.host_idx))
            .spawn(move || {
                let mut failed_routes = Vec::new();
                for (idx, route, ep) in candidates {
                    if shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    let conn = match &ep {
                        Endpoint::Tcp { host, port } => {
                            connect_tcp_with_deadline(host, *port, Instant::now() + probe_timeout)
                        }
                        _ => connect_single(&ep, Some(&children), Some(&shutdown)),
                    };
                    let Ok((mut standby, transport)) = conn else {
                        failed_routes.push(route);
                        continue;
                    };
                    let _ = standby.set_read_timeout(Some(probe_timeout));
                    let _ = standby.set_write_timeout(Some(probe_timeout));
                    let ok = write_frame(&mut standby, &ClientRequest::Ping { nonce: 0x5041_4952 })
                        .is_ok()
                        && matches!(
                            read_frame_bounded::<_, ServerMessage>(
                                &mut standby,
                                probe_timeout,
                                Some(&shutdown),
                            ),
                            Ok(Some(ServerMessage::Pong {
                                nonce: 0x5041_4952,
                                ..
                            }))
                        );
                    if ok {
                        let _ = tx.send(UpgradeProbeResult::Ready {
                            endpoint_idx: idx,
                            route,
                            stream: standby,
                            transport,
                        });
                        return;
                    }
                    failed_routes.push(route);
                }
                let _ = tx.send(UpgradeProbeResult::Failed {
                    routes: failed_routes,
                });
            })
            .is_ok()
        {
            self.in_flight = Some(rx);
        }
    }
}

fn supervisor_now_ms(origin: Instant) -> u64 {
    origin.elapsed().as_millis() as u64
}

fn ordered_endpoint_indices(endpoints: &[Endpoint], last_working_idx: Option<usize>) -> Vec<usize> {
    let mut order = Vec::with_capacity(endpoints.len());
    if let Some(idx) = last_working_idx
        && idx < endpoints.len()
    {
        order.push(idx);
    }
    for idx in 0..endpoints.len() {
        if !order.contains(&idx) {
            order.push(idx);
        }
    }
    order
}

fn emit_supervisor_gaps(host_idx: usize, tx: &WorkerTx, actions: Vec<SupervisorAction>) -> bool {
    for action in actions {
        if let SupervisorAction::RecordGap(gap) = action
            && tx.send(PeerUpdate::StaleGap { host_idx, gap }).is_err()
        {
            return false;
        }
    }
    true
}

#[derive(Default)]
struct SessionContinuityState {
    last_seen_ts: Option<u64>,
    last_instance_id: Option<u64>,
    pending_explicit_gap_from: Option<u64>,
    pending_suspend_wake_gap: bool,
}

impl SessionContinuityState {
    const fn mark_suspend_wake(&mut self) {
        if self.last_seen_ts.is_some() {
            self.pending_suspend_wake_gap = true;
        }
    }
}

struct WorkerLoopState {
    origin: Instant,
    clock_watch: WallClockWatch,
    supervisor_config: SupervisorConfig,
    supervisor: ConnectionSupervisorState,
    continuity: SessionContinuityState,
    confirmed_subscribe_modes: HashMap<usize, (SubscribeMode, Instant)>,
    backoff_ms: u64,
    ever_connected: bool,
    collector: Option<NativeCollector>,
    last_working_idx: Option<usize>,
    promoted_stream: Option<(usize, BarodStream, String)>,
    observed_epoch: u64,
}

struct StreamAttempt<'a> {
    idx: usize,
    ep: &'a Endpoint,
    stream: BarodStream,
    transport: &'a str,
    t0: Instant,
    force_mode_once: Option<SubscribeMode>,
}

impl WorkerLoopState {
    fn new(endpoints: &[Endpoint], signals: &SupervisorSignals, config: ManagerConfig) -> Self {
        let candidate_routes = endpoints.iter().map(RouteKind::from_endpoint).collect();
        let supervisor_config = SupervisorConfig {
            always_on: config.always_on,
            candidate_routes,
            upgrade_probe_interval_ms: config.upgrade_probe_interval.as_millis() as u64,
            stale_threshold_ms: 5_000,
            gap_threshold_ms: config.gap_threshold_ms,
        };
        let mut supervisor = ConnectionSupervisorState::new(supervisor_config.clone());
        let _ = supervisor.step(SupervisorEvent::ConsumerAttached);
        Self {
            origin: Instant::now(),
            clock_watch: WallClockWatch::now(),
            supervisor_config,
            supervisor,
            continuity: SessionContinuityState::default(),
            confirmed_subscribe_modes: HashMap::new(),
            backoff_ms: 500,
            ever_connected: false,
            collector: None,
            last_working_idx: None,
            promoted_stream: None,
            observed_epoch: signals.network_epoch(),
        }
    }

    fn subscribe_mode_for(&mut self, idx: usize) -> SubscribeMode {
        if let Some(&(mode, marked_at)) = self.confirmed_subscribe_modes.get(&idx) {
            if marked_at.elapsed() < LEGACY_SUBSCRIBE_RECHECK_INTERVAL {
                return mode;
            }
            let _ = self.confirmed_subscribe_modes.remove(&idx);
        }
        SubscribeMode::SessionCompressed
    }

    fn wait_while_detached(&mut self, ctx: &StreamCtx<'_>) -> bool {
        let _ = self.supervisor.step(SupervisorEvent::ConsumerDetached);
        while !ctx.signals.is_consumer_active() && !ctx.shutdown.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(25));
        }
        if ctx.shutdown.load(Ordering::Acquire) {
            return false;
        }
        self.observed_epoch = ctx.signals.network_epoch();
        let _ = self.supervisor.step(SupervisorEvent::ConsumerAttached);
        self.backoff_ms = 500;
        true
    }

    fn wait_through_suspend(&mut self, ctx: &StreamCtx<'_>) -> bool {
        self.continuity.mark_suspend_wake();
        let _ = self.supervisor.step(SupervisorEvent::SystemSuspend {
            now_ms: supervisor_now_ms(self.origin),
        });
        if ctx
            .tx
            .send(PeerUpdate::Status {
                host_idx: ctx.host_idx,
                status: PeerStatus::Reconnecting {
                    last_error: Some(String::from("system suspended")),
                },
            })
            .is_err()
        {
            return false;
        }
        while ctx.signals.is_suspended() && !ctx.shutdown.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(25));
        }
        if ctx.shutdown.load(Ordering::Acquire) {
            return false;
        }
        self.observed_epoch = ctx.signals.network_epoch();
        let _ = self.supervisor.step(SupervisorEvent::SystemWake {
            now_ms: supervisor_now_ms(self.origin),
        });
        self.backoff_ms = 500;
        true
    }

    fn run_stream_attempt(
        &mut self,
        ctx: &StreamCtx<'_>,
        attempt: StreamAttempt<'_>,
    ) -> AttemptControl {
        let StreamAttempt {
            idx,
            ep,
            mut stream,
            transport,
            t0,
            force_mode_once,
        } = attempt;
        let route = RouteKind::from_endpoint(ep);
        if let Err(err) = stream.set_read_timeout(Some(ctx.stream_read_timeout)) {
            return AttemptControl::TryNext(format!("{}: {err}", ep.transport_name()));
        }
        if let Err(err) = stream.set_write_timeout(Some(RPC_TIMEOUT)) {
            return AttemptControl::TryNext(format!("{}: {err}", ep.transport_name()));
        }
        let subscribe_mode = force_mode_once.unwrap_or_else(|| self.subscribe_mode_for(idx));
        let outcome = stream_endpoint(
            ctx,
            idx,
            route,
            subscribe_mode,
            &mut stream,
            transport,
            t0,
            self.origin,
            &mut self.clock_watch,
            &self.supervisor_config,
            &mut self.supervisor,
            &mut self.continuity,
            &mut self.backoff_ms,
            &mut self.collector,
            &mut self.observed_epoch,
        );
        // Remember uncompressed Session once a peer answers Hello after rejecting only the
        // compressed request, avoiding a wasted first dial on every reconnect. Leave Legacy
        // uncached on transient pre-Hello EOF so future reconnects still renegotiate SessionMeta.
        if subscribe_mode == SubscribeMode::Session
            && force_mode_once == Some(SubscribeMode::Session)
            && matches!(
                outcome,
                StreamOutcome::Suspended | StreamOutcome::Disconnected(_)
            )
        {
            let _ = self
                .confirmed_subscribe_modes
                .insert(idx, (SubscribeMode::Session, Instant::now()));
        }
        match outcome {
            StreamOutcome::ChannelClosed => AttemptControl::ExitWorker,
            StreamOutcome::Suspended => {
                self.last_working_idx = Some(idx);
                AttemptControl::RestartCycle
            }
            StreamOutcome::SubscribeFallback {
                next_mode,
                confirmed,
            } => {
                if confirmed {
                    let _ = self
                        .confirmed_subscribe_modes
                        .insert(idx, (next_mode, Instant::now()));
                }
                AttemptControl::RetrySubscribeSameEndpoint {
                    next_mode,
                    confirmed,
                }
            }
            StreamOutcome::Upgraded {
                endpoint_idx,
                stream: next_stream,
                transport: next_transport,
            } => {
                self.last_working_idx = Some(endpoint_idx);
                self.promoted_stream = Some((endpoint_idx, next_stream, next_transport));
                AttemptControl::RestartCycle
            }
            StreamOutcome::HandshakeFailed(err) => AttemptControl::TryNext(format!(
                "{}: {}",
                ep.transport_name(),
                collect_error_detail(&err)
            )),
            StreamOutcome::Disconnected(err) => {
                self.ever_connected = self.collector.is_none();
                self.last_working_idx = Some(idx);
                let _ = self.supervisor.step(SupervisorEvent::ConnectionLost {
                    now_ms: supervisor_now_ms(self.origin),
                    reason: collect_error_detail(&err).to_owned(),
                });
                AttemptControl::Backoff(format_transport_error(ep.transport_name(), &err))
            }
        }
    }
}

enum AttemptControl {
    ExitWorker,
    RestartCycle,
    RetrySubscribeSameEndpoint {
        next_mode: SubscribeMode,
        confirmed: bool,
    },
    TryNext(String),
    Backoff(String),
}

fn run_remote_worker(
    host_idx: usize,
    endpoints: &[Endpoint],
    rt: &WorkerRuntime,
    local_fallback: Option<(u64, &PeerStatus)>,
) {
    let shutdown = &rt.stop;
    let signals = rt.signals.as_ref();
    let config = rt.config;
    let mut state = WorkerLoopState::new(endpoints, signals, config);
    let handshake_timeout = config.handshake_timeout.max(Duration::from_millis(50));
    let stream_read_timeout = config
        .stream_read_timeout
        .min(STREAM_READ_TIMEOUT)
        .min(handshake_timeout)
        .max(Duration::from_millis(10));
    let ctx = StreamCtx {
        host_idx,
        tx: &rt.tx,
        shutdown_arc: shutdown,
        shutdown: shutdown.as_ref(),
        recovered: rt.recovered.as_ref(),
        session_info: rt.session_info.as_ref(),
        signals,
        children: &rt.children,
        endpoints,
        is_local: local_fallback.is_some(),
        handshake_timeout,
        stream_read_timeout,
        upgrade_probe_interval: config.upgrade_probe_interval,
        latest_only: config.latest_only,
    };

    while !shutdown.load(Ordering::Acquire) {
        if state.clock_watch.detect_sleep_wake() {
            state.continuity.mark_suspend_wake();
            let now_ms = supervisor_now_ms(state.origin);
            let _ = state
                .supervisor
                .step(SupervisorEvent::SystemSuspend { now_ms });
            let _ = state
                .supervisor
                .step(SupervisorEvent::SystemWake { now_ms });
            crate::pairing::PairHelperClient::from_env().notify_network_change();
            state.backoff_ms = 250;
        }
        if !signals.is_consumer_active() && !state.supervisor.always_on() {
            if !state.wait_while_detached(&ctx) {
                return;
            }
            continue;
        }
        if signals.is_suspended() {
            if !state.wait_through_suspend(&ctx) {
                return;
            }
            continue;
        }
        let Some(last_err) = run_worker_cycle(&ctx, &mut state) else {
            continue;
        };
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        if !state.ever_connected
            && let Some((tick_ms, status)) = local_fallback
        {
            collect_until_retry(
                &ctx,
                &mut state.collector,
                &mut state.continuity.last_seen_ts,
                tick_ms,
                status,
                state.backoff_ms,
            );
        } else if !wait_worker_backoff(&ctx, &mut state, last_err) {
            return;
        }
        state.backoff_ms = (state.backoff_ms * 2).min(5_000);
    }
}

fn run_worker_cycle(ctx: &StreamCtx<'_>, state: &mut WorkerLoopState) -> Option<String> {
    let mut last_err = String::from("no endpoints configured");
    let mut try_indices = ordered_endpoint_indices(ctx.endpoints, state.last_working_idx);
    let mut promoted_retry_mode: Option<(usize, SubscribeMode)> = None;

    if let Some((promoted_idx, stream, transport)) = state.promoted_stream.take() {
        try_indices.retain(|&i| i != promoted_idx);
        if let Some(ep) = ctx.endpoints.get(promoted_idx) {
            match state.run_stream_attempt(
                ctx,
                StreamAttempt {
                    idx: promoted_idx,
                    ep,
                    stream,
                    transport: &transport,
                    t0: Instant::now(),
                    force_mode_once: None,
                },
            ) {
                AttemptControl::ExitWorker | AttemptControl::RestartCycle => return None,
                AttemptControl::RetrySubscribeSameEndpoint {
                    next_mode,
                    confirmed,
                } => {
                    if !confirmed {
                        promoted_retry_mode = Some((promoted_idx, next_mode));
                    }
                    try_indices.insert(0, promoted_idx);
                }
                AttemptControl::TryNext(err) => last_err = err,
                AttemptControl::Backoff(err) => return Some(err),
            }
        }
    }

    for idx in try_indices {
        let Some(ep) = ctx.endpoints.get(idx) else {
            continue;
        };
        let mut force_mode_once = promoted_retry_mode
            .take_if(|(i, _)| *i == idx)
            .map(|(_, mode)| mode);
        loop {
            if ctx.shutdown.load(Ordering::Acquire) || ctx.signals.is_suspended() {
                return None;
            }
            // Consume the single-retry fallback mode BEFORE dialing so a failed connect can never
            // leak a downgraded request onto a later healthy reconnect cycle.
            let attempt_force_mode = force_mode_once.take();
            let t0 = Instant::now();
            let route = RouteKind::from_endpoint(ep);
            let connection = match ep {
                Endpoint::Tcp { host, port } if state.collector.is_some() => {
                    connect_tcp_with_deadline(host, *port, Instant::now() + STREAM_READ_TIMEOUT)
                }
                _ => connect_single(ep, Some(ctx.children), Some(ctx.shutdown)),
            };
            let (stream, transport) = match connection {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = state.supervisor.step(SupervisorEvent::ProbeResult {
                        route,
                        reachable: false,
                    });
                    last_err = format!("{}: {err}", ep.transport_name());
                    break;
                }
            };
            match state.run_stream_attempt(
                ctx,
                StreamAttempt {
                    idx,
                    ep,
                    stream,
                    transport: &transport,
                    t0,
                    force_mode_once: attempt_force_mode,
                },
            ) {
                AttemptControl::ExitWorker | AttemptControl::RestartCycle => return None,
                AttemptControl::RetrySubscribeSameEndpoint {
                    next_mode,
                    confirmed,
                } => {
                    if !confirmed {
                        force_mode_once = Some(next_mode);
                    }
                }
                AttemptControl::TryNext(err) => {
                    last_err = err;
                    break;
                }
                AttemptControl::Backoff(err) => return Some(err),
            }
        }
    }
    Some(last_err)
}

fn wait_worker_backoff(ctx: &StreamCtx<'_>, state: &mut WorkerLoopState, last_err: String) -> bool {
    if ctx
        .tx
        .send(PeerUpdate::Status {
            host_idx: ctx.host_idx,
            status: PeerStatus::Reconnecting {
                last_error: Some(last_err),
            },
        })
        .is_err()
    {
        return false;
    }
    sleep_with_stop_or_wake(
        Duration::from_millis(state.backoff_ms),
        ctx.shutdown,
        ctx.signals,
        state.observed_epoch,
    );
    let current_epoch = ctx.signals.network_epoch();
    if current_epoch != state.observed_epoch {
        state.observed_epoch = current_epoch;
        let _ = state.supervisor.step(SupervisorEvent::NetworkChanged {
            now_ms: supervisor_now_ms(state.origin),
        });
        state.backoff_ms = 250;
    }
    true
}

enum HelloHandshakeError {
    ExplicitUnsupported,
    ClosedBeforeHello,
    Failed(CollectError),
}

fn reset_supervisor_connected(
    supervisor: &mut ConnectionSupervisorState,
    supervisor_config: &SupervisorConfig,
    route: RouteKind,
    tick_ms: u64,
    now_ms: u64,
) {
    *supervisor = ConnectionSupervisorState::new(supervisor_config.clone());
    supervisor.set_sample_interval_ms(tick_ms);
    let _ = supervisor.step(SupervisorEvent::ConsumerAttached);
    let _ = supervisor.step(SupervisorEvent::Connected { route, now_ms });
}

fn subscribe_request_for_mode(
    mode: SubscribeMode,
    continuity: &SessionContinuityState,
) -> ClientRequest {
    match mode {
        SubscribeMode::Legacy => ClientRequest::Subscribe {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: continuity.last_seen_ts,
        },
        SubscribeMode::Session => ClientRequest::SubscribeSession {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: continuity.last_seen_ts,
            expected_instance_id: continuity.last_instance_id,
        },
        SubscribeMode::SessionCompressed => ClientRequest::SubscribeSessionCompressed {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: continuity.last_seen_ts,
            expected_instance_id: continuity.last_instance_id,
        },
    }
}

fn hello_error_to_outcome(mode: SubscribeMode, err: HelloHandshakeError) -> StreamOutcome {
    match err {
        HelloHandshakeError::ExplicitUnsupported | HelloHandshakeError::ClosedBeforeHello => {
            if let Some(next_mode) = mode.next_fallback() {
                StreamOutcome::SubscribeFallback {
                    next_mode,
                    confirmed: matches!(err, HelloHandshakeError::ExplicitUnsupported),
                }
            } else {
                StreamOutcome::HandshakeFailed(CollectError::Io(String::from(
                    "peer closed during hello",
                )))
            }
        }
        HelloHandshakeError::Failed(err) => StreamOutcome::HandshakeFailed(err),
    }
}

// REASON(2026-12-23): Streaming handshake coordinates supervisor transitions, session continuity, backfill, and live handover explicitly.
#[allow(clippy::too_many_arguments)]
fn stream_endpoint(
    ctx: &StreamCtx<'_>,
    endpoint_idx: usize,
    route: RouteKind,
    subscribe_mode: SubscribeMode,
    stream: &mut BarodStream,
    transport: &str,
    connect_started: Instant,
    origin: Instant,
    clock_watch: &mut WallClockWatch,
    supervisor_config: &SupervisorConfig,
    supervisor: &mut ConnectionSupervisorState,
    continuity: &mut SessionContinuityState,
    backoff_ms: &mut u64,
    collector: &mut Option<NativeCollector>,
    observed_epoch: &mut u64,
) -> StreamOutcome {
    let sub_req = subscribe_request_for_mode(subscribe_mode, continuity);
    if let Err(err) = write_frame(stream, &sub_req) {
        return StreamOutcome::HandshakeFailed(protocol_error_to_collect_error(err));
    }

    // Bound retries between fallback samples. A live-only subscription has no history to download.
    let retry_deadline = collector
        .is_some()
        .then(|| Instant::now() + STREAM_READ_TIMEOUT.min(ctx.handshake_timeout));
    let (tick_ms, history_capacity) = match read_hello_with_timeout(
        stream,
        ctx.shutdown,
        retry_deadline,
        ctx.handshake_timeout,
    ) {
        Ok(info) => info,
        Err(err) => return hello_error_to_outcome(subscribe_mode, err),
    };

    supervisor.set_sample_interval_ms(tick_ms);
    let _ = supervisor.step(SupervisorEvent::Connected {
        route,
        now_ms: supervisor_now_ms(origin),
    });

    let rtt_ms = Some(connect_started.elapsed().as_millis() as u32);
    let status = if ctx.is_local {
        PeerStatus::Local
    } else {
        PeerStatus::Connected {
            rtt_ms,
            transport: transport.to_string(),
        }
    };

    let mut decoder = DeltaDecoder::new();
    let read_res = match read_backfill_batch(
        stream,
        ctx.shutdown,
        retry_deadline,
        &mut decoder,
        continuity.last_seen_ts,
        ctx.latest_only,
    ) {
        Ok(result) => result,
        Err(err) => return StreamOutcome::HandshakeFailed(err),
    };

    let Ok(pending_provenance) = emit_backfill_and_provenance(
        ctx,
        origin,
        route,
        supervisor_config,
        supervisor,
        read_res.batch,
        &status,
        collector.is_some(),
        history_capacity,
        tick_ms,
        continuity,
        read_res.session_meta.as_ref(),
    ) else {
        return StreamOutcome::ChannelClosed;
    };
    ctx.recovered.store(true, Ordering::Release);
    *backoff_ms = 500;
    continuity.last_seen_ts = read_res.last_ts;

    stream_live_ticks(
        ctx,
        endpoint_idx,
        route,
        stream,
        &status,
        &mut decoder,
        origin,
        clock_watch,
        supervisor_config,
        supervisor,
        continuity,
        tick_ms,
        collector,
        pending_provenance,
        observed_epoch,
    )
}

struct BackfillReadResult {
    batch: Vec<SystemSnapshot>,
    last_ts: Option<u64>,
    session_meta: Option<DaemonSessionMeta>,
}

fn feed_backfill_samples(
    ctx: &StreamCtx<'_>,
    origin: Instant,
    supervisor: &mut ConnectionSupervisorState,
    samples: &[SystemSnapshot],
) -> Result<(), ()> {
    for snap in samples {
        let actions = supervisor.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: snap.timestamp_ms,
            now_ms: supervisor_now_ms(origin),
            from_backfill: true,
        });
        if !emit_supervisor_gaps(ctx.host_idx, ctx.tx, actions) {
            return Err(());
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct DiscontinuitySample {
    route: RouteKind,
    tick_ms: u64,
    from_ts_ms: u64,
    sample_ts_ms: u64,
    from_backfill: bool,
    suspend_wake: bool,
}

fn emit_explicit_discontinuity_sample(
    ctx: &StreamCtx<'_>,
    origin: Instant,
    supervisor_config: &SupervisorConfig,
    supervisor: &mut ConnectionSupervisorState,
    sample: DiscontinuitySample,
) -> bool {
    let now_ms = supervisor_now_ms(origin);
    let discontinuity_reason = if sample.suspend_wake {
        GapReason::SystemSuspendWake
    } else {
        GapReason::BackfillExpired
    };
    if sample.sample_ts_ms <= sample.from_ts_ms {
        reset_supervisor_connected(
            supervisor,
            supervisor_config,
            sample.route,
            sample.tick_ms,
            now_ms,
        );
        let _ = supervisor.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: sample.sample_ts_ms,
            now_ms,
            from_backfill: sample.from_backfill,
        });
        return ctx
            .tx
            .send(PeerUpdate::StaleGap {
                host_idx: ctx.host_idx,
                gap: StaleGapMarker {
                    from_ts_ms: sample.from_ts_ms,
                    to_ts_ms: sample.sample_ts_ms,
                    reason: discontinuity_reason,
                },
            })
            .is_ok();
    }
    let actions = supervisor.step(SupervisorEvent::SampleReceived {
        sample_ts_ms: sample.sample_ts_ms,
        now_ms,
        from_backfill: sample.from_backfill,
    });
    let mut emitted_gap = false;
    for action in actions {
        if let SupervisorAction::RecordGap(mut gap) = action {
            // Preserve `SystemSuspendWake` when a host suspend/wake caused the unbridged jump;
            // otherwise upgrade generic disconnect gaps to `BackfillExpired` for ring overflow or restart.
            if gap.reason == GapReason::SystemSuspendWake || sample.suspend_wake {
                gap.reason = GapReason::SystemSuspendWake;
            } else {
                gap.reason = GapReason::BackfillExpired;
            }
            if ctx
                .tx
                .send(PeerUpdate::StaleGap {
                    host_idx: ctx.host_idx,
                    gap,
                })
                .is_err()
            {
                return false;
            }
            emitted_gap = true;
        }
    }
    if !emitted_gap {
        return ctx
            .tx
            .send(PeerUpdate::StaleGap {
                host_idx: ctx.host_idx,
                gap: StaleGapMarker {
                    from_ts_ms: sample.from_ts_ms,
                    to_ts_ms: sample.sample_ts_ms,
                    reason: discontinuity_reason,
                },
            })
            .is_ok();
    }
    true
}

// REASON(2026-12-23): Backfill handover passes stream context, session continuity, supervisor state, and provenance metadata explicitly.
#[allow(clippy::too_many_arguments)]
fn emit_backfill_and_provenance(
    ctx: &StreamCtx<'_>,
    origin: Instant,
    route: RouteKind,
    supervisor_config: &SupervisorConfig,
    supervisor: &mut ConnectionSupervisorState,
    batch: Vec<SystemSnapshot>,
    status: &PeerStatus,
    has_local_collector: bool,
    history_capacity: usize,
    tick_ms: u64,
    continuity: &mut SessionContinuityState,
    session_meta: Option<&DaemonSessionMeta>,
) -> Result<Option<(usize, u64)>, ()> {
    let prev_ts = continuity.last_seen_ts.filter(|&ts| ts != u64::MAX);
    let mut explicit_discontinuity = false;

    if let Some(meta) = session_meta {
        let mut slot = match ctx.session_info.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *slot = Some(PeerSessionInfo {
            instance_id: meta.instance_id,
            persistent_daemon: meta.persistent_daemon,
        });
        drop(slot);

        let instance_changed = continuity
            .last_instance_id
            .is_some_and(|prev| prev != meta.instance_id);
        continuity.last_instance_id = Some(meta.instance_id);
        explicit_discontinuity =
            instance_changed || !matches!(meta.backfill_continuity, BackfillContinuity::Contiguous);
    }

    if let Some(from_ts_ms) = prev_ts
        && let Some(first) = batch.first()
        && (explicit_discontinuity || first.timestamp_ms <= from_ts_ms)
    {
        continuity.pending_explicit_gap_from = None;
        let suspend_wake = std::mem::take(&mut continuity.pending_suspend_wake_gap);
        if !emit_explicit_discontinuity_sample(
            ctx,
            origin,
            supervisor_config,
            supervisor,
            DiscontinuitySample {
                route,
                tick_ms,
                from_ts_ms,
                sample_ts_ms: first.timestamp_ms,
                from_backfill: true,
                suspend_wake,
            },
        ) {
            return Err(());
        }
        if let Some(rest) = batch.get(1..) {
            feed_backfill_samples(ctx, origin, supervisor, rest)?;
        }
    } else {
        if batch.is_empty() && explicit_discontinuity {
            continuity.pending_explicit_gap_from = prev_ts;
        } else if !batch.is_empty() {
            continuity.pending_suspend_wake_gap = false;
        }
        feed_backfill_samples(ctx, origin, supervisor, &batch)?;
    }

    let pending_provenance = if has_local_collector && batch.is_empty() {
        // Defer LiveDaemon provenance during fallback handover until the daemon delivers a live tick,
        // so a daemon that disconnects before sampling leaves LocalCollector provenance intact.
        Some((history_capacity, tick_ms))
    } else {
        ctx.tx
            .send(PeerUpdate::Provenance {
                host_idx: ctx.host_idx,
                source_kind: ReplaySourceKind::LiveDaemon,
                history_capacity: Some(history_capacity),
                tick_ms: Some(tick_ms),
            })
            .map_err(|_| ())?;
        None
    };
    ctx.tx
        .send(PeerUpdate::Backfill {
            host_idx: ctx.host_idx,
            frames: batch,
            status: status.clone(),
        })
        .map_err(|_| ())?;
    Ok(pending_provenance)
}

fn read_backfill_batch(
    stream: &mut BarodStream,
    shutdown: &AtomicBool,
    retry_deadline: Option<Instant>,
    decoder: &mut DeltaDecoder,
    initial_last_ts: Option<u64>,
    latest_only: bool,
) -> Result<BackfillReadResult, CollectError> {
    let mut batch = Vec::new();
    let mut batch_last_ts = initial_last_ts;
    let mut session_meta = None;
    let mut retained_bytes = 0_usize;
    let mut decoded_frames = 0_usize;
    loop {
        let bf_deadline = retry_deadline.or_else(|| Instant::now().checked_add(MID_FRAME_TIMEOUT));
        let Some(raw_msg) = read_msg_with_deadline(stream, shutdown, bf_deadline)? else {
            return Err(CollectError::Io(String::from(
                "peer disconnected during backfill",
            )));
        };
        match decode_backfill_msg(raw_msg).map_err(|err| CollectError::Parse(err.to_string()))? {
            BackfillMsg::Other(ServerMessage::SessionMeta(meta)) => {
                session_meta = Some(meta);
            }
            BackfillMsg::Batch { frames, done } => {
                for frame in frames {
                    if decoded_frames >= MAX_CLIENT_BACKFILL_FRAMES {
                        return Err(CollectError::Parse(format!(
                            "backfill frame count exceeds client limit ({MAX_CLIENT_BACKFILL_FRAMES})"
                        )));
                    }
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| CollectError::Parse(err.to_string()))?;
                    decoded_frames = decoded_frames.saturating_add(1);
                    batch_last_ts = Some(snap.timestamp_ms);
                    if latest_only {
                        let snap_bytes = estimate_snapshot_bytes(&snap);
                        if snap_bytes > MAX_CLIENT_BACKFILL_ESTIMATED_BYTES {
                            return Err(CollectError::Parse(String::from(
                                "backfill decoded payload exceeds client memory limit",
                            )));
                        }
                        batch.clear();
                        batch.push(snap);
                    } else {
                        retained_bytes =
                            retained_bytes.saturating_add(estimate_snapshot_bytes(&snap));
                        batch.push(snap);
                        // Compact frames aging past the recent scrub window immediately so
                        // 900-frame backfill from legacy daemons never spikes client heap.
                        if let Some(age_idx) = batch.len().checked_sub(AGED_FULL_RECENT_FRAMES + 1)
                            && let Some(aged) = batch.get_mut(age_idx)
                        {
                            let before_bytes = estimate_snapshot_bytes(aged);
                            compact_snapshot_processes(aged, AGED_COMPACT_MAX_PROCESSES);
                            let after_bytes = estimate_snapshot_bytes(aged);
                            retained_bytes = retained_bytes
                                .saturating_sub(before_bytes.saturating_sub(after_bytes));
                        }
                        if retained_bytes > MAX_CLIENT_BACKFILL_ESTIMATED_BYTES {
                            return Err(CollectError::Parse(String::from(
                                "backfill decoded payload exceeds client memory limit",
                            )));
                        }
                    }
                }
                if done {
                    return Ok(BackfillReadResult {
                        batch,
                        last_ts: batch_last_ts,
                        session_meta,
                    });
                }
            }
            BackfillMsg::Other(ServerMessage::Error { message }) => {
                return Err(CollectError::Io(message));
            }
            BackfillMsg::Other(_) => {
                return Err(CollectError::Parse(String::from("expected backfill batch")));
            }
        }
    }
}

fn live_idle_timeout_for(tick_ms: u64) -> Duration {
    Duration::from_millis(
        tick_ms
            .saturating_mul(5)
            .clamp(MIN_LIVE_IDLE_TIMEOUT_MS, MAX_LIVE_IDLE_TIMEOUT_MS),
    )
}

// REASON(2026-12-23): Live streaming keeps handover, suspend, and off-stream make-before-break upgrade state explicit.
#[allow(clippy::too_many_arguments)]
fn stream_live_ticks(
    ctx: &StreamCtx<'_>,
    endpoint_idx: usize,
    active_route: RouteKind,
    stream: &mut BarodStream,
    status: &PeerStatus,
    decoder: &mut DeltaDecoder,
    origin: Instant,
    clock_watch: &mut WallClockWatch,
    supervisor_config: &SupervisorConfig,
    supervisor: &mut ConnectionSupervisorState,
    continuity: &mut SessionContinuityState,
    tick_ms: u64,
    collector: &mut Option<NativeCollector>,
    mut pending_provenance: Option<(usize, u64)>,
    observed_epoch: &mut u64,
) -> StreamOutcome {
    let live_idle_timeout = live_idle_timeout_for(tick_ms);
    let mut probe_slot = UpgradeProbeSlot::new();
    while !ctx.shutdown.load(Ordering::Acquire) {
        if clock_watch.detect_sleep_wake() {
            continuity.mark_suspend_wake();
            let now_ms = supervisor_now_ms(origin);
            let _ = supervisor.step(SupervisorEvent::SystemSuspend { now_ms });
            let _ = supervisor.step(SupervisorEvent::SystemWake { now_ms });
            crate::pairing::PairHelperClient::from_env().notify_network_change();
            return StreamOutcome::Disconnected(CollectError::Io(String::from(
                "system resumed from sleep; re-probing routes",
            )));
        }
        if ctx.signals.is_suspended()
            || (!ctx.signals.is_consumer_active() && !supervisor.always_on())
        {
            return StreamOutcome::Suspended;
        }
        if let Some(upgraded) = probe_slot.poll_ready(supervisor, ctx.upgrade_probe_interval) {
            return upgraded;
        }
        let current_epoch = ctx.signals.network_epoch();
        let upgrade_actions = if current_epoch == *observed_epoch {
            supervisor.step(SupervisorEvent::Tick {
                now_ms: supervisor_now_ms(origin),
            })
        } else {
            *observed_epoch = current_epoch;
            probe_slot.reset_backoff();
            supervisor.step(SupervisorEvent::NetworkChanged {
                now_ms: supervisor_now_ms(origin),
            })
        };
        probe_slot.maybe_spawn(ctx, endpoint_idx, active_route, &upgrade_actions);

        let msg = match read_msg_with_deadline_or_suspend(
            stream,
            ctx.shutdown,
            ctx.signals,
            supervisor.always_on(),
            Instant::now().checked_add(live_idle_timeout),
        ) {
            Ok(ReadPoll::Message(msg)) => msg,
            Ok(ReadPoll::Suspended) => return StreamOutcome::Suspended,
            Ok(ReadPoll::Eof) => {
                return StreamOutcome::Disconnected(CollectError::Io(String::from(
                    "peer disconnected",
                )));
            }
            Err(err) => return StreamOutcome::Disconnected(err),
        };
        // Check wall-clock sleep jump BEFORE recording any surviving-socket Tick so a post-wake
        // gap is labelled `SystemSuspendWake` rather than `Disconnect`.
        if clock_watch.detect_sleep_wake() {
            continuity.mark_suspend_wake();
            let now_ms = supervisor_now_ms(origin);
            let _ = supervisor.step(SupervisorEvent::SystemSuspend { now_ms });
            let _ = supervisor.step(SupervisorEvent::SystemWake { now_ms });
            let _ = supervisor.step(SupervisorEvent::Connected {
                route: active_route,
                now_ms,
            });
            crate::pairing::PairHelperClient::from_env().notify_network_change();
        }
        match msg {
            ServerMessage::Tick(frame) => {
                let snap = match decoder.decode(frame) {
                    Ok(s) => s,
                    Err(e) => {
                        return StreamOutcome::Disconnected(CollectError::Parse(e.to_string()));
                    }
                };
                *collector = None;
                continuity.last_seen_ts = Some(snap.timestamp_ms);
                if !emit_live_tick_snap(
                    ctx,
                    origin,
                    active_route,
                    supervisor_config,
                    supervisor,
                    continuity,
                    tick_ms,
                    &mut pending_provenance,
                    status,
                    snap,
                ) {
                    return StreamOutcome::ChannelClosed;
                }
            }
            other => {
                if let Some(outcome) = handle_non_tick_live_msg(other) {
                    return outcome;
                }
            }
        }
    }
    StreamOutcome::ChannelClosed
}

fn handle_non_tick_live_msg(msg: ServerMessage) -> Option<StreamOutcome> {
    match msg {
        ServerMessage::Error { message } => {
            Some(StreamOutcome::Disconnected(CollectError::Io(message)))
        }
        ServerMessage::Tick(_)
        | ServerMessage::Pong { .. }
        | ServerMessage::Hello { .. }
        | ServerMessage::Backfill { .. }
        | ServerMessage::CompressedBackfill { .. }
        | ServerMessage::ShutdownAck { .. }
        | ServerMessage::RemoteConfig(_)
        | ServerMessage::History(_)
        | ServerMessage::SessionMeta(_)
        | ServerMessage::Diagnostics(_) => None,
    }
}

// REASON(2026-12-28): Live tick emission threads explicit discontinuity gap tracking alongside provenance handover.
#[allow(clippy::too_many_arguments)]
fn emit_live_tick_snap(
    ctx: &StreamCtx<'_>,
    origin: Instant,
    route: RouteKind,
    supervisor_config: &SupervisorConfig,
    supervisor: &mut ConnectionSupervisorState,
    continuity: &mut SessionContinuityState,
    tick_ms: u64,
    pending_provenance: &mut Option<(usize, u64)>,
    status: &PeerStatus,
    snap: SystemSnapshot,
) -> bool {
    if let Some(from_ts_ms) = continuity.pending_explicit_gap_from.take() {
        let suspend_wake = std::mem::take(&mut continuity.pending_suspend_wake_gap);
        if !emit_explicit_discontinuity_sample(
            ctx,
            origin,
            supervisor_config,
            supervisor,
            DiscontinuitySample {
                route,
                tick_ms,
                from_ts_ms,
                sample_ts_ms: snap.timestamp_ms,
                from_backfill: false,
                suspend_wake,
            },
        ) {
            return false;
        }
    } else {
        continuity.pending_suspend_wake_gap = false;
        let actions = supervisor.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: snap.timestamp_ms,
            now_ms: supervisor_now_ms(origin),
            from_backfill: false,
        });
        if !emit_supervisor_gaps(ctx.host_idx, ctx.tx, actions) {
            return false;
        }
    }
    if let Some((history_capacity, daemon_tick_ms)) = pending_provenance.take()
        && ctx
            .tx
            .send(PeerUpdate::Provenance {
                host_idx: ctx.host_idx,
                source_kind: ReplaySourceKind::LiveDaemon,
                history_capacity: Some(history_capacity),
                tick_ms: Some(daemon_tick_ms),
            })
            .is_err()
    {
        return false;
    }
    let sent = ctx
        .tx
        .send(PeerUpdate::Tick {
            host_idx: ctx.host_idx,
            snapshot: Box::new(snap),
            status: status.clone(),
        })
        .is_ok();
    if sent {
        ctx.recovered.store(true, Ordering::Release);
    }
    sent
}

enum ReadPoll {
    Message(ServerMessage),
    Suspended,
    Eof,
}

fn read_msg_with_deadline_or_suspend<R: Read>(
    stream: &mut R,
    shutdown: &AtomicBool,
    signals: &SupervisorSignals,
    always_on: bool,
    deadline: Option<Instant>,
) -> Result<ReadPoll, CollectError> {
    while !shutdown.load(Ordering::Acquire) {
        if signals.is_suspended() || (!signals.is_consumer_active() && !always_on) {
            return Ok(ReadPoll::Suspended);
        }
        let mid_timeout = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(CollectError::Io(String::from(
                        "timed out waiting for peer response",
                    )));
                }
                MID_FRAME_TIMEOUT.min(remaining)
            }
            None => MID_FRAME_TIMEOUT,
        };
        let mut reader = DeadlineReader {
            inner: stream,
            shutdown,
            deadline,
        };
        match read_frame_bounded::<_, ServerMessage>(&mut reader, mid_timeout, Some(shutdown)) {
            Ok(Some(msg)) => {
                if shutdown.load(Ordering::Acquire) {
                    return Ok(ReadPoll::Eof);
                }
                if deadline.is_some_and(|dl| Instant::now() > dl) {
                    return Err(CollectError::Io(String::from(
                        "timed out waiting for peer response",
                    )));
                }
                return Ok(ReadPoll::Message(msg));
            }
            Ok(None) => return Ok(ReadPoll::Eof),
            Err(ProtocolError::TimedOut) => {
                if shutdown.load(Ordering::Acquire) {
                    return Ok(ReadPoll::Eof);
                }
                if signals.is_suspended() || (!signals.is_consumer_active() && !always_on) {
                    return Ok(ReadPoll::Suspended);
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(CollectError::Io(String::from(
                        "timed out waiting for peer response",
                    )));
                }
            }
            Err(err) => return Err(protocol_error_to_collect_error(err)),
        }
    }
    Ok(ReadPoll::Eof)
}

fn sleep_with_stop_or_wake(
    duration: Duration,
    shutdown: &AtomicBool,
    signals: &SupervisorSignals,
    observed_epoch: u64,
) {
    let step = Duration::from_millis(50);
    let mut elapsed = Duration::ZERO;
    while elapsed < duration
        && !shutdown.load(Ordering::Acquire)
        && !signals.is_suspended()
        && signals.network_epoch() == observed_epoch
    {
        let chunk = step.min(duration.saturating_sub(elapsed));
        thread::sleep(chunk);
        elapsed += chunk;
    }
}

fn read_hello_with_timeout(
    stream: &mut BarodStream,
    shutdown: &AtomicBool,
    retry_deadline: Option<Instant>,
    handshake_timeout: Duration,
) -> Result<(u64, usize), HelloHandshakeError> {
    let deadline = retry_deadline.or_else(|| Instant::now().checked_add(handshake_timeout));
    let msg_opt =
        read_msg_with_deadline(stream, shutdown, deadline).map_err(HelloHandshakeError::Failed)?;
    let Some(msg) = msg_opt else {
        return Err(HelloHandshakeError::ClosedBeforeHello);
    };
    match msg {
        ServerMessage::Hello {
            protocol_version,
            tick_ms,
            history_capacity,
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(HelloHandshakeError::Failed(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                ))));
            }
            Ok((tick_ms, history_capacity))
        }
        ServerMessage::Error { message } => {
            if is_legacy_unsupported_request_error(&message) {
                Err(HelloHandshakeError::ExplicitUnsupported)
            } else {
                Err(HelloHandshakeError::Failed(CollectError::Io(message)))
            }
        }
        _ => Err(HelloHandshakeError::Failed(CollectError::Parse(
            String::from("expected hello"),
        ))),
    }
}

struct DeadlineReader<'a, R> {
    inner: &'a mut R,
    shutdown: &'a AtomicBool,
    deadline: Option<Instant>,
}

impl<R: Read> Read for DeadlineReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::TimedOut, "shutting down"));
        }
        if self.deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(io::Error::other("timed out waiting for peer response"));
        }
        let n = self.inner.read(buf)?;
        if self.shutdown.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::TimedOut, "shutting down"));
        }
        if self.deadline.is_some_and(|dl| Instant::now() > dl) {
            return Err(io::Error::other("timed out waiting for peer response"));
        }
        Ok(n)
    }
}

fn read_msg_with_deadline<R: Read>(
    stream: &mut R,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<Option<ServerMessage>, CollectError> {
    while !shutdown.load(Ordering::Acquire) {
        let mid_timeout = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(CollectError::Io(String::from(
                        "timed out waiting for peer response",
                    )));
                }
                MID_FRAME_TIMEOUT.min(remaining)
            }
            None => MID_FRAME_TIMEOUT,
        };
        let mut reader = DeadlineReader {
            inner: stream,
            shutdown,
            deadline,
        };
        match read_frame_bounded::<_, ServerMessage>(&mut reader, mid_timeout, Some(shutdown)) {
            Ok(msg) => {
                if shutdown.load(Ordering::Acquire) {
                    return Ok(None);
                }
                if deadline.is_some_and(|dl| Instant::now() > dl) {
                    return Err(CollectError::Io(String::from(
                        "timed out waiting for peer response",
                    )));
                }
                return Ok(msg);
            }
            Err(ProtocolError::TimedOut) => {
                if shutdown.load(Ordering::Acquire) {
                    return Ok(None);
                }
                if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    return Err(CollectError::Io(String::from(
                        "timed out waiting for peer response",
                    )));
                }
            }
            Err(err) => return Err(protocol_error_to_collect_error(err)),
        }
    }
    Ok(None)
}

fn sleep_with_stop(duration: Duration, shutdown: &AtomicBool) {
    let step = Duration::from_millis(50);
    let mut elapsed = Duration::ZERO;
    while elapsed < duration && !shutdown.load(Ordering::Acquire) {
        let chunk = step.min(duration.saturating_sub(elapsed));
        thread::sleep(chunk);
        elapsed += chunk;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_idle_timeout_clamps_extreme_wire_values() {
        assert_eq!(live_idle_timeout_for(0), Duration::from_secs(15));
        assert_eq!(live_idle_timeout_for(1_000), Duration::from_secs(15));
        assert_eq!(live_idle_timeout_for(10_000), Duration::from_secs(50));
        let max_timeout = live_idle_timeout_for(u64::MAX);
        assert_eq!(max_timeout, Duration::from_secs(300));
        assert!(Instant::now().checked_add(max_timeout).is_some());
    }

    struct TrickleReader<'a> {
        wire: Vec<u8>,
        pos: usize,
        chunk_size: usize,
        delay_before_second_chunk: Duration,
        reads: usize,
        trigger_shutdown_on_read: Option<(usize, &'a AtomicBool)>,
    }

    impl Read for TrickleReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            if let Some((target_read, flag)) = self.trigger_shutdown_on_read
                && self.reads == target_read
            {
                flag.store(true, Ordering::Release);
            }
            if self.reads >= 2 && !self.delay_before_second_chunk.is_zero() {
                thread::sleep(self.delay_before_second_chunk);
            }
            let Some(rem) = self.wire.get(self.pos..) else {
                return Ok(0);
            };
            if rem.is_empty() {
                return Ok(0);
            }
            let n = rem.len().min(self.chunk_size).min(buf.len());
            if let (Some(dst), Some(src)) = (buf.get_mut(..n), rem.get(..n)) {
                dst.copy_from_slice(src);
            }
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn read_msg_with_deadline_aborts_trickling_late_completion_and_shutdown() {
        let mut wire = Vec::new();
        write_frame(
            &mut wire,
            &ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                host_id: HostId::new("slow-peer").expect("id"),
                history_len: 0,
                history_capacity: 10,
                tick_ms: 1_000,
            },
        )
        .expect("encode hello");
        assert!(wire.len() > 10);

        // 1. Read #1 supplies the complete 4-byte header; read #2 completes the entire payload
        //    after the deadline. Post-read enforcement must reject the late completed frame.
        let mut late_split = TrickleReader {
            wire: wire.clone(),
            pos: 0,
            chunk_size: wire.len(),
            delay_before_second_chunk: Duration::from_millis(60),
            reads: 0,
            trigger_shutdown_on_read: None,
        };
        let split_res = read_msg_with_deadline(
            &mut late_split,
            &AtomicBool::new(false),
            Instant::now().checked_add(Duration::from_millis(25)),
        );
        assert!(
            matches!(split_res, Err(CollectError::Io(_))),
            "expected deadline error on late completed Hello, got {split_res:?}"
        );
        assert_eq!(
            late_split.pos,
            late_split.wire.len(),
            "late-completion test must exercise full payload arrival past deadline"
        );

        // 2. A byte-by-byte trickle aborts mid-frame before consuming the full wire payload.
        let mut trickle = TrickleReader {
            wire: wire.clone(),
            pos: 0,
            chunk_size: 1,
            delay_before_second_chunk: Duration::from_millis(20),
            reads: 0,
            trigger_shutdown_on_read: None,
        };
        let trickle_res = read_msg_with_deadline(
            &mut trickle,
            &AtomicBool::new(false),
            Instant::now().checked_add(Duration::from_millis(50)),
        );
        assert!(
            matches!(trickle_res, Err(CollectError::Io(_))),
            "expected deadline error on slow trickle, got {trickle_res:?}"
        );
        assert!(
            trickle.pos < trickle.wire.len(),
            "trickle reader should abort before reading entire {} byte frame (read {})",
            trickle.wire.len(),
            trickle.pos
        );

        // 3. Shutdown during continuous partial reads aborts cleanly before consuming the frame.
        let shutdown = AtomicBool::new(false);
        let mut shutting_down = TrickleReader {
            wire,
            pos: 0,
            chunk_size: 1,
            delay_before_second_chunk: Duration::ZERO,
            reads: 0,
            trigger_shutdown_on_read: Some((3, &shutdown)),
        };
        let shutdown_res = read_msg_with_deadline(
            &mut shutting_down,
            &shutdown,
            Instant::now().checked_add(Duration::from_secs(10)),
        );
        assert!(
            matches!(shutdown_res, Ok(None)),
            "expected clean Ok(None) on shutdown during partial reads, got {shutdown_res:?}"
        );
        assert!(
            shutting_down.pos < shutting_down.wire.len(),
            "shutdown should stop partial reads before consuming entire {} byte frame (read {})",
            shutting_down.wire.len(),
            shutting_down.pos
        );
    }

    #[cfg(unix)]
    fn manager_with_worker(children: ChildRegistry, handle: JoinHandle<()>) -> MultiHostManager {
        let (tx, rx) = mpsc::channel();
        MultiHostManager {
            signals: Arc::new(SupervisorSignals::default()),
            config: ManagerConfig::default(),
            tx,
            rx,
            next_slot_id: 2,
            workers: vec![WorkerEntry {
                slot_id: 1,
                spec: PeerSpec::Remote {
                    label: HostId::new("hanging-ssh").expect("id"),
                    endpoints: Vec::new(),
                },
                origin: PeerOrigin::Registry {
                    key: HostId::new("hanging-ssh").expect("id"),
                },
                stop: Arc::new(AtomicBool::new(false)),
                recovered: Arc::new(AtomicBool::new(false)),
                session_info: Arc::new(Mutex::new(None)),
                children,
                handle: Some(handle),
                spawned_at: Instant::now(),
                spawn_attempts: 0,
                next_retry_at: None,
            }],
            retired: Vec::new(),
            peer_endpoints: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    // REASON(2026-12-10): Unit test verifies ChildRegistry kill-before-join teardown against a hanging child process.
    #[allow(clippy::disallowed_types)]
    fn manager_drop_kills_registered_blocked_child_immediately() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let slot = Arc::new(Mutex::new(Some(child)));
        let children: ChildRegistry = Arc::default();
        if let Ok(mut list) = children.lock() {
            list.push(Arc::clone(&slot));
        }

        let mut ssh_stream = BarodStream::Ssh(
            SshStream::new(slot, stdin, stdout).expect("create ssh stream wrapper"),
        );
        let handle = thread::spawn(move || {
            let mut buf = [0_u8; 8];
            let _ = ssh_stream.read(&mut buf);
        });

        let manager = manager_with_worker(children, handle);

        let t0 = Instant::now();
        drop(manager);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "MultiHostManager::drop stalled for {:?} with hanging child",
            t0.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    // REASON(2026-12-28): Unit test verifies non-blocking shutdown against real child processes.
    #[allow(clippy::disallowed_types)]
    fn signal_shutdown_and_detach_never_reap_children_or_join_stalled_workers() {
        let registered_child = || {
            let child = std::process::Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let slot: ChildSlot = Arc::new(Mutex::new(Some(child)));
            let registry: ChildRegistry = Arc::new(Mutex::new(vec![Arc::clone(&slot)]));
            (slot, registry)
        };
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (retired_release_tx, retired_release_rx) = mpsc::channel::<()>();
        let stalled_worker = |rx: mpsc::Receiver<()>| {
            thread::spawn(move || {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            })
        };
        let (active_slot, active_children) = registered_child();
        let (retired_slot, retired_children) = registered_child();
        let mut manager =
            manager_with_worker(Arc::clone(&active_children), stalled_worker(release_rx));
        manager.retired.push(RetiredWorker {
            stop: Arc::new(AtomicBool::new(false)),
            children: Arc::clone(&retired_children),
            handle: stalled_worker(retired_release_rx),
        });

        let started = Instant::now();
        manager.signal_shutdown();
        manager.detach_without_joining();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "non-blocking shutdown took {elapsed:?}"
        );

        // A drained slot would mean shutdown had called `wait()`. Reaping here also proves the
        // kill was delivered, since `sleep 30` cannot exit on its own within the deadline.
        for (slot, registry) in [
            (active_slot, active_children),
            (retired_slot, retired_children),
        ] {
            assert_eq!(registry.lock().expect("registry").len(), 1);
            let mut child = slot
                .lock()
                .expect("slot")
                .take()
                .expect("child must stay registered and unreaped");
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    break status;
                }
                assert!(Instant::now() < deadline, "child was never killed");
                thread::sleep(Duration::from_millis(5));
            };
            assert!(!status.success());
        }
        drop((release_tx, retired_release_tx));
    }

    #[cfg(unix)]
    #[test]
    // REASON(2026-12-10): Unit test verifies SshStream read_timeout and deadline enforcement against a hanging child process.
    #[allow(clippy::disallowed_types)]
    fn ssh_stream_honors_read_timeout_and_deadline_when_child_hangs() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let slot = Arc::new(Mutex::new(Some(child)));

        let mut ssh_stream = BarodStream::Ssh(
            SshStream::new(slot, stdin, stdout).expect("create ssh stream wrapper"),
        );
        ssh_stream
            .set_read_timeout(Some(Duration::from_millis(30)))
            .expect("set read timeout");

        let t0 = Instant::now();
        let res = read_msg_with_deadline(
            &mut ssh_stream,
            &AtomicBool::new(false),
            Instant::now().checked_add(Duration::from_millis(110)),
        );
        let elapsed = t0.elapsed();
        assert!(
            matches!(res, Err(CollectError::Io(_))),
            "expected Io timeout error, got {res:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(90),
            "SSH deadline returned prematurely on first read timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(1_000),
            "timed out SSH deadline took too long: {elapsed:?}"
        );
        drop(ssh_stream);
    }

    #[test]
    fn live_peer_plan_protects_local_slot_and_disambiguates_colliding_peers() {
        let mut registry = HostRegistry::default();
        registry.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("linux-ml").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("linux-ml"),
                port: 47621,
            }],
            icon: None,
        });

        let err_local = build_live_peer_plan(
            None,
            &[String::from("local=tcp://10.0.0.9:47621")],
            true,
            1_000,
            &registry,
        );
        assert!(err_local.is_err());

        let peers = vec![
            String::from("tcp://10.0.0.5:47621"),
            String::from("tcp://10.0.0.5:47621"),
            String::from("tcp://10.0.0.5:47622"),
            String::from("unix:///tmp/local.sock"),
        ];
        let plan = build_live_peer_plan(
            Some("tcp://10.0.0.5:47622"),
            &peers,
            false,
            1_000,
            &registry,
        )
        .expect("plan");
        let labels: Vec<&str> = plan.initial_slots.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(
            labels,
            vec!["local", "linux-ml", "10.0.0.5", "10.0.0.5-2", "local-2"]
        );
        assert_eq!(plan.active_idx, 3);
        assert!(matches!(
            plan.specs.first(),
            Some(PeerSpec::LocalDaemonOrFallback {
                autostart: false,
                ..
            })
        ));
    }

    #[test]
    fn live_peer_plan_preserves_distinct_local_and_local_2_registry_entries() {
        let mut local_collision_reg = HostRegistry::default();
        local_collision_reg.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("local").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("10.0.0.8"),
                port: 47621,
            }],
            icon: None,
        });
        local_collision_reg.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("local-2").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("10.0.0.9"),
                port: 47621,
            }],
            icon: None,
        });
        let local_plan = build_live_peer_plan(
            None,
            &[String::from("local")],
            true,
            1_000,
            &local_collision_reg,
        )
        .expect("local collision plan");
        let local_labels: Vec<&str> = local_plan
            .initial_slots
            .iter()
            .map(|(h, _)| h.as_str())
            .collect();
        assert_eq!(local_labels, vec!["local", "local-3", "local-2"]);
        assert!(matches!(
            local_plan.specs.get(1),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "local-3"
                    && endpoints == &vec![Endpoint::Tcp {
                        host: String::from("10.0.0.8"),
                        port: 47621,
                    }]
        ));
        assert!(matches!(
            local_plan.specs.get(2),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "local-2"
                    && endpoints == &vec![Endpoint::Tcp {
                        host: String::from("10.0.0.9"),
                        port: 47621,
                    }]
        ));

        let mut reversed_reg = HostRegistry::default();
        reversed_reg.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("local-2").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("10.0.0.9"),
                port: 47621,
            }],
            icon: None,
        });
        reversed_reg.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("local").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("10.0.0.8"),
                port: 47621,
            }],
            icon: None,
        });
        let reversed_plan =
            build_live_peer_plan(None, &[String::from("local")], true, 1_000, &reversed_reg)
                .expect("reversed local collision plan");
        let reversed_labels: Vec<&str> = reversed_plan
            .initial_slots
            .iter()
            .map(|(h, _)| h.as_str())
            .collect();
        assert_eq!(reversed_labels, vec!["local", "local-2", "local-3"]);
    }

    #[test]
    fn live_peer_plan_reserves_explicit_cli_aliases_before_local_disambiguation() {
        let mut local_only_reg = HostRegistry::default();
        local_only_reg.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("local").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("10.0.0.8"),
                port: 47621,
            }],
            icon: None,
        });
        let alias_plan = build_live_peer_plan(
            None,
            &[
                String::from("local-2=tcp://10.0.0.9:47621"),
                String::from("local"),
            ],
            true,
            1_000,
            &local_only_reg,
        )
        .expect("alias plan");
        let alias_labels: Vec<&str> = alias_plan
            .initial_slots
            .iter()
            .map(|(h, _)| h.as_str())
            .collect();
        assert_eq!(alias_labels, vec!["local", "local-3", "local-2"]);
        assert!(matches!(
            alias_plan.specs.get(1),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "local-3"
                    && endpoints == &vec![Endpoint::Tcp {
                        host: String::from("10.0.0.8"),
                        port: 47621,
                    }]
        ));
        assert!(matches!(
            alias_plan.specs.get(2),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "local-2"
                    && endpoints == &vec![Endpoint::Tcp {
                        host: String::from("10.0.0.9"),
                        port: 47621,
                    }]
        ));
    }

    fn accept_tcp_with_stop(
        listener: &std::net::TcpListener,
        stop: &AtomicBool,
        limit: Duration,
    ) -> Option<TcpStream> {
        let end = Instant::now() + limit;
        while !stop.load(Ordering::Acquire) && Instant::now() < end {
            match listener.accept() {
                Ok((sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
                    return Some(sock);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
        // Check once more after `stop` flips so a connection already queued in the kernel
        // listen backlog before client timeout is never missed when the server thread wakes late.
        if let Ok((sock, _)) = listener.accept() {
            let _ = sock.set_nonblocking(false);
            let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
            return Some(sock);
        }
        None
    }

    #[test]
    fn fetch_latest_never_retries_pre_pong_eof_or_mid_frame_stall() {
        // 1. Pre-Pong EOF (e.g. SSH auth failure) does NOT trigger a fallback reconnect.
        let eof_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind eof");
        eof_listener.set_nonblocking(true).expect("nonblocking");
        let eof_addr = eof_listener.local_addr().expect("addr");
        let eof_conns = Arc::new(AtomicUsize::new(0));
        let eof_conns_srv = Arc::clone(&eof_conns);
        let eof_done = Arc::new(AtomicBool::new(false));
        let eof_done_srv = Arc::clone(&eof_done);
        let eof_srv = thread::spawn(move || {
            if let Some(sock) =
                accept_tcp_with_stop(&eof_listener, &eof_done_srv, Duration::from_secs(2))
            {
                let _ = eof_conns_srv.fetch_add(1, Ordering::AcqRel);
                let _ = sock.shutdown(std::net::Shutdown::Write);
                let hold_until = Instant::now() + Duration::from_secs(5);
                while !eof_done_srv.load(Ordering::Acquire) && Instant::now() < hold_until {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });
        let eof_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: eof_addr.port(),
        };
        let err = fetch_latest_snapshot_with_timeout(&[eof_ep], Duration::from_millis(500))
            .expect_err("pre-pong EOF must fail");
        eof_done.store(true, Ordering::Release);
        assert!(
            err.to_string().contains("ping") || err.to_string().contains("closed"),
            "unexpected pre-pong EOF error: {err}"
        );
        assert_eq!(eof_conns.load(Ordering::Acquire), 1);
        eof_srv.join().expect("eof server joined");

        // 2. Mid-frame stall after Pong does NOT trigger fallback and obeys the single deadline.
        let stall_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stall");
        stall_listener.set_nonblocking(true).expect("nonblocking");
        let stall_addr = stall_listener.local_addr().expect("addr");
        let stall_conns = Arc::new(AtomicUsize::new(0));
        let stall_conns_srv = Arc::clone(&stall_conns);
        let stop_stall = Arc::new(AtomicBool::new(false));
        let stop_stall_srv = Arc::clone(&stop_stall);
        let stall_srv = thread::spawn(move || {
            if let Some(mut sock) =
                accept_tcp_with_stop(&stall_listener, &stop_stall_srv, Duration::from_secs(2))
            {
                let _ = stall_conns_srv.fetch_add(1, Ordering::AcqRel);
                if let Ok(Some(ClientRequest::Ping { nonce })) =
                    read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(1),
                        Some(&stop_stall_srv),
                    )
                {
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 1,
                        },
                    );
                    let _ = read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(1),
                        Some(&stop_stall_srv),
                    );
                    let _ = sock.write_all(&[0_u8, 1_u8]);
                    let _ = sock.flush();
                    let hold_until = Instant::now() + Duration::from_secs(5);
                    while !stop_stall_srv.load(Ordering::Acquire) && Instant::now() < hold_until {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });
        let stall_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: stall_addr.port(),
        };
        let t0 = Instant::now();
        let stall_err = fetch_latest_snapshot_with_timeout(&[stall_ep], Duration::from_millis(220))
            .expect_err("mid-frame stall must time out");
        let elapsed = t0.elapsed();
        stop_stall.store(true, Ordering::Release);
        stall_srv.join().expect("stall server joined");
        assert!(
            stall_err.to_string().contains("timed out"),
            "expected timeout error, got {stall_err}"
        );
        assert_eq!(stall_conns.load(Ordering::Acquire), 1);
        assert!(
            elapsed < Duration::from_millis(400),
            "mid-frame timeout must not double-spend deadline: {elapsed:?}"
        );
    }

    #[test]
    fn fetch_latest_legacy_fallback_shares_single_deadline() {
        let slow_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind slow legacy");
        slow_listener.set_nonblocking(true).expect("nonblocking");
        let slow_addr = slow_listener.local_addr().expect("addr");
        let stop_slow = Arc::new(AtomicBool::new(false));
        let stop_slow_srv = Arc::clone(&stop_slow);
        let fallback_connected = Arc::new(AtomicBool::new(false));
        let fallback_connected_srv = Arc::clone(&fallback_connected);
        let (ready_tx, ready_rx) = mpsc::channel();
        let slow_srv = thread::spawn(move || {
            let _ = ready_tx.send(());
            if let Some(mut sock) =
                accept_tcp_with_stop(&slow_listener, &stop_slow_srv, Duration::from_secs(2))
                && let Ok(Some(ClientRequest::Ping { nonce })) =
                    read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(1),
                        Some(&stop_slow_srv),
                    )
            {
                thread::sleep(Duration::from_millis(300));
                let _ = write_frame(
                    &mut sock,
                    &ServerMessage::Pong {
                        nonce,
                        server_ts_ms: 1,
                    },
                );
                let _ = read_frame_bounded::<_, ClientRequest>(
                    &mut sock,
                    Duration::from_secs(1),
                    Some(&stop_slow_srv),
                );
            }
            if let Some(_sock2) =
                accept_tcp_with_stop(&slow_listener, &stop_slow_srv, Duration::from_secs(2))
            {
                fallback_connected_srv.store(true, Ordering::Release);
                let hold_until = Instant::now() + Duration::from_secs(5);
                while !stop_slow_srv.load(Ordering::Acquire) && Instant::now() < hold_until {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });
        let slow_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: slow_addr.port(),
        };
        let _ = ready_rx.recv_timeout(Duration::from_secs(2));
        let t1 = Instant::now();
        let err = fetch_latest_snapshot_with_timeout(&[slow_ep], Duration::from_millis(700))
            .expect_err("slow fallback must hit shared deadline");
        let total_elapsed = t1.elapsed();
        stop_slow.store(true, Ordering::Release);
        slow_srv.join().expect("slow server joined");
        assert!(
            fallback_connected.load(Ordering::Acquire),
            "fallback reconnect must occur before shared deadline expires"
        );
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error on shared fallback deadline, got {err}"
        );
        assert!(
            total_elapsed < Duration::from_millis(950),
            "fallback exceeded shared single deadline: {total_elapsed:?}"
        );
    }

    #[test]
    fn fetch_latest_trickling_frame_respects_absolute_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind trickle");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            if let Some(mut sock) =
                accept_tcp_with_stop(&listener, &stop_srv, Duration::from_secs(2))
                && let Ok(Some(ClientRequest::Ping { nonce })) =
                    read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(1),
                        Some(&stop_srv),
                    )
            {
                let _ = write_frame(
                    &mut sock,
                    &ServerMessage::Pong {
                        nonce,
                        server_ts_ms: 1,
                    },
                );
                let _ = read_frame_bounded::<_, ClientRequest>(
                    &mut sock,
                    Duration::from_secs(1),
                    Some(&stop_srv),
                );
                // Send valid 4-byte length header (64 bytes) then trickle 1 byte every 25 ms.
                if sock.write_all(&64_u32.to_be_bytes()).is_ok() {
                    let _ = sock.flush();
                    let trickle_until = Instant::now() + Duration::from_secs(5);
                    for _ in 0..64 {
                        if stop_srv.load(Ordering::Acquire) || Instant::now() >= trickle_until {
                            break;
                        }
                        thread::sleep(Duration::from_millis(25));
                        if sock.write_all(&[0_u8]).is_err() || sock.flush().is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: addr.port(),
        };
        let t0 = Instant::now();
        let err = fetch_latest_snapshot_with_timeout(&[ep], Duration::from_millis(180))
            .expect_err("trickling frame must time out at absolute deadline");
        let elapsed = t0.elapsed();
        stop.store(true, Ordering::Release);
        srv.join().expect("trickle server joined");
        assert!(
            err.to_string().contains("timed out") || err.to_string().contains("deadline"),
            "expected timeout error, got {err}"
        );
        assert!(
            elapsed < Duration::from_millis(320),
            "trickling frame bypassed absolute deadline: {elapsed:?}"
        );
    }

    #[test]
    fn resolve_tcp_addrs_enforces_deadline_and_skips_dns_for_ip_literals() {
        static TEST_DNS_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let calls = Arc::new(AtomicUsize::new(0));

        // 1. Expired deadline aborts immediately without invoking DNS resolver.
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(10))
            .unwrap_or_else(Instant::now);
        let calls_expired = Arc::clone(&calls);
        let err = resolve_tcp_addrs_with_limits(
            "slow.invalid",
            47621,
            expired,
            &TEST_DNS_SLOTS,
            4,
            move |_| {
                let _ = calls_expired.fetch_add(1, Ordering::AcqRel);
                Ok(Vec::new())
            },
        )
        .expect_err("expired deadline must abort before DNS");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert_eq!(calls.load(Ordering::Acquire), 0);

        // 2. IPv4 and IPv6 literals resolve directly without invoking DNS resolver.
        let dl = Instant::now() + Duration::from_secs(1);
        for (host, expected_ip) in [("127.0.0.1", "127.0.0.1"), ("::1", "::1"), ("[::1]", "::1")] {
            let calls_ip = Arc::clone(&calls);
            let addrs =
                resolve_tcp_addrs_with_limits(host, 47621, dl, &TEST_DNS_SLOTS, 4, move |_| {
                    let _ = calls_ip.fetch_add(1, Ordering::AcqRel);
                    Ok(Vec::new())
                })
                .expect("IP literal resolves directly");
            let first = addrs.first().expect("resolved addr");
            assert_eq!(addrs.len(), 1);
            assert_eq!(first.ip().to_string(), expected_ip);
            assert_eq!(first.port(), 47621);
        }
        assert_eq!(calls.load(Ordering::Acquire), 0);

        // 3. Slow hostname resolution times out strictly at the remaining deadline.
        let t0 = Instant::now();
        let slow_dl = Instant::now() + Duration::from_millis(60);
        let slow_err = resolve_tcp_addrs_with_limits(
            "delayed.invalid",
            47621,
            slow_dl,
            &TEST_DNS_SLOTS,
            4,
            move |_| {
                thread::sleep(Duration::from_millis(200));
                Ok(vec![SocketAddr::from(([127, 0, 0, 1], 47621))])
            },
        )
        .expect_err("slow DNS must time out at deadline");
        assert_eq!(slow_err.kind(), ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn resolve_tcp_addrs_caps_concurrent_resolver_threads_and_releases_slots() {
        use std::sync::Condvar;

        static CAP_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));

        // Occupy both slots (limit = 2) with blocked lookups that time out on the caller side.
        for _ in 0..2 {
            let g = Arc::clone(&gate);
            let err = resolve_tcp_addrs_with_limits(
                "stalled.invalid",
                47621,
                Instant::now() + Duration::from_millis(25),
                &CAP_SLOTS,
                2,
                move |_| {
                    let (lock, cvar) = &*g;
                    let mut released = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let wait_until = Instant::now() + Duration::from_secs(5);
                    while !*released && Instant::now() < wait_until {
                        let rem = wait_until.saturating_duration_since(Instant::now());
                        let (next, _) = cvar
                            .wait_timeout(released, rem)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        released = next;
                    }
                    Ok(vec![SocketAddr::from(([127, 0, 0, 1], 47621))])
                },
            )
            .expect_err("stalled lookup must time out");
            assert_eq!(err.kind(), ErrorKind::TimedOut);
        }
        assert_eq!(CAP_SLOTS.load(Ordering::Acquire), 2);

        // A 3rd lookup while cap is full fails immediately without spawning another thread.
        let extra_calls = Arc::new(AtomicUsize::new(0));
        let extra_calls_c = Arc::clone(&extra_calls);
        let t_cap = Instant::now();
        let cap_err = resolve_tcp_addrs_with_limits(
            "overflow.invalid",
            47621,
            Instant::now() + Duration::from_secs(1),
            &CAP_SLOTS,
            2,
            move |_| {
                let _ = extra_calls_c.fetch_add(1, Ordering::AcqRel);
                Ok(vec![SocketAddr::from(([127, 0, 0, 1], 47621))])
            },
        )
        .expect_err("capped DNS pool must reject overflow immediately");
        assert_eq!(cap_err.kind(), ErrorKind::TimedOut);
        assert!(cap_err.to_string().contains("capacity"));
        assert_eq!(extra_calls.load(Ordering::Acquire), 0);
        assert!(t_cap.elapsed() < Duration::from_millis(100));

        // Release parked resolver threads and verify slots drain back to 0 so new lookups succeed.
        {
            let (lock, cvar) = &*gate;
            let mut released = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *released = true;
            cvar.notify_all();
        }
        let drain_until = Instant::now() + Duration::from_secs(2);
        while CAP_SLOTS.load(Ordering::Acquire) != 0 && Instant::now() < drain_until {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(CAP_SLOTS.load(Ordering::Acquire), 0);

        let addrs = resolve_tcp_addrs_with_limits(
            "recovered.invalid",
            47621,
            Instant::now() + Duration::from_secs(1),
            &CAP_SLOTS,
            2,
            |_| Ok(vec![SocketAddr::from(([127, 0, 0, 1], 47621))]),
        )
        .expect("lookup must succeed once slots release");
        assert_eq!(addrs, vec![SocketAddr::from(([127, 0, 0, 1], 47621))]);
        let drain_final = Instant::now() + Duration::from_secs(2);
        while CAP_SLOTS.load(Ordering::Acquire) != 0 && Instant::now() < drain_final {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(CAP_SLOTS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn live_session_reload_drops_removed_registry_selector_and_keeps_adhoc_uris() {
        let mut reg = HostRegistry::default();
        reg.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("lab").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: 47621,
            }],
            icon: None,
        });
        let session = LiveSessionConfig::new(
            Some(String::from("lab")),
            vec![
                String::from("lab"),
                String::from("adhoc=tcp://127.0.0.1:47699"),
            ],
            false,
            1_000,
        );
        let initial = session.build_initial_plan(&reg).expect("initial plan");
        assert_eq!(initial.active_idx, 1);
        assert_eq!(initial.initial_slots.len(), 3);

        // Removing `lab` from hosts.json must succeed on reload and omit `lab` while keeping local + adhoc.
        let empty = HostRegistry::default();
        let reloaded = session
            .rebuild_plan_for_reload(&empty)
            .expect("reload plan after active removal");
        let labels: Vec<&str> = reloaded
            .initial_slots
            .iter()
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(labels, vec!["local", "adhoc"]);
        assert_eq!(reloaded.active_idx, 0);

        // Removing saved `lab` while an ad-hoc `--peer tcp://lab:47699` exists must keep distinct
        // origins (Registry vs CliAdHoc) so the ad-hoc peer does not impersonate removed `lab`.
        let adhoc_session = LiveSessionConfig::new(
            Some(String::from("lab")),
            vec![String::from("tcp://lab:47699")],
            false,
            1_000,
        );
        let init_adhoc = adhoc_session.build_initial_plan(&reg).expect("init adhoc");
        assert_eq!(
            init_adhoc.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("lab").expect("id"),
            })
        );
        let adhoc_ep = Endpoint::Tcp {
            host: String::from("lab"),
            port: 47699,
        };
        assert_eq!(
            init_adhoc.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![adhoc_ep.clone()],
            })
        );
        let after_remove = adhoc_session
            .rebuild_plan_for_reload(&empty)
            .expect("reload adhoc");
        assert_eq!(
            after_remove.origins.get(1),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![adhoc_ep],
            })
        );
    }

    fn wait_for_slot_host_id(
        manager: &mut MultiHostManager,
        expected_idx: usize,
        expected_host: &HostId,
        min_ts: u64,
        forbidden_host: Option<&HostId>,
    ) -> Option<u64> {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let mut matched_ts: Option<u64> = None;
            for upd in manager.drain_updates() {
                if let Some(forbid) = forbidden_host {
                    match &upd {
                        PeerUpdate::Backfill { frames, .. } => {
                            for snap in frames {
                                assert_ne!(
                                    &snap.host.id,
                                    forbid,
                                    "stale backfill frame leaked from removed worker `{}`",
                                    forbid.as_str()
                                );
                            }
                        }
                        PeerUpdate::Tick { snapshot, .. } => {
                            assert_ne!(
                                &snapshot.host.id,
                                forbid,
                                "stale tick leaked from removed worker `{}`",
                                forbid.as_str()
                            );
                        }
                        _ => {}
                    }
                }
                let frame = match upd {
                    PeerUpdate::Backfill {
                        host_idx, frames, ..
                    } if host_idx == expected_idx => frames.into_iter().last(),
                    PeerUpdate::Tick {
                        host_idx, snapshot, ..
                    } if host_idx == expected_idx => Some(*snapshot),
                    _ => None,
                };
                if let Some(snap) = frame
                    && &snap.host.id == expected_host
                    && snap.timestamp_ms > min_ts
                {
                    matched_ts = Some(
                        matched_ts.map_or(snap.timestamp_ms, |prev| prev.max(snap.timestamp_ms)),
                    );
                }
            }
            if let Some(ts) = matched_ts {
                return Some(ts);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn assert_renamed_worker_backfills_and_reports_provenance(
        manager: &mut MultiHostManager,
        session: &LiveSessionConfig,
        beta_ep: &Endpoint,
    ) {
        let renamed_beta = registry_from(&[("beta-renamed", beta_ep)]);
        let renamed_plan = manager
            .reconcile_registry(session, &renamed_beta)
            .expect("renamed")
            .expect("rename must reconcile worker");
        assert_eq!(renamed_plan.initial_slots.len(), 2);
        let mut saw_backfill = false;
        let mut saw_provenance = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while !(saw_backfill && saw_provenance) && Instant::now() < deadline {
            for upd in manager.drain_updates() {
                match upd {
                    PeerUpdate::Backfill { host_idx: 1, .. } => saw_backfill = true,
                    PeerUpdate::Provenance { host_idx: 1, .. } => saw_provenance = true,
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_backfill && saw_provenance,
            "renamed host worker must emit Backfill ({saw_backfill}) and Provenance ({saw_provenance})"
        );
    }

    fn registry_from(entries: &[(&str, &Endpoint)]) -> HostRegistry {
        let mut reg = HostRegistry::default();
        for (label, ep) in entries {
            reg.upsert(baro_core::hosts::HostEntry {
                label: HostId::new(*label).expect("id"),
                endpoints: vec![(*ep).clone()],
                icon: None,
            });
        }
        reg
    }

    #[test]
    fn multi_host_manager_reconcile_registry_remaps_and_drops_removed_workers() {
        use baro_core::sim::{SimCollector, SimScenario};

        use crate::server::{DaemonConfig, DaemonServer};

        let cfg = DaemonConfig {
            tick_ms: 100,
            ..DaemonConfig::default()
        };
        let alpha_srv = DaemonServer::spawn(
            SimCollector::with_scenario(19, SimScenario::AgentsMemory),
            cfg,
        )
        .expect("alpha server");
        let (alpha_addr, alpha_listener) = alpha_srv.serve_tcp("127.0.0.1:0").expect("alpha tcp");
        let beta_srv = DaemonServer::spawn(
            SimCollector::with_scenario(29, SimScenario::MlDataloader),
            DaemonConfig {
                tick_ms: 100,
                ..DaemonConfig::default()
            },
        )
        .expect("beta server");
        let (beta_addr, beta_listener) = beta_srv.serve_tcp("127.0.0.1:0").expect("beta tcp");
        let alpha_id = alpha_srv.host_id().clone();
        let beta_id = beta_srv.host_id().clone();
        assert_ne!(alpha_id, beta_id);

        let alpha_ep = Endpoint::parse(&format!("tcp://{alpha_addr}")).expect("alpha ep");
        let beta_ep = Endpoint::parse(&format!("tcp://{beta_addr}")).expect("beta ep");

        let session = LiveSessionConfig::new(None, Vec::new(), false, 100);
        let reg = registry_from(&[("alpha", &alpha_ep)]);
        let initial = session.build_initial_plan(&reg).expect("initial");
        let mut manager = MultiHostManager::start_plan_with_config(
            &initial,
            ManagerConfig {
                handshake_timeout: Duration::from_secs(2),
                stream_read_timeout: Duration::from_millis(250),
                ..ManagerConfig::default()
            },
        );
        let alpha_ts0 = wait_for_slot_host_id(&mut manager, 1, &alpha_id, 0, None)
            .expect("initial alpha frame at slot 1");
        assert!(
            manager
                .reconcile_registry(&session, &reg)
                .expect("unchanged")
                .is_none()
        );

        // Add beta and reorder [beta, alpha]: fresh live updates must remap to idx 1=beta, idx 2=alpha.
        let reordered = registry_from(&[("beta", &beta_ep), ("alpha", &alpha_ep)]);
        let plan = manager
            .reconcile_registry(&session, &reordered)
            .expect("reordered")
            .expect("plan changed");
        assert_eq!(plan.initial_slots.len(), 3);
        assert_eq!(manager.peer_endpoints(1), std::slice::from_ref(&beta_ep));
        assert_eq!(manager.peer_endpoints(2), std::slice::from_ref(&alpha_ep));

        let beta_ts1 = wait_for_slot_host_id(&mut manager, 1, &beta_id, 0, None)
            .expect("beta frames mapped to slot 1 after reorder");
        let _alpha_ts1 = wait_for_slot_host_id(&mut manager, 2, &alpha_id, alpha_ts0, None)
            .expect("fresh alpha frames mapped to slot 2 after reorder");

        // Remove alpha while keeping beta: assert ZERO leaked alpha frames across the entire wait!
        let only_beta = registry_from(&[("beta", &beta_ep)]);
        let removed_plan = manager
            .reconcile_registry(&session, &only_beta)
            .expect("removed")
            .expect("plan changed");
        assert_eq!(removed_plan.initial_slots.len(), 2);
        assert_eq!(manager.peer_endpoints(1), std::slice::from_ref(&beta_ep));
        assert_eq!(manager.peer_endpoints(2), []);

        let _ = wait_for_slot_host_id(&mut manager, 1, &beta_id, beta_ts1, Some(&alpha_id))
            .expect("beta keeps streaming after alpha removal without leaking alpha frames");

        assert_renamed_worker_backfills_and_reports_provenance(&mut manager, &session, &beta_ep);

        drop(manager);
        alpha_srv.shutdown();
        beta_srv.shutdown();
        alpha_listener.join().expect("alpha listener");
        beta_listener.join().expect("beta listener");
    }

    #[test]
    fn reconcile_registry_detects_origin_change_with_identical_specs() {
        let ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 1,
        };
        let reg = registry_from(&[("lab", &ep)]);
        let alias_session = LiveSessionConfig::new(
            None,
            vec![String::from("lab=tcp://127.0.0.1:1")],
            false,
            1_000,
        );
        let registry_session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let initial = alias_session
            .build_initial_plan(&HostRegistry::default())
            .expect("initial");
        assert_eq!(
            initial.origins.get(1),
            Some(&PeerOrigin::CliAlias {
                label: HostId::new("lab").expect("id"),
            })
        );
        let mut manager = MultiHostManager::start_plan_with_config(
            &initial,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let before_slot_id = manager.workers.get(1).expect("slot 1").slot_id;
        assert!(manager.workers.get(1).is_some_and(WorkerEntry::is_alive));

        // Reconciling against a registry session produces identical `specs` (label `lab` + `ep`)
        // while changing slot 1's origin from CliAlias -> Registry; reconcile_registry must detect
        // this origin change and replace the worker.
        let reloaded = manager
            .reconcile_registry(&registry_session, &reg)
            .expect("reconcile")
            .expect("origin change must trigger reconciliation");
        assert_eq!(reloaded.specs, initial.specs);
        assert_ne!(reloaded.origins, initial.origins);
        assert_eq!(
            reloaded.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("lab").expect("id"),
            })
        );
        let registry_slot_id = manager.workers.get(1).expect("slot 1").slot_id;
        assert_ne!(
            registry_slot_id, before_slot_id,
            "origin change must replace worker rather than reusing old slot"
        );

        // Direct `reconcile_peers_with_origins` with identical `specs` and changed origin must
        // likewise replace slot 1.
        manager.reconcile_peers_with_origins(
            reloaded.specs,
            vec![
                PeerOrigin::Local,
                PeerOrigin::CliAdHoc {
                    endpoints: vec![ep],
                },
            ],
        );
        assert_ne!(
            manager.workers.get(1).map(|w| w.slot_id),
            Some(registry_slot_id),
            "direct origin change must replace worker"
        );
    }

    #[test]
    fn literal_peer_uri_keeps_cli_adhoc_origin_when_matching_saved_host_is_added() {
        let ep = Endpoint::Tcp {
            host: String::from("10.0.0.10"),
            port: 47621,
        };
        let session = LiveSessionConfig::new(
            None,
            vec![String::from("tcp://10.0.0.10:47621")],
            false,
            1_000,
        );
        let initial = session
            .build_initial_plan(&HostRegistry::default())
            .expect("initial");
        assert_eq!(
            initial.origins.get(1),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep.clone()],
            })
        );

        // Saving a registry host with identical endpoints must preserve the literal `--peer`
        // slot's `CliAdHoc` origin so active GUI/TUI views keep their history instead of
        // collapsing into `local`.
        let reg_lab = registry_from(&[("lab", &ep)]);
        let with_lab = session.rebuild_plan_for_reload(&reg_lab).expect("with lab");
        assert_eq!(
            with_lab.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("lab").expect("lab"),
            })
        );
        assert_eq!(
            with_lab.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep.clone()],
            })
        );

        // Even when the saved host uses the exact same derived label `10.0.0.10`, the literal
        // `--peer` keeps its `CliAdHoc` origin under a disambiguated label.
        let reg_same_label = registry_from(&[("10.0.0.10", &ep)]);
        let with_same = session
            .rebuild_plan_for_reload(&reg_same_label)
            .expect("with same label");
        assert_eq!(
            with_same.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("10.0.0.10").expect("id"),
            })
        );
        assert_eq!(
            with_same.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep],
            })
        );
        assert_eq!(
            with_same.initial_slots.get(2).map(|(h, _)| h.as_str()),
            Some("10.0.0.10-2")
        );
    }

    #[test]
    fn derived_peer_uri_disambiguation_reserves_explicit_aliases() {
        let ep_lab = Endpoint::Tcp {
            host: String::from("lab"),
            port: 47621,
        };
        let ep_other = Endpoint::Tcp {
            host: String::from("other"),
            port: 47621,
        };
        let session = LiveSessionConfig::new(
            None,
            vec![
                String::from("tcp://lab:47621"),
                String::from("lab-2=tcp://other:47621"),
            ],
            false,
            1_000,
        );

        let init = session
            .build_initial_plan(&HostRegistry::default())
            .expect("initial");
        assert_eq!(
            init.origins.get(1),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep_lab.clone()],
            })
        );
        assert_eq!(
            init.origins.get(2),
            Some(&PeerOrigin::CliAlias {
                label: HostId::new("lab-2").expect("lab-2"),
            })
        );

        // Saving `lab` with the first endpoint must disambiguate the derived URI around the
        // reserved explicit alias `lab-2` -> `lab-3`, so `lab-2=` never overwrites `CliAdHoc`.
        let reg = registry_from(&[("lab", &ep_lab)]);
        let reloaded = session.rebuild_plan_for_reload(&reg).expect("reload");
        let labels: Vec<&str> = reloaded
            .initial_slots
            .iter()
            .map(|(h, _)| h.as_str())
            .collect();
        assert_eq!(labels, vec!["local", "lab", "lab-3", "lab-2"]);
        assert_eq!(
            reloaded.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("lab").expect("lab"),
            })
        );
        assert_eq!(
            reloaded.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep_lab],
            })
        );
        assert_eq!(
            reloaded.origins.get(3),
            Some(&PeerOrigin::CliAlias {
                label: HostId::new("lab-2").expect("lab-2"),
            })
        );
        assert!(matches!(
            reloaded.specs.get(3),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "lab-2" && endpoints == &vec![ep_other]
        ));
    }

    #[test]
    fn literal_peer_uri_stays_cli_adhoc_even_when_saved_host_uses_uri_as_label() {
        let ep_orig = Endpoint::Tcp {
            host: String::from("lab"),
            port: 47621,
        };
        let ep_other = Endpoint::Tcp {
            host: String::from("other"),
            port: 47621,
        };
        let session =
            LiveSessionConfig::new(None, vec![String::from("tcp://lab:47621")], false, 1_000);
        let initial = session
            .build_initial_plan(&HostRegistry::default())
            .expect("initial");
        assert_eq!(
            initial.origins.get(1),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep_orig.clone()],
            })
        );

        // Saving a registry host literally named `tcp://lab:47621` with different endpoints must
        // NOT reclassify the launch-time literal URI peer into a RegistryEntry.
        let reg = registry_from(&[("tcp://lab:47621", &ep_other)]);
        let reloaded = session.rebuild_plan_for_reload(&reg).expect("reload");
        assert_eq!(
            reloaded.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("tcp://lab:47621").expect("id"),
            })
        );
        assert!(matches!(
            reloaded.specs.get(1),
            Some(PeerSpec::Remote { endpoints, .. }) if endpoints == &vec![ep_other]
        ));
        assert_eq!(
            reloaded.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep_orig.clone()],
            })
        );
        assert!(matches!(
            reloaded.specs.get(2),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "lab" && endpoints == &vec![ep_orig]
        ));
    }

    #[test]
    fn explicit_host_uri_keeps_cli_adhoc_origin_across_saved_host_label_collision() {
        let adhoc_ep = Endpoint::Tcp {
            host: String::from("lab"),
            port: 47699,
        };
        let saved_ep = Endpoint::Tcp {
            host: String::from("10.0.0.1"),
            port: 47621,
        };
        let session = LiveSessionConfig::new(
            Some(String::from("tcp://lab:47699")),
            Vec::new(),
            false,
            1_000,
        );

        // Launch with `-S tcp://lab:47699` while registry has no `lab`.
        let initial = session
            .build_initial_plan(&HostRegistry::default())
            .expect("initial");
        assert_eq!(initial.active_idx, 1);
        assert_eq!(
            initial.origins.get(1),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![adhoc_ep.clone()],
            })
        );

        // Reload after adding saved `lab` with different endpoints: saved `lab` keeps its own
        // endpoints at slot 1 (`Registry`), while active `-S tcp://lab:47699` stays `CliAdHoc`
        // under disambiguated label `lab-2` at slot 2 without falling back to `local`.
        let reg = registry_from(&[("lab", &saved_ep)]);
        let reloaded = session.rebuild_plan_for_reload(&reg).expect("reload");
        assert_eq!(reloaded.active_idx, 2);
        assert_eq!(
            reloaded.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("lab").expect("lab"),
            })
        );
        assert!(matches!(
            reloaded.specs.get(1),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "lab" && endpoints == &vec![saved_ep]
        ));
        assert_eq!(
            reloaded.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![adhoc_ep.clone()],
            })
        );
        assert!(matches!(
            reloaded.specs.get(2),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "lab-2" && endpoints == &vec![adhoc_ep]
        ));
    }

    #[test]
    fn load_host_registry_sanitizes_wrong_type_fields_and_rejects_sequences() {
        let dir = std::env::temp_dir().join(format!("barod-sanitize-hosts-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("hosts.json");
        for payload in [
            "192.0.2.10:badport",
            "192.0.2.10:badport must specify at least one endpoint",
            "192.0.2.10:badport icon cannot contain control characters",
        ] {
            let wrong_type = format!(
                r#"{{"hosts":[{{"label":"p","endpoints":[{{"Pair":{{"endpoint_id":"{}","direct_addrs":"{payload}"}}}}],"icon":null}}]}}"#,
                "a".repeat(64)
            );
            fs::write(&path, &wrong_type).expect("write");
            let err = load_host_registry(&path)
                .expect_err("wrong type direct_addrs")
                .to_string();
            assert!(!err.contains("192.0.2.10"), "leaked IP ({payload}): {err}");
            assert!(
                !err.contains("badport"),
                "leaked raw val ({payload}): {err}"
            );
        }

        fs::write(&path, "[[]]").expect("write seq");
        assert!(load_host_registry(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    fn finished_thread_handle() -> JoinHandle<()> {
        let handle = thread::spawn(|| {});
        while !handle.is_finished() {
            thread::sleep(Duration::from_millis(5));
        }
        handle
    }

    fn dead_worker_manager(spec: &PeerSpec, slot0_recovered: bool) -> MultiHostManager {
        let (tx, rx) = mpsc::channel();
        let failed_tx = WorkerTx {
            slot_id: 7,
            tx: tx.clone(),
        };
        emit_worker_spawn_failure(
            &failed_tx,
            1,
            &io::Error::new(ErrorKind::WouldBlock, "resource unavailable"),
        );
        MultiHostManager {
            signals: Arc::new(SupervisorSignals::default()),
            config: ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
            tx,
            rx,
            next_slot_id: 10,
            workers: vec![
                WorkerEntry {
                    slot_id: 1,
                    spec: PeerSpec::LocalDaemonOrFallback {
                        label: HostId::new("local").expect("id"),
                        socket_path: default_socket_path(),
                        tcp_fallback: Some(format!("tcp://{}", default_tcp_addr())),
                        autostart: false,
                        tick_ms: 1_000,
                    },
                    origin: PeerOrigin::Local,
                    stop: Arc::new(AtomicBool::new(false)),
                    recovered: Arc::new(AtomicBool::new(slot0_recovered)),
                    session_info: Arc::new(Mutex::new(None)),
                    children: Arc::default(),
                    handle: Some(finished_thread_handle()),
                    spawned_at: Instant::now(),
                    spawn_attempts: if slot0_recovered { 3 } else { 0 },
                    next_retry_at: None,
                },
                WorkerEntry {
                    slot_id: 7,
                    spec: spec.clone(),
                    origin: PeerOrigin::Registry {
                        key: HostId::new("lab").expect("id"),
                    },
                    stop: Arc::new(AtomicBool::new(false)),
                    recovered: Arc::new(AtomicBool::new(false)),
                    session_info: Arc::new(Mutex::new(None)),
                    children: Arc::default(),
                    handle: None,
                    spawned_at: Instant::now(),
                    spawn_attempts: 1,
                    next_retry_at: Some(Instant::now() + Duration::from_secs(60)),
                },
            ],
            retired: Vec::new(),
            peer_endpoints: vec![Vec::new(), endpoints_for_spec(spec)],
        }
    }

    #[test]
    fn failed_or_finished_worker_reports_status_and_is_not_reused_on_reconcile() {
        let spec = PeerSpec::Remote {
            label: HostId::new("lab").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: 1,
            }],
        };
        let mut manager = dead_worker_manager(&spec, true);

        // Spawn failure must surface as explicit PeerStatus::Reconnecting rather than silent Connecting.
        let updates = manager.drain_updates();
        assert!(updates.iter().any(|u| matches!(
            u,
            PeerUpdate::Status {
                host_idx: 1,
                status: PeerStatus::Reconnecting {
                    last_error: Some(msg),
                }
            } if msg.contains("failed to start peer worker")
        )));

        // A worker that demonstrated recovery resets `spawn_attempts` to 0 and respawns immediately,
        // while slot 1 respects its future backoff deadline.
        assert!(manager.retry_dead_workers());
        let slot0 = manager.workers.first().expect("slot 0");
        let slot0_id = slot0.slot_id;
        assert!(slot0_id >= 10 && slot0.handle.is_some());
        assert_eq!(slot0.spawn_attempts, 0);
        assert_eq!(manager.workers.get(1).map(|w| w.slot_id), Some(7));
        assert!(manager.workers.get(1).is_some_and(|w| w.handle.is_none()));

        // Once slot 1's backoff expires, retry_dead_workers respawns it without resetting attempts
        // until the respawned worker demonstrates recovery.
        if let Some(w1) = manager.workers.get_mut(1) {
            w1.next_retry_at = Some(
                Instant::now()
                    .checked_sub(Duration::from_millis(1))
                    .unwrap_or_else(Instant::now),
            );
        }
        assert!(manager.retry_dead_workers());
        assert!(manager.workers.get(1).is_some_and(|w| {
            w.slot_id > slot0_id && w.handle.is_some() && w.spawn_attempts == 1
        }));

        // And reconcile_registry also respawns dead workers when called directly.
        let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 1,
        };
        let reg = registry_from(&[("lab", &ep)]);
        if let Some(w1) = manager.workers.get_mut(1) {
            w1.handle = None;
        }
        let reconciled = manager
            .reconcile_registry(&session, &reg)
            .expect("reconcile")
            .expect("dead workers must trigger respawn");
        assert_eq!(reloaded_len(&reconciled), 2);
        assert!(manager.workers.iter().all(|w| w.handle.is_some()));
    }

    fn reloaded_len(plan: &LivePeerPlan) -> usize {
        plan.specs.len()
    }

    #[test]
    fn prematurely_exiting_worker_enters_exponential_backoff_until_recovery() {
        let spec = PeerSpec::Remote {
            label: HostId::new("lab").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: 1,
            }],
        };
        let mut manager = dead_worker_manager(&spec, false);

        // Slot 0 exited immediately without demonstrating recovery: first poll joins it and enters
        // backoff rather than tight-loop respawning.
        assert!(!manager.retry_dead_workers());
        let w0 = manager.workers.first().expect("slot 0");
        assert_eq!(w0.slot_id, 1);
        assert!(w0.handle.is_none());
        assert_eq!(w0.spawn_attempts, 1);
        assert!(w0.next_retry_at.is_some_and(|at| at > Instant::now()));

        // Very next poll must still hold off while backoff is active.
        assert!(!manager.retry_dead_workers());
        assert_eq!(manager.workers.first().map(|w| w.slot_id), Some(1));

        // Once backoff elapses, worker respawns while retaining `spawn_attempts == 1`.
        if let Some(w0) = manager.workers.first_mut() {
            w0.next_retry_at = Some(
                Instant::now()
                    .checked_sub(Duration::from_millis(1))
                    .unwrap_or_else(Instant::now),
            );
        }
        assert!(manager.retry_dead_workers());
        let respawned_id = manager.workers.first().expect("slot 0").slot_id;
        assert!(respawned_id >= 10);
        assert_eq!(manager.workers.first().map(|w| w.spawn_attempts), Some(1));

        // Simulate a second premature exit without recovery: backoff escalates to attempt 2 (>= 2s).
        if let Some(w0) = manager.workers.first_mut() {
            w0.stop.store(true, Ordering::Release);
            if let Some(h) = w0.handle.take() {
                let _ = h.join();
            }
            w0.recovered.store(false, Ordering::Release);
            w0.spawned_at = Instant::now();
            w0.handle = Some(finished_thread_handle());
            w0.next_retry_at = None;
        }
        let before_second_backoff = Instant::now();
        assert!(!manager.retry_dead_workers());
        let w0 = manager.workers.first().expect("slot 0");
        assert!(w0.handle.is_none());
        assert_eq!(w0.spawn_attempts, 2);
        assert!(
            w0.next_retry_at
                .is_some_and(|at| at >= before_second_backoff + Duration::from_millis(1_500))
        );
    }

    #[test]
    fn reconcile_registry_preserves_backoff_state_for_prematurely_exited_worker() {
        let lab_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 1,
        };
        let beta_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 2,
        };
        let spec = PeerSpec::Remote {
            label: HostId::new("lab").expect("id"),
            endpoints: vec![lab_ep.clone()],
        };
        let mut manager = dead_worker_manager(&spec, true);
        // Let slot 0 stay alive by respawning it first, then put slot 1 (`lab`) into premature exit.
        assert!(manager.retry_dead_workers());
        if let Some(w1) = manager.workers.get_mut(1) {
            w1.handle = Some(finished_thread_handle());
            w1.recovered.store(false, Ordering::Release);
            w1.spawned_at = Instant::now();
            w1.spawn_attempts = 1;
            w1.next_retry_at = None;
        }

        let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let reg_lab = registry_from(&[("lab", &lab_ep)]);

        // Reconciling an unchanged registry transitions the prematurely exited worker into backoff
        // (attempts 1 -> 2, deadline in future) and returns Ok(None) without immediate respawn.
        assert!(
            manager
                .reconcile_registry(&session, &reg_lab)
                .expect("unchanged reconcile")
                .is_none()
        );
        let w1_after_unchanged = manager.workers.get(1).expect("slot 1");
        let saved_slot_id = w1_after_unchanged.slot_id;
        let saved_deadline = w1_after_unchanged.next_retry_at.expect("backoff deadline");
        assert!(w1_after_unchanged.handle.is_none());
        assert_eq!(w1_after_unchanged.spawn_attempts, 2);
        assert!(saved_deadline > Instant::now());

        // Adding an unrelated host `beta` triggers reconciliation, yet `lab` must retain its exact
        // backoff state (`slot_id`, `spawn_attempts`, `next_retry_at`, no live handle) instead of
        // immediately respawning with `spawn_attempts == 0`.
        let reg_with_beta = registry_from(&[("lab", &lab_ep), ("beta", &beta_ep)]);
        let plan = manager
            .reconcile_registry(&session, &reg_with_beta)
            .expect("unrelated reconcile")
            .expect("plan changed for beta");
        assert_eq!(plan.specs.len(), 3);
        let w1_after_beta = manager.workers.get(1).expect("slot 1");
        assert_eq!(w1_after_beta.slot_id, saved_slot_id);
        assert!(w1_after_beta.handle.is_none());
        assert_eq!(w1_after_beta.spawn_attempts, 2);
        assert_eq!(w1_after_beta.next_retry_at, Some(saved_deadline));
        assert!(manager.workers.get(2).is_some_and(|w| w.handle.is_some()));
    }

    #[test]
    fn reconcile_peers_directly_transitions_finished_worker_into_backoff_without_immediate_respawn()
    {
        let lab_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 1,
        };
        let spec = PeerSpec::Remote {
            label: HostId::new("lab").expect("id"),
            endpoints: vec![lab_ep],
        };
        let mut manager = dead_worker_manager(&spec, true);
        assert!(manager.retry_dead_workers());
        if let Some(w1) = manager.workers.get_mut(1) {
            w1.handle = Some(finished_thread_handle());
            w1.recovered.store(false, Ordering::Release);
            w1.spawned_at = Instant::now();
            w1.spawn_attempts = 1;
            w1.next_retry_at = None;
        }
        let saved_slot_id = manager.workers.get(1).expect("slot 1").slot_id;
        let specs: Vec<PeerSpec> = manager.workers.iter().map(|w| w.spec.clone()).collect();
        let origins: Vec<PeerOrigin> = manager.workers.iter().map(|w| w.origin.clone()).collect();

        // Calling `reconcile_peers_with_origins` directly must snapshot the finished handle once,
        // transition it into backoff (`spawn_attempts == 2`, `handle == None`), and reuse it
        // rather than respawning with `attempts = 0`.
        manager.reconcile_peers_with_origins(specs, origins);
        let w1 = manager.workers.get(1).expect("slot 1");
        assert_eq!(w1.slot_id, saved_slot_id);
        assert!(w1.handle.is_none());
        assert_eq!(w1.spawn_attempts, 2);
        assert!(w1.next_retry_at.is_some_and(|at| at > Instant::now()));
    }

    #[test]
    fn reconcile_peers_with_snapshots_ignores_worker_exit_after_lifecycle_snapshot() {
        let lab_ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 1,
        };
        let spec = PeerSpec::Remote {
            label: HostId::new("lab").expect("id"),
            endpoints: vec![lab_ep],
        };
        let mut manager = dead_worker_manager(&spec, true);
        let (exit_tx, exit_rx) = mpsc::channel::<()>();
        let gated_handle = thread::spawn(move || {
            let _ = exit_rx.recv();
        });
        if let Some(w1) = manager.workers.get_mut(1) {
            w1.handle = Some(gated_handle);
            w1.recovered.store(false, Ordering::Release);
            w1.spawned_at = Instant::now();
            w1.spawn_attempts = 1;
            w1.next_retry_at = None;
        }
        let saved_slot_id = manager.workers.get(1).expect("slot 1").slot_id;
        let specs: Vec<PeerSpec> = manager.workers.iter().map(|w| w.spec.clone()).collect();
        let origins: Vec<PeerOrigin> = manager.workers.iter().map(|w| w.origin.clone()).collect();

        // Capture lifecycle snapshot while slot 1 is still alive, then let the thread exit
        // BEFORE `reconcile_peers_with_snapshots` makes its reuse/respawn decision.
        let now = Instant::now();
        let old_workers: Vec<Option<(WorkerEntry, WorkerLifecycle)>> = manager
            .workers
            .drain(..)
            .map(|mut w| {
                let state = w.snapshot_lifecycle(now);
                Some((w, state))
            })
            .collect();
        assert_eq!(
            old_workers.get(1).and_then(|e| e.as_ref().map(|(_, s)| *s)),
            Some(WorkerLifecycle::Alive)
        );
        drop(exit_tx);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let finished = old_workers
                .get(1)
                .and_then(|e| e.as_ref())
                .is_some_and(|(w, _)| !w.is_alive());
            if finished {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            old_workers
                .get(1)
                .and_then(|e| e.as_ref())
                .is_some_and(|(w, _)| !w.is_alive()),
            "worker thread must have finished before reconciliation decision"
        );

        // Reconciliation must trust the `WorkerLifecycle::Alive` snapshot without re-polling
        // `is_alive()`, reusing slot 1 instead of respawning it immediately with `attempts = 0`.
        manager.reconcile_peers_with_snapshots(specs, origins, old_workers);
        let w1 = manager.workers.get(1).expect("slot 1");
        assert_eq!(w1.slot_id, saved_slot_id);
        assert_eq!(w1.spawn_attempts, 1);

        // Subsequent retry pass cleanly observes the finished handle and enters backoff.
        assert!(!manager.retry_dead_workers());
        let w1_after = manager.workers.get(1).expect("slot 1");
        assert_eq!(w1_after.slot_id, saved_slot_id);
        assert!(w1_after.handle.is_none());
        assert_eq!(w1_after.spawn_attempts, 2);
        assert!(w1_after.next_retry_at.is_some_and(|at| at > Instant::now()));
    }

    #[test]
    fn explicit_host_uri_stays_pinned_when_saved_host_with_same_endpoint_changes() {
        let ep_a = Endpoint::Tcp {
            host: String::from("10.0.0.10"),
            port: 47621,
        };
        let ep_b = Endpoint::Tcp {
            host: String::from("10.0.0.20"),
            port: 47621,
        };
        let reg_a = registry_from(&[("lab", &ep_a)]);
        let session = LiveSessionConfig::new(
            Some(String::from("tcp://10.0.0.10:47621")),
            Vec::new(),
            false,
            1_000,
        );

        // Launching `-S tcp://10.0.0.10:47621` while saved `lab` already uses `ep_a` keeps the
        // explicit `-S` target on its own `CliAdHoc` origin rather than collapsing onto `Registry`.
        let init = session.build_initial_plan(&reg_a).expect("init");
        assert_eq!(init.active_idx, 2);
        assert_eq!(
            init.origins.get(1),
            Some(&PeerOrigin::Registry {
                key: HostId::new("lab").expect("lab"),
            })
        );
        assert_eq!(
            init.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep_a.clone()],
            })
        );

        // Editing saved `lab` from `ep_a` -> `ep_b` updates `lab` at slot 1 while keeping the
        // explicit `-S` target pinned to `ep_a` (`CliAdHoc`) at slot 2.
        let reg_b = registry_from(&[("lab", &ep_b)]);
        let reloaded = session.rebuild_plan_for_reload(&reg_b).expect("reload");
        assert_eq!(reloaded.active_idx, 2);
        assert!(matches!(
            reloaded.specs.get(1),
            Some(PeerSpec::Remote { label, endpoints })
                if label.as_str() == "lab" && endpoints == &vec![ep_b]
        ));
        assert_eq!(
            reloaded.origins.get(2),
            Some(&PeerOrigin::CliAdHoc {
                endpoints: vec![ep_a.clone()],
            })
        );
        assert!(matches!(
            reloaded.specs.get(2),
            Some(PeerSpec::Remote { endpoints, .. }) if endpoints == &vec![ep_a]
        ));
    }

    #[test]
    fn probe_endpoints_error_redacts_private_paths_and_credentials() {
        let secret_unix =
            Endpoint::parse("unix:///private/secret-token-dir/barod.sock").expect("unix endpoint");
        let err = probe_endpoints(&[secret_unix]).expect_err("unreachable unix");
        let text = err.to_string();
        assert!(!text.contains("secret-token-dir"), "leaked path: {text}");
        assert!(text.contains("unix"), "expected transport name: {text}");
    }

    #[test]
    fn fetch_history_legacy_fallback_shares_single_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind slow legacy");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let fallback_seen = Arc::new(AtomicBool::new(false));
        let fallback_seen_srv = Arc::clone(&fallback_seen);
        let (ready_tx, ready_rx) = mpsc::channel();

        let srv = thread::spawn(move || {
            let _ = ready_tx.send(());
            if let Some(mut sock) =
                accept_tcp_with_stop(&listener, &stop_srv, Duration::from_secs(2))
                && let Ok(Some(ClientRequest::Ping { nonce })) =
                    read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(1),
                        Some(&stop_srv),
                    )
            {
                thread::sleep(Duration::from_millis(300));
                let _ = write_frame(
                    &mut sock,
                    &ServerMessage::Pong {
                        nonce,
                        server_ts_ms: 1,
                    },
                );
                let _ = read_frame_bounded::<_, ClientRequest>(
                    &mut sock,
                    Duration::from_secs(1),
                    Some(&stop_srv),
                );
            }
            if let Some(_sock2) = accept_tcp_with_stop(&listener, &stop_srv, Duration::from_secs(2))
            {
                fallback_seen_srv.store(true, Ordering::Release);
                let hold_until = Instant::now() + Duration::from_secs(5);
                while !stop_srv.load(Ordering::Acquire) && Instant::now() < hold_until {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: addr.port(),
        };
        let _ = ready_rx.recv_timeout(Duration::from_secs(2));
        let t0 = Instant::now();
        let err = fetch_history_summary_with_timeout(&[ep], None, None, Duration::from_millis(700))
            .expect_err("slow history fallback must hit shared deadline");
        let elapsed = t0.elapsed();
        stop.store(true, Ordering::Release);
        srv.join().expect("server joined");
        assert!(
            fallback_seen.load(Ordering::Acquire),
            "legacy fallback reconnect must occur before shared deadline"
        );
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got {err}"
        );
        assert!(
            elapsed < Duration::from_millis(950),
            "history fallback exceeded shared single deadline: {elapsed:?}"
        );
    }

    fn mock_pair_endpoint(ch: &str) -> Endpoint {
        Endpoint::Pair {
            endpoint_id: ch.repeat(64),
            relay_url: None,
            host_id: None,
            direct_addrs: Vec::new(),
        }
    }

    #[test]
    fn pair_endpoint_enforces_shared_absolute_deadline_on_trickling_backfill() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind trickling pair");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let snap = SimCollector::new(7).collect().expect("sim snap");

        let srv = thread::spawn(move || {
            let rd = Duration::from_secs(1);
            // Reject both WindowCompressed and Window before serving legacy RequestBackfill.
            for _ in 0..2 {
                if let Some(mut s) =
                    accept_tcp_with_stop(&listener, &stop_srv, Duration::from_secs(2))
                    && let Ok(Some(ClientRequest::Ping { nonce })) =
                        read_frame_bounded::<_, ClientRequest>(&mut s, rd, Some(&stop_srv))
                {
                    let _ = write_frame(
                        &mut s,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 1,
                        },
                    );
                    let _ = read_frame_bounded::<_, ClientRequest>(&mut s, rd, Some(&stop_srv));
                }
            }
            if let Some(mut s2) = accept_tcp_with_stop(&listener, &stop_srv, Duration::from_secs(2))
                && let Ok(Some(ClientRequest::RequestBackfill { .. })) =
                    read_frame_bounded::<_, ClientRequest>(&mut s2, rd, Some(&stop_srv))
            {
                let _ = write_frame(
                    &mut s2,
                    &ServerMessage::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        host_id: snap.host.id.clone(),
                        history_len: 10,
                        history_capacity: 60,
                        tick_ms: 1_000,
                    },
                );
                for step in 0..15_u64 {
                    if stop_srv.load(Ordering::Acquire) {
                        break;
                    }
                    let mut frame_snap = snap.clone();
                    frame_snap.timestamp_ms += step * 1_000;
                    let frame = baro_core::protocol::StreamFrame::Full(Box::new(frame_snap));
                    if write_frame(
                        &mut s2,
                        &ServerMessage::Backfill {
                            frames: vec![frame],
                            done: false,
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(80));
                }
            }
        });

        let pair_ep = mock_pair_endpoint("b");
        let t0 = Instant::now();
        let err = fetch_backfill_window_with_connector(
            std::slice::from_ref(&pair_ep),
            None,
            None,
            None,
            Duration::from_millis(280),
            |_, _, dl| {
                let s = TcpStream::connect_timeout(
                    &addr,
                    dl.saturating_duration_since(Instant::now()),
                )?;
                Ok((BarodStream::Tcp(s), String::from("pair")))
            },
        )
        .expect_err("trickling pair:// backfill must fail at shared deadline");
        let elapsed = t0.elapsed();
        stop.store(true, Ordering::Release);
        srv.join().expect("trickling server joined");
        assert!(
            err.to_string().contains("timed out") || err.to_string().contains("deadline"),
            "expected deadline timeout error, got {err}"
        );
        assert!(
            elapsed < Duration::from_millis(750),
            "pair:// trickling backfill exceeded shared absolute deadline: {elapsed:?}"
        );
    }

    #[test]
    fn read_backfill_frames_rejects_large_host_id_delta_amplification() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind amp");
        let addr = listener.local_addr().expect("addr");
        let mut sim = SimCollector::new(7);
        let mut base = sim.collect().expect("base snap");
        base.host.id = HostId::new("h".repeat(1_024 * 1_024)).expect("1 MiB host_id");

        let srv = thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let _ = sock.set_write_timeout(Some(Duration::from_secs(3)));
            let mut enc = baro_core::protocol::DeltaEncoder::new();
            let first_frame = enc.encode(&base);
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: vec![first_frame],
                    done: false,
                },
            );
            // Send 140 tiny deltas (~100 B wire each) that amplify to >140 MiB via host.id clones.
            let mut deltas = Vec::with_capacity(140);
            for step in 1..=140_u64 {
                let mut next = base.clone();
                next.timestamp_ms = base.timestamp_ms.saturating_add(step * 1_000);
                deltas.push(enc.encode(&next));
            }
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: deltas,
                    done: true,
                },
            );
        });

        let sock = TcpStream::connect(addr).expect("connect amp");
        let mut stream = BarodStream::Tcp(sock);
        let res = read_backfill_frames_with_deadline(
            &mut stream,
            Some(Instant::now() + Duration::from_secs(5)),
            None,
        );
        let _ = srv.join();
        let Err(RpcStreamError::Retryable(err)) = res else {
            assert!(
                matches!(res, Err(RpcStreamError::Retryable(_))),
                "expected memory-limit rejection, got {res:?}"
            );
            return;
        };
        assert!(
            err.to_string().contains("memory limit"),
            "expected memory limit error, got {err}"
        );
    }

    #[test]
    fn typed_permission_denied_connect_failure_is_terminal_without_dialing_second_endpoint() {
        let backup = std::net::TcpListener::bind("127.0.0.1:0").expect("bind backup");
        backup.set_nonblocking(true).expect("nonblocking");
        let backup_addr = backup.local_addr().expect("addr");
        let dialed_second = Arc::new(AtomicUsize::new(0));
        let dialed_second_srv = Arc::clone(&dialed_second);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while !stop_srv.load(Ordering::Acquire) && Instant::now() < until {
                match backup.accept() {
                    Ok((_s, _)) => {
                        let _ = dialed_second_srv.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let ep_pair = Endpoint::Pair {
            endpoint_id: "d".repeat(64),
            relay_url: None,
            host_id: None,
            direct_addrs: Vec::new(),
        };
        let ep_tcp = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: backup_addr.port(),
        };
        let err = fetch_history_summary_with_connector(
            &[ep_pair, ep_tcp],
            None,
            None,
            Duration::from_secs(2),
            |ep, _, _| {
                if matches!(ep, Endpoint::Pair { .. }) {
                    Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "remote_pairing_enabled is false",
                    ))
                } else {
                    let s = TcpStream::connect(backup_addr)?;
                    Ok((BarodStream::Tcp(s), String::from("tcp")))
                }
            },
        )
        .expect_err("PermissionDenied connect must fail immediately");
        stop.store(true, Ordering::Release);
        let _ = srv.join();
        assert!(err.to_string().contains("remote_pairing_enabled is false"));
        assert_eq!(
            dialed_second.load(Ordering::Acquire),
            0,
            "second endpoint must never be dialed after PermissionDenied"
        );

        // Verify legacy_probe_on_stream preserves ServerMessage::Error on Ping as Terminal.
        let lp = std::net::TcpListener::bind("127.0.0.1:0").expect("bind legacy err");
        let lp_addr = lp.local_addr().expect("addr");
        let lp_h = thread::spawn(move || {
            if let Ok((mut s, _)) = lp.accept() {
                let _ =
                    read_frame_bounded::<_, ClientRequest>(&mut s, Duration::from_secs(1), None);
                let _ = write_frame(
                    &mut s,
                    &ServerMessage::Error {
                        message: String::from("permission_denied: peer_revoked"),
                    },
                );
            }
        });
        let mut s = BarodStream::Tcp(TcpStream::connect(lp_addr).expect("connect lp"));
        let probe_res =
            legacy_probe_on_stream(&mut s, "tcp", Some(Instant::now() + Duration::from_secs(2)));
        let _ = lp_h.join();
        assert!(
            matches!(
                probe_res,
                Err(RpcStreamError::Terminal(ref e)) if e.to_string().contains("peer_revoked")
            ),
            "expected terminal policy error from legacy probe, got {probe_res:?}"
        );
    }

    fn build_dense_preseed(
        sim: &mut SimCollector,
        frames: usize,
        procs: u32,
    ) -> Vec<SystemSnapshot> {
        let workers: Vec<baro_core::types::ProcessSample> = (0..procs)
            .filter_map(|i| {
                Some(baro_core::types::ProcessSample {
                    pid: baro_core::types::Pid::new(4_000 + i)?,
                    ppid: 1,
                    name: Arc::from("w"),
                    cmdline: Arc::from("w"),
                    cwd: None,
                    session_tag: None,
                    cpu_pct: baro_core::types::NonNegF32::new(if i < 5 { 8.0 } else { 0.0 }),
                    rss: baro_core::types::Bytes(8_000_000),
                    vram: baro_core::types::Bytes(0),
                    io_bytes_per_sec: 0,
                })
            })
            .collect();
        let mut out = Vec::with_capacity(frames);
        for _ in 0..frames {
            if let Ok(mut snap) = sim.collect() {
                snap.processes.clone_from(&workers);
                out.push(snap);
            }
        }
        out
    }

    #[test]
    fn pair_endpoint_negotiates_history_queries_preserving_compaction() {
        let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
        let preseed = build_dense_preseed(&mut sim, 100, 64);
        let server = crate::server::DaemonServer::spawn(
            sim,
            crate::server::DaemonConfig {
                tick_ms: 60_000,
                history_capacity: NonZeroUsize::MIN.saturating_add(149),
                preseed,
                ..crate::server::DaemonConfig::default()
            },
        )
        .expect("spawn modern daemon");
        let (addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
        let pair_ep = mock_pair_endpoint("e");
        let dial = |_: &Endpoint, _: Option<&[SocketAddr]>, dl: Instant| {
            let s =
                TcpStream::connect_timeout(&addr, dl.saturating_duration_since(Instant::now()))?;
            Ok((BarodStream::Tcp(s), String::from("pair")))
        };

        let summary = fetch_history_summary_with_connector(
            std::slice::from_ref(&pair_ep),
            None,
            None,
            Duration::from_secs(3),
            dial,
        )
        .expect("pair summary");
        assert_eq!(summary.sample_count, 100);
        assert!(summary.samples.first().is_some_and(|r| r.partial));
        assert!(summary.samples.last().is_some_and(|r| !r.partial));

        let peak = fetch_history_pair_with_connector(
            std::slice::from_ref(&pair_ep),
            0x4850_454B,
            HistoryQuery::PeakPair,
            Duration::from_secs(3),
            dial,
            peak_pair_from_legacy_frames,
        )
        .expect("pair peak");
        let exact = fetch_history_pair_with_connector(
            std::slice::from_ref(&pair_ep),
            0x4845_5854,
            HistoryQuery::ExactPair {
                from_ms: peak.before.timestamp_ms,
                to_ms: peak.after.timestamp_ms,
            },
            Duration::from_secs(3),
            dial,
            |frames| {
                exact_pair_from_legacy_frames(
                    frames,
                    peak.before.timestamp_ms,
                    peak.after.timestamp_ms,
                )
            },
        )
        .expect("pair exact");
        assert_eq!(exact.before.timestamp_ms, peak.before.timestamp_ms);

        let win = fetch_backfill_window_with_connector(
            std::slice::from_ref(&pair_ep),
            None,
            None,
            None,
            Duration::from_secs(3),
            dial,
        )
        .expect("pair window");
        assert!(win.session_meta.is_some());
        assert!(
            win.frames
                .first()
                .is_some_and(|f| f.compacted_omitted_procs > 0)
        );
        assert!(
            win.frames
                .last()
                .is_some_and(|f| f.compacted_omitted_procs == 0)
        );

        server.shutdown();
        let _ = accept_h.join();
    }

    #[test]
    fn resolve_tcp_addrs_cancels_promptly_while_resolver_blocks() {
        static CANCEL_DNS_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_t = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            cancel_t.store(true, Ordering::Release);
        });
        let t0 = Instant::now();
        let err = resolve_tcp_addrs_with_limits_cancel(
            "stalled.invalid",
            47621,
            Instant::now() + Duration::from_secs(3),
            Some(&cancel),
            &CANCEL_DNS_SLOTS,
            2,
            move |_| {
                thread::sleep(Duration::from_secs(3));
                Ok(vec![SocketAddr::from(([127, 0, 0, 1], 47621))])
            },
        )
        .expect_err("cancelled DNS lookup must abort promptly");
        let elapsed = t0.elapsed();
        let _ = trigger.join();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(
            elapsed < Duration::from_millis(500),
            "DNS cancel stalled: {elapsed:?}"
        );
    }

    #[test]
    fn connect_tcp_addr_cancels_promptly_while_connect_blocks() {
        static CANCEL_TCP_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_t = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            cancel_t.store(true, Ordering::Release);
        });
        let addr = SocketAddr::from(([127, 0, 0, 1], 47621));
        let t0 = Instant::now();
        let err = connect_tcp_addr_with_connector_cancel(
            "127.0.0.1",
            47621,
            addr,
            Instant::now() + Duration::from_secs(3),
            Some(&cancel),
            &CANCEL_TCP_SLOTS,
            2,
            |_, _| {
                thread::sleep(Duration::from_secs(3));
                Err(io::Error::new(ErrorKind::TimedOut, "simulated hang"))
            },
        )
        .expect_err("cancelled TCP connect must abort promptly");
        let elapsed = t0.elapsed();
        let _ = trigger.join();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(
            elapsed < Duration::from_millis(500),
            "TCP connect cancel stalled: {elapsed:?}"
        );
    }

    #[test]
    fn streaming_latest_backfill_enforces_frame_limit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let frames = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(4);
        let srv = thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let wire = frames
                .into_iter()
                .map(|s| baro_core::protocol::StreamFrame::Full(Box::new(s)))
                .collect();
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: wire,
                    done: true,
                },
            );
        });
        let tcp = TcpStream::connect(addr).expect("connect");
        let mut stream = BarodStream::Tcp(tcp);
        let err = read_streaming_latest_backfill_with_limits(
            &mut stream,
            Some(Instant::now() + Duration::from_secs(2)),
            None,
            3,
            MAX_CLIENT_BACKFILL_ESTIMATED_BYTES,
        )
        .expect_err("exceeding frame limit must fail");
        let _ = srv.join();
        assert!(
            matches!(err, RpcStreamError::Retryable(CollectError::Parse(ref msg)) if msg.contains("backfill frame count exceeds client limit")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn streaming_latest_backfill_enforces_cumulative_delta_memory_limit() {
        use baro_core::protocol::{ProcessMeta, SnapshotDelta, StreamFrame};
        use baro_core::types::{Pid, ProcessSample};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = SimCollector::with_scenario(7, SimScenario::MlDataloader)
            .preseed_history(1)
            .pop()
            .expect("base snapshot");
        let base_bytes = estimate_snapshot_bytes(&base);
        let max_bytes = base_bytes.saturating_mul(2).saturating_add(4_096);

        let delta = SnapshotDelta {
            timestamp_ms: base.timestamp_ms.saturating_add(1_000),
            uptime_secs: base.host.uptime_secs.saturating_add(1),
            cpu: base.cpu.clone(),
            memory: base.memory.clone(),
            gpus: base.gpus.clone(),
            storage: base.storage.clone(),
            network: base.network.clone(),
            frame: base.frame.clone(),
            collector_duration_us: base.collector_duration_us,
            meta_upserts: (0..12)
                .map(|i| ProcessMeta {
                    pid: Pid::new(90_000 + i).expect("valid pid"),
                    ppid: 0,
                    name: Arc::from("worker"),
                    cmdline: Arc::from("x".repeat(1_024)),
                    cwd: None,
                    session_tag: None,
                })
                .collect(),
            metric_updates: Vec::new(),
            removed_pids: Vec::new(),
            cgroups: Vec::new(),
        };
        let _ = std::mem::size_of::<ProcessSample>();
        let srv = thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: vec![
                        StreamFrame::Full(Box::new(base)),
                        StreamFrame::Delta(Box::new(delta)),
                    ],
                    done: true,
                },
            );
        });
        let tcp = TcpStream::connect(addr).expect("connect");
        let mut stream = BarodStream::Tcp(tcp);
        let err = read_streaming_latest_backfill_with_limits(
            &mut stream,
            Some(Instant::now() + Duration::from_secs(2)),
            None,
            16,
            max_bytes,
        )
        .expect_err("cumulative delta memory growth must fail");
        let _ = srv.join();
        assert!(
            matches!(err, RpcStreamError::Retryable(CollectError::Parse(ref msg)) if msg.contains("backfill decoded payload exceeds client memory limit")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn pair_endpoint_falls_back_sequentially_on_legacy_peer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind legacy pair");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let frames = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(6);
        let srv = thread::spawn(move || {
            let rd = Duration::from_secs(2);
            // Reject both WindowCompressed and Window before serving legacy RequestBackfill.
            for _ in 0..2 {
                if let Some(mut s) = accept_tcp_with_stop(&listener, &stop_srv, rd)
                    && let Ok(Some(ClientRequest::Ping { nonce })) =
                        read_frame_bounded::<_, ClientRequest>(&mut s, rd, Some(&stop_srv))
                {
                    let _ = write_frame(
                        &mut s,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 1,
                        },
                    );
                    let _ = read_frame_bounded::<_, ClientRequest>(&mut s, rd, Some(&stop_srv));
                    drop(s);
                }
            }
            if let Some(mut s2) = accept_tcp_with_stop(&listener, &stop_srv, rd)
                && let Ok(Some(ClientRequest::RequestBackfill { .. })) =
                    read_frame_bounded::<_, ClientRequest>(&mut s2, rd, Some(&stop_srv))
            {
                let host_id = frames
                    .first()
                    .map_or_else(HostId::localhost, |f| f.host.id.clone());
                let _ = write_frame(
                    &mut s2,
                    &ServerMessage::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        host_id,
                        history_len: frames.len(),
                        history_capacity: 60,
                        tick_ms: 1_000,
                    },
                );
                let wire: Vec<_> = frames
                    .into_iter()
                    .map(|s| baro_core::protocol::StreamFrame::Full(Box::new(s)))
                    .collect();
                let _ = write_frame(
                    &mut s2,
                    &ServerMessage::Backfill {
                        frames: wire,
                        done: true,
                    },
                );
            }
        });

        let pair_ep = mock_pair_endpoint("f");
        let win = fetch_backfill_window_with_connector(
            std::slice::from_ref(&pair_ep),
            None,
            None,
            Some(3),
            Duration::from_secs(3),
            |_, _, dl| {
                let s = TcpStream::connect_timeout(
                    &addr,
                    dl.saturating_duration_since(Instant::now()),
                )?;
                Ok((BarodStream::Tcp(s), String::from("pair")))
            },
        )
        .expect("legacy pair fallback must succeed");
        stop.store(true, Ordering::Release);
        let _ = srv.join();
        assert!(win.session_meta.is_none());
        assert_eq!(win.frames.len(), 3);
    }

    #[test]
    fn local_auth_ready_distinguishes_live_wrong_secret_and_stale_files() {
        let dir = std::env::temp_dir().join(format!("bready_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let auth_path = dir.join("barod-local.auth");
        let sim = SimCollector::with_scenario(1, SimScenario::MlDataloader);
        let server =
            crate::server::DaemonServer::spawn(sim, crate::server::DaemonConfig::default())
                .expect("spawn");
        let (addr, handle) = server
            .serve_local_tcp_authenticated(&auth_path)
            .expect("serve auth");
        assert!(local_auth_ready(&auth_path));

        // Wrong secret on the live port must fail readiness.
        let bad_secret = dir.join("bad-local.auth");
        std::fs::write(
            &bad_secret,
            format!(
                r#"{{"addr":"{addr}","token":"0000000000000000000000000000000000000000000000000000000000000000"}}"#
            ),
        )
        .expect("write bad");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&bad_secret, std::fs::Permissions::from_mode(0o600))
                .expect("chmod");
        }
        assert!(!local_auth_ready(&bad_secret));

        let saved = std::fs::read_to_string(&auth_path).expect("read auth");
        server.shutdown();
        let _ = handle.join();

        // Stale auth file pointing at the closed port must fail readiness.
        std::fs::write(&auth_path, saved).expect("restore stale");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod stale");
        }
        assert!(!local_auth_ready(&auth_path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tasklist_liveness_parser_handles_running_reused_exited_and_unknown() {
        let pid = NonZeroU32::new(4242).expect("pid");
        let self_pid = 9001;
        assert_eq!(
            parse_windows_tasklist_barod_liveness(
                "\"barod.exe\",\"4242\",\"Console\",\"1\",\"12,344 K\"\n\"baro.exe\",\"9001\",\"Console\",\"1\",\"8,000 K\"",
                pid,
                self_pid,
            ),
            WindowsPidLiveness::Running
        );
        assert_eq!(
            parse_windows_tasklist_barod_liveness(
                "\"BAROD.EXE\",\"4242\",\"Console\",\"1\",\"12,344 K\"\n\"baro.exe\",\"9001\",\"Console\",\"1\",\"8,000 K\"",
                pid,
                self_pid,
            ),
            WindowsPidLiveness::Running
        );
        assert_eq!(
            parse_windows_tasklist_barod_liveness(
                "\"notepad.exe\",\"4242\",\"Console\",\"1\",\"8,000 K\"\n\"baro.exe\",\"9001\",\"Console\",\"1\",\"8,000 K\"",
                pid,
                self_pid,
            ),
            WindowsPidLiveness::Exited
        );
        assert_eq!(
            parse_windows_tasklist_barod_liveness(
                "\"baro.exe\",\"9001\",\"Console\",\"1\",\"8,000 K\"\n",
                pid,
                self_pid,
            ),
            WindowsPidLiveness::Exited
        );
        assert_eq!(
            parse_windows_tasklist_barod_liveness(
                "INFO: No tasks are running which match the specified criteria.",
                pid,
                self_pid,
            ),
            WindowsPidLiveness::Unknown
        );
        assert_eq!(
            parse_windows_tasklist_barod_liveness("Error: access denied", pid, self_pid),
            WindowsPidLiveness::Unknown
        );
        assert_eq!(
            parse_windows_tasklist_barod_liveness("", pid, self_pid),
            WindowsPidLiveness::Unknown
        );
    }

    #[test]
    fn remove_pid_file_if_matches_preserves_replacement_pid() {
        let dir = std::env::temp_dir().join(format!("bpidmatch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let pid_file = dir.join("barod.pid");
        std::fs::write(&pid_file, "2002\n").expect("write");

        assert!(!remove_pid_file_if_matches(&pid_file, 1001).expect("mismatch"));
        assert_eq!(std::fs::read_to_string(&pid_file).expect("kept"), "2002\n");
        assert!(remove_pid_file_if_matches(&pid_file, 2002).expect("match"));
        assert!(!pid_file.exists());
        assert!(!remove_pid_file_if_matches(&pid_file, 2002).expect("missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_tcp_listener_closed_distinguishes_bound_from_refused() {
        let timeout = if cfg!(unix) {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(3)
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        assert!(!crate::server::is_tcp_listener_closed_within(addr, timeout));
        drop(listener);
        assert!(crate::server::is_tcp_listener_closed_within(addr, timeout));
    }

    #[test]
    fn stop_authenticated_local_tcp_and_wait_times_out_when_companion_stays_open() {
        let dir = std::env::temp_dir().join(format!("bstopto_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let auth_path = dir.join("barod-local.auth");
        let companion = std::net::TcpListener::bind("127.0.0.1:0").expect("companion");
        let companion_addr = companion.local_addr().expect("companion addr");

        let sim = SimCollector::with_scenario(2, SimScenario::MlDataloader);
        let server =
            crate::server::DaemonServer::spawn(sim, crate::server::DaemonConfig::default())
                .expect("spawn");
        let (_addr, handle) = server
            .serve_local_tcp_authenticated(&auth_path)
            .expect("serve auth");

        let err = stop_authenticated_local_tcp_and_wait(
            &auth_path,
            Some(companion_addr),
            Duration::from_millis(150),
        )
        .expect_err("must time out while companion remains open");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        let _ = handle.join();
        drop(companion);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_auth_fetch_marks_post_connect_errors_substantive_not_unreachable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut secret = [0_u8; 32];
                let _ = s.read_exact(&mut secret);
                let _ =
                    read_frame_bounded::<_, ClientRequest>(&mut s, Duration::from_secs(2), None);
                let _ = write_frame(
                    &mut s,
                    &ServerMessage::Pong {
                        nonce: 0x4449_4147,
                        server_ts_ms: 1,
                    },
                );
                let _ = s.write_all(&[0_u8, 0_u8, 0_u8, 8_u8, 0xff_u8, 0xff_u8]);
                let _ = s.flush();
            }
        });
        let auth = crate::server::LocalTcpAuth {
            addr,
            secret: [7_u8; 32],
        };
        let err = fetch_local_authenticated_diagnostics_with_auth(&auth, 8, None)
            .expect_err("malformed reply must fail");
        assert!(
            matches!(err, LocalAuthFetchError::Substantive(_)),
            "expected Substantive, got {err:?}"
        );
        let _ = srv.join();

        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed");
        let closed_addr = closed_listener.local_addr().expect("closed addr");
        drop(closed_listener);
        let closed_auth = crate::server::LocalTcpAuth {
            addr: closed_addr,
            secret: [7_u8; 32],
        };
        let closed_err = fetch_local_authenticated_diagnostics_with_auth(&closed_auth, 8, None)
            .expect_err("closed port must fail");
        assert!(
            matches!(closed_err, LocalAuthFetchError::ConnectUnreachable(_)),
            "expected ConnectUnreachable, got {closed_err:?}"
        );
    }

    #[test]
    fn reconnect_worker_error_does_not_stack_collector_or_protocol_prefixes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let rd = Duration::from_secs(2);
            if let Some(mut s) = accept_tcp_with_stop(&listener, &stop_srv, rd) {
                let _ = read_frame_bounded::<_, ClientRequest>(&mut s, rd, Some(&stop_srv));
                let _ = write_frame(
                    &mut s,
                    &ServerMessage::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        host_id: HostId::new("trunc-peer").expect("id"),
                        tick_ms: 1_000,
                        history_len: 0,
                        history_capacity: 10,
                    },
                );
                let _ = write_frame(
                    &mut s,
                    &ServerMessage::Backfill {
                        frames: Vec::new(),
                        done: true,
                    },
                );
                let _ = s.write_all(&[0_u8, 0_u8, 0_u8, 32_u8, 1_u8, 2_u8]);
                let _ = s.flush();
            }
        });
        let ep = Endpoint::parse(&format!("tcp://{addr}")).expect("ep");
        let manager = MultiHostManager::start(vec![PeerSpec::Remote {
            label: HostId::new("trunc-peer").expect("id"),
            endpoints: vec![ep],
        }]);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_msg = None;
        while Instant::now() < deadline && saw_msg.is_none() {
            for upd in manager.drain_updates() {
                if let PeerUpdate::Status {
                    status:
                        PeerStatus::Reconnecting {
                            last_error: Some(msg),
                        },
                    ..
                } = upd
                {
                    saw_msg = Some(msg);
                    break;
                }
            }
            if saw_msg.is_none() {
                thread::sleep(Duration::from_millis(20));
            }
        }
        stop.store(true, Ordering::Release);
        drop(manager);
        let _ = srv.join();
        let msg = saw_msg.expect("expected Reconnecting last_error");
        assert!(
            !msg.contains("collector I/O error:") && !msg.contains("protocol I/O error:"),
            "stacked prefix in reconnect banner: {msg}"
        );
    }
}
