//! Bounded concurrent fleet prober for `baro fleet` CLI snapshots.
//!
//! Queries local telemetry and active saved hosts in parallel with a strict per-host wall-clock
//! deadline so a slow or blackholed peer never delays healthy peers indefinitely. Imported
//! inactive hosts from `hosts.json` are surfaced distinctly and never dialed.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use baro_collectors::NativeCollector;
use baro_core::collector::Collector;
use baro_core::fleet::{
    DEFAULT_FLEET_TIMEOUT_MS, DEFAULT_STALE_THRESHOLD_MS, FleetConnection, FleetConnectionKind,
    FleetHostRow, FleetRowInput, FleetSnapshot, FleetSort, effective_stale_threshold_ms,
    epoch_ms_now, is_simulated_snapshot,
};
use baro_core::hosts::{Endpoint, HostRegistry, PeerOrigin};
use baro_core::protocol::{
    ClientRequest, DeltaDecoder, PROTOCOL_VERSION, ProtocolError, ServerMessage,
    check_protocol_version, read_frame_until, write_frame,
};
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{default_hosts_registry_path, fetch_latest_snapshot, load_host_registry};

/// Maximum number of remote peer probes executed concurrently in one batch.
const MAX_CONCURRENT_PROBES: usize = 16;

/// Nonce stamped on pipelined `Ping` + `RequestLatest` fleet probes.
const FLEET_PROBE_NONCE: u64 = 0xF1EE_7001;

/// How the local machine is sampled during a fleet probe.
#[derive(Debug, Clone)]
pub enum LocalProbeMode {
    /// Query the local `barod` endpoint (without starting it) and optionally fall back to direct local sampling.
    DaemonOrLocal {
        daemon_endpoints: Vec<Endpoint>,
        allow_direct_fallback: bool,
    },
    /// Use a pre-collected snapshot (for deterministic tests).
    StaticSnapshot {
        label: HostId,
        snapshot: Box<SystemSnapshot>,
        connection: FleetConnection,
    },
    /// Omit the local host from the fleet probe.
    Disabled,
}

impl LocalProbeMode {
    /// Default read-only local probing mode (checks local `barod`, falls back to direct local sampling).
    #[must_use]
    pub fn default_read_only() -> Self {
        Self::DaemonOrLocal {
            daemon_endpoints: default_local_daemon_endpoints(),
            allow_direct_fallback: true,
        }
    }
}

/// Configuration for [`probe_fleet`].
#[derive(Debug, Clone)]
pub struct FleetProbeOptions {
    /// Strict per-host timeout budget.
    pub timeout: Duration,
    /// Local host sampling behavior.
    pub local: LocalProbeMode,
    /// Whether inactive restored hosts from `hosts.json` appear as distinct `Inactive` rows.
    pub include_inactive: bool,
    /// Deterministic sort applied to the resulting [`FleetSnapshot`].
    pub sort: FleetSort,
    /// Text filter applied to the resulting [`FleetSnapshot`].
    pub filter: String,
}

impl Default for FleetProbeOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(DEFAULT_FLEET_TIMEOUT_MS),
            local: LocalProbeMode::default_read_only(),
            include_inactive: true,
            sort: FleetSort::Attention,
            filter: String::new(),
        }
    }
}

/// Default local `barod` endpoint list for read-only probing on the current OS.
#[must_use]
pub fn default_local_daemon_endpoints() -> Vec<Endpoint> {
    #[cfg(unix)]
    {
        vec![Endpoint::Unix(crate::server::default_socket_path())]
    }
    #[cfg(not(unix))]
    {
        vec![Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: crate::server::DEFAULT_TCP_PORT,
        }]
    }
}

/// Loads `hosts.json` from the default path and probes local + active saved hosts concurrently.
///
/// # Errors
/// Returns [`io::Error`] if `hosts.json` exists and cannot be read or validated.
pub fn probe_default_fleet(
    timeout: Duration,
    sort: FleetSort,
    filter: String,
) -> io::Result<FleetSnapshot> {
    let reg_path = default_hosts_registry_path();
    let registry = load_host_registry(&reg_path)?;
    Ok(probe_fleet(
        &registry,
        &FleetProbeOptions {
            timeout,
            local: LocalProbeMode::default_read_only(),
            include_inactive: true,
            sort,
            filter,
        },
    ))
}

