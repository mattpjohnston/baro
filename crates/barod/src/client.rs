use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use baro_collectors::NativeCollector;
use baro_core::collector::{CollectError, Collector};
use baro_core::history::{
    AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, compact_snapshot_processes,
};
use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus, validate_ssh_components};
use baro_core::pairing::{
    ConnectionSupervisorState, RouteKind, StaleGapMarker, SupervisorAction, SupervisorConfig,
    SupervisorEvent,
};
use baro_core::profiles::{LensBook, LensConfig};
use baro_core::protocol::{
    ClientRequest, DeltaDecoder, PROTOCOL_VERSION, ProtocolError, ServerMessage,
    read_frame_bounded, read_frame_until, write_frame,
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
            Err(err) => last_err = format!("{ep}: {err}"),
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
        } => connect_pair(endpoint_id, relay_url.as_deref(), direct_addrs, shutdown),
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
        } => connect_pair(endpoint_id, relay_url.as_deref(), direct_addrs, None),
    }
}

fn connect_pair(
    endpoint_id: &str,
    relay_url: Option<&str>,
    direct_addrs: &[String],
    shutdown: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
    let stream =
        crate::pairing::connect_pair_endpoint(endpoint_id, relay_url, direct_addrs, shutdown)?;
    let label = if relay_url.is_some() {
        String::from("pair-relay")
    } else {
        String::from("pair")
    };
    Ok((BarodStream::Pair(stream), label))
}

const MAX_CONCURRENT_DNS_LOOKUPS: usize = 8;
static ACTIVE_DNS_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

struct DnsLookupSlot {
    counter: &'static AtomicUsize,
}

impl DnsLookupSlot {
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
}

impl Drop for DnsLookupSlot {
    fn drop(&mut self) {
        let _ = self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn resolve_tcp_addrs_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
) -> io::Result<Vec<SocketAddr>> {
    resolve_tcp_addrs_with_limits(
        host,
        port,
        deadline,
        &ACTIVE_DNS_LOOKUPS,
        MAX_CONCURRENT_DNS_LOOKUPS,
        |target| target.to_socket_addrs().map(Iterator::collect),
    )
}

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

    let Some(slot) = DnsLookupSlot::try_acquire(slot_counter, slot_limit) else {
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
    let rem_after_spawn = deadline.saturating_duration_since(Instant::now());
    if rem_after_spawn.is_zero() {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            format!("timed out resolving {host}:{port}"),
        ));
    }
    let addrs = match rx.recv_timeout(rem_after_spawn) {
        Ok(res) => res?,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("timed out resolving {host}:{port}"),
            ));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(io::Error::other(format!(
                "DNS resolver exited unexpectedly for {host}:{port}"
            )));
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

fn connect_tcp_addrs_with_deadline(
    host: &str,
    port: u16,
    addrs: &[SocketAddr],
    deadline: Instant,
) -> io::Result<(BarodStream, String)> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("could not resolve {host}:{port}"),
        ));
    }
    let mut last_err = io::Error::new(ErrorKind::NotFound, "no resolved addresses");
    for &addr in addrs {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("timed out connecting to {host}:{port}"),
            ));
        }
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(stream) => return Ok((BarodStream::Tcp(stream), String::from("tcp"))),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

fn connect_tcp_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
) -> io::Result<(BarodStream, String)> {
    let addrs = resolve_tcp_addrs_with_deadline(host, port, deadline)?;
    connect_tcp_addrs_with_deadline(host, port, &addrs, deadline)
}

