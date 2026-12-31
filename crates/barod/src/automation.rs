//! Executes the read-only automation contract (`baro capabilities`, `baro query`, `baro events`)
//! against deterministic demo telemetry or a local/remote `barod`.
//!
//! Only telemetry and history reads are issued, which the default read-only monitoring grant
//! already permits. A target that cannot be reached is an error, never a silent fallback, and
//! policy or revocation denials terminate immediately without retrying or failing over.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use baro_core::automation::{
    AutomationError, CallerContext, ConnectionState, DEFAULT_EVENT_BUFFER, DEFAULT_HEARTBEAT_MS,
    ErrorCode, EventCursor, EventEnvelope, EventQueue, EventStream, GapCause, HelloData,
    QueryReport, QueryRequest, SessionFilter, SessionScope, SourceKind, TimeSelection,
    group_samples, resolve_session, run_query, run_query_with_retention, session_tag_from_env,
    validate_samples,
};
use baro_core::collector::{CollectError, Collector};
use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus, validate_ssh_components};
use baro_core::protocol::{
    ClientRequest, DaemonSessionMeta, DeltaDecoder, HistoryQuery, HistoryQueryRejection,
    HistoryReply, HistorySampleSummary, MAX_HISTORY_SUMMARY_CHUNK_SAMPLES, PROTOCOL_VERSION,
    ServerMessage, decode_backfill_frames, read_frame_until, write_frame,
};
use baro_core::sim::{SIM_CADENCE_MS, SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{
    ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate, resolve_target_endpoints,
};
use crate::pairing::PairHelperClient;

/// Seed and preseed length shared with `baro --demo` so every interface shows the same samples.
pub const DEMO_SEED: u64 = 7;
pub const DEMO_PRESEED: usize = 120;
/// Wall-clock pacing of simulated demo ticks in `baro events --demo`.
pub const DEMO_EVENT_INTERVAL: Duration = Duration::from_millis(250);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(15);
const CONSUMER_WAIT_SLICE: Duration = Duration::from_millis(25);
const REPLAY_BACKPRESSURE_GRACE: Duration = Duration::from_millis(5);
const RPC_DEADLINE: Duration = Duration::from_secs(5);
const MAX_AUTOMATION_BACKFILL_FRAMES: usize = 16_384;
const MAX_AUTOMATION_BACKFILL_BYTES: usize = 128 * 1024 * 1024;
const MAX_AUTOMATION_SUMMARY_SAMPLES: usize = 65_536;
const MAX_AUTOMATION_DNS_LOOKUPS: usize = 8;
const SSH_DROP_JOIN_GRACE: Duration = Duration::from_millis(50);
const SESSION_INFO_NONCE: u64 = 0x4134_3453;
const WINDOW_NONCE: u64 = 0x4134_3457;
const LATEST_NONCE: u64 = 0x4134_344C;
const LEGACY_NONCE: u64 = 0x4134_3442;
const OUTPUT_TIMEOUT_MESSAGE: &str = "Event output timed out before completing an event line.";

static ACTIVE_AUTOMATION_DNS: AtomicUsize = AtomicUsize::new(0);

const URI_SCHEME_PREFIXES: &[&str] =
    &["unix:", "tcp:", "ssh:", "pair:", "http:", "https:", "file:"];

/// Returns whether a raw host target looks like a URI or may carry embedded credentials, so
/// errors never echo untrusted values verbatim.
#[must_use]
pub fn is_uri_or_credential_like(value: &str) -> bool {
    if value.contains("://")
        || value.contains(['/', '\\', '@', ':', '?', '#', '='])
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    URI_SCHEME_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

#[cfg(unix)]
fn current_ppid() -> Option<u32> {
    rustix::process::getppid().and_then(|pid| u32::try_from(pid.as_raw_nonzero().get()).ok())
}

#[cfg(not(unix))]
const fn current_ppid() -> Option<u32> {
    None
}

/// Builds the caller identity for `--session self` from this process.
#[must_use]
pub fn caller_context(telemetry_is_local: bool) -> CallerContext {
    CallerContext {
        pid: std::process::id(),
        ppid: current_ppid(),
        session_tag: session_tag_from_env(|key| std::env::var(key).ok()),
        telemetry_is_local,
    }
}

/// Endpoint of this machine's own daemon.
///
/// # Errors
/// Returns [`ErrorCode::InvalidArguments`] when the configured loopback address does not parse.
pub fn default_local_endpoint() -> Result<Endpoint, AutomationError> {
    #[cfg(unix)]
    {
        Ok(Endpoint::Unix(crate::server::default_socket_path()))
    }
    #[cfg(not(unix))]
    {
        Endpoint::parse(&format!("tcp://{}", crate::server::default_tcp_addr())).map_err(|err| {
            AutomationError::new(
                ErrorCode::InvalidArguments,
                format!("Invalid local daemon address: {err}"),
            )
        })
    }
}

/// Where automation commands read telemetry from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelemetryTarget {
    Demo(SimScenario),
    Daemon {
        label: HostId,
        endpoints: Vec<Endpoint>,
        source: SourceKind,
    },
}

impl TelemetryTarget {
    /// Resolves `--host` (or the local daemon when absent), refusing inactive saved hosts before
    /// any connection is attempted and never echoing raw untrusted host strings on error.
    ///
    /// # Errors
    /// Returns [`ErrorCode::HostInactive`] or [`ErrorCode::UnknownHost`].
    pub fn resolve(
        host: Option<&str>,
        registry: &HostRegistry,
        local: Endpoint,
    ) -> Result<Self, AutomationError> {
        let Some(raw) = host else {
            return Ok(Self::Daemon {
                label: HostId::localhost(),
                endpoints: vec![local],
                source: SourceKind::LocalDaemon,
            });
        };
        let (label, endpoints) = resolve_target_endpoints(raw, registry).map_err(|_| {
            let message = if is_uri_or_credential_like(raw) {
                "Invalid endpoint URI for --host. Use unix://, tcp://, ssh:// or pair://."
            } else {
                "Unknown host for --host. Add it with `baro hosts add` or pass a unix://, tcp://, ssh:// or pair:// URI."
            };
            AutomationError::new(ErrorCode::UnknownHost, message)
        })?;
        if registry.is_inactive(label.as_str()) {
            return Err(AutomationError::new(
                ErrorCode::HostInactive,
                format!(
                    "Host {} is inactive (imported from a backup). Enable it in `baro hosts` before querying it.",
                    label.as_str()
                ),
            ));
        }
        let source = if endpoints.iter().all(|ep| matches!(ep, Endpoint::Unix(_))) {
            SourceKind::LocalDaemon
        } else {
            SourceKind::RemoteDaemon
        };
        Ok(Self::Daemon {
            label,
            endpoints,
            source,
        })
    }

    #[must_use]
    pub const fn source(&self) -> SourceKind {
        match self {
            Self::Demo(_) => SourceKind::Demo,
            Self::Daemon { source, .. } => *source,
        }
    }

    /// Whether the calling process can appear in this telemetry (`--session self`).
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self.source(), SourceKind::LocalDaemon)
    }

    fn describe(&self) -> String {
        match self {
            Self::Demo(scenario) => format!("demo host {}", scenario.host_name()),
            Self::Daemon {
                source: SourceKind::LocalDaemon,
                ..
            } => String::from("the local daemon"),
            Self::Daemon { label, .. } => {
                if is_uri_or_credential_like(label.as_str()) {
                    String::from("requested endpoint")
                } else {
                    format!("host {}", label.as_str())
                }
            }
        }
    }
}

fn demo_collector(scenario: SimScenario) -> (SimCollector, Vec<SystemSnapshot>) {
    let mut sim = SimCollector::with_scenario(DEMO_SEED, scenario);
    let samples = sim.preseed_history(DEMO_PRESEED);
    (sim, samples)
}

/// Recognizes every policy, grant, revocation, or permission denial phrasing from `barod`,
/// `baro-net-pair` (`PairHelperError`, `evaluate_policy_file`, local control-socket guards), and
/// OS sockets so automation exits `4` and never retries or fails over.
#[must_use]
pub fn is_permission_or_policy_error(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    lowered.contains("permission_denied")
        || lowered.contains("permission denied")
        || lowered.contains("not permitted")
        || lowered.contains("policy_disabled")
        || lowered.contains("pairing disabled by device policy")
        || lowered.contains("disabled by device policy")
        || lowered.contains("remote pairing disabled")
        || lowered.contains("device-policy.jsonc")
        || lowered.contains("unable to inspect policy file")
        || lowered.contains("path is not a regular file")
        || lowered.contains("opened descriptor is not a regular file")
        || lowered.contains("refusing to open symlink")
        || lowered.contains("refusing to connect to non-socket path")
        || lowered.contains("refusing to write over symlink")
        || lowered.contains("helper control descriptor address must be loopback")
        || lowered.contains("insecure file permissions")
        || lowered.contains("remote_pairing_enabled")
        || lowered.contains("peer_revoked")
        || lowered.contains("grant_revoked")
        || lowered.contains("grant revoked")
        || lowered.contains("grant_expired")
        || lowered.contains("grant expired")
        || lowered.contains("unauthorized")
        || lowered.contains("not authorized")
        || lowered.contains("forbidden")
}

fn permission_denied_error(target: &TelemetryTarget) -> AutomationError {
    AutomationError::new(
        ErrorCode::PermissionDenied,
        format!(
            "{} refused the read-only telemetry request. Check device policy or grants with `baro pair status` / `baro pair grants`.",
            target.describe()
        ),
    )
}

fn transport_error(target: &TelemetryTarget, err: &CollectError) -> AutomationError {
    if is_permission_or_policy_error(&err.to_string()) {
        return permission_denied_error(target);
    }
    let hint = if target.is_local() {
        "Check `baro server status`."
    } else {
        "Check connectivity and daemon version with `baro hosts check`."
    };
    AutomationError::new(
        ErrorCode::TransportUnavailable,
        format!("Cannot read telemetry from {}. {hint}", target.describe()),
    )
}

/// Enforces `device-policy.jsonc` fail-closed before dialing any `pair://` endpoint so
/// disabled/invalid/non-regular policy files always classify as `PermissionDenied` (exit `4`).
fn check_pair_policy(target: &TelemetryTarget, ep: &Endpoint) -> Result<(), AutomationError> {
    let Endpoint::Pair { relay_url, .. } = ep else {
        return Ok(());
    };
    let client = PairHelperClient::from_env();
    let eval = client.evaluate_policy();
    if !eval.effective.remote_pairing_enabled {
        return Err(permission_denied_error(target));
    }
    if let Some(relay) = relay_url.as_deref()
        && !eval.effective.allows_relay_url(relay)
    {
        return Err(permission_denied_error(target));
    }
    if let Some(configured) = client.config().relay_url.as_deref()
        && !eval.effective.allows_relay_url(configured)
    {
        return Err(permission_denied_error(target));
    }
    Ok(())
}

/// Lightweight daemon metadata returned by `HistoryQuery::SessionInfo` (or legacy fallback)
/// paired with the single endpoint that answered.
#[derive(Debug, Clone)]
struct DaemonBounds {
    endpoint: Endpoint,
    host_id: String,
    tick_ms: u64,
    history_len: usize,
    history_capacity: usize,
    oldest_ts_ms: Option<u64>,
    latest_ts_ms: Option<u64>,
    last_evicted_ts_ms: Option<u64>,
}

impl DaemonBounds {
    /// Safe upper frame cap derived from ring retention rather than configured `tick_ms`, so
    /// high `tick_ms` settings never silently truncate retained samples in a bounded window.
    fn retention_cap(&self) -> usize {
        self.history_capacity.max(self.history_len).max(1)
    }
}

#[derive(Debug, Clone, Copy)]
struct BackfillLimits {
    max_frames: usize,
    max_bytes: usize,
}

#[derive(Debug)]
struct DecodedBackfill {
    frames: Vec<SystemSnapshot>,
    session_meta: Option<DaemonSessionMeta>,
}

struct DnsPermit {
    counter: &'static AtomicUsize,
}

impl DnsPermit {
    fn acquire(counter: &'static AtomicUsize, cap: usize) -> Option<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < cap).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self { counter })
    }
}