/// Probes local telemetry and active saved hosts concurrently under a strict per-host timeout.
///
/// Inactive restored entries in `registry` are never dialed and remain visible as `Inactive`.
#[must_use]
pub fn probe_fleet(registry: &HostRegistry, options: &FleetProbeOptions) -> FleetSnapshot {
    let timeout = options.timeout.max(Duration::from_millis(1));
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);

    let mut rows: Vec<FleetHostRow> = Vec::with_capacity(registry.list().len() + 1);
    let mut jobs: Vec<ProbeJob> = Vec::with_capacity(registry.list().len() + 1);

    match &options.local {
        LocalProbeMode::DaemonOrLocal {
            daemon_endpoints,
            allow_direct_fallback,
        } => {
            jobs.push(ProbeJob {
                origin_key: PeerOrigin::Local.preference_key(),
                label: HostId::new("local").unwrap_or_else(|_| HostId::localhost()),
                endpoints: daemon_endpoints.clone(),
                kind: ProbeJobKind::Local {
                    allow_direct_fallback: *allow_direct_fallback,
                },
            });
        }
        LocalProbeMode::StaticSnapshot {
            label,
            snapshot,
            connection,
        } => {
            let now = epoch_ms_now();
            let sample_age_ms = if is_simulated_snapshot(snapshot) {
                Some(0)
            } else {
                Some(now.saturating_sub(snapshot.timestamp_ms))
            };
            rows.push(FleetHostRow::from_observation(FleetRowInput {
                origin_key: PeerOrigin::Local.preference_key(),
                label: label.clone(),
                connection: connection.clone(),
                snapshot: Some(snapshot.as_ref()),
                sample_age_ms,
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: None,
                openable: true,
            }));
        }
        LocalProbeMode::Disabled => {}
    }

    for entry in registry.list() {
        let origin = PeerOrigin::Registry {
            key: entry.label.clone(),
        };
        if registry.is_inactive(entry.label.as_str()) {
            if options.include_inactive {
                rows.push(FleetHostRow::inactive(
                    &origin,
                    entry.label.clone(),
                    Endpoint::primary_transport(&entry.endpoints),
                ));
            }
            continue;
        }
        jobs.push(ProbeJob {
            origin_key: origin.preference_key(),
            label: entry.label.clone(),
            endpoints: entry.endpoints.clone(),
            kind: ProbeJobKind::Remote,
        });
    }

    for chunk in jobs.chunks(MAX_CONCURRENT_PROBES) {
        rows.extend(run_probe_batch(chunk, timeout, timeout_ms));
    }

    FleetSnapshot::from_rows(
        epoch_ms_now(),
        options.sort,
        &options.filter,
        Some(timeout_ms),
        rows,
    )
}

#[derive(Debug, Clone)]
enum ProbeJobKind {
    Local { allow_direct_fallback: bool },
    Remote,
}

#[derive(Debug, Clone)]
struct ProbeJob {
    origin_key: String,
    label: HostId,
    endpoints: Vec<Endpoint>,
    kind: ProbeJobKind,
}