fn connect_ssh(
    target: &str,
    port: Option<u16>,
    remote_bin: Option<&str>,
    children: Option<&ChildRegistry>,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(BarodStream, String)> {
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
    if let Some(reg) = children {
        if let Ok(mut list) = reg.lock() {
            list.retain(|entry| entry.lock().is_ok_and(|guard| guard.is_some()));
            list.push(Arc::clone(&slot));
        }
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            kill_child_slot(&slot);
            return Err(io::Error::new(ErrorKind::Interrupted, "shutting down"));
        }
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
    if let Ok(mut guard) = slot.lock()
        && let Some(mut child) = guard.take()
    {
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
fn connect_unix(path: &Path) -> io::Result<(BarodStream, String)> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        format!(
            "unix sockets unavailable on this platform ({})",
            path.display()
        ),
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

// REASON(2026-12-10): `--autostart` spawns a detached sibling `barod` daemon on first TUI launch.
#[allow(clippy::disallowed_types)]
fn spawn_local_daemon_command(bin: &Path, socket_path: &Path) -> io::Result<Child> {
    // The detached child cannot report a malformed configuration to the caller.
    crate::settings::load(&crate::settings::default_path())?;
    let mut command = std::process::Command::new(bin);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        baro_collectors::windows::prevent_stdio_pipe_inheritance()?;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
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

    if listening() {
        return Ok(());
    }
    if !autostart {
        #[cfg(unix)]
        let address = socket_path.display();
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("no daemon at {address}"),
        ));
    }

    // The listener opens only after the first sample. A cold collector and
    // Windows TCP connection attempts both contribute to the elapsed time.
    let mut child = spawn_local_daemon_command(&resolve_barod_binary(), socket_path)?;
    let started = Instant::now();
    loop {
        if listening() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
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
        let raw = fs::read_to_string(&pid_file)?;
        let pid = parse_nonzero_pid(&raw)?;
        let ep = Endpoint::parse(&format!("tcp://{}", crate::server::default_tcp_addr()))
            .map_err(|err| io::Error::other(err.to_string()))?;
        if probe_endpoints(&[ep]).is_err() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "pid file present but local TCP barod is not responding",
            ));
        }
        stop_pid_signal(pid)?;
        for _ in 0..100 {
            if TcpStream::connect(crate::server::default_tcp_addr()).is_err() {
                let _ = fs::remove_file(&pid_file);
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

#[cfg(not(unix))]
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

fn resolve_barod_binary() -> PathBuf {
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
    mut action: impl FnMut(&mut BarodStream, &str) -> Result<T, CollectError>,
) -> Result<T, CollectError> {
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }
    let mut last_err = String::from("no endpoint succeeded");
    for ep in endpoints {
        match connect_single(ep, None, None) {
            Err(err) => last_err = format!("{ep}: {err}"),
            Ok((mut stream, transport)) => {
                let _ = stream.set_read_timeout(Some(RPC_TIMEOUT));
                let _ = stream.set_write_timeout(Some(RPC_TIMEOUT));
                match action(&mut stream, &transport) {
                    Ok(res) => return Ok(res),
                    Err(err) => last_err = format!("{ep}: {err}"),
                }
            }
        }
    }
    Err(CollectError::Io(last_err))
}

/// Probes an ordered endpoint list for latency, active sampling interval and history capacity.
///
/// # Errors
/// Returns [`CollectError`] on connection, protocol, or server error.
pub fn probe_endpoints(endpoints: &[Endpoint]) -> Result<EndpointProbe, CollectError> {
    try_endpoints_rpc(endpoints, |stream, transport| {
        let t0 = Instant::now();
        write_frame(stream, &ClientRequest::Ping { nonce: 1 })
            .map_err(|e| CollectError::Io(e.to_string()))?;
        let pong: Option<ServerMessage> = read_frame_bounded(stream, RPC_TIMEOUT, None)
            .map_err(|e| CollectError::Parse(e.to_string()))?;
        if !matches!(pong, Some(ServerMessage::Pong { nonce: 1, .. })) {
            return Err(CollectError::Parse(String::from(
                "unexpected ping response",
            )));
        }
        let rtt_ms = t0.elapsed().as_millis() as u32;

        write_frame(
            stream,
            &ClientRequest::RequestBackfill {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms: Some(u64::MAX),
            },
        )
        .map_err(|e| CollectError::Io(e.to_string()))?;

        let details = read_hello_rpc(stream)?;
        drain_backfill_chunks(stream)?;
        Ok(EndpointProbe {
            host_id: details.host_id,
            transport: transport.to_string(),
            rtt_ms,
            tick_ms: details.tick_ms,
            history_len: details.history_len,
            history_capacity: details.history_capacity,
        })
    })
}

enum LatestRpcAttempt {
    Snapshot(Box<SystemSnapshot>),
    Empty,
    FallbackNeeded(CollectError),
    Failed(CollectError),
}

fn remaining_deadline(deadline: Instant) -> Result<Duration, CollectError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        Err(CollectError::Io(ProtocolError::TimedOut.to_string()))
    } else {
        Ok(rem)
    }
}

fn is_legacy_unsupported_latest_error(message: &str) -> bool {
    let trimmed = message.trim();
    trimmed.eq_ignore_ascii_case("unsupported request")
        || trimmed.eq_ignore_ascii_case("unsupported local request")
}

struct StreamDeadlineReader<'a> {
    stream: &'a mut BarodStream,
    deadline: Instant,
}

impl Read for StreamDeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(ErrorKind::TimedOut, "RPC deadline exceeded"));
        }
        let _ = self.stream.set_read_timeout(Some(rem));
        self.stream.read(buf)
    }
}

fn read_server_msg_with_deadline(
    stream: &mut BarodStream,
    deadline: Instant,
) -> Result<Option<ServerMessage>, ProtocolError> {
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(ProtocolError::TimedOut);
    }
    let mut reader = StreamDeadlineReader { stream, deadline };
    read_frame_until::<_, ServerMessage>(&mut reader, deadline, None)
}