impl Drop for DnsPermit {
    fn drop(&mut self) {
        let _ = self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn parse_literal_ip(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().ok()
}

fn resolve_tcp_with_deadline_using<F>(
    host: &str,
    port: u16,
    deadline: Instant,
    counter: &'static AtomicUsize,
    cap: usize,
    lookup: F,
) -> Result<Vec<SocketAddr>, CollectError>
where
    F: FnOnce(String) -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(CollectError::Io(String::from("timed out resolving host")));
    }
    if let Some(ip) = parse_literal_ip(host) {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let Some(permit) = DnsPermit::acquire(counter, cap) else {
        return Err(CollectError::Io(String::from(
            "timed out resolving host: DNS concurrency limit reached",
        )));
    };
    let (tx, rx) = mpsc::channel();
    let target = format!("{host}:{port}");
    thread::Builder::new()
        .name(String::from("baro-auto-dns"))
        .spawn(move || {
            let _permit = permit;
            let _ = tx.send(lookup(target));
        })
        .map_err(|err| CollectError::Io(err.to_string()))?;
    let wait = deadline.saturating_duration_since(Instant::now());
    if wait.is_zero() {
        return Err(CollectError::Io(String::from("timed out resolving host")));
    }
    match rx.recv_timeout(wait) {
        Ok(Ok(addrs)) if !addrs.is_empty() => Ok(addrs),
        Ok(Ok(_)) => Err(CollectError::Io(String::from("no resolved addresses"))),
        Ok(Err(err)) => Err(CollectError::Io(err.to_string())),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(CollectError::Io(String::from("timed out resolving host")))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(CollectError::Io(String::from(
            "DNS lookup worker terminated",
        ))),
    }
}

fn resolve_tcp_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<Vec<SocketAddr>, CollectError> {
    resolve_tcp_with_deadline_using(
        host,
        port,
        deadline,
        &ACTIVE_AUTOMATION_DNS,
        MAX_AUTOMATION_DNS_LOOKUPS,
        |addr| addr.to_socket_addrs().map(Iterator::collect),
    )
}

/// Deadline-bounded stdio child stream for `ssh://` automation RPCs; kills and reaps the child
/// cleanly on timeout or drop so stalled SSH sessions never outlast `--timeout-ms`.
struct BoundedSshStream {
    child: Option<std::process::Child>,
    stdin: Option<std::process::ChildStdin>,
    rx: Option<mpsc::Receiver<io::Result<Vec<u8>>>>,
    pending: Vec<u8>,
    pending_pos: usize,
    deadline: Instant,
    reader_done: Arc<(Mutex<bool>, Condvar)>,
    reader: Option<thread::JoinHandle<()>>,
}

impl BoundedSshStream {
    // REASON(2026-12-29): Read-only automation RPC over ssh:// invokes barod --stdio bounded by the caller's deadline.
    #[allow(clippy::disallowed_types)]
    fn spawn_command(
        program: &str,
        args: &[String],
        deadline: Instant,
    ) -> Result<Self, CollectError> {
        let mut cmd = std::process::Command::new(program);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|err| CollectError::Io(err.to_string()))?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CollectError::Io(String::from("ssh stdin unavailable")));
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CollectError::Io(String::from("ssh stdout unavailable")));
        };
        let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(32);
        let reader_done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_signal = Arc::clone(&reader_done);
        let reader = match thread::Builder::new()
            .name(String::from("baro-auto-ssh-read"))
            .spawn(move || {
                let mut scratch = [0_u8; 8_192];
                loop {
                    match stdout.read(&mut scratch) {
                        Ok(0) => break,
                        Ok(n) => {
                            let Some(chunk) = scratch.get(..n) else {
                                break;
                            };
                            if tx.send(Ok(chunk.to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            break;
                        }
                    }
                }
                let mut finished = done_signal.0.lock().unwrap_or_else(PoisonError::into_inner);
                *finished = true;
                done_signal.1.notify_all();
            }) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CollectError::Io(err.to_string()));
            }
        };
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            rx: Some(rx),
            pending: Vec::new(),
            pending_pos: 0,
            deadline,
            reader_done,
            reader: Some(reader),
        })
    }

    fn connect_ssh(
        target: &str,
        port: Option<u16>,
        remote_bin: Option<&str>,
        deadline: Instant,
    ) -> Result<Self, CollectError> {
        let bin = remote_bin.unwrap_or("barod");
        validate_ssh_components(target, Some(bin))
            .map_err(|err| CollectError::Io(err.to_string()))?;
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(CollectError::Io(String::from("timed out")));
        }
        let connect_secs = rem
            .as_secs()
            .saturating_add(u64::from(rem.subsec_nanos() > 0))
            .clamp(1, 5);
        let mut args = vec![
            String::from("-o"),
            String::from("BatchMode=yes"),
            String::from("-o"),
            format!("ConnectTimeout={connect_secs}"),
            String::from("-o"),
            String::from("ServerAliveInterval=5"),
            String::from("-o"),
            String::from("ServerAliveCountMax=2"),
            String::from("-T"),
        ];
        if let Some(p) = port {
            args.push(String::from("-p"));
            args.push(p.to_string());
        }
        args.push(String::from("--"));
        args.push(target.to_owned());
        args.push(bin.to_owned());
        args.push(String::from("--stdio"));
        Self::spawn_command("ssh", &args, deadline)
    }

    fn copy_buffered(&mut self, dst: &mut [u8]) -> usize {
        let Some(rest) = self.pending.get(self.pending_pos..) else {
            return 0;
        };
        if rest.is_empty() {
            return 0;
        }
        let n = dst.len().min(rest.len());
        if let (Some(out), Some(src)) = (dst.get_mut(..n), rest.get(..n)) {
            out.copy_from_slice(src);
            self.pending_pos += n;
            if self.pending_pos >= self.pending.len() {
                self.pending.clear();
                self.pending_pos = 0;
            }
            return n;
        }
        0
    }
}

impl Read for BoundedSshStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let cached = self.copy_buffered(buf);
        if cached > 0 {
            return Ok(cached);
        }
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ssh rpc deadline expired",
            ));
        }
        let Some(rx) = self.rx.as_ref() else {
            return Ok(0);
        };
        match rx.recv_timeout(rem) {
            Ok(Ok(chunk)) if chunk.is_empty() => Ok(0),
            Ok(Ok(chunk)) => {
                self.pending = chunk;
                self.pending_pos = 0;
                Ok(self.copy_buffered(buf))
            }
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ssh rpc deadline expired",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(0),
        }
    }
}

impl Write for BoundedSshStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self
            .deadline
            .saturating_duration_since(Instant::now())
            .is_zero()
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ssh rpc deadline expired",
            ));
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ssh stdin closed",
            ));
        };
        stdin.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self
            .deadline
            .saturating_duration_since(Instant::now())
            .is_zero()
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ssh rpc deadline expired",
            ));
        }
        self.stdin.as_mut().map_or(Ok(()), Write::flush)
    }
}

impl Drop for BoundedSshStream {
    fn drop(&mut self) {
        drop(self.stdin.take());
        drop(self.rx.take());
        if let Some(mut child) = self.child.take() {
            // Kill the entire spawned process group on Unix so descendants holding inherited
            // stdout open terminate immediately and cannot block reader cleanup.
            #[cfg(unix)]
            if let Ok(raw_pid) = i32::try_from(child.id())
                && let Some(pgid) = rustix::process::Pid::from_raw(raw_pid)
            {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader.take() {
            let mut finished = self
                .reader_done
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let wait_end = Instant::now() + SSH_DROP_JOIN_GRACE;
            while !*finished {
                let rem = wait_end.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                finished = self
                    .reader_done
                    .1
                    .wait_timeout(finished, rem)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            let can_join = *finished;
            drop(finished);
            if can_join {
                let _ = handle.join();
            }
        }
    }
}

enum AutomationTransport {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(TcpStream),
    Pair(crate::pairing::PairTransportStream),
    Ssh(BoundedSshStream),
}

impl AutomationTransport {
    fn set_read_timeout(&mut self, timeout: Duration, deadline: Instant) {
        let slice = Some(timeout.max(Duration::from_millis(1)));
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_read_timeout(slice);
            }
            Self::Tcp(s) => {
                let _ = s.set_read_timeout(slice);
            }
            Self::Pair(s) => {
                let _ = s.set_read_timeout(slice);
            }
            Self::Ssh(s) => {
                s.deadline = deadline;
            }
        }
    }

    fn set_write_timeout(&mut self, timeout: Duration, deadline: Instant) {
        let slice = Some(timeout.max(Duration::from_millis(1)));
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_write_timeout(slice);
            }
            Self::Tcp(s) => {
                let _ = s.set_write_timeout(slice);
            }
            Self::Pair(s) => {
                let _ = s.set_write_timeout(slice);
            }
            Self::Ssh(s) => {
                s.deadline = deadline;
            }
        }
    }
}

/// Deadline-aware RPC transport that recomputes remaining time and updates the underlying
/// socket/stdio timeout before EVERY single read and write syscall.
struct AutomationStream {
    transport: AutomationTransport,
    deadline: Instant,
}

impl Read for AutomationStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "RPC deadline exceeded",
            ));
        }
        self.transport.set_read_timeout(rem, self.deadline);
        match &mut self.transport {
            #[cfg(unix)]
            AutomationTransport::Unix(s) => s.read(buf),
            AutomationTransport::Tcp(s) => s.read(buf),
            AutomationTransport::Pair(s) => s.read(buf),
            AutomationTransport::Ssh(s) => s.read(buf),
        }
    }
}

impl Write for AutomationStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "RPC deadline exceeded",
            ));
        }
        self.transport.set_write_timeout(rem, self.deadline);
        match &mut self.transport {
            #[cfg(unix)]
            AutomationTransport::Unix(s) => s.write(buf),
            AutomationTransport::Tcp(s) => s.write(buf),
            AutomationTransport::Pair(s) => s.write(buf),
            AutomationTransport::Ssh(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "RPC deadline exceeded",
            ));
        }
        self.transport.set_write_timeout(rem, self.deadline);
        match &mut self.transport {
            #[cfg(unix)]
            AutomationTransport::Unix(s) => s.flush(),
            AutomationTransport::Tcp(s) => s.flush(),
            AutomationTransport::Pair(s) => s.flush(),
            AutomationTransport::Ssh(s) => s.flush(),
        }
    }
}

fn map_connect_io_err(err: &io::Error) -> CollectError {
    if err.kind() == io::ErrorKind::PermissionDenied {
        CollectError::Io(format!("permission_denied: {err}"))
    } else {
        CollectError::Io(err.to_string())
    }
}

fn is_legacy_unsupported(message: &str) -> bool {
    let trimmed = message.trim();
    trimmed.eq_ignore_ascii_case("unsupported request")
        || trimmed.eq_ignore_ascii_case("unsupported local request")
}

/// Connects to one endpoint respecting `deadline` across DNS lookup, TCP/pair/SSH connect,
/// and per-syscall socket/stdio I/O timeouts.
fn connect_ep_with_deadline(
    ep: &Endpoint,
    deadline: Instant,
) -> Result<AutomationStream, CollectError> {
    if deadline_expired(Some(deadline)) {
        return Err(CollectError::Io(String::from("timed out")));
    }
    let transport = match ep {
        Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                let sock = std::os::unix::net::UnixStream::connect(path)
                    .map_err(|e| map_connect_io_err(&e))?;
                AutomationTransport::Unix(sock)
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                return Err(CollectError::Io(String::from(
                    "unix sockets unavailable on this platform",
                )));
            }
        }
        Endpoint::Tcp { host, port } => {
            let addrs = resolve_tcp_with_deadline(host, *port, deadline)?;
            let mut last_err = io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addr");
            let mut connected = None;
            for addr in addrs {
                let slice = deadline.saturating_duration_since(Instant::now());
                if slice.is_zero() {
                    return Err(CollectError::Io(String::from("timed out")));
                }
                match TcpStream::connect_timeout(&addr, slice) {
                    Ok(sock) => {
                        connected = Some(AutomationTransport::Tcp(sock));
                        break;
                    }
                    Err(err) => last_err = err,
                }
            }
            connected.ok_or_else(|| map_connect_io_err(&last_err))?
        }
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            direct_addrs,
            ..
        } => {
            let sock = crate::pairing::connect_pair_endpoint(
                endpoint_id,
                relay_url.as_deref(),
                direct_addrs,
                None,
                Some(deadline),
            )
            .map_err(|e| map_connect_io_err(&e))?;
            AutomationTransport::Pair(sock)
        }
        Endpoint::Ssh {
            target,
            port,
            remote_bin,
        } => {
            let ssh =
                BoundedSshStream::connect_ssh(target, *port, remote_bin.as_deref(), deadline)?;
            AutomationTransport::Ssh(ssh)
        }
    };
    if deadline_expired(Some(deadline)) {
        return Err(CollectError::Io(String::from("timed out")));
    }
    Ok(AutomationStream {
        transport,
        deadline,
    })
}