fn run_probe_batch(jobs: &[ProbeJob], timeout: Duration, timeout_ms: u64) -> Vec<FleetHostRow> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<(usize, FleetHostRow)>();
    let batch_deadline = Instant::now() + timeout;

    for (idx, job) in jobs.iter().cloned().enumerate() {
        let tx_clone = tx.clone();
        let cancel_clone = Arc::clone(&cancel);
        let _ = thread::Builder::new()
            .name(format!("baro-fleet-probe-{idx}"))
            .spawn(move || {
                let row = execute_probe_job(&job, batch_deadline, &cancel_clone, timeout_ms);
                let _ = tx_clone.send((idx, row));
            });
    }
    drop(tx);

    let mut results: Vec<Option<FleetHostRow>> = vec![None; jobs.len()];
    let mut received = 0_usize;

    while received < jobs.len() {
        let remaining = batch_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok((idx, row)) => {
                if let Some(slot) = results.get_mut(idx)
                    && slot.is_none()
                {
                    *slot = Some(row);
                    received += 1;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Signal any straggling probes (e.g. pair/blackholed dialers) to cancel immediately.
    cancel.store(true, Ordering::Relaxed);

    // Drain any responses that landed right at the deadline boundary.
    while let Ok((idx, row)) = rx.try_recv() {
        if let Some(slot) = results.get_mut(idx)
            && slot.is_none()
        {
            *slot = Some(row);
        }
    }

    jobs.iter()
        .zip(results)
        .map(|(job, maybe_row)| {
            maybe_row.unwrap_or_else(|| {
                FleetHostRow::from_observation(FleetRowInput {
                    origin_key: job.origin_key.clone(),
                    label: job.label.clone(),
                    connection: FleetConnection {
                        kind: FleetConnectionKind::TimedOut,
                        transport: Endpoint::primary_transport(&job.endpoints).map(str::to_owned),
                        rtt_ms: None,
                        detail: Some(format!("Timed out after {timeout_ms}ms")),
                    },
                    snapshot: None,
                    sample_age_ms: None,
                    stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                    history_frames: None,
                    openable: true,
                })
            })
        })
        .collect()
}

fn execute_probe_job(
    job: &ProbeJob,
    deadline: Instant,
    cancel: &AtomicBool,
    timeout_ms: u64,
) -> FleetHostRow {
    match job.kind {
        ProbeJobKind::Local {
            allow_direct_fallback,
        } => execute_local_job(job, deadline, cancel, allow_direct_fallback, timeout_ms),
        ProbeJobKind::Remote => execute_remote_job(job, deadline, cancel, timeout_ms),
    }
}

fn execute_local_job(
    job: &ProbeJob,
    deadline: Instant,
    cancel: &AtomicBool,
    allow_direct_fallback: bool,
    timeout_ms: u64,
) -> FleetHostRow {
    if !job.endpoints.is_empty() {
        match probe_endpoints_latest(&job.endpoints, deadline, cancel) {
            Ok(outcome) => {
                let sample_age_ms = Some(compute_sample_age_ms(
                    &outcome.snapshot,
                    outcome.server_ts_ms,
                ));
                return FleetHostRow::from_observation(FleetRowInput {
                    origin_key: job.origin_key.clone(),
                    label: job.label.clone(),
                    connection: FleetConnection {
                        kind: FleetConnectionKind::Local,
                        transport: Some(outcome.transport),
                        rtt_ms: outcome.rtt_ms,
                        detail: None,
                    },
                    snapshot: Some(&outcome.snapshot),
                    sample_age_ms,
                    stale_after_ms: effective_stale_threshold_ms(outcome.tick_ms),
                    history_frames: outcome.history_len,
                    openable: true,
                });
            }
            Err(err) if !allow_direct_fallback => {
                return error_row(job, err, timeout_ms);
            }
            Err(_) => {}
        }
    }

    if !allow_direct_fallback {
        return FleetHostRow::from_observation(FleetRowInput {
            origin_key: job.origin_key.clone(),
            label: job.label.clone(),
            connection: FleetConnection {
                kind: FleetConnectionKind::Offline,
                transport: Endpoint::primary_transport(&job.endpoints).map(str::to_owned),
                rtt_ms: None,
                detail: Some(String::from("Local daemon is not running")),
            },
            snapshot: None,
            sample_age_ms: None,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: None,
            openable: true,
        });
    }

    match collect_direct_local_snapshot(deadline, cancel) {
        Ok(snapshot) => {
            let now = epoch_ms_now();
            let sample_age_ms = if is_simulated_snapshot(&snapshot) {
                Some(0)
            } else {
                Some(now.saturating_sub(snapshot.timestamp_ms))
            };
            FleetHostRow::from_observation(FleetRowInput {
                origin_key: job.origin_key.clone(),
                label: job.label.clone(),
                connection: FleetConnection {
                    kind: FleetConnectionKind::LocalFallback,
                    transport: Some(String::from("local")),
                    rtt_ms: None,
                    detail: Some(String::from("Local daemon offline; direct reading")),
                },
                snapshot: Some(&snapshot),
                sample_age_ms,
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: Some(1),
                openable: true,
            })
        }
        Err(detail) => FleetHostRow::from_observation(FleetRowInput {
            origin_key: job.origin_key.clone(),
            label: job.label.clone(),
            connection: FleetConnection {
                kind: FleetConnectionKind::Unavailable,
                transport: Some(String::from("local")),
                rtt_ms: None,
                detail: Some(detail),
            },
            snapshot: None,
            sample_age_ms: None,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: None,
            openable: true,
        }),
    }
}

fn execute_remote_job(
    job: &ProbeJob,
    deadline: Instant,
    cancel: &AtomicBool,
    timeout_ms: u64,
) -> FleetHostRow {
    match probe_endpoints_latest(&job.endpoints, deadline, cancel) {
        Ok(outcome) => {
            let sample_age_ms = Some(compute_sample_age_ms(
                &outcome.snapshot,
                outcome.server_ts_ms,
            ));
            FleetHostRow::from_observation(FleetRowInput {
                origin_key: job.origin_key.clone(),
                label: job.label.clone(),
                connection: FleetConnection {
                    kind: FleetConnectionKind::Connected,
                    transport: Some(outcome.transport),
                    rtt_ms: outcome.rtt_ms,
                    detail: None,
                },
                snapshot: Some(&outcome.snapshot),
                sample_age_ms,
                stale_after_ms: effective_stale_threshold_ms(outcome.tick_ms),
                history_frames: outcome.history_len,
                openable: true,
            })
        }
        Err(err) => error_row(job, err, timeout_ms),
    }
}

fn error_row(job: &ProbeJob, err: ProbeFailure, timeout_ms: u64) -> FleetHostRow {
    let (kind, detail) = match err.kind {
        ProbeFailureKind::Offline => (FleetConnectionKind::Offline, err.detail),
        ProbeFailureKind::TimedOut => (
            FleetConnectionKind::TimedOut,
            format!("Timed out after {timeout_ms}ms"),
        ),
        ProbeFailureKind::Unavailable => (FleetConnectionKind::Unavailable, err.detail),
    };
    FleetHostRow::from_observation(FleetRowInput {
        origin_key: job.origin_key.clone(),
        label: job.label.clone(),
        connection: FleetConnection {
            kind,
            transport: err
                .transport
                .or_else(|| Endpoint::primary_transport(&job.endpoints).map(str::to_owned)),
            rtt_ms: None,
            detail: Some(detail),
        },
        snapshot: None,
        sample_age_ms: None,
        stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
        history_frames: None,
        openable: true,
    })
}

fn collect_direct_local_snapshot(
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<SystemSnapshot, String> {
    if cancel.load(Ordering::Relaxed) || deadline <= Instant::now() {
        return Err(String::from("Timed out before local sampling"));
    }
    let mut collector = NativeCollector::new();
    let first = collector
        .collect()
        .map_err(|_| String::from("Local system telemetry unavailable"))?;
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem >= Duration::from_millis(120) && !cancel.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(80));
        if !cancel.load(Ordering::Relaxed)
            && let Ok(second) = collector.collect()
        {
            return Ok(second);
        }
    }
    Ok(first)
}

struct ProbeOutcome {
    snapshot: SystemSnapshot,
    transport: String,
    rtt_ms: Option<u32>,
    server_ts_ms: u64,
    tick_ms: Option<u64>,
    history_len: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailureKind {
    Offline,
    TimedOut,
    Unavailable,
}

#[derive(Debug, Clone)]
struct ProbeFailure {
    kind: ProbeFailureKind,
    transport: Option<String>,
    detail: String,
}

impl ProbeFailure {
    fn from_io(transport: &str, err: &io::Error) -> Self {
        let (kind, detail) = match err.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => {
                (ProbeFailureKind::TimedOut, String::from("Timed out"))
            }
            ErrorKind::ConnectionRefused => (
                ProbeFailureKind::Offline,
                String::from("Connection refused"),
            ),
            ErrorKind::NotFound => (ProbeFailureKind::Offline, String::from("Socket not found")),
            ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                (ProbeFailureKind::Offline, String::from("Host unreachable"))
            }
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof => {
                (ProbeFailureKind::Offline, String::from("Connection closed"))
            }
            ErrorKind::PermissionDenied => (
                ProbeFailureKind::Unavailable,
                String::from("Permission denied"),
            ),
            ErrorKind::Unsupported => (
                ProbeFailureKind::Unavailable,
                String::from("Transport unsupported on this platform"),
            ),
            _ => (
                ProbeFailureKind::Unavailable,
                String::from("Unable to connect"),
            ),
        };
        Self {
            kind,
            transport: Some(transport.to_owned()),
            detail,
        }
    }

    fn from_protocol(transport: &str, err: &ProtocolError) -> Self {
        match err {
            ProtocolError::TimedOut => Self {
                kind: ProbeFailureKind::TimedOut,
                transport: Some(transport.to_owned()),
                detail: String::from("Timed out"),
            },
            ProtocolError::UnexpectedEof => Self {
                kind: ProbeFailureKind::Offline,
                transport: Some(transport.to_owned()),
                detail: String::from("Connection closed"),
            },
            ProtocolError::Io(msg) => {
                let lower = msg.to_ascii_lowercase();
                let kind = if lower.contains("timed out") || lower.contains("would block") {
                    ProbeFailureKind::TimedOut
                } else if lower.contains("refused")
                    || lower.contains("reset")
                    || lower.contains("broken pipe")
                    || lower.contains("eof")
                {
                    ProbeFailureKind::Offline
                } else {
                    ProbeFailureKind::Unavailable
                };
                let detail = match kind {
                    ProbeFailureKind::TimedOut => String::from("Timed out"),
                    ProbeFailureKind::Offline => String::from("Connection closed"),
                    ProbeFailureKind::Unavailable => String::from("Transport error"),
                };
                Self {
                    kind,
                    transport: Some(transport.to_owned()),
                    detail,
                }
            }
            ProtocolError::VersionMismatch { .. } => Self {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Protocol version mismatch"),
            },
            ProtocolError::FrameTooLarge(_)
            | ProtocolError::Codec(_)
            | ProtocolError::DeltaWithoutBaseline
            | ProtocolError::UnknownDeltaPid(_) => Self {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Protocol framing error"),
            },
        }
    }
}