fn try_fetch_latest_on_stream(stream: &mut BarodStream, deadline: Instant) -> LatestRpcAttempt {
    const LATEST_PROBE_NONCE: u64 = 0x4C41_5445;

    let Ok(rem) = remaining_deadline(deadline) else {
        return LatestRpcAttempt::Failed(CollectError::Io(ProtocolError::TimedOut.to_string()));
    };
    let _ = stream.set_write_timeout(Some(rem));

    // Pipeline Ping + RequestLatest in one round trip so a verified Pong distinguishes a live
    // legacy barod (which closes cleanly at frame boundary on unknown RequestLatest) from SSH
    // auth failures, unreachable sockets, or policy/auth rejections before RequestLatest.
    if let Err(err) = write_frame(
        stream,
        &ClientRequest::Ping {
            nonce: LATEST_PROBE_NONCE,
        },
    ) {
        return LatestRpcAttempt::Failed(CollectError::Io(err.to_string()));
    }
    if let Err(err) = write_frame(
        stream,
        &ClientRequest::RequestLatest {
            protocol_version: PROTOCOL_VERSION,
        },
    ) {
        return LatestRpcAttempt::Failed(CollectError::Io(err.to_string()));
    }

    match read_server_msg_with_deadline(stream, deadline) {
        Ok(Some(ServerMessage::Pong {
            nonce: LATEST_PROBE_NONCE,
            ..
        })) => {}
        Ok(Some(ServerMessage::Error { message })) => {
            return LatestRpcAttempt::Failed(CollectError::Io(message));
        }
        Ok(Some(_)) => {
            return LatestRpcAttempt::Failed(CollectError::Parse(String::from(
                "unexpected ping response",
            )));
        }
        Ok(None) => {
            return LatestRpcAttempt::Failed(CollectError::Io(String::from(
                "peer closed before ping acknowledgement",
            )));
        }
        Err(err) => return LatestRpcAttempt::Failed(CollectError::Io(err.to_string())),
    }

    let first_msg = match read_server_msg_with_deadline(stream, deadline) {
        Ok(Some(msg)) => msg,
        Ok(None) => {
            return LatestRpcAttempt::FallbackNeeded(CollectError::Io(String::from(
                "legacy daemon closed on RequestLatest",
            )));
        }
        Err(err) => return LatestRpcAttempt::Failed(CollectError::Io(err.to_string())),
    };

    match first_msg {
        ServerMessage::Hello {
            protocol_version, ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return LatestRpcAttempt::Failed(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                )));
            }
            match read_backfill_frames_with_deadline(stream, Some(deadline)) {
                Ok(frames) => frames
                    .into_iter()
                    .last()
                    .map_or(LatestRpcAttempt::Empty, |snap| {
                        LatestRpcAttempt::Snapshot(Box::new(snap))
                    }),
                Err(err) => LatestRpcAttempt::Failed(err),
            }
        }
        ServerMessage::Error { message } => {
            if is_legacy_unsupported_latest_error(&message) {
                LatestRpcAttempt::FallbackNeeded(CollectError::Io(message))
            } else {
                LatestRpcAttempt::Failed(CollectError::Io(message))
            }
        }
        _ => LatestRpcAttempt::Failed(CollectError::Parse(String::from("expected server hello"))),
    }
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
    if endpoints.is_empty() {
        return Err(CollectError::Io(String::from("no endpoints configured")));
    }

    let mut last_err = String::from("no endpoint succeeded");
    for ep in endpoints {
        if matches!(ep, Endpoint::Pair { .. }) {
            // Keep pair:// on the single-shot backfill path so helper locks and relay
            // reconciliation never contend with tight RequestLatest fallback deadlines.
            match connect_single(ep, None, None) {
                Err(err) => last_err = format!("{ep}: {err}"),
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(RPC_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(RPC_TIMEOUT));
                    match fetch_backfill_on_stream_with_deadline(&mut stream, None, None) {
                        Ok(batch) => {
                            return batch.frames.into_iter().last().ok_or_else(|| {
                                CollectError::Parse(String::from("peer buffered zero snapshots"))
                            });
                        }
                        Err(err) => last_err = format!("{ep}: {err}"),
                    }
                }
            }
            continue;
        }

        let deadline = Instant::now() + timeout;
        if remaining_deadline(deadline).is_err() {
            last_err = format!("{ep}: {}", ProtocolError::TimedOut);
            continue;
        }
        let resolved_tcp = match ep {
            Endpoint::Tcp { host, port } => {
                let dns_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
                match resolve_tcp_addrs_with_deadline(host, *port, dns_deadline) {
                    Ok(addrs) => Some(addrs),
                    Err(err) => {
                        last_err = format!("{ep}: {err}");
                        continue;
                    }
                }
            }
            _ => None,
        };
        match connect_latest_endpoint(ep, resolved_tcp.as_deref(), deadline) {
            Err(err) => last_err = format!("{ep}: {err}"),
            Ok((mut stream, _)) => match try_fetch_latest_on_stream(&mut stream, deadline) {
                LatestRpcAttempt::Snapshot(snap) => return Ok(*snap),
                LatestRpcAttempt::Empty => {
                    return Err(CollectError::Parse(String::from(
                        "peer buffered zero snapshots",
                    )));
                }
                LatestRpcAttempt::Failed(err) => last_err = format!("{ep}: {err}"),
                LatestRpcAttempt::FallbackNeeded(latest_err) => {
                    drop(stream);
                    if let Err(err) = remaining_deadline(deadline) {
                        last_err = format!("{ep}: {err}");
                        continue;
                    }
                    match connect_latest_endpoint(ep, resolved_tcp.as_deref(), deadline) {
                        Err(err) => last_err = format!("{ep}: {err} ({latest_err})"),
                        Ok((mut fallback_stream, _)) => {
                            match fetch_backfill_on_stream_with_deadline(
                                &mut fallback_stream,
                                None,
                                Some(deadline),
                            ) {
                                Ok(batch) => {
                                    return batch.frames.into_iter().last().ok_or_else(|| {
                                        CollectError::Parse(String::from(
                                            "peer buffered zero snapshots",
                                        ))
                                    });
                                }
                                Err(err) => last_err = format!("{ep}: {err}"),
                            }
                        }
                    }
                }
            },
        }
    }
    Err(CollectError::Io(last_err))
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
    try_endpoints_rpc(endpoints, |stream, _| {
        fetch_backfill_on_stream_with_deadline(stream, since_ts_ms, None)
    })
}

