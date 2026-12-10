use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

use baro_collectors::NativeCollector;
use baro_core::collector::{CollectError, Collector};
use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus};
use baro_core::protocol::{
    ClientRequest, DeltaDecoder, PROTOCOL_VERSION, ProtocolError, ServerMessage, read_frame,
    write_frame,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const STREAM_READ_TIMEOUT: Duration = Duration::from_millis(250);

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
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Drop for SshStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Read for BarodStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
            Self::Ssh(s) => s.stdout.read(buf),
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
        match connect_single(ep) {
            Ok((stream, label)) => return Ok((stream, label)),
            Err(err) => last_err = format!("{ep}: {err}"),
        }
    }
    Err(CollectError::Io(last_err))
}

fn connect_single(endpoint: &Endpoint) -> io::Result<(BarodStream, String)> {
    match endpoint {
        Endpoint::Unix(path) => connect_unix(path),
        Endpoint::Tcp { host, port } => {
            let addrs: Vec<SocketAddr> = format!("{host}:{port}").to_socket_addrs()?.collect();
            let Some(&first_addr) = addrs.first() else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("could not resolve {host}:{port}"),
                ));
            };
            let stream = TcpStream::connect_timeout(&first_addr, CONNECT_TIMEOUT)?;
            Ok((BarodStream::Tcp(stream), String::from("tcp")))
        }
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => {
            let bin = remote_bin.as_deref().unwrap_or("barod");
            let mut child = spawn_ssh_stdio_command(target, *port, bin)?;
            let Some(stdin) = child.stdin.take() else {
                return Err(io::Error::other("ssh stdin unavailable"));
            };
            let Some(stdout) = child.stdout.take() else {
                return Err(io::Error::other("ssh stdout unavailable"));
            };
            Ok((
                BarodStream::Ssh(SshStream {
                    child,
                    stdin,
                    stdout,
                }),
                String::from("ssh"),
            ))
        }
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
        io::ErrorKind::Unsupported,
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
    cmd.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=5")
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

#[cfg(unix)]
// REASON(2026-12-10): `--autostart` spawns a detached sibling `barod` daemon on first TUI launch.
#[allow(clippy::disallowed_types)]
fn spawn_local_daemon_command(bin: &Path, socket_path: &Path) -> io::Result<Child> {
    std::process::Command::new(bin)
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

// REASON(2026-12-10): `baro server stop` signals the recorded local daemon PID to shut down cleanly.
#[allow(clippy::disallowed_types)]
fn stop_pid_signal(pid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        let status = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "kill -TERM {pid} exited {status}"
            )));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let status = std::process::Command::new("taskkill")
            .arg("/PID")
            .arg(pid.to_string())
            .arg("/F")
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!("taskkill {pid} exited {status}")));
        }
        Ok(())
    }
}

/// Ensures a local `barod` daemon is running at `socket_path` when `autostart` is enabled on Unix.
///
/// # Errors
/// Returns an `io::Error` if connecting and starting the daemon both fail.
pub fn ensure_local_daemon(socket_path: &Path, autostart: bool) -> io::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (socket_path, autostart);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unix daemon autostart requires unix platform",
        ))
    }

    #[cfg(unix)]
    {
        if UnixStream::connect(socket_path).is_ok() {
            return Ok(());
        }
        if !autostart {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no daemon at {}", socket_path.display()),
            ));
        }

        let bin_path = resolve_barod_binary();
        let _child = spawn_local_daemon_command(&bin_path, socket_path)?;
        for _ in 0..24 {
            if UnixStream::connect(socket_path).is_ok() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(25));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "barod daemon did not open socket within 600ms",
        ))
    }
}

/// Stops the local `barod` daemon recorded beside `socket_path`, returning the signaled PID.
///
/// # Errors
/// Returns an `io::Error` when no daemon PID file exists or signaling fails.
pub fn stop_local_daemon(socket_path: &Path) -> io::Result<u32> {
    let pid_file = crate::server::pid_path_for_socket(socket_path);
    let raw = fs::read_to_string(&pid_file)?;
    let pid = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid pid file"))?;
    stop_pid_signal(pid)?;
    let _ = fs::remove_file(&pid_file);
    let _ = fs::remove_file(socket_path);
    Ok(pid)
}

#[cfg(unix)]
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