fn probe_endpoints_latest(
    endpoints: &[Endpoint],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<ProbeOutcome, ProbeFailure> {
    if endpoints.is_empty() {
        return Err(ProbeFailure {
            kind: ProbeFailureKind::Unavailable,
            transport: None,
            detail: String::from("No endpoints configured"),
        });
    }
    let mut last_err = ProbeFailure {
        kind: ProbeFailureKind::Offline,
        transport: Endpoint::primary_transport(endpoints).map(str::to_owned),
        detail: String::from("No reachable endpoint"),
    };

    for ep in endpoints {
        if cancel.load(Ordering::Relaxed) || deadline <= Instant::now() {
            return Err(ProbeFailure {
                kind: ProbeFailureKind::TimedOut,
                transport: Some(ep.transport_name().to_owned()),
                detail: String::from("Timed out"),
            });
        }
        match probe_single_endpoint(ep, deadline, cancel) {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                let terminal_auth =
                    err.kind == ProbeFailureKind::Unavailable && err.detail == "Permission denied";
                last_err = err;
                if terminal_auth {
                    break;
                }
            }
        }
    }
    Err(last_err)
}

enum FleetStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
    Pair(crate::pairing::PairTransportStream),
}

impl FleetStream {
    fn set_timeouts(&self, timeout: Duration) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
            }
            Self::Tcp(s) => {
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
            }
            Self::Pair(s) => {
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
            }
        }
    }
}