fn fetch_backfill_on_stream_with_deadline(
    stream: &mut BarodStream,
    since_ts_ms: Option<u64>,
    deadline: Option<Instant>,
) -> Result<BackfillBatch, CollectError> {
    if let Some(dl) = deadline {
        let rem = remaining_deadline(dl)?;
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
    .map_err(|e| CollectError::Io(e.to_string()))?;

    let hello = read_hello_rpc_with_deadline(stream, deadline)?;
    let frames = read_backfill_frames_with_deadline(stream, deadline)?;
    Ok(BackfillBatch {
        frames,
        history_capacity: hello.history_capacity,
        tick_ms: hello.tick_ms,
    })
}

fn read_backfill_frames_with_deadline(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
) -> Result<Vec<SystemSnapshot>, CollectError> {
    let mut decoder = DeltaDecoder::new();
    let mut out = Vec::new();
    loop {
        let msg_opt = match deadline {
            Some(dl) => {
                let _ = remaining_deadline(dl)?;
                let mut reader = StreamDeadlineReader {
                    stream,
                    deadline: dl,
                };
                read_frame_until::<_, ServerMessage>(&mut reader, dl, None)
                    .map_err(|e| CollectError::Parse(e.to_string()))?
            }
            None => read_frame_bounded::<_, ServerMessage>(stream, MID_FRAME_TIMEOUT, None)
                .map_err(|e| CollectError::Parse(e.to_string()))?,
        };
        let Some(msg) = msg_opt else {
            return Err(CollectError::Parse(String::from(
                "closed before backfill finished",
            )));
        };
        match msg {
            ServerMessage::Backfill { frames, done } => {
                for frame in frames {
                    let snap = decoder
                        .decode(frame)
                        .map_err(|e| CollectError::Parse(e.to_string()))?;
                    out.push(snap);
                }
                if done {
                    break;
                }
            }
            ServerMessage::Error { message } => return Err(CollectError::Io(message)),
            _ => {
                return Err(CollectError::Parse(String::from("expected backfill batch")));
            }
        }
    }
    Ok(out)
}

struct HelloDetails {
    host_id: HostId,
    tick_ms: u64,
    history_len: usize,
    history_capacity: usize,
}

fn read_hello_rpc(stream: &mut BarodStream) -> Result<HelloDetails, CollectError> {
    read_hello_rpc_with_deadline(stream, None)
}

fn read_hello_rpc_with_deadline(
    stream: &mut BarodStream,
    deadline: Option<Instant>,
) -> Result<HelloDetails, CollectError> {
    let msg_opt = match deadline {
        Some(dl) => {
            let _ = remaining_deadline(dl)?;
            let mut reader = StreamDeadlineReader {
                stream,
                deadline: dl,
            };
            read_frame_until::<_, ServerMessage>(&mut reader, dl, None)
                .map_err(|e| CollectError::Io(e.to_string()))?
        }
        None => read_frame_bounded::<_, ServerMessage>(stream, RPC_TIMEOUT, None)
            .map_err(|e| CollectError::Io(e.to_string()))?,
    };
    let Some(msg) = msg_opt else {
        return Err(CollectError::Io(String::from(
            "peer closed during handshake",
        )));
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
                return Err(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                )));
            }
            Ok(HelloDetails {
                host_id,
                tick_ms,
                history_len,
                history_capacity,
            })
        }
        ServerMessage::Error { message } => Err(CollectError::Io(message)),
        _ => Err(CollectError::Parse(String::from("expected server hello"))),
    }
}

