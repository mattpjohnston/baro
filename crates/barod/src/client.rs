use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
use baro_core::profiles::{LensBook, LensConfig};
use baro_core::protocol::{
    ClientRequest, DeltaDecoder, PROTOCOL_VERSION, ProtocolError, ServerMessage,
    read_frame_bounded, write_frame,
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

/// Bidirectional transport stream over Unix socket, TCP socket, or SSH stdio subprocess.
#[derive(Debug)]
pub enum BarodStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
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
            Self::Tcp(s) => s.write(buf),
            Self::Ssh(s) => s.stdin.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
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

/// Connects to the first reachable endpoint in declared preference order (`unix://` -> `tcp://` -> `ssh://`).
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
        Endpoint::Tcp { host, port } => connect_tcp(host, *port, CONNECT_TIMEOUT),
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => connect_ssh(target, *port, remote_bin.as_deref(), children, shutdown),
    }
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> io::Result<(BarodStream, String)> {
    let addrs: Vec<SocketAddr> = format!("{host}:{port}").to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("could not resolve {host}:{port}"),
        ));
    }
    let mut last_err = io::Error::new(ErrorKind::NotFound, "no resolved addresses");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok((BarodStream::Tcp(stream), String::from("tcp"))),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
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
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.exists() {
            return sibling;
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

/// Fetches backfill snapshots and returns the latest full snapshot (`--host ... --once`).
///
/// # Errors
/// Returns [`CollectError`] if no snapshot could be retrieved.
pub fn fetch_latest_snapshot(endpoints: &[Endpoint]) -> Result<SystemSnapshot, CollectError> {
    let frames = fetch_backfill_snapshots(endpoints, None)?;
    frames
        .into_iter()
        .last()
        .ok_or_else(|| CollectError::Parse(String::from("peer buffered zero snapshots")))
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
        write_frame(
            stream,
            &ClientRequest::RequestBackfill {
                protocol_version: PROTOCOL_VERSION,
                since_ts_ms,
            },
        )
        .map_err(|e| CollectError::Io(e.to_string()))?;

        let hello = read_hello_rpc(stream)?;
        let mut decoder = DeltaDecoder::new();
        let mut out = Vec::new();
        loop {
            let Some(msg) = read_frame_bounded::<_, ServerMessage>(stream, MID_FRAME_TIMEOUT, None)
                .map_err(|e| CollectError::Parse(e.to_string()))?
            else {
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
        Ok(BackfillBatch {
            frames: out,
            history_capacity: hello.history_capacity,
            tick_ms: hello.tick_ms,
        })
    })
}

struct HelloDetails {
    host_id: HostId,
    tick_ms: u64,
    history_len: usize,
    history_capacity: usize,
}

fn read_hello_rpc(stream: &mut BarodStream) -> Result<HelloDetails, CollectError> {
    let Some(msg) = read_frame_bounded::<_, ServerMessage>(stream, RPC_TIMEOUT, None)
        .map_err(|e| CollectError::Io(e.to_string()))?
    else {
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
    let raw = match endpoint {
        Endpoint::Tcp { host, .. } => host.as_str(),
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
}

/// Timeout configuration for [`MultiHostManager`] peer streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagerConfig {
    pub handshake_timeout: Duration,
    pub stream_read_timeout: Duration,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: HANDSHAKE_TIMEOUT,
            stream_read_timeout: STREAM_READ_TIMEOUT,
        }
    }
}

/// Background multi-host worker supervisor funneling delta streams into one non-blocking channel.
#[derive(Debug)]
pub struct MultiHostManager {
    shutdown: Arc<AtomicBool>,
    children: ChildRegistry,
    handles: Vec<JoinHandle<()>>,
    rx: mpsc::Receiver<PeerUpdate>,
}

impl MultiHostManager {
    /// Launches one background worker thread per host in `specs` using default timeouts.
    #[must_use]
    pub fn start(specs: Vec<PeerSpec>) -> Self {
        Self::start_with_config(specs, ManagerConfig::default())
    }