impl Read for FleetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
            Self::Pair(s) => s.read(buf),
        }
    }
}

impl Write for FleetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
            Self::Pair(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
            Self::Pair(s) => s.flush(),
        }
    }
}

struct DeadlineReader<'a> {
    stream: &'a mut FleetStream,
    deadline: Instant,
    cancel: &'a AtomicBool,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(ErrorKind::TimedOut, "probe cancelled"));
        }
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(ErrorKind::TimedOut, "probe timed out"));
        }
        self.stream.set_timeouts(rem);
        self.stream.read(buf)
    }
}

fn probe_single_endpoint(
    endpoint: &Endpoint,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<ProbeOutcome, ProbeFailure> {
    let transport = endpoint.transport_name();
    if matches!(endpoint, Endpoint::Ssh { .. }) {
        let t0 = Instant::now();
        return fetch_latest_snapshot(std::slice::from_ref(endpoint))
            .map(|snapshot| ProbeOutcome {
                snapshot,
                transport: transport.to_owned(),
                rtt_ms: Some(u32::try_from(t0.elapsed().as_millis()).unwrap_or(u32::MAX)),
                server_ts_ms: epoch_ms_now(),
                tick_ms: None,
                history_len: None,
            })
            .map_err(|_| ProbeFailure {
                kind: ProbeFailureKind::Offline,
                transport: Some(transport.to_owned()),
                detail: String::from("SSH peer unreachable"),
            });
    }

    let mut stream = connect_stream(endpoint, deadline, cancel)
        .map_err(|err| ProbeFailure::from_io(transport, &err))?;

    match query_latest_on_stream(&mut stream, transport, deadline, cancel) {
        Ok(outcome) => Ok(outcome),
        Err(StreamQueryError::LegacyFallback) => {
            drop(stream);
            let mut fb_stream = connect_stream(endpoint, deadline, cancel)
                .map_err(|err| ProbeFailure::from_io(transport, &err))?;
            query_legacy_backfill_on_stream(&mut fb_stream, transport, deadline, cancel)
        }
        Err(StreamQueryError::Failed(failure)) => Err(failure),
    }
}

fn connect_stream(
    endpoint: &Endpoint,
    deadline: Instant,
    cancel: &AtomicBool,
) -> io::Result<FleetStream> {
    let rem = remaining_or_timeout(deadline, cancel)?;
    match endpoint {
        Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                let sock = UnixStream::connect(path)?;
                let _ = sock.set_read_timeout(Some(rem));
                let _ = sock.set_write_timeout(Some(rem));
                Ok(FleetStream::Unix(sock))
            }
            #[cfg(not(unix))]
            {
                let _ = (path, rem);
                Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "unix socket unsupported on this platform",
                ))
            }
        }
        Endpoint::Tcp { host, port } => {
            let addrs = resolve_tcp_addrs(host, *port)?;
            let mut last_err = io::Error::new(ErrorKind::HostUnreachable, "no addresses resolved");
            for addr in addrs {
                let addr_rem = remaining_or_timeout(deadline, cancel)?;
                match TcpStream::connect_timeout(&addr, addr_rem) {
                    Ok(sock) => {
                        let _ = sock.set_nodelay(true);
                        let _ = sock.set_read_timeout(Some(addr_rem));
                        let _ = sock.set_write_timeout(Some(addr_rem));
                        return Ok(FleetStream::Tcp(sock));
                    }
                    Err(err) => last_err = err,
                }
            }
            Err(last_err)
        }
        Endpoint::Pair {
            endpoint_id,
            relay_url,
            host_id: _,
            direct_addrs,
        } => {
            let stream = crate::pairing::connect_pair_endpoint(
                endpoint_id,
                relay_url.as_deref(),
                direct_addrs,
                Some(cancel),
                Some(deadline),
            )?;
            let _ = stream.set_read_timeout(Some(rem));
            let _ = stream.set_write_timeout(Some(rem));
            Ok(FleetStream::Pair(stream))
        }
        Endpoint::Ssh { .. } => Err(io::Error::new(
            ErrorKind::Unsupported,
            "ssh uses dedicated path",
        )),
    }
}