/// Probes an ordered endpoint list with `Ping` + empty `RequestBackfill` and reports latency and ring size.
///
/// # Errors
/// Returns [`CollectError`] on connection, protocol, or server error.
pub fn probe_endpoints(endpoints: &[Endpoint]) -> Result<EndpointProbe, CollectError> {
    let (mut stream, transport) = connect_ordered(endpoints)?;
    let t0 = Instant::now();
    write_frame(&mut stream, &ClientRequest::Ping { nonce: 1 })
        .map_err(|e| CollectError::Io(e.to_string()))?;
    let pong: Option<ServerMessage> =
        read_frame(&mut stream).map_err(|e| CollectError::Parse(e.to_string()))?;
    if !matches!(pong, Some(ServerMessage::Pong { nonce: 1, .. })) {
        return Err(CollectError::Parse(String::from(
            "unexpected ping response",
        )));
    }
    let rtt_ms = t0.elapsed().as_millis() as u32;

    write_frame(
        &mut stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: Some(u64::MAX),
        },
    )
    .map_err(|e| CollectError::Io(e.to_string()))?;

    let Some(hello) = read_frame::<_, ServerMessage>(&mut stream)
        .map_err(|e| CollectError::Parse(e.to_string()))?
    else {
        return Err(CollectError::Io(String::from("closed before hello")));
    };
    match hello {
        ServerMessage::Hello {
            host_id,
            history_len,
            history_capacity,
            ..
        } => Ok(EndpointProbe {
            host_id,
            transport,
            rtt_ms,
            history_len,
            history_capacity,
        }),
        ServerMessage::Error { message } => Err(CollectError::Io(message)),
        _ => Err(CollectError::Parse(String::from("expected server hello"))),
    }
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

/// Fetches all buffered snapshots newer than `since_ts_ms` via `RequestBackfill`.
///
/// # Errors
/// Returns [`CollectError`] if transport, protocol handshake, or decoding fails.
pub fn fetch_backfill_snapshots(
    endpoints: &[Endpoint],
    since_ts_ms: Option<u64>,
) -> Result<Vec<SystemSnapshot>, CollectError> {
    let (mut stream, _) = connect_ordered(endpoints)?;
    write_frame(
        &mut stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms,
        },
    )
    .map_err(|e| CollectError::Io(e.to_string()))?;

    read_hello_msg(&mut stream)?;
    let Some(ServerMessage::Backfill { frames }) = read_frame::<_, ServerMessage>(&mut stream)
        .map_err(|e| CollectError::Parse(e.to_string()))?
    else {
        return Err(CollectError::Parse(String::from("expected backfill batch")));
    };
    decode_batch(frames).map_err(|e| CollectError::Parse(e.to_string()))
}

fn read_hello_msg(stream: &mut BarodStream) -> Result<(HostId, u64), CollectError> {
    let Some(msg) =
        read_frame::<_, ServerMessage>(stream).map_err(|e| CollectError::Io(e.to_string()))?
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
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                )));
            }
            Ok((host_id, tick_ms))
        }
        ServerMessage::Error { message } => Err(CollectError::Io(message)),
        _ => Err(CollectError::Parse(String::from("expected server hello"))),
    }
}

fn decode_batch(
    frames: Vec<baro_core::protocol::StreamFrame>,
) -> Result<Vec<SystemSnapshot>, ProtocolError> {
    let mut decoder = DeltaDecoder::new();
    let mut out = Vec::with_capacity(frames.len());
    for frame in frames {
        out.push(decoder.decode(frame)?);
    }
    Ok(out)
}

/// Default config path (`BARO_HOSTS_PATH`, `$XDG_CONFIG_HOME/baro/hosts.json`, or `~/.config/baro/hosts.json`).
#[must_use]
pub fn default_hosts_registry_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("BARO_HOSTS_PATH")
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("baro/hosts.json");
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("baro\\hosts.json");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config/baro/hosts.json");
    }
    std::env::temp_dir().join("baro/hosts.json")
}

/// Loads [`HostRegistry`] from disk, returning empty default when absent.
///
/// # Errors
/// Returns an `io::Error` if the file exists and cannot be read or parsed.
pub fn load_host_registry(path: &Path) -> io::Result<HostRegistry> {
    if !path.exists() {
        return Ok(HostRegistry::default());
    }
    let text = fs::read_to_string(path)?;
    serde_json::from_str(&text)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
}

/// Atomically persists [`HostRegistry`] via temporary file rename.
///
/// # Errors
/// Returns an `io::Error` if directory creation, serialization, or rename fails.
pub fn save_host_registry(path: &Path, registry: &HostRegistry) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(registry)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, format!("{json}\n"))?;
    #[cfg(windows)]
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path)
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
}

/// Background multi-host worker supervisor funneling delta streams into one non-blocking channel.
#[derive(Debug)]
pub struct MultiHostManager {
    shutdown: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
    rx: mpsc::Receiver<PeerUpdate>,
}