    /// Launches one background worker thread per host in `specs` with custom [`ManagerConfig`].
    #[must_use]
    pub fn start_with_config(specs: Vec<PeerSpec>, config: ManagerConfig) -> Self {
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let children: ChildRegistry = Arc::default();
        let mut handles = Vec::with_capacity(specs.len());

        for (host_idx, spec) in specs.into_iter().enumerate() {
            let worker_tx = tx.clone();
            let worker_stop = Arc::clone(&shutdown);
            let worker_children = Arc::clone(&children);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("baro-peer-{host_idx}"))
                .spawn(move || {
                    run_peer_worker(
                        host_idx,
                        spec,
                        &worker_tx,
                        &worker_stop,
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
            children,
            handles,
            rx,
        }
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
    shutdown: &AtomicBool,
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
            run_remote_worker(host_idx, &endpoints, tx, shutdown, children, None, config);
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
    HandshakeFailed(CollectError),
    Disconnected(CollectError),
}

struct StreamCtx<'a> {
    host_idx: usize,
    tx: &'a mpsc::Sender<PeerUpdate>,
    shutdown: &'a AtomicBool,
    is_local: bool,
    handshake_timeout: Duration,
}

fn run_remote_worker(
    host_idx: usize,
    endpoints: &[Endpoint],
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &AtomicBool,
    children: &ChildRegistry,
    local_fallback: Option<(u64, &PeerStatus)>,
    config: ManagerConfig,
) {
    let mut last_seen_ts: Option<u64> = None;
    let mut backoff_ms = 500_u64;
    let mut ever_connected = false;
    let mut collector = None;
    let handshake_timeout = config.handshake_timeout.max(Duration::from_millis(50));
    let stream_read_timeout = config
        .stream_read_timeout
        .min(STREAM_READ_TIMEOUT)
        .min(handshake_timeout)
        .max(Duration::from_millis(10));
    let ctx = StreamCtx {
        host_idx,
        tx,
        shutdown,
        is_local: local_fallback.is_some(),
        handshake_timeout,
    };

    while !shutdown.load(Ordering::Acquire) {
        let mut last_err = String::from("no endpoints configured");

        for ep in endpoints {
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            let t0 = Instant::now();
            let connection = match ep {
                Endpoint::Tcp { host, port } if collector.is_some() => {
                    connect_tcp(host, *port, STREAM_READ_TIMEOUT)
                }
                _ => connect_single(ep, Some(children), Some(shutdown)),
            };
            let (mut stream, transport) = match connection {
                Ok(pair) => pair,
                Err(err) => {
                    last_err = format!("{ep}: {err}");
                    continue;
                }
            };
            if let Err(err) = stream.set_read_timeout(Some(stream_read_timeout)) {
                last_err = format!("{ep}: {err}");
                continue;
            }
            if let Err(err) = stream.set_write_timeout(Some(RPC_TIMEOUT)) {
                last_err = format!("{ep}: {err}");
                continue;
            }

            match stream_endpoint(
                &ctx,
                &mut stream,
                &transport,
                t0,
                &mut last_seen_ts,
                &mut backoff_ms,
                &mut collector,
            ) {
                StreamOutcome::ChannelClosed => return,
                StreamOutcome::HandshakeFailed(err) => {
                    last_err = format!("{ep}: {err}");
                }
                StreamOutcome::Disconnected(err) => {
                    ever_connected = collector.is_none();
                    last_err = format!("{ep}: {err}");
                    break;
                }
            }
        }

        if shutdown.load(Ordering::Acquire) {
            return;
        }
        if !ever_connected && let Some((tick_ms, status)) = local_fallback {
            collect_until_retry(
                &ctx,
                &mut collector,
                &mut last_seen_ts,
                tick_ms,
                status,
                backoff_ms,
            );
        } else {
            if tx
                .send(PeerUpdate::Status {
                    host_idx,
                    status: PeerStatus::Reconnecting {
                        last_error: Some(last_err),
                    },
                })
                .is_err()
            {
                return;
            }
            sleep_with_stop(Duration::from_millis(backoff_ms), shutdown);
        }
        backoff_ms = (backoff_ms * 2).min(5_000);
    }
}

fn stream_endpoint(
    ctx: &StreamCtx<'_>,
    stream: &mut BarodStream,
    transport: &str,
    connect_started: Instant,
    last_seen_ts: &mut Option<u64>,
    backoff_ms: &mut u64,
    collector: &mut Option<NativeCollector>,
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

    let pending_provenance = if collector.is_some() && batch.is_empty() {
        // Defer LiveDaemon provenance during fallback handover until the daemon delivers a live tick,
        // so a daemon that disconnects before sampling leaves LocalCollector provenance intact.
        Some((history_capacity, tick_ms))
    } else {
        if ctx
            .tx
            .send(PeerUpdate::Provenance {
                host_idx: ctx.host_idx,
                source_kind: ReplaySourceKind::LiveDaemon,
                history_capacity: Some(history_capacity),
                tick_ms: Some(tick_ms),
            })
            .is_err()
        {
            return StreamOutcome::ChannelClosed;
        }
        None
    };
    if ctx
        .tx
        .send(PeerUpdate::Backfill {
            host_idx: ctx.host_idx,
            frames: batch,
            status: status.clone(),
        })
        .is_err()
    {
        return StreamOutcome::ChannelClosed;
    }
    *backoff_ms = 500;
    *last_seen_ts = batch_last_ts;

    stream_live_ticks(
        ctx,
        stream,
        &status,
        &mut decoder,
        last_seen_ts,
        tick_ms,
        collector,
        pending_provenance,
    )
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

// REASON(2026-12-23): Live streaming keeps handover state explicit without introducing an extra wrapper struct.
#[allow(clippy::too_many_arguments)]
fn stream_live_ticks(
    ctx: &StreamCtx<'_>,
    stream: &mut BarodStream,
    status: &PeerStatus,
    decoder: &mut DeltaDecoder,
    last_seen_ts: &mut Option<u64>,
    tick_ms: u64,
    collector: &mut Option<NativeCollector>,
    mut pending_provenance: Option<(usize, u64)>,
) -> StreamOutcome {
    let live_idle_timeout = live_idle_timeout_for(tick_ms);
    while !ctx.shutdown.load(Ordering::Acquire) {
        let dl = Instant::now().checked_add(live_idle_timeout);
        let msg = match read_msg_with_deadline(stream, ctx.shutdown, dl) {
            Ok(Some(msg)) => msg,
            Ok(None) => {
                return StreamOutcome::Disconnected(CollectError::Io(String::from(
                    "peer disconnected",
                )));
            }
            Err(err) => return StreamOutcome::Disconnected(err),
        };
        match msg {
            ServerMessage::Tick(frame) => {
                let snap = match decoder.decode(frame) {
                    Ok(s) => s,
                    Err(e) => {
                        return StreamOutcome::Disconnected(CollectError::Parse(e.to_string()));
                    }
                };
                // An empty backfill alone does not establish that the daemon is sampling.
                *collector = None;
                *last_seen_ts = Some(snap.timestamp_ms);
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
                    return StreamOutcome::ChannelClosed;
                }
                if ctx
                    .tx
                    .send(PeerUpdate::Tick {
                        host_idx: ctx.host_idx,
                        snapshot: Box::new(snap),
                        status: status.clone(),
                    })
                    .is_err()
                {
                    return StreamOutcome::ChannelClosed;
                }
            }
            ServerMessage::Error { message } => {
                return StreamOutcome::Disconnected(CollectError::Io(message));
            }
            ServerMessage::Pong { .. }
            | ServerMessage::Hello { .. }
            | ServerMessage::Backfill { .. }
            | ServerMessage::ShutdownAck { .. } => {}
        }
    }
    StreamOutcome::ChannelClosed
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
            children,
            handles: vec![handle],
            rx,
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
}