fn resolve_tcp_addrs(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs: Vec<SocketAddr> = (bare, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::HostUnreachable,
            "hostname resolved zero addresses",
        ));
    }
    Ok(addrs)
}

enum StreamQueryError {
    LegacyFallback,
    Failed(ProbeFailure),
}

fn query_latest_on_stream(
    stream: &mut FleetStream,
    transport: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<ProbeOutcome, StreamQueryError> {
    let rem = remaining_or_timeout(deadline, cancel)
        .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_io(transport, &err)))?;
    stream.set_timeouts(rem);

    let t0 = Instant::now();
    write_frame(
        stream,
        &ClientRequest::Ping {
            nonce: FLEET_PROBE_NONCE,
        },
    )
    .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?;
    write_frame(
        stream,
        &ClientRequest::RequestLatest {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?;

    let server_ts_ms = match read_msg(stream, deadline, cancel)
        .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?
    {
        Some(ServerMessage::Pong {
            nonce,
            server_ts_ms,
        }) if nonce == FLEET_PROBE_NONCE => server_ts_ms,
        Some(ServerMessage::Error { message }) => {
            return Err(StreamQueryError::Failed(classify_server_msg_error(
                transport, &message,
            )));
        }
        _ => {
            return Err(StreamQueryError::Failed(ProbeFailure {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Unexpected daemon response"),
            }));
        }
    };
    let rtt_ms = Some(u32::try_from(t0.elapsed().as_millis()).unwrap_or(u32::MAX));

    match read_msg(stream, deadline, cancel)
        .map_err(|err| StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err)))?
    {
        Some(ServerMessage::Hello {
            protocol_version,
            history_len,
            tick_ms,
            ..
        }) => {
            check_protocol_version(protocol_version).map_err(|err| {
                StreamQueryError::Failed(ProbeFailure::from_protocol(transport, &err))
            })?;
            let snapshot = read_last_backfill_snapshot(stream, transport, deadline, cancel)
                .map_err(StreamQueryError::Failed)?;
            Ok(ProbeOutcome {
                snapshot,
                transport: transport.to_owned(),
                rtt_ms,
                server_ts_ms,
                tick_ms: Some(tick_ms),
                history_len: Some(history_len),
            })
        }
        Some(ServerMessage::Error { message }) => {
            let trimmed = message.trim();
            if trimmed.eq_ignore_ascii_case("unsupported request")
                || trimmed.eq_ignore_ascii_case("unsupported local request")
            {
                Err(StreamQueryError::LegacyFallback)
            } else {
                Err(StreamQueryError::Failed(classify_server_msg_error(
                    transport, &message,
                )))
            }
        }
        None => Err(StreamQueryError::LegacyFallback),
        Some(_) => Err(StreamQueryError::Failed(ProbeFailure {
            kind: ProbeFailureKind::Unavailable,
            transport: Some(transport.to_owned()),
            detail: String::from("Unexpected daemon hello"),
        })),
    }
}