fn drain_backfill_chunks(stream: &mut BarodStream) -> Result<(), CollectError> {
    while let Some(msg) = read_frame_bounded::<_, ServerMessage>(stream, RPC_TIMEOUT, None)
        .map_err(|e| CollectError::Parse(e.to_string()))?
    {
        match msg {
            ServerMessage::Backfill { done: false, .. } => {}
            ServerMessage::Error { message } => return Err(CollectError::Io(message)),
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

fn lenses_path() -> PathBuf {
    std::env::var_os("BARO_LENSES_PATH")
        .filter(|p| !p.is_empty())
        .map_or_else(|| config_dir().join("lenses.json"), PathBuf::from)
}

/// Reads the shared client lens configuration, using presets on first launch.
///
/// # Errors
/// Returns an error for unreadable, invalid or ambiguous profiles.
pub fn load_lenses() -> io::Result<LensBook> {
    load_config(&lenses_path())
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
    let path = lenses_path();
    let _lock = lock_config(&path, "lenses.lock")?;
    let current = load_lenses()?;
    if let Some(expected) = expected {
        crate::preferences::check_current(&current, expected, "Lenses")?;
    }
    let mut config = current.config().clone();
    edit(&mut config).map_err(io::Error::other)?;
    let book = LensBook::try_from(config).map_err(io::Error::other)?;
    save_config(&path, &book)?;
    Ok(book)
}

/// Loads [`HostRegistry`] from disk, returning empty default when absent.
///
/// # Errors
/// Returns an `io::Error` if the file exists and cannot be read or parsed.
pub fn load_host_registry(path: &Path) -> io::Result<HostRegistry> {
    load_config(path)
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

pub(crate) fn lock_config(path: &Path, extension: &str) -> io::Result<fs::File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension(extension))?;
    lock.lock()?;
    Ok(lock)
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
#[derive(Debug, Clone)]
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
    },
}

/// Resolved host slots, active focus index, and worker specs for live multi-host UIs.
#[derive(Debug, Clone)]
pub struct LivePeerPlan {
    pub specs: Vec<PeerSpec>,
    pub initial_slots: Vec<(HostId, PeerStatus)>,
    pub active_idx: usize,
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
    let clamped_tick = tick_ms.max(100);
    let local_label = HostId::new("local").map_err(|err| err.to_string())?;

    let mut labels = vec![local_label.clone()];
    let mut specs = vec![PeerSpec::LocalDaemonOrFallback {
        label: local_label,
        socket_path: default_socket_path(),
        tcp_fallback: Some(format!("tcp://{}", default_tcp_addr())),
        autostart,
        tick_ms: clamped_tick,
    }];
    let mut parsed_peers = Vec::with_capacity(peers.len());
    for raw in peers {
        parsed_peers.push(parse_peer_input(raw, registry)?);
    }

    let mut statuses = vec![PeerStatus::Local];
    let mut registry_slots: HashMap<String, usize> = HashMap::new();
    let mut reserved_labels = collect_reserved_labels(&labels, registry, &parsed_peers)?;

    for entry in registry.list() {
        if let Some(&slot_idx) = registry_slots.get(entry.label.as_str()) {
            update_remote_at(&mut specs, &mut statuses, slot_idx, entry.endpoints.clone());
            continue;
        }
        let label = if entry.label.as_str() == "local" {
            let disambiguated = disambiguate_label(&reserved_labels, &entry.label)?;
            reserved_labels.push(disambiguated.clone());
            disambiguated
        } else {
            entry.label.clone()
        };
        let slot_idx = push_or_update_remote(
            &mut labels,
            &mut specs,
            &mut statuses,
            &label,
            entry.endpoints.clone(),
            false,
        )?;
        registry_slots.insert(entry.label.as_str().to_string(), slot_idx);
    }

    for parsed in parsed_peers {
        let label = match parsed.kind {
            PeerInputKind::ExplicitAlias => parsed.label,
            PeerInputKind::RegistryEntry => {
                if let Some(&slot_idx) = registry_slots.get(parsed.label.as_str()) {
                    update_remote_at(&mut specs, &mut statuses, slot_idx, parsed.endpoints);
                    continue;
                }
                parsed.label
            }
            PeerInputKind::DerivedUri => {
                if find_remote_by_endpoints(&specs, &parsed.endpoints).is_some() {
                    continue;
                }
                disambiguate_label(&labels, &parsed.label)?
            }
        };
        let allow_overwrite = !matches!(parsed.kind, PeerInputKind::DerivedUri);
        let _ = push_or_update_remote(
            &mut labels,
            &mut specs,
            &mut statuses,
            &label,
            parsed.endpoints,
            allow_overwrite,
        )?;
    }

    let active_idx = apply_host_target(host, &mut labels, &mut specs, &mut statuses, registry)?;
    let initial_slots = labels.into_iter().zip(statuses).collect();
    Ok(LivePeerPlan {
        specs,
        initial_slots,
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
    labels: &mut Vec<HostId>,
    specs: &mut Vec<PeerSpec>,
    statuses: &mut Vec<PeerStatus>,
    registry: &HostRegistry,
) -> Result<usize, String> {
    let Some(target) = host else {
        return Ok(0);
    };
    if target.contains("://") {
        let ep = Endpoint::parse(target).map_err(|err| err.to_string())?;
        if let Some(existing_idx) = find_remote_by_endpoints(specs, std::slice::from_ref(&ep)) {
            return Ok(existing_idx);
        }
        let derived = derive_label_from_endpoint(&ep)?;
        if derived.as_str() != "local"
            && registry.get(derived.as_str()).is_some()
            && let Some(pos) = labels.iter().skip(1).position(|id| id == &derived)
        {
            let remote_idx = pos + 1;
            let _ = push_or_update_remote(labels, specs, statuses, &derived, vec![ep], true)?;
            return Ok(remote_idx);
        }
        let label = disambiguate_label(labels, &derived)?;
        return push_or_update_remote(labels, specs, statuses, &label, vec![ep], false);
    }
    if let Some(pos) = labels.iter().position(|id| id.as_str() == target) {
        return Ok(pos);
    }
    Err(format!(
        "unknown host `{target}` (add via `baro hosts add` or pass a URI)"
    ))
}

fn find_remote_by_endpoints(specs: &[PeerSpec], target: &[Endpoint]) -> Option<usize> {
    specs.iter().enumerate().skip(1).find_map(|(idx, spec)| {
        matches!(spec, PeerSpec::Remote { endpoints, .. } if endpoints == target).then_some(idx)
    })
}

fn update_remote_at(
    specs: &mut [PeerSpec],
    statuses: &mut [PeerStatus],
    idx: usize,
    endpoints: Vec<Endpoint>,
) {
    if let Some(PeerSpec::Remote {
        endpoints: slot_eps,
        ..
    }) = specs.get_mut(idx)
    {
        *slot_eps = endpoints;
    }
    if let Some(st) = statuses.get_mut(idx) {
        *st = PeerStatus::Connecting;
    }
}

fn push_or_update_remote(
    labels: &mut Vec<HostId>,
    specs: &mut Vec<PeerSpec>,
    statuses: &mut Vec<PeerStatus>,
    label: &HostId,
    endpoints: Vec<Endpoint>,
    allow_overwrite_remote: bool,
) -> Result<usize, String> {
    if allow_overwrite_remote && let Some(rel) = labels.iter().skip(1).position(|id| id == label) {
        let idx = rel + 1;
        update_remote_at(specs, statuses, idx, endpoints);
        return Ok(idx);
    }
    let final_label = disambiguate_label(labels, label)?;
    labels.push(final_label.clone());
    specs.push(PeerSpec::Remote {
        label: final_label,
        endpoints,
    });
    statuses.push(PeerStatus::Connecting);
    Ok(labels.len().saturating_sub(1))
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
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: HANDSHAKE_TIMEOUT,
            stream_read_timeout: STREAM_READ_TIMEOUT,
            upgrade_probe_interval: Duration::from_secs(15),
            gap_threshold_ms: 3_000,
            always_on: false,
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

/// Background multi-host worker supervisor funneling delta streams into one non-blocking channel.
#[derive(Debug)]
pub struct MultiHostManager {
    shutdown: Arc<AtomicBool>,
    signals: Arc<SupervisorSignals>,
    children: ChildRegistry,
    handles: Vec<JoinHandle<()>>,
    rx: mpsc::Receiver<PeerUpdate>,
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
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let signals = Arc::new(SupervisorSignals::default());
        let children: ChildRegistry = Arc::default();
        let mut handles = Vec::with_capacity(specs.len());
        let peer_endpoints: Vec<Vec<Endpoint>> = specs
            .iter()
            .map(|spec| match spec {
                PeerSpec::Remote { endpoints, .. } => endpoints.clone(),
                PeerSpec::LocalDaemonOrFallback { .. } | PeerSpec::DemoSimulated { .. } => {
                    Vec::new()
                }
            })
            .collect();

        for (host_idx, spec) in specs.into_iter().enumerate() {
            let worker_tx = tx.clone();
            let worker_stop = Arc::clone(&shutdown);
            let worker_signals = Arc::clone(&signals);
            let worker_children = Arc::clone(&children);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("baro-peer-{host_idx}"))
                .spawn(move || {
                    run_peer_worker(
                        host_idx,
                        spec,
                        &worker_tx,
                        &worker_stop,
                        &worker_signals,
                        &worker_children,
                        config,
                    );
                })
            {
                handles.push(handle);
            }
        }

        Self {
            shutdown,
            signals,
            children,
            handles,
            rx,
            peer_endpoints,
        }
    }

    /// Configured endpoints for the peer slot at `host_idx` (empty for local or demo slots).
    #[must_use]
    pub fn peer_endpoints(&self, host_idx: usize) -> &[Endpoint] {
        self.peer_endpoints.get(host_idx).map_or(&[], Vec::as_slice)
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
    #[must_use]
    pub fn drain_updates(&self) -> Vec<PeerUpdate> {
        let mut out = Vec::new();
        while let Ok(upd) = self.rx.try_recv() {
            out.push(upd);
        }
        out
    }
}

impl Drop for MultiHostManager {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let slots: Vec<ChildSlot> = match self.children.lock() {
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
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn run_peer_worker(
    host_idx: usize,
    spec: PeerSpec,
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &Arc<AtomicBool>,
    signals: &SupervisorSignals,
    children: &ChildRegistry,
    config: ManagerConfig,
) {
    match spec {
        PeerSpec::DemoSimulated {
            label,
            seed,
            scenario,
            preseed_count,
            tick_ms,
        } => {
            let ctx = DemoContext {
                host_idx,
                label: &label,
                seed,
                scenario,
                preseed_count,
                tick_ms,
            };
            run_demo_worker(&ctx, tx, shutdown);
        }
        PeerSpec::Remote {
            label: _,
            endpoints,
        } => {
            run_remote_worker(
                host_idx, &endpoints, tx, shutdown, signals, children, None, config,
            );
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
            run_remote_worker(
                host_idx,
                &endpoints,
                tx,
                shutdown,
                signals,
                children,
                Some((tick_ms, &fallback)),
                config,
            );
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
}

fn run_demo_worker(ctx: &DemoContext<'_>, tx: &mpsc::Sender<PeerUpdate>, shutdown: &AtomicBool) {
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
            status: PeerStatus::Local,
        })
        .is_err()
    {
        return;
    }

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
                    status: PeerStatus::Local,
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
        let update = match native.collect() {
            Ok(snapshot) => {
                // The daemon may still be behind these samples. Subscribe live without replaying older history.
                *last_seen_ts = Some(u64::MAX);
                PeerUpdate::Tick {
                    host_idx: ctx.host_idx,
                    snapshot: Box::new(snapshot),
                    status: status.clone(),
                }
            }
            Err(err) => PeerUpdate::Status {
                host_idx: ctx.host_idx,
                status: PeerStatus::Reconnecting {
                    last_error: Some(err.to_string()),
                },
            },
        };
        if ctx.tx.send(update).is_err() {
            return;
        }
        // A short first interval gives CPU, disk and network counters a second sample.
        let wait = if first { 150 } else { effective_tick_ms };
        first = false;
        sleep_with_stop(Duration::from_millis(wait), ctx.shutdown);
    }
}

enum StreamOutcome {
    ChannelClosed,
    Suspended,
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
    tx: &'a mpsc::Sender<PeerUpdate>,
    shutdown_arc: &'a Arc<AtomicBool>,
    shutdown: &'a AtomicBool,
    signals: &'a SupervisorSignals,
    children: &'a ChildRegistry,
    endpoints: &'a [Endpoint],
    is_local: bool,
    handshake_timeout: Duration,
    stream_read_timeout: Duration,
    upgrade_probe_interval: Duration,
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

fn emit_supervisor_gaps(
    host_idx: usize,
    tx: &mpsc::Sender<PeerUpdate>,
    actions: Vec<SupervisorAction>,
) -> bool {
    for action in actions {
        if let SupervisorAction::RecordGap(gap) = action
            && tx.send(PeerUpdate::StaleGap { host_idx, gap }).is_err()
        {
            return false;
        }
    }
    true
}

struct WorkerLoopState {
    origin: Instant,
    clock_watch: WallClockWatch,
    supervisor: ConnectionSupervisorState,
    last_seen_ts: Option<u64>,
    backoff_ms: u64,
    ever_connected: bool,
    collector: Option<NativeCollector>,
    last_working_idx: Option<usize>,
    promoted_stream: Option<(usize, BarodStream, String)>,
    observed_epoch: u64,
}

impl WorkerLoopState {
    fn new(endpoints: &[Endpoint], signals: &SupervisorSignals, config: ManagerConfig) -> Self {
        let candidate_routes = endpoints.iter().map(RouteKind::from_endpoint).collect();
        let mut supervisor = ConnectionSupervisorState::new(SupervisorConfig {
            always_on: config.always_on,
            candidate_routes,
            upgrade_probe_interval_ms: config.upgrade_probe_interval.as_millis() as u64,
            stale_threshold_ms: 5_000,
            gap_threshold_ms: config.gap_threshold_ms,
        });
        let _ = supervisor.step(SupervisorEvent::ConsumerAttached);
        Self {
            origin: Instant::now(),
            clock_watch: WallClockWatch::now(),
            supervisor,
            last_seen_ts: None,
            backoff_ms: 500,
            ever_connected: false,
            collector: None,
            last_working_idx: None,
            promoted_stream: None,
            observed_epoch: signals.network_epoch(),
        }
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
        idx: usize,
        ep: &Endpoint,
        mut stream: BarodStream,
        transport: &str,
        t0: Instant,
    ) -> AttemptControl {
        let route = RouteKind::from_endpoint(ep);
        if let Err(err) = stream.set_read_timeout(Some(ctx.stream_read_timeout)) {
            return AttemptControl::TryNext(format!("{ep}: {err}"));
        }
        if let Err(err) = stream.set_write_timeout(Some(RPC_TIMEOUT)) {
            return AttemptControl::TryNext(format!("{ep}: {err}"));
        }
        match stream_endpoint(
            ctx,
            idx,
            route,
            &mut stream,
            transport,
            t0,
            self.origin,
            &mut self.clock_watch,
            &mut self.supervisor,
            &mut self.last_seen_ts,
            &mut self.backoff_ms,
            &mut self.collector,
            &mut self.observed_epoch,
        ) {
            StreamOutcome::ChannelClosed => AttemptControl::ExitWorker,
            StreamOutcome::Suspended => {
                self.last_working_idx = Some(idx);
                AttemptControl::RestartCycle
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
            StreamOutcome::HandshakeFailed(err) => AttemptControl::TryNext(format!("{ep}: {err}")),
            StreamOutcome::Disconnected(err) => {
                self.ever_connected = self.collector.is_none();
                self.last_working_idx = Some(idx);
                let _ = self.supervisor.step(SupervisorEvent::ConnectionLost {
                    now_ms: supervisor_now_ms(self.origin),
                    reason: err.to_string(),
                });
                AttemptControl::Backoff(format!("{ep}: {err}"))
            }
        }
    }
}

enum AttemptControl {
    ExitWorker,
    RestartCycle,
    TryNext(String),
    Backoff(String),
}

// REASON(2026-12-23): Worker loop coordinates endpoints, supervisor signals, and fallback state cleanly.
#[allow(clippy::too_many_arguments)]
fn run_remote_worker(
    host_idx: usize,
    endpoints: &[Endpoint],
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &Arc<AtomicBool>,
    signals: &SupervisorSignals,
    children: &ChildRegistry,
    local_fallback: Option<(u64, &PeerStatus)>,
    config: ManagerConfig,
) {
    let mut state = WorkerLoopState::new(endpoints, signals, config);
    let handshake_timeout = config.handshake_timeout.max(Duration::from_millis(50));
    let stream_read_timeout = config
        .stream_read_timeout
        .min(STREAM_READ_TIMEOUT)
        .min(handshake_timeout)
        .max(Duration::from_millis(10));
    let ctx = StreamCtx {
        host_idx,
        tx,
        shutdown_arc: shutdown,
        shutdown: shutdown.as_ref(),
        signals,
        children,
        endpoints,
        is_local: local_fallback.is_some(),
        handshake_timeout,
        stream_read_timeout,
        upgrade_probe_interval: config.upgrade_probe_interval,
    };

    while !shutdown.load(Ordering::Acquire) {
        if state.clock_watch.detect_sleep_wake() {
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
                &mut state.last_seen_ts,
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

    if let Some((promoted_idx, stream, transport)) = state.promoted_stream.take() {
        try_indices.retain(|&i| i != promoted_idx);
        if let Some(ep) = ctx.endpoints.get(promoted_idx) {
            match state.run_stream_attempt(
                ctx,
                promoted_idx,
                ep,
                stream,
                &transport,
                Instant::now(),
            ) {
                AttemptControl::ExitWorker | AttemptControl::RestartCycle => return None,
                AttemptControl::TryNext(err) => last_err = err,
                AttemptControl::Backoff(err) => return Some(err),
            }
        }
    }

    for idx in try_indices {
        let Some(ep) = ctx.endpoints.get(idx) else {
            continue;
        };
        if ctx.shutdown.load(Ordering::Acquire) || ctx.signals.is_suspended() {
            return None;
        }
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
                last_err = format!("{ep}: {err}");
                continue;
            }
        };
        match state.run_stream_attempt(ctx, idx, ep, stream, &transport, t0) {
            AttemptControl::ExitWorker | AttemptControl::RestartCycle => return None,
            AttemptControl::TryNext(err) => last_err = err,
            AttemptControl::Backoff(err) => return Some(err),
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

// REASON(2026-12-23): Streaming handshake coordinates supervisor transitions, backfill, and live handover explicitly.
#[allow(clippy::too_many_arguments)]
fn stream_endpoint(
    ctx: &StreamCtx<'_>,
    endpoint_idx: usize,
    route: RouteKind,
    stream: &mut BarodStream,
    transport: &str,
    connect_started: Instant,
    origin: Instant,
    clock_watch: &mut WallClockWatch,
    supervisor: &mut ConnectionSupervisorState,
    last_seen_ts: &mut Option<u64>,
    backoff_ms: &mut u64,
    collector: &mut Option<NativeCollector>,
    observed_epoch: &mut u64,
) -> StreamOutcome {
    if let Err(err) = write_frame(
        stream,
        &ClientRequest::Subscribe {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: *last_seen_ts,
        },
    ) {
        return StreamOutcome::HandshakeFailed(CollectError::Io(err.to_string()));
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
        Err(err) => return StreamOutcome::HandshakeFailed(err),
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
    let (batch, batch_last_ts) = match read_backfill_batch(
        stream,
        ctx.shutdown,
        retry_deadline,
        &mut decoder,
        *last_seen_ts,
    ) {
        Ok(result) => result,
        Err(err) => return StreamOutcome::HandshakeFailed(err),
    };

    let Ok(pending_provenance) = emit_backfill_and_provenance(
        ctx,
        origin,
        supervisor,
        batch,
        &status,
        collector.is_some(),
        history_capacity,
        tick_ms,
    ) else {
        return StreamOutcome::ChannelClosed;
    };
    *backoff_ms = 500;
    *last_seen_ts = batch_last_ts;

    stream_live_ticks(
        ctx,
        endpoint_idx,
        route,
        stream,
        &status,
        &mut decoder,
        origin,
        clock_watch,
        supervisor,
        last_seen_ts,
        tick_ms,
        collector,
        pending_provenance,
        observed_epoch,
    )
}

// REASON(2026-12-23): Backfill handover passes stream context, supervisor state, and provenance metadata explicitly.
#[allow(clippy::too_many_arguments)]
fn emit_backfill_and_provenance(
    ctx: &StreamCtx<'_>,
    origin: Instant,
    supervisor: &mut ConnectionSupervisorState,
    batch: Vec<SystemSnapshot>,
    status: &PeerStatus,
    has_local_collector: bool,
    history_capacity: usize,
    tick_ms: u64,
) -> Result<Option<(usize, u64)>, ()> {
    for snap in &batch {
        let actions = supervisor.step(SupervisorEvent::SampleReceived {
            sample_ts_ms: snap.timestamp_ms,
            now_ms: supervisor_now_ms(origin),
            from_backfill: true,
        });
        if !emit_supervisor_gaps(ctx.host_idx, ctx.tx, actions) {
            return Err(());
        }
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
) -> Result<(Vec<SystemSnapshot>, Option<u64>), CollectError> {
    let mut batch = Vec::new();
    let mut batch_last_ts = initial_last_ts;
    loop {
        let bf_deadline = retry_deadline.or_else(|| Instant::now().checked_add(MID_FRAME_TIMEOUT));
        match read_msg_with_deadline(stream, shutdown, bf_deadline)? {
            None => {
                return Err(CollectError::Io(String::from(
                    "peer disconnected during backfill",
                )));
            }
            Some(ServerMessage::Backfill { frames, done }) => {
                for frame in frames {
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| CollectError::Parse(err.to_string()))?;
                    batch_last_ts = Some(snap.timestamp_ms);
                    batch.push(snap);
                    // Compact frames aging past the recent scrub window immediately so
                    // 900-frame backfill never spikes client heap across 500+ process hosts.
                    if let Some(age_idx) = batch.len().checked_sub(AGED_FULL_RECENT_FRAMES + 1)
                        && let Some(aged) = batch.get_mut(age_idx)
                    {
                        compact_snapshot_processes(aged, AGED_COMPACT_MAX_PROCESSES);
                    }
                }
                if done {
                    return Ok((batch, batch_last_ts));
                }
            }
            Some(ServerMessage::Error { message }) => return Err(CollectError::Io(message)),
            Some(_) => {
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
    supervisor: &mut ConnectionSupervisorState,
    last_seen_ts: &mut Option<u64>,
    tick_ms: u64,
    collector: &mut Option<NativeCollector>,
    mut pending_provenance: Option<(usize, u64)>,
    observed_epoch: &mut u64,
) -> StreamOutcome {
    let live_idle_timeout = live_idle_timeout_for(tick_ms);
    let mut probe_slot = UpgradeProbeSlot::new();
    while !ctx.shutdown.load(Ordering::Acquire) {
        if clock_watch.detect_sleep_wake() {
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

        let dl = Instant::now().checked_add(live_idle_timeout);
        let msg = match read_msg_with_deadline_or_suspend(
            stream,
            ctx.shutdown,
            ctx.signals,
            supervisor.always_on(),
            dl,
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
                *last_seen_ts = Some(snap.timestamp_ms);
                if !emit_live_tick_snap(
                    ctx,
                    origin,
                    supervisor,
                    &mut pending_provenance,
                    status,
                    snap,
                ) {
                    return StreamOutcome::ChannelClosed;
                }
            }
            ServerMessage::Error { message } => {
                return StreamOutcome::Disconnected(CollectError::Io(message));
            }
            ServerMessage::Pong { .. }
            | ServerMessage::Hello { .. }
            | ServerMessage::Backfill { .. }
            | ServerMessage::ShutdownAck { .. }
            | ServerMessage::RemoteConfig(_) => {}
        }
    }
    StreamOutcome::ChannelClosed
}

fn emit_live_tick_snap(
    ctx: &StreamCtx<'_>,
    origin: Instant,
    supervisor: &mut ConnectionSupervisorState,
    pending_provenance: &mut Option<(usize, u64)>,
    status: &PeerStatus,
    snap: SystemSnapshot,
) -> bool {
    let actions = supervisor.step(SupervisorEvent::SampleReceived {
        sample_ts_ms: snap.timestamp_ms,
        now_ms: supervisor_now_ms(origin),
        from_backfill: false,
    });
    if !emit_supervisor_gaps(ctx.host_idx, ctx.tx, actions) {
        return false;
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
    ctx.tx
        .send(PeerUpdate::Tick {
            host_idx: ctx.host_idx,
            snapshot: Box::new(snap),
            status: status.clone(),
        })
        .is_ok()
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
            Err(err) => return Err(CollectError::Io(err.to_string())),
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
) -> Result<(u64, usize), CollectError> {
    let deadline = retry_deadline.or_else(|| Instant::now().checked_add(handshake_timeout));
    let Some(msg) = read_msg_with_deadline(stream, shutdown, deadline)? else {
        return Err(CollectError::Io(String::from("peer closed during hello")));
    };
    match msg {
        ServerMessage::Hello {
            protocol_version,
            tick_ms,
            history_capacity,
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                )));
            }
            Ok((tick_ms, history_capacity))
        }
        ServerMessage::Error { message } => Err(CollectError::Io(message)),
        _ => Err(CollectError::Parse(String::from("expected hello"))),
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
            Err(err) => return Err(CollectError::Io(err.to_string())),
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

        let (_tx, rx) = mpsc::channel();
        let manager = MultiHostManager {
            shutdown: Arc::new(AtomicBool::new(false)),
            signals: Arc::new(SupervisorSignals::default()),
            children,
            handles: vec![handle],
            rx,
            peer_endpoints: Vec::new(),
        };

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
        let slow_srv = thread::spawn(move || {
            if let Some(mut sock) =
                accept_tcp_with_stop(&slow_listener, &stop_slow_srv, Duration::from_secs(2))
                && let Ok(Some(ClientRequest::Ping { nonce })) =
                    read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(1),
                        Some(&stop_slow_srv),
                    )
            {
                thread::sleep(Duration::from_millis(140));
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
        let t1 = Instant::now();
        let err = fetch_latest_snapshot_with_timeout(&[slow_ep], Duration::from_millis(260))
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
            total_elapsed < Duration::from_millis(320),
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
}