fn send_ping_and_request(
    stream: &mut AutomationStream,
    nonce: u64,
    req: &ClientRequest,
    deadline: Instant,
) -> Result<Option<ServerMessage>, CollectError> {
    let ping = ClientRequest::Ping { nonce };
    write_frame(stream, &ping).map_err(|err| CollectError::Io(err.to_string()))?;
    write_frame(stream, req).map_err(|err| CollectError::Io(err.to_string()))?;
    match read_frame_until::<_, ServerMessage>(stream, deadline, None) {
        Ok(Some(ServerMessage::Pong { nonce: got, .. })) if got == nonce => {}
        Ok(Some(ServerMessage::Error { message })) => return Err(CollectError::Io(message)),
        Ok(Some(_)) => return Err(CollectError::Parse(String::from("unexpected ping reply"))),
        Ok(None) => return Err(CollectError::Io(String::from("peer closed during ping"))),
        Err(err) => return Err(CollectError::Io(err.to_string())),
    }
    read_frame_until::<_, ServerMessage>(stream, deadline, None)
        .map_err(|err| CollectError::Io(err.to_string()))
}

fn snapshot_decoded_bytes(snap: &SystemSnapshot) -> usize {
    let mut total = std::mem::size_of::<SystemSnapshot>()
        .saturating_add(snap.host.id.as_str().len())
        .saturating_add(snap.host.os_name.len())
        .saturating_add(snap.host.hardware_summary.len())
        .saturating_add(
            snap.cpu
                .per_core_pct
                .len()
                .saturating_mul(std::mem::size_of::<baro_core::types::Percent>()),
        );
    for gpu in &snap.gpus {
        total = total
            .saturating_add(std::mem::size_of::<baro_core::types::GpuMetrics>())
            .saturating_add(gpu.name.len());
    }
    for proc in &snap.processes {
        total = total
            .saturating_add(std::mem::size_of::<baro_core::types::ProcessSample>())
            .saturating_add(proc.name.len())
            .saturating_add(proc.cmdline.len())
            .saturating_add(proc.cwd.as_deref().map_or(0, str::len))
            .saturating_add(proc.session_tag.as_deref().map_or(0, str::len));
    }
    if let Some(ev) = &snap.network.evidence {
        total = total.saturating_add(ev.interval.interface.len());
    }
    if let Some(frame) = &snap.frame {
        total = total.saturating_add(frame.target_name.len());
    }
    total
}

enum BackfillMsg {
    Batch {
        frames: Vec<baro_core::protocol::StreamFrame>,
        done: bool,
    },
    Other(ServerMessage),
}

fn decode_backfill_msg(
    msg: ServerMessage,
) -> Result<BackfillMsg, baro_core::protocol::ProtocolError> {
    match msg {
        ServerMessage::Backfill { frames, done } => Ok(BackfillMsg::Batch { frames, done }),
        ServerMessage::CompressedBackfill { payload, done } => Ok(BackfillMsg::Batch {
            frames: decode_backfill_frames(&payload)?,
            done,
        }),
        other => Ok(BackfillMsg::Other(other)),
    }
}

/// Strictly decodes `ServerMessage::Backfill` / `CompressedBackfill` batches up to `done: true`,
/// enforcing both frame-count and decoded-memory ceilings and rejecting premature EOF or unexpected frames.
fn read_decoded_backfill_with_limits<R: Read>(
    stream: &mut R,
    deadline: Instant,
    limits: BackfillLimits,
) -> Result<DecodedBackfill, CollectError> {
    let mut decoder = DeltaDecoder::new();
    let mut frames = Vec::new();
    let mut session_meta = None;
    let mut decoded_bytes = 0_usize;
    loop {
        let msg = match read_frame_until::<_, ServerMessage>(stream, deadline, None) {
            Ok(Some(m)) => m,
            Ok(None) => {
                return Err(CollectError::Parse(String::from(
                    "peer closed before backfill completed",
                )));
            }
            Err(err) => return Err(CollectError::Io(err.to_string())),
        };
        match decode_backfill_msg(msg).map_err(|err| CollectError::Parse(err.to_string()))? {
            BackfillMsg::Other(ServerMessage::SessionMeta(meta)) => {
                session_meta = Some(meta);
            }
            BackfillMsg::Batch {
                frames: batch,
                done,
            } => {
                for frame in batch {
                    if frames.len() >= limits.max_frames {
                        return Err(CollectError::Parse(format!(
                            "backfill frame count exceeds client limit ({})",
                            limits.max_frames
                        )));
                    }
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| CollectError::Parse(err.to_string()))?;
                    decoded_bytes = decoded_bytes.saturating_add(snapshot_decoded_bytes(&snap));
                    if decoded_bytes > limits.max_bytes {
                        return Err(CollectError::Parse(String::from(
                            "backfill decoded payload exceeds client memory limit",
                        )));
                    }
                    frames.push(snap);
                }
                if done {
                    return Ok(DecodedBackfill {
                        frames,
                        session_meta,
                    });
                }
            }
            BackfillMsg::Other(ServerMessage::Error { message }) => {
                return Err(CollectError::Io(message));
            }
            BackfillMsg::Other(_) => {
                return Err(CollectError::Parse(String::from(
                    "unexpected server message during backfill",
                )));
            }
        }
    }
}

fn read_decoded_backfill_until(
    stream: &mut AutomationStream,
    deadline: Instant,
    max_frames_cap: Option<usize>,
) -> Result<DecodedBackfill, CollectError> {
    let max_frames = max_frames_cap.map_or(MAX_AUTOMATION_BACKFILL_FRAMES, |cap| {
        cap.min(MAX_AUTOMATION_BACKFILL_FRAMES)
    });
    read_decoded_backfill_with_limits(
        stream,
        deadline,
        BackfillLimits {
            max_frames,
            max_bytes: MAX_AUTOMATION_BACKFILL_BYTES,
        },
    )
}

/// Streams a legacy `RequestBackfill` response under the caller's remaining `deadline`,
/// filtering to `from_ms..=to_ms` while enforcing client-side frame/memory limits and `done: true`.
fn fetch_legacy_backfill_filtered(
    ep: &Endpoint,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    deadline: Instant,
) -> Result<(Vec<SystemSnapshot>, usize, u64), CollectError> {
    let mut stream = connect_ep_with_deadline(ep, deadline)?;
    let req = ClientRequest::RequestBackfill {
        protocol_version: PROTOCOL_VERSION,
        since_ts_ms: None,
    };
    let (history_capacity, tick_ms) =
        match send_ping_and_request(&mut stream, LEGACY_NONCE, &req, deadline)? {
            Some(ServerMessage::Hello {
                protocol_version,
                history_capacity,
                tick_ms,
                ..
            }) if protocol_version == PROTOCOL_VERSION => (history_capacity, tick_ms.max(1)),
            Some(ServerMessage::Error { message }) => return Err(CollectError::Io(message)),
            Some(_) => return Err(CollectError::Parse(String::from("expected server hello"))),
            None => {
                return Err(CollectError::Io(String::from(
                    "peer closed during legacy backfill",
                )));
            }
        };
    let retained_cap = max_frames.map_or(MAX_AUTOMATION_BACKFILL_FRAMES, |cap| {
        cap.min(MAX_AUTOMATION_BACKFILL_FRAMES)
    });
    let mut decoder = DeltaDecoder::new();
    let mut ring: VecDeque<SystemSnapshot> = VecDeque::with_capacity(retained_cap.min(64));
    let mut retained_bytes = 0_usize;
    let mut decoded_total = 0_usize;
    loop {
        let msg = match read_frame_until::<_, ServerMessage>(&mut stream, deadline, None) {
            Ok(Some(m)) => m,
            Ok(None) => {
                return Err(CollectError::Parse(String::from(
                    "peer closed before legacy backfill completed",
                )));
            }
            Err(err) => return Err(CollectError::Io(err.to_string())),
        };
        match decode_backfill_msg(msg).map_err(|err| CollectError::Parse(err.to_string()))? {
            BackfillMsg::Other(ServerMessage::SessionMeta(_)) => {}
            BackfillMsg::Batch { frames, done } => {
                for frame in frames {
                    if decoded_total >= MAX_AUTOMATION_BACKFILL_FRAMES {
                        return Err(CollectError::Parse(format!(
                            "backfill frame count exceeds client limit ({MAX_AUTOMATION_BACKFILL_FRAMES})"
                        )));
                    }
                    decoded_total = decoded_total.saturating_add(1);
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| CollectError::Parse(err.to_string()))?;
                    let snap_bytes = snapshot_decoded_bytes(&snap);
                    if retained_bytes.saturating_add(snap_bytes) > MAX_AUTOMATION_BACKFILL_BYTES {
                        return Err(CollectError::Parse(String::from(
                            "backfill decoded payload exceeds client memory limit",
                        )));
                    }
                    if retained_cap == 0
                        || from_ms.is_some_and(|lo| snap.timestamp_ms < lo)
                        || to_ms.is_some_and(|hi| snap.timestamp_ms > hi)
                    {
                        continue;
                    }
                    if ring.len() >= retained_cap
                        && let Some(evicted) = ring.pop_front()
                    {
                        retained_bytes =
                            retained_bytes.saturating_sub(snapshot_decoded_bytes(&evicted));
                    }
                    retained_bytes = retained_bytes.saturating_add(snap_bytes);
                    ring.push_back(snap);
                }
                if done {
                    return Ok((Vec::from(ring), history_capacity, tick_ms));
                }
            }
            BackfillMsg::Other(ServerMessage::Error { message }) => {
                return Err(CollectError::Io(message));
            }
            BackfillMsg::Other(_) => {
                return Err(CollectError::Parse(String::from(
                    "unexpected server message during legacy backfill",
                )));
            }
        }
    }
}

/// Fetches lightweight `SessionInfo` from one endpoint without transferring full snapshots.
fn query_single_session_info(
    ep: &Endpoint,
    deadline: Instant,
) -> Result<DaemonBounds, CollectError> {
    let mut stream = connect_ep_with_deadline(ep, deadline)?;
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query: HistoryQuery::SessionInfo,
    };
    match send_ping_and_request(&mut stream, SESSION_INFO_NONCE, &req, deadline)? {
        Some(ServerMessage::History(HistoryReply::SessionInfo(info))) => Ok(DaemonBounds {
            endpoint: ep.clone(),
            host_id: info.host_id.as_str().to_owned(),
            tick_ms: info.tick_ms.max(1),
            history_len: info.history_len,
            history_capacity: info.history_capacity.max(info.history_len).max(1),
            oldest_ts_ms: info.oldest_ts_ms,
            latest_ts_ms: info.latest_ts_ms,
            last_evicted_ts_ms: info.last_evicted_ts_ms,
        }),
        Some(ServerMessage::Error { message }) if !is_legacy_unsupported(&message) => {
            Err(CollectError::Io(message))
        }
        Some(ServerMessage::Error { .. }) | None => {
            if deadline_expired(Some(deadline)) {
                return Err(CollectError::Io(String::from("timed out")));
            }
            query_legacy_summary_bounds(ep, deadline)
        }
        Some(_) => Err(CollectError::Parse(String::from(
            "expected session info reply",
        ))),
    }
}

struct SummaryChunkFields {
    host_id: HostId,
    first_ms: u64,
    last_ms: u64,
    total_count: usize,
    samples: Vec<HistorySampleSummary>,
    done: bool,
}