fn query_legacy_backfill_on_stream(
    stream: &mut FleetStream,
    transport: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<ProbeOutcome, ProbeFailure> {
    let rem = remaining_or_timeout(deadline, cancel)
        .map_err(|err| ProbeFailure::from_io(transport, &err))?;
    stream.set_timeouts(rem);

    let t0 = Instant::now();
    write_frame(
        stream,
        &ClientRequest::Ping {
            nonce: FLEET_PROBE_NONCE,
        },
    )
    .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
    let server_ts_ms = match read_msg(stream, deadline, cancel)
        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?
    {
        Some(ServerMessage::Pong {
            nonce,
            server_ts_ms,
        }) if nonce == FLEET_PROBE_NONCE => server_ts_ms,
        _ => {
            return Err(ProbeFailure {
                kind: ProbeFailureKind::Unavailable,
                transport: Some(transport.to_owned()),
                detail: String::from("Unexpected daemon response"),
            });
        }
    };
    let rtt_ms = Some(u32::try_from(t0.elapsed().as_millis()).unwrap_or(u32::MAX));

    write_frame(
        stream,
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
    )
    .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;

    match read_msg(stream, deadline, cancel)
        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?
    {
        Some(ServerMessage::Hello {
            protocol_version,
            history_len,
            tick_ms,
            ..
        }) => {
            check_protocol_version(protocol_version)
                .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
            let snapshot = read_last_backfill_snapshot(stream, transport, deadline, cancel)?;
            Ok(ProbeOutcome {
                snapshot,
                transport: transport.to_owned(),
                rtt_ms,
                server_ts_ms,
                tick_ms: Some(tick_ms),
                history_len: Some(history_len),
            })
        }
        Some(ServerMessage::Error { message }) => {
            Err(classify_server_msg_error(transport, &message))
        }
        _ => Err(ProbeFailure {
            kind: ProbeFailureKind::Unavailable,
            transport: Some(transport.to_owned()),
            detail: String::from("Unexpected daemon hello"),
        }),
    }
}

fn read_last_backfill_snapshot(
    stream: &mut FleetStream,
    transport: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<SystemSnapshot, ProbeFailure> {
    let mut decoder = DeltaDecoder::new();
    let mut latest: Option<SystemSnapshot> = None;
    loop {
        match read_msg(stream, deadline, cancel)
            .map_err(|err| ProbeFailure::from_protocol(transport, &err))?
        {
            Some(ServerMessage::Backfill { frames, done }) => {
                for frame in frames {
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| ProbeFailure::from_protocol(transport, &err))?;
                    latest = Some(snap);
                }
                if done {
                    break;
                }
            }
            Some(ServerMessage::Error { message }) => {
                return Err(classify_server_msg_error(transport, &message));
            }
            Some(ServerMessage::SessionMeta(_)) => {}
            Some(_) => {
                return Err(ProbeFailure {
                    kind: ProbeFailureKind::Unavailable,
                    transport: Some(transport.to_owned()),
                    detail: String::from("Unexpected backfill frame"),
                });
            }
            None => break,
        }
    }
    latest.ok_or_else(|| ProbeFailure {
        kind: ProbeFailureKind::Unavailable,
        transport: Some(transport.to_owned()),
        detail: String::from("Daemon buffered zero snapshots"),
    })
}

fn read_msg(
    stream: &mut FleetStream,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Option<ServerMessage>, ProtocolError> {
    if cancel.load(Ordering::Relaxed) || deadline <= Instant::now() {
        return Err(ProtocolError::TimedOut);
    }
    let mut reader = DeadlineReader {
        stream,
        deadline,
        cancel,
    };
    read_frame_until::<_, ServerMessage>(&mut reader, deadline, None)
}

fn classify_server_msg_error(transport: &str, message: &str) -> ProbeFailure {
    let lower = message.to_ascii_lowercase();
    let detail = if lower.contains("permission")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("policy")
        || lower.contains("revoked")
    {
        String::from("Permission denied")
    } else {
        String::from("Daemon reported error")
    };
    ProbeFailure {
        kind: ProbeFailureKind::Unavailable,
        transport: Some(transport.to_owned()),
        detail,
    }
}

fn remaining_or_timeout(deadline: Instant, cancel: &AtomicBool) -> io::Result<Duration> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(ErrorKind::TimedOut, "probe cancelled"));
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        Err(io::Error::new(ErrorKind::TimedOut, "probe timed out"))
    } else {
        Ok(rem)
    }
}