impl MultiHostManager {
    /// Launches one background worker thread per host in `specs`.
    #[must_use]
    pub fn start(specs: Vec<PeerSpec>) -> Self {
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(specs.len());

        for (host_idx, spec) in specs.into_iter().enumerate() {
            let worker_tx = tx.clone();
            let worker_stop = Arc::clone(&shutdown);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("baro-peer-{host_idx}"))
                .spawn(move || run_peer_worker(host_idx, spec, &worker_tx, &worker_stop))
            {
                handles.push(handle);
            }
        }

        Self {
            shutdown,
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
) {
    match spec {
        PeerSpec::DemoSimulated {
            label,
            seed,
            scenario,
            preseed_count,
            tick_ms,
        } => run_demo_worker(
            host_idx,
            &label,
            seed,
            scenario,
            preseed_count,
            tick_ms,
            tx,
            shutdown,
        ),
        PeerSpec::Remote {
            label: _,
            endpoints,
        } => {
            run_remote_worker(host_idx, &endpoints, tx, shutdown, None);
        }
        PeerSpec::LocalDaemonOrFallback {
            label: _,
            socket_path,
            tcp_fallback,
            autostart,
            tick_ms,
        } => {
            let mut endpoints = vec![Endpoint::Unix(socket_path.clone())];
            if let Some(tcp_ep) = tcp_fallback.and_then(|raw| Endpoint::parse(&raw).ok()) {
                endpoints.push(tcp_ep);
            }
            let _ = ensure_local_daemon(&socket_path, autostart);
            run_remote_worker(host_idx, &endpoints, tx, shutdown, Some(tick_ms));
        }
    }
}

// REASON(2026-12-10): Explicit simulation parameters keep demo worker self-contained without a throwaway struct.
#[allow(clippy::too_many_arguments)]
fn run_demo_worker(
    host_idx: usize,
    label: &HostId,
    seed: u64,
    scenario: SimScenario,
    preseed_count: usize,
    tick_ms: u64,
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &AtomicBool,
) {
    let mut sim = SimCollector::with_scenario(seed, scenario);
    let mut preseed = sim.preseed_history(preseed_count.max(1));
    for frame in &mut preseed {
        frame.host.id = label.clone();
    }
    if tx
        .send(PeerUpdate::Backfill {
            host_idx,
            frames: preseed,
            status: PeerStatus::Local,
        })
        .is_err()
    {
        return;
    }

    let sleep_dur = Duration::from_millis(tick_ms.max(100));
    while !shutdown.load(Ordering::Acquire) {
        sleep_with_stop(sleep_dur, shutdown);
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if let Ok(mut snap) = sim.collect() {
            snap.host.id = label.clone();
            if tx
                .send(PeerUpdate::Tick {
                    host_idx,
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

fn run_local_collector_worker(
    host_idx: usize,
    tick_ms: u64,
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &AtomicBool,
) {
    let mut native = NativeCollector::new();
    if let Ok(first) = native.collect()
        && tx
            .send(PeerUpdate::Tick {
                host_idx,
                snapshot: Box::new(first),
                status: PeerStatus::Local,
            })
            .is_err()
    {
        return;
    }

    // Short first wait (150ms) gives TUI immediate live CPU/disk/net deltas on startup.
    let mut first_wait = true;
    while !shutdown.load(Ordering::Acquire) {
        let dur = if first_wait {
            first_wait = false;
            Duration::from_millis(150)
        } else {
            Duration::from_millis(tick_ms.max(100))
        };
        sleep_with_stop(dur, shutdown);
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match native.collect() {
            Ok(snap) => {
                if tx
                    .send(PeerUpdate::Tick {
                        host_idx,
                        snapshot: Box::new(snap),
                        status: PeerStatus::Local,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(err) => {
                if tx
                    .send(PeerUpdate::Status {
                        host_idx,
                        status: PeerStatus::Reconnecting {
                            last_error: Some(err.to_string()),
                        },
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

fn run_remote_worker(
    host_idx: usize,
    endpoints: &[Endpoint],
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &AtomicBool,
    local_fallback_tick_ms: Option<u64>,
) {
    let mut last_seen_ts: Option<u64> = None;
    let mut backoff_ms = 500_u64;
    let is_local = local_fallback_tick_ms.is_some();

    while !shutdown.load(Ordering::Acquire) {
        let t0 = Instant::now();
        match connect_ordered(endpoints) {
            Err(err) => {
                if let Some(tick_ms) = local_fallback_tick_ms {
                    run_local_collector_worker(host_idx, tick_ms, tx, shutdown);
                    return;
                }
                if tx
                    .send(PeerUpdate::Status {
                        host_idx,
                        status: PeerStatus::Reconnecting {
                            last_error: Some(err.to_string()),
                        },
                    })
                    .is_err()
                {
                    break;
                }
                sleep_with_stop(Duration::from_millis(backoff_ms), shutdown);
                backoff_ms = (backoff_ms * 2).min(5_000);
            }
            Ok((mut stream, transport)) => {
                backoff_ms = 500;
                let _ = stream.set_read_timeout(Some(STREAM_READ_TIMEOUT));
                let res = stream_connected_peer(
                    host_idx,
                    &mut stream,
                    &transport,
                    t0,
                    &mut last_seen_ts,
                    tx,
                    shutdown,
                    is_local,
                );
                if res.is_err() && !shutdown.load(Ordering::Acquire) {
                    if let Err(err) = res {
                        let _ = tx.send(PeerUpdate::Status {
                            host_idx,
                            status: PeerStatus::Reconnecting {
                                last_error: Some(err.to_string()),
                            },
                        });
                    }
                    sleep_with_stop(Duration::from_millis(backoff_ms), shutdown);
                }
            }
        }
    }
}

// REASON(2026-12-10): Keeps remote subscription state machine localized without extra wrapper structs.
#[allow(clippy::too_many_arguments)]
fn stream_connected_peer(
    host_idx: usize,
    stream: &mut BarodStream,
    transport: &str,
    connect_started: Instant,
    last_seen_ts: &mut Option<u64>,
    tx: &mpsc::Sender<PeerUpdate>,
    shutdown: &AtomicBool,
    is_local: bool,
) -> Result<(), CollectError> {
    write_frame(
        stream,
        &ClientRequest::Subscribe {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: *last_seen_ts,
        },
    )
    .map_err(|e| CollectError::Io(e.to_string()))?;

    read_hello_with_timeout(stream, shutdown)?;
    let rtt_ms = Some(connect_started.elapsed().as_millis() as u32);
    let status = if is_local {
        PeerStatus::Local
    } else {
        PeerStatus::Connected {
            rtt_ms,
            transport: transport.to_string(),
        }
    };

    let Some(ServerMessage::Backfill { frames }) = read_msg_with_timeout(stream, shutdown)? else {
        return Err(CollectError::Io(String::from("expected initial backfill")));
    };

    let mut decoder = DeltaDecoder::new();
    let mut batch = Vec::with_capacity(frames.len());
    for frame in frames {
        let snap = decoder
            .decode(frame)
            .map_err(|e| CollectError::Parse(e.to_string()))?;
        *last_seen_ts = Some(snap.timestamp_ms);
        batch.push(snap);
    }
    if tx
        .send(PeerUpdate::Backfill {
            host_idx,
            frames: batch,
            status: status.clone(),
        })
        .is_err()
    {
        return Ok(());
    }

    while !shutdown.load(Ordering::Acquire) {
        let Some(msg) = read_msg_with_timeout(stream, shutdown)? else {
            return Err(CollectError::Io(String::from("peer disconnected")));
        };
        match msg {
            ServerMessage::Tick(frame) => {
                let snap = decoder
                    .decode(frame)
                    .map_err(|e| CollectError::Parse(e.to_string()))?;
                *last_seen_ts = Some(snap.timestamp_ms);
                if tx
                    .send(PeerUpdate::Tick {
                        host_idx,
                        snapshot: Box::new(snap),
                        status: status.clone(),
                    })
                    .is_err()
                {
                    return Ok(());
                }
            }
            ServerMessage::Error { message } => return Err(CollectError::Io(message)),
            ServerMessage::Pong { .. }
            | ServerMessage::Hello { .. }
            | ServerMessage::Backfill { .. } => {}
        }
    }
    Ok(())
}

fn read_hello_with_timeout(
    stream: &mut BarodStream,
    shutdown: &AtomicBool,
) -> Result<(), CollectError> {
    let Some(msg) = read_msg_with_timeout(stream, shutdown)? else {
        return Err(CollectError::Io(String::from("peer closed during hello")));
    };
    match msg {
        ServerMessage::Hello {
            protocol_version, ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(CollectError::Parse(format!(
                    "protocol version {protocol_version} != {PROTOCOL_VERSION}"
                )));
            }
            Ok(())
        }
        ServerMessage::Error { message } => Err(CollectError::Io(message)),
        _ => Err(CollectError::Parse(String::from("expected hello"))),
    }
}

fn read_msg_with_timeout(
    stream: &mut BarodStream,
    shutdown: &AtomicBool,
) -> Result<Option<ServerMessage>, CollectError> {
    while !shutdown.load(Ordering::Acquire) {
        match read_frame::<_, ServerMessage>(stream) {
            Ok(msg) => return Ok(msg),
            Err(ProtocolError::TimedOut) => {}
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