/// Streaming validator for `HistoryReply::SummaryChunk` replies checking host ID consistency,
/// range bounds, sample cap, monotonic timestamps, and exact delivered sample count.
struct SummaryValidator {
    host_id: HostId,
    first_ms: u64,
    last_ms: u64,
    total_count: usize,
    delivered: usize,
    first_delivered_ms: Option<u64>,
    last_delivered_ms: Option<u64>,
}

impl SummaryValidator {
    fn from_first(first: &SummaryChunkFields) -> Result<Self, CollectError> {
        if first.total_count > MAX_AUTOMATION_SUMMARY_SAMPLES {
            return Err(CollectError::Parse(format!(
                "history summary total {} exceeds client limit {MAX_AUTOMATION_SUMMARY_SAMPLES}",
                first.total_count
            )));
        }
        if first.total_count == 0 && (!first.samples.is_empty() || !first.done) {
            return Err(CollectError::Parse(String::from(
                "malformed empty history summary chunk",
            )));
        }
        if first.total_count > 0 && first.first_ms > first.last_ms {
            return Err(CollectError::Parse(String::from(
                "malformed history summary range",
            )));
        }
        let mut validator = Self {
            host_id: first.host_id.clone(),
            first_ms: first.first_ms,
            last_ms: first.last_ms,
            total_count: first.total_count,
            delivered: 0,
            first_delivered_ms: None,
            last_delivered_ms: None,
        };
        validator.ingest(first)?;
        Ok(validator)
    }

    fn ingest(&mut self, chunk: &SummaryChunkFields) -> Result<(), CollectError> {
        if chunk.samples.len() > MAX_HISTORY_SUMMARY_CHUNK_SAMPLES {
            return Err(CollectError::Parse(format!(
                "history summary chunk exceeds {MAX_HISTORY_SUMMARY_CHUNK_SAMPLES} samples"
            )));
        }
        if chunk.host_id != self.host_id
            || chunk.first_ms != self.first_ms
            || chunk.last_ms != self.last_ms
            || chunk.total_count != self.total_count
        {
            return Err(CollectError::Parse(String::from(
                "inconsistent metadata across history summary chunks",
            )));
        }
        if self.delivered.saturating_add(chunk.samples.len()) > self.total_count {
            return Err(CollectError::Parse(String::from(
                "history summary samples exceed advertised total count",
            )));
        }
        for row in &chunk.samples {
            if self
                .last_delivered_ms
                .is_some_and(|prev| row.timestamp_ms <= prev)
            {
                return Err(CollectError::Parse(String::from(
                    "history summary timestamps are not strictly increasing",
                )));
            }
            if row.timestamp_ms < self.first_ms || row.timestamp_ms > self.last_ms {
                return Err(CollectError::Parse(String::from(
                    "history summary sample outside advertised range",
                )));
            }
            if self.first_delivered_ms.is_none() {
                self.first_delivered_ms = Some(row.timestamp_ms);
            }
            self.last_delivered_ms = Some(row.timestamp_ms);
        }
        self.delivered = self.delivered.saturating_add(chunk.samples.len());
        if chunk.done {
            if self.delivered != self.total_count {
                return Err(CollectError::Parse(String::from(
                    "history summary final count does not match advertised total",
                )));
            }
            if self.total_count > 0
                && (self.first_delivered_ms != Some(self.first_ms)
                    || self.last_delivered_ms != Some(self.last_ms))
            {
                return Err(CollectError::Parse(String::from(
                    "history summary bounds do not match delivered samples",
                )));
            }
        }
        Ok(())
    }

    fn into_bounds(self, endpoint: Endpoint) -> DaemonBounds {
        DaemonBounds {
            endpoint,
            host_id: self.host_id.as_str().to_owned(),
            tick_ms: SIM_CADENCE_MS,
            history_len: self.total_count,
            history_capacity: self.total_count.max(1),
            oldest_ts_ms: (self.total_count > 0).then_some(self.first_ms),
            latest_ts_ms: (self.total_count > 0).then_some(self.last_ms),
            last_evicted_ts_ms: None,
        }
    }
}

fn validate_summary_stream<R: Read>(
    ep: &Endpoint,
    first: &SummaryChunkFields,
    stream: &mut R,
    deadline: Instant,
) -> Result<DaemonBounds, CollectError> {
    let mut validator = SummaryValidator::from_first(first)?;
    let mut done = first.done;
    while !done {
        match read_frame_until::<_, ServerMessage>(stream, deadline, None) {
            Ok(Some(ServerMessage::History(HistoryReply::SummaryChunk {
                host_id,
                first_ms,
                last_ms,
                total_count,
                samples,
                done: chunk_done,
            }))) => {
                let chunk = SummaryChunkFields {
                    host_id,
                    first_ms,
                    last_ms,
                    total_count,
                    samples,
                    done: chunk_done,
                };
                validator.ingest(&chunk)?;
                done = chunk_done;
            }
            Ok(Some(ServerMessage::Error { message })) => return Err(CollectError::Io(message)),
            Ok(None) => {
                return Err(CollectError::Parse(String::from(
                    "peer closed before history summary completed",
                )));
            }
            Ok(Some(_)) => {
                return Err(CollectError::Parse(String::from(
                    "unexpected message during history summary",
                )));
            }
            Err(err) => return Err(CollectError::Io(err.to_string())),
        }
    }
    Ok(validator.into_bounds(ep.clone()))
}

fn query_legacy_summary_bounds(
    ep: &Endpoint,
    deadline: Instant,
) -> Result<DaemonBounds, CollectError> {
    let mut stream = connect_ep_with_deadline(ep, deadline)?;
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query: HistoryQuery::Summary {
            from_ms: None,
            to_ms: None,
        },
    };
    match send_ping_and_request(&mut stream, LEGACY_NONCE, &req, deadline)? {
        Some(ServerMessage::History(HistoryReply::SummaryChunk {
            host_id,
            first_ms,
            last_ms,
            total_count,
            samples,
            done,
        })) => validate_summary_stream(
            ep,
            &SummaryChunkFields {
                host_id,
                first_ms,
                last_ms,
                total_count,
                samples,
                done,
            },
            &mut stream,
            deadline,
        ),
        Some(ServerMessage::History(HistoryReply::Rejected(HistoryQueryRejection::Empty))) => {
            Ok(DaemonBounds {
                endpoint: ep.clone(),
                host_id: String::new(),
                tick_ms: SIM_CADENCE_MS,
                history_len: 0,
                history_capacity: 1,
                oldest_ts_ms: None,
                latest_ts_ms: None,
                last_evicted_ts_ms: None,
            })
        }
        Some(ServerMessage::Error { message }) if !is_legacy_unsupported(&message) => {
            Err(CollectError::Io(message))
        }
        Some(ServerMessage::Error { .. }) | None => {
            if deadline_expired(Some(deadline)) {
                return Err(CollectError::Io(String::from("timed out")));
            }
            let (frames, cap, tick_ms) =
                fetch_legacy_backfill_filtered(ep, None, None, None, deadline)?;
            Ok(DaemonBounds {
                endpoint: ep.clone(),
                host_id: frames
                    .first()
                    .map_or_else(String::new, |s| s.host.id.as_str().to_owned()),
                tick_ms,
                history_len: frames.len(),
                history_capacity: cap.max(frames.len()).max(1),
                oldest_ts_ms: frames.first().map(|s| s.timestamp_ms),
                latest_ts_ms: frames.last().map(|s| s.timestamp_ms),
                last_evicted_ts_ms: None,
            })
        }
        Some(ServerMessage::History(HistoryReply::Rejected(rej))) => Err(CollectError::Parse(
            format!("history summary rejected: {rej:?}"),
        )),
        Some(_) => Err(CollectError::Parse(String::from(
            "expected history summary reply",
        ))),
    }
}

/// Fetches a bounded history window respecting `deadline`, stepping down
/// `WindowCompressed -> Window -> RequestBackfill` on the exact same remaining deadline so
/// released daemons that reject only the compressed tag keep `SessionMeta` and compaction counts.
fn fetch_window_with_deadline(
    ep: &Endpoint,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    deadline: Instant,
) -> Result<DecodedBackfill, CollectError> {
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
    for query in queries {
        if deadline_expired(Some(deadline)) {
            return Err(CollectError::Io(String::from("timed out")));
        }
        let mut stream = connect_ep_with_deadline(ep, deadline)?;
        let req = ClientRequest::RequestHistory {
            protocol_version: PROTOCOL_VERSION,
            query,
        };
        match send_ping_and_request(&mut stream, WINDOW_NONCE, &req, deadline)? {
            Some(ServerMessage::Hello {
                protocol_version, ..
            }) if protocol_version == PROTOCOL_VERSION => {
                return read_decoded_backfill_until(&mut stream, deadline, max_frames);
            }
            Some(ServerMessage::Error { message }) if !is_legacy_unsupported(&message) => {
                return Err(CollectError::Io(message));
            }
            Some(ServerMessage::Error { .. }) | None => {
                drop(stream);
            }
            Some(ServerMessage::History(HistoryReply::Rejected(rej))) => {
                return Err(CollectError::Parse(format!(
                    "history window rejected: {rej:?}"
                )));
            }
            Some(_) => return Err(CollectError::Parse(String::from("expected server hello"))),
        }
    }
    if deadline_expired(Some(deadline)) {
        return Err(CollectError::Io(String::from("timed out")));
    }
    let (frames, _, _) = fetch_legacy_backfill_filtered(ep, from_ms, to_ms, max_frames, deadline)?;
    Ok(DecodedBackfill {
        frames,
        session_meta: None,
    })
}

/// Fetches the single latest snapshot respecting `deadline` and enforcing a 1-frame client limit.
fn fetch_latest_with_deadline(
    ep: &Endpoint,
    deadline: Instant,
) -> Result<SystemSnapshot, CollectError> {
    let mut stream = connect_ep_with_deadline(ep, deadline)?;
    let req = ClientRequest::RequestLatest {
        protocol_version: PROTOCOL_VERSION,
    };
    match send_ping_and_request(&mut stream, LATEST_NONCE, &req, deadline)? {
        Some(ServerMessage::Hello {
            protocol_version, ..
        }) if protocol_version == PROTOCOL_VERSION => {
            read_decoded_backfill_until(&mut stream, deadline, Some(1))?
                .frames
                .into_iter()
                .last()
                .ok_or_else(|| CollectError::Parse(String::from("peer buffered zero snapshots")))
        }
        Some(ServerMessage::Error { message }) if !is_legacy_unsupported(&message) => {
            Err(CollectError::Io(message))
        }
        Some(ServerMessage::Error { .. }) | None => {
            if deadline_expired(Some(deadline)) {
                return Err(CollectError::Io(String::from("timed out")));
            }
            let (frames, _, _) = fetch_legacy_backfill_filtered(ep, None, None, Some(1), deadline)?;
            frames
                .into_iter()
                .last()
                .ok_or_else(|| CollectError::Parse(String::from("peer buffered zero snapshots")))
        }
        Some(_) => Err(CollectError::Parse(String::from("expected server hello"))),
    }
}

/// Probes endpoints in order, pinning the first responsive endpoint and stopping immediately on
/// any policy or permission denial without dialing subsequent endpoints.
fn select_endpoint_bounds(
    target: &TelemetryTarget,
    endpoints: &[Endpoint],
    deadline: Instant,
) -> Result<DaemonBounds, AutomationError> {
    let mut last_err = CollectError::Io(String::from("no endpoints configured"));
    for ep in endpoints {
        check_pair_policy(target, ep)?;
        match query_single_session_info(ep, deadline) {
            Ok(bounds) => return Ok(bounds),
            Err(err) if is_permission_or_policy_error(&err.to_string()) => {
                return Err(permission_denied_error(target));
            }
            Err(err) => {
                last_err = err;
                if deadline_expired(Some(deadline)) {
                    break;
                }
            }
        }
    }
    Err(transport_error(target, &last_err))
}