fn compute_sample_age_ms(snapshot: &SystemSnapshot, server_ts_ms: u64) -> u64 {
    if is_simulated_snapshot(snapshot) {
        0
    } else {
        server_ts_ms.saturating_sub(snapshot.timestamp_ms)
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::num::NonZeroUsize;
    use std::sync::atomic::AtomicUsize;

    use baro_core::collector::CollectError;
    use baro_core::fleet::{FLEET_SNAPSHOT_SCHEMA, FleetState};
    use baro_core::hosts::HostEntry;
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_core::types::Percent;

    use super::*;
    use crate::server::{DaemonConfig, DaemonServer};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct FixedCollector {
        snap: SystemSnapshot,
    }

    impl Collector for FixedCollector {
        fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
            Ok(self.snap.clone())
        }
    }

    fn stamped_snapshot(
        scenario: SimScenario,
        seed: u64,
        tick: usize,
        ts_ms: u64,
    ) -> Result<SystemSnapshot, String> {
        let mut snap = SimCollector::with_scenario(seed, scenario)
            .preseed_history(tick + 1)
            .pop()
            .ok_or_else(|| String::from("empty preseed"))?;
        snap.timestamp_ms = ts_ms;
        snap.host.hardware_summary = String::from("Daemon probe test host");
        Ok(snap)
    }

    fn spawn_fixed_tcp(
        snap: SystemSnapshot,
    ) -> Result<(DaemonServer, u16), Box<dyn std::error::Error>> {
        let cap = NonZeroUsize::new(16).ok_or("nonzero cap")?;
        let srv = DaemonServer::spawn(
            FixedCollector { snap },
            DaemonConfig {
                tick_ms: 1_000,
                history_capacity: cap,
                ..DaemonConfig::default()
            },
        )?;
        let (addr, _handle) = srv.serve_tcp("127.0.0.1:0")?;
        Ok((srv, addr.port()))
    }

    fn add_tcp_host(reg: &mut HostRegistry, name: &str, port: u16) -> TestResult {
        reg.upsert(HostEntry {
            label: HostId::new(name)?,
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port,
            }],
            icon: None,
        });
        Ok(())
    }

    fn assert_mixed_fleet_states(fleet: &FleetSnapshot) {
        assert_eq!(fleet.schema, FLEET_SNAPSHOT_SCHEMA);
        assert_eq!(fleet.hosts.len(), 6);
        assert!(fleet.summary.partial);
        assert_eq!(fleet.recommended_exit_code(), 3);

        let state_of = |name: &str| {
            fleet
                .hosts
                .iter()
                .find(|row| row.label.as_str() == name)
                .map(|row| (row.state, row.connection.kind))
        };
        assert_eq!(
            state_of("pressured-peer"),
            Some((FleetState::Pressured, FleetConnectionKind::Connected))
        );
        assert_eq!(
            state_of("offline-peer"),
            Some((FleetState::Offline, FleetConnectionKind::Offline))
        );
        assert_eq!(
            state_of("blackhole-peer"),
            Some((FleetState::Unavailable, FleetConnectionKind::TimedOut))
        );
        assert_eq!(
            state_of("stale-peer"),
            Some((FleetState::Stale, FleetConnectionKind::Connected))
        );
        assert_eq!(
            state_of("restored-inactive"),
            Some((FleetState::Inactive, FleetConnectionKind::Inactive))
        );
        assert_eq!(
            state_of("local"),
            Some((FleetState::Healthy, FleetConnectionKind::Local))
        );
        let ordered_names: Vec<&str> = fleet.hosts.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            ordered_names,
            vec![
                "pressured-peer",
                "offline-peer",
                "blackhole-peer",
                "stale-peer",
                "restored-inactive",
                "local",
            ]
        );
    }

    #[test]
    fn mixed_fleet_handles_healthy_pressured_offline_blackholed_stale_and_inactive_within_timeout()
    -> TestResult {
        let now_ms = epoch_ms_now();
        let (pressured_srv, pressured_port) =
            spawn_fixed_tcp(stamped_snapshot(SimScenario::AgentsMemory, 11, 80, now_ms)?)?;
        let (stale_srv, stale_port) = spawn_fixed_tcp(stamped_snapshot(
            SimScenario::MlDataloader,
            7,
            119,
            now_ms.saturating_sub(60_000),
        )?)?;

        let refused_port = {
            let l = TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?.port()
        };
        let blackhole = TcpListener::bind("127.0.0.1:0")?;
        let blackhole_port = blackhole.local_addr()?.port();
        let _blackhole_thread = thread::spawn(move || {
            if let Ok((_conn, _)) = blackhole.accept() {
                thread::sleep(Duration::from_secs(5));
            }
        });

        let inactive_listener = TcpListener::bind("127.0.0.1:0")?;
        let inactive_port = inactive_listener.local_addr()?.port();
        let _ = inactive_listener.set_nonblocking(true);
        let inactive_dials = Arc::new(AtomicUsize::new(0));
        let dials_clone = Arc::clone(&inactive_dials);
        let stop_watch = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_watch);
        let inactive_watcher = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                if inactive_listener.accept().is_ok() {
                    dials_clone.fetch_add(1, Ordering::Relaxed);
                }
                thread::sleep(Duration::from_millis(10));
            }
        });

        let mut registry = HostRegistry::default();
        add_tcp_host(&mut registry, "pressured-peer", pressured_port)?;
        add_tcp_host(&mut registry, "stale-peer", stale_port)?;
        add_tcp_host(&mut registry, "offline-peer", refused_port)?;
        add_tcp_host(&mut registry, "blackhole-peer", blackhole_port)?;
        add_tcp_host(&mut registry, "restored-inactive", inactive_port)?;
        registry.mark_inactive("restored-inactive");

        let mut local_healthy = stamped_snapshot(SimScenario::MlDataloader, 7, 119, now_ms)?;
        local_healthy.cpu.total_pct = Percent::new(28.0);

        let t0 = Instant::now();
        let fleet = probe_fleet(
            &registry,
            &FleetProbeOptions {
                timeout: Duration::from_millis(350),
                local: LocalProbeMode::StaticSnapshot {
                    label: HostId::new("local")?,
                    snapshot: Box::new(local_healthy),
                    connection: FleetConnection {
                        kind: FleetConnectionKind::Local,
                        transport: Some(String::from("unix")),
                        rtt_ms: Some(1),
                        detail: None,
                    },
                },
                include_inactive: true,
                sort: FleetSort::Attention,
                filter: String::new(),
            },
        );
        let elapsed = t0.elapsed();

        stop_watch.store(true, Ordering::Relaxed);
        let _ = inactive_watcher.join();
        pressured_srv.shutdown();
        stale_srv.shutdown();

        assert!(
            elapsed < Duration::from_millis(1_500),
            "blackholed peer delayed fleet probe too long: {elapsed:?}"
        );
        assert_eq!(inactive_dials.load(Ordering::Relaxed), 0);
        assert_mixed_fleet_states(&fleet);
        Ok(())
    }
}