/// Loads retained samples from `target`, validated for one host and increasing time.
///
/// # Errors
/// Returns a transport, permission or history error.
pub fn load_samples(target: &TelemetryTarget) -> Result<Vec<SystemSnapshot>, AutomationError> {
    let samples = match target {
        TelemetryTarget::Demo(scenario) => demo_collector(*scenario).1,
        TelemetryTarget::Daemon { endpoints, .. } => {
            let deadline = Instant::now() + RPC_DEADLINE;
            let bounds = select_endpoint_bounds(target, endpoints, deadline)?;
            let (Some(oldest), Some(latest)) = (bounds.oldest_ts_ms, bounds.latest_ts_ms) else {
                return Err(AutomationError::new(
                    ErrorCode::NoRetainedHistory,
                    "No samples retained by the selected daemon yet. Wait for a tick and retry.",
                ));
            };
            fetch_window_with_deadline(
                &bounds.endpoint,
                Some(oldest),
                Some(latest),
                Some(bounds.retention_cap()),
                deadline,
            )
            .map_err(|err| transport_error(target, &err))?
            .frames
        }
    };
    validate_samples(&samples)?;
    Ok(samples)
}

/// Runs `baro query` against `target`, bounding daemon backfill RPCs from lightweight
/// `SessionInfo` metadata without ever truncating valid samples due to configured `tick_ms`.
///
/// # Errors
/// Returns a transport, permission or history error; unresolved sessions and empty ranges are
/// reported inside the returned document instead.
pub fn execute_query(
    target: &TelemetryTarget,
    request: &QueryRequest,
    caller: &CallerContext,
) -> Result<QueryReport, AutomationError> {
    match target {
        TelemetryTarget::Demo(scenario) => {
            let samples = demo_collector(*scenario).1;
            run_query(&samples, SourceKind::Demo, request, caller)
        }
        TelemetryTarget::Daemon {
            endpoints, source, ..
        } => {
            let deadline = Instant::now() + RPC_DEADLINE;
            let bounds = select_endpoint_bounds(target, endpoints, deadline)?;
            let (Some(oldest_ms), Some(latest_ms)) = (bounds.oldest_ts_ms, bounds.latest_ts_ms)
            else {
                return Err(AutomationError::new(
                    ErrorCode::NoRetainedHistory,
                    "No samples retained by the selected daemon yet. Wait for a tick and retry.",
                ));
            };
            let cap = bounds.retention_cap();
            let fetch_bounds = match request.time {
                TimeSelection::Between { from_ms, to_ms } => {
                    if to_ms < oldest_ms || from_ms > latest_ms {
                        None
                    } else {
                        Some((from_ms, to_ms, cap))
                    }
                }
                TimeSelection::Window { secs } => {
                    let from_ms = latest_ms.saturating_sub(secs.saturating_mul(1_000));
                    Some((from_ms, latest_ms, cap))
                }
                TimeSelection::Retained => Some((oldest_ms, latest_ms, cap)),
            };
            let frames = match fetch_bounds {
                None => Vec::new(),
                Some((from_ms, to_ms, max_frames)) => {
                    fetch_window_with_deadline(
                        &bounds.endpoint,
                        Some(from_ms),
                        Some(to_ms),
                        Some(max_frames),
                        deadline,
                    )
                    .map_err(|err| transport_error(target, &err))?
                    .frames
                }
            };
            run_query_with_retention(
                &bounds.host_id,
                (oldest_ms, latest_ms),
                &frames,
                *source,
                request,
                caller,
            )
        }
    }
}

/// Options for [`run_events`].
#[derive(Debug, Clone)]
pub struct EventOptions {
    pub session: Option<SessionFilter>,
    pub cursor: Option<EventCursor>,
    pub max_events: Option<u64>,
    pub max_buffer: NonZeroUsize,
    pub timeout: Option<Duration>,
    pub heartbeat: Duration,
    pub demo_interval: Duration,
    pub manager: ManagerConfig,
}

impl Default for EventOptions {
    fn default() -> Self {
        Self {
            session: None,
            cursor: None,
            max_events: None,
            max_buffer: NonZeroUsize::new(DEFAULT_EVENT_BUFFER).unwrap_or(NonZeroUsize::MIN),
            timeout: None,
            heartbeat: Duration::from_millis(DEFAULT_HEARTBEAT_MS),
            demo_interval: DEMO_EVENT_INTERVAL,
            manager: ManagerConfig::default(),
        }
    }
}

/// Why an event stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    MaxEvents,
    Timeout,
    ReaderClosed,
    SessionUnresolved,
}

/// Summary of a finished event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventsOutcome {
    pub delivered: u64,
    pub dropped: u64,
    pub stop: StopReason,
}

use baro_core::diagnostics::now_unix_ms as now_ms;

fn remaining_until(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|d| d.saturating_duration_since(Instant::now()))
}

fn deadline_expired(deadline: Option<Instant>) -> bool {
    remaining_until(deadline).is_some_and(|r| r.is_zero())
}

// ---------------------------------------------------------------------------------------------
// Bounded deadline-aware writer thread (prevents paused stdout pipes from hanging past timeout)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteOutcome {
    Written,
    Closed,
    ExpiredBeforeQueue,
    TimedOutStalled,
}

#[derive(Debug)]
struct WriterState {
    pending: Option<Vec<u8>>,
    in_flight: bool,
    cancelled: bool,
    closed: bool,
    io_error: Option<String>,
}

#[derive(Debug)]
struct WriterShared {
    state: Mutex<WriterState>,
    has_work: Condvar,
    drained: Condvar,
}

struct BoundedWriter {
    shared: Arc<WriterShared>,
    handle: Option<thread::JoinHandle<()>>,
}

impl BoundedWriter {
    fn spawn<W: Write + Send + 'static>(mut out: W) -> Result<Self, AutomationError> {
        let shared = Arc::new(WriterShared {
            state: Mutex::new(WriterState {
                pending: None,
                in_flight: false,
                cancelled: false,
                closed: false,
                io_error: None,
            }),
            has_work: Condvar::new(),
            drained: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name(String::from("baro-events-writer"))
            .spawn(move || writer_loop(&worker_shared, &mut out))
            .map_err(|err| {
                AutomationError::new(ErrorCode::Io, format!("Cannot start event writer: {err}"))
            })?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    fn submit(
        &self,
        event: &EventEnvelope,
        deadline: Option<Instant>,
    ) -> Result<WriteOutcome, AutomationError> {
        let mut buf = serde_json::to_vec(event).map_err(|err| {
            AutomationError::new(ErrorCode::Io, format!("Cannot encode event: {err}"))
        })?;
        buf.push(b'\n');
        self.submit_bytes(buf, deadline)
    }

    fn submit_bytes(
        &self,
        buf: Vec<u8>,
        deadline: Option<Instant>,
    ) -> Result<WriteOutcome, AutomationError> {
        let mut st = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(err) = st.io_error.take() {
            return Err(AutomationError::new(
                ErrorCode::Io,
                format!("Cannot write events: {err}"),
            ));
        }
        if st.closed {
            return Ok(WriteOutcome::Closed);
        }
        if st.cancelled {
            return Ok(WriteOutcome::TimedOutStalled);
        }
        if deadline_expired(deadline) {
            return Ok(WriteOutcome::ExpiredBeforeQueue);
        }
        st.pending = Some(buf);
        drop(st);
        self.shared.has_work.notify_one();

        let mut st = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while (st.pending.is_some() || st.in_flight)
            && !st.closed
            && !st.cancelled
            && st.io_error.is_none()
        {
            if let Some(d) = deadline {
                let rem = d.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    // Atomically cancel and drop any unstarted queued line before returning so
                    // the worker thread can never subsequently pick it up and block on shutdown.
                    st.cancelled = true;
                    st.pending = None;
                    drop(st);
                    self.shared.has_work.notify_one();
                    return Ok(WriteOutcome::TimedOutStalled);
                }
                st = self
                    .shared
                    .drained
                    .wait_timeout(st, rem)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            } else {
                st = self
                    .shared
                    .drained
                    .wait(st)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        if let Some(err) = st.io_error.take() {
            Err(AutomationError::new(
                ErrorCode::Io,
                format!("Cannot write events: {err}"),
            ))
        } else if st.closed {
            Ok(WriteOutcome::Closed)
        } else if st.cancelled {
            Ok(WriteOutcome::TimedOutStalled)
        } else {
            Ok(WriteOutcome::Written)
        }
    }

    /// Cancels and clears any unstarted pending write BEFORE joining, so shutdown never joins a
    /// worker that could subsequently start a blocked write. If an OS `write(2)` is already
    /// mid-flight past `deadline`, detaches rather than hanging because safe `std::io::Write`
    /// cannot cancel an in-flight kernel pipe write on an arbitrary `W`.
    fn shutdown(&mut self, deadline: Option<Instant>) {
        let should_join = {
            let mut st = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.cancelled = true;
            st.pending = None;
            while st.in_flight {
                let Some(d) = deadline else {
                    break;
                };
                let rem = d.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                st = self
                    .shared
                    .drained
                    .wait_timeout(st, rem)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            !st.in_flight
        };
        self.shared.has_work.notify_one();
        if should_join && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn finish(mut self, deadline: Option<Instant>) {
        self.shutdown(deadline);
    }
}

impl Drop for BoundedWriter {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.shutdown(None);
        }
    }
}

/// Writes `bytes` to `out` bounded by `deadline` so a full stdout pipe cannot hang past
/// `--timeout-ms` when emitting CLI error documents. Returns `true` if fully written and flushed.
pub fn write_bytes_bounded<W: Write + Send + 'static>(
    out: W,
    bytes: Vec<u8>,
    deadline: Option<Instant>,
) -> bool {
    if deadline_expired(deadline) {
        return false;
    }
    let Ok(writer) = BoundedWriter::spawn(out) else {
        return false;
    };
    let written = matches!(
        writer.submit_bytes(bytes, deadline),
        Ok(WriteOutcome::Written)
    );
    writer.finish(deadline);
    written
}

enum RecordWriteError {
    CleanClose,
    PartialOrIo(String),
}

/// POSIX `_POSIX_PIPE_BUF` (also macOS XNU `PIPE_BUF`). Pipe writes at or below this bound are
/// atomic, so XNU `pipe_write` cannot copy a partial prefix of a large write and then discard the
/// byte count on `EPIPE` (which would leave `written == 0` and misclassify truncation as clean).
const RECORD_WRITE_CHUNK: usize = 512;

/// Writes one complete NDJSON line, classifying `BrokenPipe`/`ConnectionReset`/`WriteZero` as a
/// clean reader close ONLY at a record boundary (`written == 0`). A partial mid-line break
/// returns an explicit error so truncated JSON never exits 0.
fn write_record(out: &mut impl Write, line: &[u8]) -> Result<(), RecordWriteError> {
    let mut written = 0_usize;
    while written < line.len() {
        let Some(rest) = line.get(written..) else {
            break;
        };
        let chunk = rest
            .get(..rest.len().min(RECORD_WRITE_CHUNK))
            .unwrap_or(rest);
        match out.write(chunk) {
            Ok(0) => {
                return Err(if written == 0 {
                    RecordWriteError::CleanClose
                } else {
                    RecordWriteError::PartialOrIo(format!(
                        "output closed mid-record after {written}/{} bytes",
                        line.len()
                    ))
                });
            }
            Ok(n) => {
                if written == 0 {
                    // Flush before committing `written = n` so a buffered writer (e.g. LineWriter)
                    // over an already-closed pipe reports CleanClose rather than mid-record EPIPE.
                    if let Err(err) = out.flush() {
                        return Err(
                            if matches!(
                                err.kind(),
                                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                            ) {
                                RecordWriteError::CleanClose
                            } else {
                                RecordWriteError::PartialOrIo(format!(
                                    "flush failed before writing record: {err}"
                                ))
                            },
                        );
                    }
                }
                written = written.saturating_add(n);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err)
                if written == 0
                    && matches!(
                        err.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) =>
            {
                return Err(RecordWriteError::CleanClose);
            }
            Err(err) => {
                return Err(RecordWriteError::PartialOrIo(if written > 0 {
                    format!(
                        "output interrupted mid-record after {written}/{} bytes: {err}",
                        line.len()
                    )
                } else {
                    err.to_string()
                }));
            }
        }
    }
    out.flush().map_err(|err| {
        RecordWriteError::PartialOrIo(format!("flush failed after writing record: {err}"))
    })
}

fn writer_loop(shared: &WriterShared, out: &mut impl Write) {
    loop {
        let line = {
            let mut st = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            while st.pending.is_none() && !st.cancelled {
                st = shared
                    .has_work
                    .wait(st)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if st.cancelled {
                st.pending = None;
                break;
            }
            let Some(bytes) = st.pending.take() else {
                break;
            };
            st.in_flight = true;
            bytes
        };
        let res = write_record(out, &line);
        let mut st = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight = false;
        match res {
            Ok(()) => {}
            Err(RecordWriteError::CleanClose) => {
                st.closed = true;
                st.pending = None;
                drop(st);
                shared.drained.notify_all();
                break;
            }
            Err(RecordWriteError::PartialOrIo(msg)) => {
                st.io_error = Some(msg);
                st.pending = None;
                drop(st);
                shared.drained.notify_all();
                break;
            }
        }
        let cancelled = st.cancelled;
        drop(st);
        shared.drained.notify_all();
        if cancelled {
            break;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Producer / consumer shared queue
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct QueueState {
    queue: EventQueue,
    stop: bool,
    fatal_error: Option<AutomationError>,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<QueueState>,
    ready: Condvar,
    not_full: Condvar,
    stop_cv: Condvar,
}

impl Shared {
    fn new(capacity: NonZeroUsize, initial_cursor: Option<String>) -> Self {
        Self {
            state: Mutex::new(QueueState {
                queue: EventQueue::with_initial_cursor(capacity, initial_cursor),
                stop: false,
                fatal_error: None,
            }),
            ready: Condvar::new(),
            not_full: Condvar::new(),
            stop_cv: Condvar::new(),
        }
    }

    fn stopped(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop
    }

    fn signal_stop(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.stop = true;
        }
        self.ready.notify_all();
        self.not_full.notify_all();
        self.stop_cv.notify_all();
    }

    fn fail(&self, err: AutomationError) {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.fatal_error.is_none() {
                st.fatal_error = Some(err);
            }
            st.stop = true;
        }
        self.ready.notify_all();
        self.not_full.notify_all();
        self.stop_cv.notify_all();
    }

    /// Pushes one replay event incrementally, waiting briefly for a fast consumer to pop so
    /// small buffers do not drop replay before consumption starts, while genuinely slow readers
    /// still overflow and receive an explicit `dropped` notice.
    fn push_replay(&self, event: EventEnvelope, deadline: Option<Instant>) -> bool {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.stop {
            return false;
        }
        let wait_end = Instant::now() + REPLAY_BACKPRESSURE_GRACE;
        let wait_limit = deadline.map_or(wait_end, |d| d.min(wait_end));
        while st.queue.is_full() && !st.stop {
            let rem = wait_limit.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            st = self
                .not_full
                .wait_timeout(st, rem)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if st.stop {
            return false;
        }
        st.queue.push(event);
        drop(st);
        self.ready.notify_all();
        true
    }

    /// Pushes live events without blocking on a slow reader; overflow drops the oldest event.
    fn push_live(&self, events: impl IntoIterator<Item = EventEnvelope>) -> bool {
        let mut pushed = false;
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.stop {
                return false;
            }
            for event in events {
                st.queue.push(event);
                pushed = true;
            }
        }
        if pushed {
            self.ready.notify_all();
        }
        pushed
    }

    /// Interruptible sleep returning `false` as soon as stop is signaled or `deadline` expires.
    fn wait_stop_or(&self, duration: Duration, deadline: Option<Instant>) -> bool {
        let end = Instant::now() + duration;
        let target_end = deadline.map_or(end, |d| d.min(end));
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !st.stop {
            let rem = target_end.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            st = self
                .stop_cv
                .wait_timeout(st, rem)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        !st.stop && !deadline_expired(deadline)
    }
}

struct InitialEventsSource {
    host: String,
    samples: Vec<SystemSnapshot>,
    interval_ms: u64,
    last_evicted_ts_ms: Option<u64>,
    demo_sim: Option<SimCollector>,
    pinned_endpoint: Option<Endpoint>,
}

fn median_interval_ms(samples: &[SystemSnapshot], fallback_ms: u64) -> u64 {
    if samples.len() < 2 {
        return fallback_ms.max(1);
    }
    let mut deltas: Vec<u64> = samples
        .iter()
        .zip(samples.iter().skip(1))
        .map(|(a, b)| b.timestamp_ms.saturating_sub(a.timestamp_ms))
        .filter(|d| *d > 0)
        .collect();
    if deltas.is_empty() {
        return fallback_ms.max(1);
    }
    deltas.sort_unstable();
    deltas
        .get(deltas.len() / 2)
        .copied()
        .unwrap_or(fallback_ms)
        .max(1)
}

fn load_initial_events_source(
    target: &TelemetryTarget,
    opts: &EventOptions,
    deadline: Option<Instant>,
) -> Result<InitialEventsSource, AutomationError> {
    match target {
        TelemetryTarget::Demo(scenario) => {
            let (sim, samples) = demo_collector(*scenario);
            validate_samples(&samples)?;
            let host = samples
                .first()
                .map_or_else(String::new, |s| s.host.id.as_str().to_owned());
            if let Some(cursor) = &opts.cursor {
                cursor.ensure_host(&host)?;
            }
            Ok(InitialEventsSource {
                host,
                samples,
                interval_ms: SIM_CADENCE_MS,
                last_evicted_ts_ms: None,
                demo_sim: Some(sim),
                pinned_endpoint: None,
            })
        }
        TelemetryTarget::Daemon { endpoints, .. } => {
            let rpc_end = deadline.map_or_else(
                || Instant::now() + RPC_DEADLINE,
                |d| d.min(Instant::now() + RPC_DEADLINE),
            );
            let bounds = select_endpoint_bounds(target, endpoints, rpc_end)?;
            if bounds.oldest_ts_ms.is_none() || bounds.latest_ts_ms.is_none() {
                return Err(AutomationError::new(
                    ErrorCode::NoRetainedHistory,
                    "No samples retained by the selected daemon yet. Wait for a tick and retry.",
                ));
            }
            if let Some(cursor) = &opts.cursor {
                cursor.ensure_host(&bounds.host_id)?;
            }
            let (samples, last_evicted_ts_ms) =
                fetch_initial_event_samples(target, &bounds, opts, rpc_end)?;
            validate_samples(&samples)?;
            // Validate every initial sample against the established SessionInfo host identity
            // BEFORE resolving sessions or emitting `hello` (even when `--max-events 1`).
            if let Some(first) = samples.first()
                && first.host.id.as_str() != bounds.host_id
            {
                return Err(AutomationError::new(
                    ErrorCode::HostMismatch,
                    format!(
                        "Stream opened for host {}, but initial backfill returned host {}. Refusing to mix machines.",
                        bounds.host_id,
                        first.host.id.as_str()
                    ),
                ));
            }
            let interval_ms = median_interval_ms(&samples, bounds.tick_ms);
            Ok(InitialEventsSource {
                host: bounds.host_id,
                samples,
                interval_ms,
                last_evicted_ts_ms,
                demo_sim: None,
                pinned_endpoint: Some(bounds.endpoint),
            })
        }
    }
}

fn fetch_initial_event_samples(
    target: &TelemetryTarget,
    bounds: &DaemonBounds,
    opts: &EventOptions,
    deadline: Instant,
) -> Result<(Vec<SystemSnapshot>, Option<u64>), AutomationError> {
    let ep = &bounds.endpoint;
    if opts.session.is_none() && opts.cursor.is_none() {
        let latest = fetch_latest_with_deadline(ep, deadline)
            .map_err(|err| transport_error(target, &err))?;
        return Ok((vec![latest], bounds.last_evicted_ts_ms));
    }
    // Fetch one atomic retained window (single daemon lock acquisition) so predecessor lookup and
    // tail replay come from the same ring state and retention advancement between two RPCs can
    // never hide evicted samples behind a stale predecessor.
    let backfill =
        fetch_window_with_deadline(ep, None, None, Some(bounds.retention_cap()), deadline)
            .map_err(|err| transport_error(target, &err))?;
    let last_evicted = backfill
        .session_meta
        .and_then(|meta| meta.last_evicted_ts_ms)
        .or(bounds.last_evicted_ts_ms);
    Ok((backfill.frames, last_evicted))
}

fn output_timeout_error() -> AutomationError {
    AutomationError::new(ErrorCode::Io, OUTPUT_TIMEOUT_MESSAGE)
}

/// Streams `baro.events.v1` NDJSON to `out` until `max_events`, `timeout`, reader close, or a
/// terminal revocation/host-mismatch/output-timeout error.
///
/// # Errors
/// Returns a transport, permission, host-mismatch, cursor or output error. An unresolved
/// `--session` is reported in the `hello` line and ends the stream with
/// [`StopReason::SessionUnresolved`].
pub fn run_events<W: Write + Send + 'static>(
    target: &TelemetryTarget,
    opts: &EventOptions,
    caller: &CallerContext,
    out: W,
) -> Result<EventsOutcome, AutomationError> {
    let deadline = opts.timeout.map(|t| Instant::now() + t);
    run_events_with_deadline(target, opts, caller, out, deadline)
}

/// Like [`run_events`], reusing a pre-computed absolute `deadline` captured at CLI invocation.
///
/// # Errors
/// Returns a transport, permission, host-mismatch, cursor or output error.
pub fn run_events_with_deadline<W: Write + Send + 'static>(
    target: &TelemetryTarget,
    opts: &EventOptions,
    caller: &CallerContext,
    out: W,
    deadline: Option<Instant>,
) -> Result<EventsOutcome, AutomationError> {
    // One absolute deadline covers setup, replay, live streaming, writer flushing and cancellation.
    let initial = load_initial_events_source(target, opts, deadline)?;
    let session = opts
        .session
        .as_ref()
        .map(|filter| resolve_session(filter, &group_samples(&initial.samples), caller));
    let unresolved = session.as_ref().is_some_and(|r| !r.is_resolved());
    let scope = SessionScope::from_resolution(session.as_ref(), caller);
    let mut stream = EventStream::with_scope(initial.host.clone(), scope);
    let hello = stream.hello(
        HelloData {
            source: target.source(),
            session,
            replay_cursor: opts.cursor.as_ref().map(EventCursor::encode),
            max_buffer: opts.max_buffer.get(),
            heartbeat_ms: u64::try_from(opts.heartbeat.as_millis()).unwrap_or(u64::MAX),
        },
        now_ms(),
    );
    let writer = BoundedWriter::spawn(out)?;
    match writer.submit(&hello, deadline)? {
        WriteOutcome::Closed => {
            writer.finish(deadline);
            return Ok(EventsOutcome {
                delivered: 0,
                dropped: 0,
                stop: if unresolved {
                    StopReason::SessionUnresolved
                } else {
                    StopReason::ReaderClosed
                },
            });
        }
        WriteOutcome::ExpiredBeforeQueue => {
            writer.finish(deadline);
            return Ok(EventsOutcome {
                delivered: 0,
                dropped: 0,
                stop: if unresolved {
                    StopReason::SessionUnresolved
                } else {
                    StopReason::Timeout
                },
            });
        }
        WriteOutcome::TimedOutStalled => {
            writer.finish(deadline);
            return Err(output_timeout_error());
        }
        WriteOutcome::Written => {}
    }
    if unresolved {
        writer.finish(deadline);
        return Ok(EventsOutcome {
            delivered: 1,
            dropped: 0,
            stop: StopReason::SessionUnresolved,
        });
    }
    if opts.max_events == Some(1) {
        writer.finish(deadline);
        return Ok(EventsOutcome {
            delivered: 1,
            dropped: 0,
            stop: StopReason::MaxEvents,
        });
    }
    if deadline_expired(deadline) {
        writer.finish(deadline);
        return Ok(EventsOutcome {
            delivered: 1,
            dropped: 0,
            stop: StopReason::Timeout,
        });
    }
    let initial_cursor = opts.cursor.as_ref().map(EventCursor::encode);
    let shared = Arc::new(Shared::new(opts.max_buffer, initial_cursor));
    let producer = spawn_producer(
        Arc::clone(&shared),
        target.clone(),
        opts.clone(),
        stream,
        initial,
        deadline,
    )?;
    let result = consume(&shared, opts, deadline, &writer);
    shared.signal_stop();
    let _ = producer.join();
    writer.finish(deadline);
    let dropped = shared
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .queue
        .total_dropped();
    result.map(|(delivered, stop)| EventsOutcome {
        delivered: delivered.saturating_add(1),
        dropped,
        stop,
    })
}

fn spawn_producer(
    shared: Arc<Shared>,
    target: TelemetryTarget,
    opts: EventOptions,
    mut stream: EventStream,
    initial: InitialEventsSource,
    deadline: Option<Instant>,
) -> Result<thread::JoinHandle<()>, AutomationError> {
    thread::Builder::new()
        .name(String::from("baro-events"))
        .spawn(move || {
            if !stream_replay_incrementally(
                &mut stream,
                &initial.samples,
                opts.cursor.as_ref(),
                initial.interval_ms,
                initial.last_evicted_ts_ms,
                &shared,
                deadline,
            ) {
                return;
            }
            if let Some(sim) = initial.demo_sim {
                produce_demo(sim, stream, &shared, &opts, deadline);
            } else if let Some(endpoint) = initial.pinned_endpoint {
                produce_daemon(
                    &target,
                    endpoint,
                    initial.interval_ms,
                    stream,
                    &shared,
                    &opts,
                    deadline,
                );
            }
        })
        .map_err(|err| {
            AutomationError::new(ErrorCode::Io, format!("Cannot start event stream: {err}"))
        })
}

fn stream_replay_incrementally(
    stream: &mut EventStream,
    samples: &[SystemSnapshot],
    cursor: Option<&EventCursor>,
    interval_ms: u64,
    last_evicted_ts_ms: Option<u64>,
    shared: &Shared,
    deadline: Option<Instant>,
) -> bool {
    let plan =
        match stream.begin_replay_with_eviction(samples, cursor, interval_ms, last_evicted_ts_ms) {
            Ok(plan) => plan,
            Err(err) => {
                shared.fail(err);
                return false;
            }
        };
    for event in plan.initial_events {
        if !shared.push_replay(event, deadline) {
            return false;
        }
    }
    if let Some(tail) = samples.get(plan.next_index..) {
        for sample in tail {
            if shared.stopped() || deadline_expired(deadline) {
                return false;
            }
            match stream.ingest(sample) {
                Ok(events) => {
                    for event in events {
                        if !shared.push_replay(event, deadline) {
                            return false;
                        }
                    }
                }
                Err(err) => {
                    shared.fail(err);
                    return false;
                }
            }
        }
    }
    true
}

fn consume(
    shared: &Shared,
    opts: &EventOptions,
    deadline: Option<Instant>,
    writer: &BoundedWriter,
) -> Result<(u64, StopReason), AutomationError> {
    let mut delivered = 0_u64;
    let limit = opts.max_events.map(|n| n.saturating_sub(1));
    loop {
        if limit.is_some_and(|limit| delivered >= limit) {
            return Ok((delivered, StopReason::MaxEvents));
        }
        let remaining = remaining_until(deadline);
        if remaining.is_some_and(|r| r.is_zero()) {
            return Ok((delivered, StopReason::Timeout));
        }
        let next = {
            let mut st = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.queue.is_empty() && !st.stop {
                let wait = remaining.map_or(CONSUMER_WAIT_SLICE, |r| r.min(CONSUMER_WAIT_SLICE));
                st = shared
                    .ready
                    .wait_timeout(st, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            if let Some(event) = st.queue.pop() {
                drop(st);
                shared.not_full.notify_all();
                Some(Ok(event))
            } else if let Some(err) = st.fatal_error.take() {
                Some(Err(err))
            } else if st.stop {
                return Ok((delivered, StopReason::Timeout));
            } else {
                None
            }
        };
        let Some(item) = next else {
            continue;
        };
        let event = item?;
        match writer.submit(&event, deadline)? {
            WriteOutcome::Written => delivered = delivered.saturating_add(1),
            WriteOutcome::Closed => return Ok((delivered, StopReason::ReaderClosed)),
            WriteOutcome::ExpiredBeforeQueue => return Ok((delivered, StopReason::Timeout)),
            WriteOutcome::TimedOutStalled => return Err(output_timeout_error()),
        }
    }
}

fn produce_demo(
    mut sim: SimCollector,
    mut stream: EventStream,
    shared: &Shared,
    opts: &EventOptions,
    deadline: Option<Instant>,
) {
    let mut last_push = Instant::now();
    while shared.wait_stop_or(opts.demo_interval, deadline) {
        match sim.collect() {
            Ok(sample) => match stream.ingest(&sample) {
                Ok(events) => {
                    if shared.push_live(events) {
                        last_push = Instant::now();
                    }
                }
                Err(err) => {
                    shared.fail(err);
                    return;
                }
            },
            Err(_) => break,
        }
        if last_push.elapsed() >= opts.heartbeat {
            let _ = shared.push_live([stream.heartbeat(ConnectionState::Simulated, now_ms())]);
            last_push = Instant::now();
        }
    }
}

const fn connection_state(status: &PeerStatus) -> ConnectionState {
    match status {
        PeerStatus::Local | PeerStatus::Connected { .. } => ConnectionState::Connected,
        PeerStatus::Connecting | PeerStatus::LocalFallback { .. } => ConnectionState::Connecting,
        PeerStatus::Reconnecting { .. } => ConnectionState::Reconnecting,
    }
}

fn status_denied(status: &PeerStatus) -> bool {
    matches!(
        status,
        PeerStatus::Reconnecting {
            last_error: Some(err)
        } if is_permission_or_policy_error(err)
    )
}

struct LiveStreamTracker {
    connection: ConnectionState,
    interval_ms: u64,
    last_gap_to_ms: Option<u64>,
}

fn produce_daemon(
    target: &TelemetryTarget,
    pinned_endpoint: Endpoint,
    interval_ms: u64,
    mut stream: EventStream,
    shared: &Shared,
    opts: &EventOptions,
    deadline: Option<Instant>,
) {
    let TelemetryTarget::Daemon { label, .. } = target else {
        return;
    };
    if let Err(err) = check_pair_policy(target, &pinned_endpoint) {
        shared.fail(err);
        return;
    }
    let mut cfg = opts.manager;
    if let Some(rem) = remaining_until(deadline) {
        let cap = rem.max(Duration::from_millis(10));
        cfg.stream_read_timeout = cfg.stream_read_timeout.min(cap);
        cfg.handshake_timeout = cfg.handshake_timeout.min(cap);
    }
    // Pin the single winning endpoint so a revoked peer never silently fails over to an
    // alternate route, and stop immediately on any policy/revocation denial before backoff fires.
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: label.clone(),
            endpoints: vec![pinned_endpoint],
        }],
        cfg,
    );
    let mut tracker = LiveStreamTracker {
        connection: ConnectionState::Connecting,
        interval_ms: interval_ms.max(1),
        last_gap_to_ms: None,
    };
    let mut last_push = Instant::now();
    while !shared.stopped() && !deadline_expired(deadline) {
        let mut events = Vec::new();
        for update in manager.drain_updates() {
            if let Err(err) =
                apply_daemon_update(target, &mut stream, &mut tracker, update, &mut events)
            {
                manager.signal_shutdown();
                shared.fail(err);
                drop(manager);
                return;
            }
        }
        if shared.push_live(events) {
            last_push = Instant::now();
        } else if last_push.elapsed() >= opts.heartbeat {
            let _ = shared.push_live([stream.heartbeat(tracker.connection, now_ms())]);
            last_push = Instant::now();
        }
        if !shared.wait_stop_or(DAEMON_POLL_INTERVAL, deadline) {
            break;
        }
    }
    if deadline_expired(deadline) {
        manager.detach_without_joining();
    } else {
        manager.signal_shutdown();
        drop(manager);
    }
}

fn apply_daemon_update(
    target: &TelemetryTarget,
    stream: &mut EventStream,
    tracker: &mut LiveStreamTracker,
    update: PeerUpdate,
    events: &mut Vec<EventEnvelope>,
) -> Result<(), AutomationError> {
    match update {
        PeerUpdate::Backfill { frames, status, .. } => {
            if status_denied(&status) {
                return Err(permission_denied_error(target));
            }
            note_status(stream, &mut tracker.connection, &status, events);
            let tolerance = tracker
                .interval_ms
                .saturating_add(tracker.interval_ms / 2)
                .max(1);
            if let (Some(last_ms), Some(first)) = (stream.last_sample_ms(), frames.first())
                && first.timestamp_ms > last_ms
                && first.timestamp_ms - last_ms > tolerance
                && tracker.last_gap_to_ms != Some(first.timestamp_ms)
            {
                events.push(stream.gap(last_ms, first.timestamp_ms, GapCause::BackfillExpired));
            }
            tracker.last_gap_to_ms = None;
            for frame in &frames {
                events.extend(stream.ingest(frame)?);
            }
        }
        PeerUpdate::Tick {
            snapshot, status, ..
        } => {
            if status_denied(&status) {
                return Err(permission_denied_error(target));
            }
            note_status(stream, &mut tracker.connection, &status, events);
            tracker.last_gap_to_ms = None;
            events.extend(stream.ingest(&snapshot)?);
        }
        PeerUpdate::Status { status, .. } => {
            if status_denied(&status) {
                return Err(permission_denied_error(target));
            }
            note_status(stream, &mut tracker.connection, &status, events);
        }
        PeerUpdate::StaleGap { gap, .. } => {
            tracker.last_gap_to_ms = Some(gap.to_ts_ms);
            events.push(stream.gap(gap.from_ts_ms, gap.to_ts_ms, gap.reason.into()));
        }
        PeerUpdate::Provenance { .. } => {}
    }
    Ok(())
}

/// Emits a heartbeat when the connection state changes so readers see reconnects as they happen.
fn note_status(
    stream: &mut EventStream,
    connection: &mut ConnectionState,
    status: &PeerStatus,
    events: &mut Vec<EventEnvelope>,
) {
    let next = connection_state(status);
    if next != *connection {
        *connection = next;
        events.push(stream.heartbeat(next, now_ms()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::PairHelperError;
    use baro_core::protocol::DeltaEncoder;

    #[test]
    fn transport_errors_distinguish_policy_refusals_from_outages() {
        let target = TelemetryTarget::Daemon {
            label: HostId::new("lab").expect("host id"),
            endpoints: vec![Endpoint::parse("tcp://127.0.0.1:7878").expect("ep")],
            source: SourceKind::RemoteDaemon,
        };
        let policy_disabled =
            PairHelperError::PolicyDisabled(String::from("remote_pairing_enabled is false"))
                .to_string();
        let helper_denied =
            PairHelperError::PermissionDenied(String::from("grant revoked")).to_string();
        for raw in [
            "permission_denied: peer_revoked",
            "policy_disabled: remote pairing off",
            "remote_pairing_enabled is false",
            "pair: path is not a regular file",
            "pair: opened descriptor is not a regular file",
            "pair: refusing to open symlink",
            "pair: refusing to connect to non-socket path /dev/null",
            "pair: refusing to write over symlink /tmp/sock",
            "pair: helper control descriptor address must be loopback with non-zero port",
            "pair: insecure file permissions 0o666",
            "pair: unable to inspect policy file: EACCES",
            "pair: relay url `https://x` is not allowlisted by device-policy.jsonc",
            "Permission denied (os error 13)",
            "unauthorized grant",
            policy_disabled.as_str(),
            helper_denied.as_str(),
        ] {
            let err = transport_error(&target, &CollectError::Io(String::from(raw)));
            assert_eq!(err.code, ErrorCode::PermissionDenied, "{raw}");
            assert_eq!(err.exit_code(), baro_core::automation::EXIT_UNAVAILABLE);
        }
        let outage = transport_error(
            &target,
            &CollectError::Io(String::from("connection refused")),
        );
        assert_eq!(outage.code, ErrorCode::TransportUnavailable);
        assert_eq!(outage.exit_code(), baro_core::automation::EXIT_RUNTIME);
    }

    #[test]
    fn malformed_and_unknown_hosts_never_echo_untrusted_values() {
        let local = Endpoint::Unix("/nonexistent".into());
        for raw in [
            "ssh:user:dummy@host",
            "token=dummy",
            "user:secret@10.0.0.1",
            "tcp:127.0.0.1:7878",
            "http:token@example.com/path",
        ] {
            let err = TelemetryTarget::resolve(Some(raw), &HostRegistry::default(), local.clone())
                .expect_err("malformed host");
            assert_eq!(err.code, ErrorCode::UnknownHost);
            assert!(
                !err.message.contains("dummy")
                    && !err.message.contains("secret")
                    && !err.message.contains("token")
                    && !err.message.contains(raw),
                "leaked raw host {raw}: {}",
                err.message
            );
        }
    }

    #[test]
    fn backfill_reader_rejects_premature_eof_unexpected_messages_and_limits() {
        let (_, samples) = demo_collector(SimScenario::MlDataloader);
        let mut enc = DeltaEncoder::new();
        let f0 = enc.encode(samples.first().expect("s0"));
        let f1 = enc.encode(samples.get(1).expect("s1"));
        let deadline = Instant::now() + Duration::from_secs(2);

        // Premature EOF after done: false must fail.
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &ServerMessage::Backfill {
                frames: vec![f0.clone()],
                done: false,
            },
        )
        .expect("encode");
        let err = read_decoded_backfill_with_limits(
            &mut buf.as_slice(),
            deadline,
            BackfillLimits {
                max_frames: 10,
                max_bytes: MAX_AUTOMATION_BACKFILL_BYTES,
            },
        )
        .expect_err("premature EOF must fail");
        assert!(
            err.to_string().contains("before backfill completed"),
            "{err}"
        );

        // Unexpected message (Pong) during backfill must fail.
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &ServerMessage::Pong {
                nonce: 1,
                server_ts_ms: 1,
            },
        )
        .expect("encode");
        let err = read_decoded_backfill_with_limits(
            &mut buf.as_slice(),
            deadline,
            BackfillLimits {
                max_frames: 10,
                max_bytes: MAX_AUTOMATION_BACKFILL_BYTES,
            },
        )
        .expect_err("unexpected message must fail");
        assert!(
            err.to_string().contains("unexpected server message"),
            "{err}"
        );

        // Frame count ceiling must be enforced.
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &ServerMessage::Backfill {
                frames: vec![f0.clone(), f1.clone()],
                done: true,
            },
        )
        .expect("encode");
        let err = read_decoded_backfill_with_limits(
            &mut buf.as_slice(),
            deadline,
            BackfillLimits {
                max_frames: 1,
                max_bytes: MAX_AUTOMATION_BACKFILL_BYTES,
            },
        )
        .expect_err("frame ceiling must reject");
        assert!(err.to_string().contains("frame count exceeds"), "{err}");

        // Decoded byte ceiling must be enforced.
        let err = read_decoded_backfill_with_limits(
            &mut buf.as_slice(),
            deadline,
            BackfillLimits {
                max_frames: 10,
                max_bytes: 16,
            },
        )
        .expect_err("byte ceiling must reject");
        assert!(err.to_string().contains("memory limit"), "{err}");
    }

    #[test]
    fn dns_lookup_and_bounded_ssh_stream_honor_deadline() {
        static TEST_DNS_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(40);
        let err = resolve_tcp_with_deadline_using(
            "slow.example.invalid",
            7878,
            deadline,
            &TEST_DNS_SLOTS,
            4,
            |_| {
                thread::sleep(Duration::from_millis(500));
                Ok(Vec::new())
            },
        )
        .expect_err("stalling dns must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "dns exceeded deadline: {:?}",
            started.elapsed()
        );

        #[cfg(unix)]
        {
            // Spawn a shell WITH a background descendant holding inherited stdout open;
            // Drop must kill the whole process group so neither child nor descendant blocks cleanup.
            let started = Instant::now();
            let ssh_deadline = started + Duration::from_millis(50);
            let mut stream = BoundedSshStream::spawn_command(
                "/bin/sh",
                &[String::from("-c"), String::from("sleep 30 & wait")],
                ssh_deadline,
            )
            .expect("spawn child");
            let mut byte = [0_u8; 1];
            let err = stream
                .read(&mut byte)
                .expect_err("stalled ssh read must time out");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            drop(stream);
            assert!(
                started.elapsed() < Duration::from_millis(400),
                "ssh read + process-group kill/join took too long: {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn mid_line_broken_pipe_fails_while_line_boundary_close_succeeds() {
        struct PartialPipe {
            allow: usize,
            written: usize,
        }
        impl Write for PartialPipe {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let rem = self.allow.saturating_sub(self.written);
                if rem == 0 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
                }
                let take = rem.min(buf.len());
                self.written += take;
                Ok(take)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Line-boundary BrokenPipe (0 bytes written for this record) is a clean close.
        let mut closed = PartialPipe {
            allow: 0,
            written: 0,
        };
        assert!(matches!(
            write_record(&mut closed, b"{\"seq\":1}\n"),
            Err(RecordWriteError::CleanClose)
        ));

        // Partial mid-line BrokenPipe (4 bytes written of 10) MUST fail as PartialOrIo.
        let mut truncated = PartialPipe {
            allow: 4,
            written: 0,
        };
        assert!(matches!(
            write_record(&mut truncated, b"{\"seq\":1}\n"),
            Err(RecordWriteError::PartialOrIo(msg)) if msg.contains("mid-record")
        ));
    }

    #[test]
    fn xnu_style_broken_pipe_after_partial_buffer_never_returns_clean_close() {
        // Models XNU pipe_write on oversized writes: if buf.len() exceeds remaining pipe capacity,
        // it fails with EPIPE discarding progress; writes <= remaining succeed completely.
        struct XnuPipe {
            capacity: usize,
            written: usize,
        }
        impl Write for XnuPipe {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let rem = self.capacity.saturating_sub(self.written);
                if buf.len() > rem {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
                }
                self.written = self.written.saturating_add(buf.len());
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let payload = vec![b'a'; 2048];
        let mut partial = XnuPipe {
            capacity: 1024,
            written: 0,
        };
        assert!(matches!(
            write_record(&mut partial, &payload),
            Err(RecordWriteError::PartialOrIo(msg)) if msg.contains("mid-record")
        ));
        assert_eq!(partial.written, 1024);

        let mut closed = XnuPipe {
            capacity: 0,
            written: 0,
        };
        assert!(matches!(
            write_record(&mut closed, &payload),
            Err(RecordWriteError::CleanClose)
        ));

        let mut buffered_closed = io::LineWriter::new(XnuPipe {
            capacity: 0,
            written: 0,
        });
        assert!(matches!(
            write_record(&mut buffered_closed, &payload),
            Err(RecordWriteError::CleanClose)
        ));

        let mut buffered_partial = io::LineWriter::new(XnuPipe {
            capacity: 1024,
            written: 0,
        });
        assert!(matches!(
            write_record(&mut buffered_partial, &payload),
            Err(RecordWriteError::PartialOrIo(msg)) if msg.contains("mid-record")
        ));
    }

    #[test]
    fn demo_events_timeout_cancels_before_demo_interval() {
        #[derive(Clone, Default)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let buf = SharedBuf::default();
        let target = TelemetryTarget::Demo(SimScenario::AgentsMemory);
        let timeout = Duration::from_millis(250);
        let opts = EventOptions {
            timeout: Some(timeout),
            demo_interval: Duration::from_secs(5),
            ..EventOptions::default()
        };
        let caller = CallerContext {
            pid: std::process::id(),
            ppid: None,
            session_tag: None,
            telemetry_is_local: false,
        };
        let started = Instant::now();
        let deadline = Some(started + timeout);
        let outcome = run_events_with_deadline(&target, &opts, &caller, buf.clone(), deadline)
            .expect("demo events timeout");
        let elapsed = started.elapsed();
        assert_eq!(outcome.stop, StopReason::Timeout);
        assert!(
            elapsed < Duration::from_secs(2),
            "demo events waited too long instead of cancelling on timeout: {elapsed:?}"
        );
        let text = String::from_utf8(buf.0.lock().unwrap_or_else(PoisonError::into_inner).clone())
            .expect("utf8 ndjson");
        let first_line = text.lines().next().expect("hello line");
        let parsed: serde_json::Value = serde_json::from_str(first_line).expect("json hello");
        assert_eq!(
            parsed.get("kind").and_then(serde_json::Value::as_str),
            Some("hello")
        );
    }

    #[test]
    fn legacy_summary_validation_rejects_inconsistent_chunks_and_bad_counts() {
        let ep = Endpoint::parse("tcp://127.0.0.1:7878").expect("ep");
        let host_a = HostId::new("host-a").expect("host-a");
        let host_b = HostId::new("host-b").expect("host-b");
        let sample = |ts| HistorySampleSummary {
            timestamp_ms: ts,
            health: baro_core::types::HealthState::Healthy,
            partial: false,
        };
        let deadline = Instant::now() + Duration::from_secs(2);

        // Host mismatch across chunks must fail.
        let mut wire = Vec::new();
        write_frame(
            &mut wire,
            &ServerMessage::History(HistoryReply::SummaryChunk {
                host_id: host_b,
                first_ms: 1_000,
                last_ms: 2_000,
                total_count: 2,
                samples: vec![sample(2_000)],
                done: true,
            }),
        )
        .expect("encode");
        let first = SummaryChunkFields {
            host_id: host_a.clone(),
            first_ms: 1_000,
            last_ms: 2_000,
            total_count: 2,
            samples: vec![sample(1_000)],
            done: false,
        };
        let err = validate_summary_stream(&ep, &first, &mut wire.as_slice(), deadline)
            .expect_err("mismatched host chunk must fail");
        assert!(err.to_string().contains("inconsistent metadata"), "{err}");

        // Advertised count mismatch on done: true must fail.
        let bad_count = SummaryChunkFields {
            host_id: host_a,
            first_ms: 1_000,
            last_ms: 2_000,
            total_count: 2,
            samples: vec![sample(1_000)],
            done: true,
        };
        let err = validate_summary_stream(&ep, &bad_count, &mut [].as_slice(), deadline)
            .expect_err("count mismatch must fail");
        assert!(err.to_string().contains("final count"), "{err}");
    }

    struct GatedWriter {
        entered_first: Arc<(Mutex<bool>, Condvar)>,
        release_first: Arc<(Mutex<bool>, Condvar)>,
        writes: Arc<AtomicUsize>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.writes.fetch_add(1, Ordering::AcqRel) == 0 {
                let mut entered = self
                    .entered_first
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *entered = true;
                self.entered_first.1.notify_all();
                drop(entered);
                let mut released = self
                    .release_first
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                while !*released {
                    released = self
                        .release_first
                        .1
                        .wait(released)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn bounded_writer_cancels_pending_line_and_joins_cleanly() {
        let entered_first = Arc::new((Mutex::new(false), Condvar::new()));
        let release_first = Arc::new((Mutex::new(false), Condvar::new()));
        let write_count = Arc::new(AtomicUsize::new(0));
        let writer = BoundedWriter::spawn(GatedWriter {
            entered_first: Arc::clone(&entered_first),
            release_first: Arc::clone(&release_first),
            writes: Arc::clone(&write_count),
        })
        .expect("spawn");

        {
            let mut st = writer
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.pending = Some(b"first\n".to_vec());
        }
        writer.shared.has_work.notify_one();
        let mut entered = entered_first
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while !*entered {
            entered = entered_first
                .1
                .wait(entered)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(entered);

        {
            let mut st = writer
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert!(st.in_flight);
            st.pending = Some(b"must-be-cancelled\n".to_vec());
        }

        let shared_for_releaser = Arc::clone(&writer.shared);
        let release_for_releaser = Arc::clone(&release_first);
        let releaser = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if shared_for_releaser
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .cancelled
                {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            let mut rel = release_for_releaser
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *rel = true;
            release_for_releaser.1.notify_all();
        });

        writer.finish(Some(Instant::now() + Duration::from_secs(2)));
        let _ = releaser.join();
        assert_eq!(
            write_count.load(Ordering::Acquire),
            1,
            "pending line 2 must be dropped on cancellation and never written"
        );
    }
}
