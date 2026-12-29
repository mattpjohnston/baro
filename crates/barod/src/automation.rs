//! Executes the read-only automation contract (`baro capabilities`, `baro query`, `baro events`)
//! against deterministic demo telemetry or a local/remote `barod`.
//!
//! Only telemetry and history reads are issued, which the default read-only monitoring grant
//! already permits. A target that cannot be reached is an error, never a silent fallback, and
//! policy or revocation denials terminate immediately without retrying or failing over.

use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::automation::{
    AutomationError, CallerContext, ConnectionState, DEFAULT_EVENT_BUFFER, DEFAULT_HEARTBEAT_MS,
    ErrorCode, EventCursor, EventEnvelope, EventQueue, EventStream, HelloData, QueryReport,
    QueryRequest, SessionFilter, SessionScope, SourceKind, TimeSelection, group_samples,
    resolve_session, run_query, run_query_with_retention, session_tag_from_env, validate_samples,
};
use baro_core::collector::{CollectError, Collector};
use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus};
use baro_core::protocol::{
    ClientRequest, DeltaDecoder, HistoryQuery, HistoryQueryRejection, HistoryReply,
    PROTOCOL_VERSION, ServerMessage, read_frame_until, write_frame,
};
use baro_core::sim::{SIM_CADENCE_MS, SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{
    BarodStream, HistoryFetchError, ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate,
    connect_ordered, fetch_backfill_window, fetch_history_summary, fetch_latest_snapshot,
    resolve_target_endpoints,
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
const SESSION_INFO_NONCE: u64 = 0x4134_3453;
const WINDOW_NONCE: u64 = 0x4134_3457;
const LATEST_NONCE: u64 = 0x4134_344C;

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
/// `baro-net-pair` (`PairHelperError`, `evaluate_policy_file`), and OS sockets so automation
/// exits `4` and never retries.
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

/// Lightweight daemon metadata returned by `HistoryQuery::SessionInfo` (or `Summary` fallback)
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
}

impl DaemonBounds {
    /// Safe upper frame cap derived from ring retention rather than configured `tick_ms`, so
    /// high `tick_ms` settings never silently truncate retained samples in a bounded window.
    fn retention_cap(&self) -> usize {
        self.history_capacity.max(self.history_len).max(1)
    }
}

fn set_stream_timeouts(stream: &BarodStream, timeout: Duration) {
    let timeout = Some(timeout.max(Duration::from_millis(1)));
    match stream {
        #[cfg(unix)]
        BarodStream::Unix(s) => {
            let _ = s.set_read_timeout(timeout);
            let _ = s.set_write_timeout(timeout);
        }
        BarodStream::Tcp(s) => {
            let _ = s.set_read_timeout(timeout);
            let _ = s.set_write_timeout(timeout);
        }
        BarodStream::Pair(s) => {
            let _ = s.set_read_timeout(timeout);
            let _ = s.set_write_timeout(timeout);
        }
        BarodStream::Ssh(_) => {}
    }
}

fn is_legacy_unsupported(message: &str) -> bool {
    let trimmed = message.trim();
    trimmed.eq_ignore_ascii_case("unsupported request")
        || trimmed.eq_ignore_ascii_case("unsupported local request")
}

/// Connects to one endpoint respecting `deadline` for TCP connect and socket I/O timeouts.
fn connect_ep_with_deadline(ep: &Endpoint, deadline: Instant) -> Result<BarodStream, CollectError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(CollectError::Io(String::from("timed out")));
    }
    let stream = match ep {
        Endpoint::Tcp { host, port } => {
            let addrs: Vec<_> = (host.as_str(), *port)
                .to_socket_addrs()
                .map_err(|err| CollectError::Io(err.to_string()))?
                .collect();
            let mut last_err = io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addr");
            let mut connected = None;
            for addr in addrs {
                let slice = deadline.saturating_duration_since(Instant::now());
                if slice.is_zero() {
                    return Err(CollectError::Io(String::from("timed out")));
                }
                match TcpStream::connect_timeout(&addr, slice) {
                    Ok(sock) => {
                        connected = Some(BarodStream::Tcp(sock));
                        break;
                    }
                    Err(err) => last_err = err,
                }
            }
            connected.ok_or_else(|| CollectError::Io(last_err.to_string()))?
        }
        _ => connect_ordered(std::slice::from_ref(ep))?.0,
    };
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(CollectError::Io(String::from("timed out")));
    }
    set_stream_timeouts(&stream, rem);
    Ok(stream)
}

fn send_ping_and_request(
    stream: &mut BarodStream,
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
        }),
        Some(ServerMessage::Error { message }) if !is_legacy_unsupported(&message) => {
            Err(CollectError::Io(message))
        }
        Some(ServerMessage::Error { .. }) | None => {
            if deadline_expired(Some(deadline)) {
                return Err(CollectError::Io(String::from("timed out")));
            }
            query_legacy_summary_bounds(ep)
        }
        Some(_) => Err(CollectError::Parse(String::from(
            "expected session info reply",
        ))),
    }
}

fn query_legacy_summary_bounds(ep: &Endpoint) -> Result<DaemonBounds, CollectError> {
    match fetch_history_summary(std::slice::from_ref(ep), None, None) {
        Ok(summary) => Ok(DaemonBounds {
            endpoint: ep.clone(),
            host_id: summary.host_id.as_str().to_owned(),
            tick_ms: SIM_CADENCE_MS,
            history_len: summary.sample_count,
            history_capacity: summary.sample_count.max(1),
            oldest_ts_ms: (summary.sample_count > 0).then_some(summary.first_ms),
            latest_ts_ms: (summary.sample_count > 0).then_some(summary.last_ms),
        }),
        Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty)) => Ok(DaemonBounds {
            endpoint: ep.clone(),
            host_id: String::new(),
            tick_ms: SIM_CADENCE_MS,
            history_len: 0,
            history_capacity: 1,
            oldest_ts_ms: None,
            latest_ts_ms: None,
        }),
        Err(HistoryFetchError::Transport(err)) => Err(err),
        Err(other) => Err(CollectError::Parse(other.to_string())),
    }
}

fn read_decoded_backfill_until(
    stream: &mut BarodStream,
    deadline: Instant,
) -> Result<Vec<SystemSnapshot>, CollectError> {
    let mut decoder = DeltaDecoder::new();
    let mut frames = Vec::new();
    loop {
        match read_frame_until::<_, ServerMessage>(stream, deadline, None) {
            Ok(Some(ServerMessage::Backfill {
                frames: batch,
                done,
            })) => {
                for frame in batch {
                    let snap = decoder
                        .decode(frame)
                        .map_err(|err| CollectError::Parse(err.to_string()))?;
                    frames.push(snap);
                }
                if done {
                    return Ok(frames);
                }
            }
            Ok(Some(ServerMessage::Error { message })) => return Err(CollectError::Io(message)),
            Ok(None) => return Ok(frames),
            Ok(Some(_)) => {}
            Err(err) => return Err(CollectError::Io(err.to_string())),
        }
    }
}

/// Fetches a bounded history window respecting `deadline`, falling back to `fetch_backfill_window`
/// only for legacy daemons when time remains.
fn fetch_window_with_deadline(
    ep: &Endpoint,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    max_frames: Option<usize>,
    deadline: Instant,
) -> Result<Vec<SystemSnapshot>, CollectError> {
    let mut stream = connect_ep_with_deadline(ep, deadline)?;
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query: HistoryQuery::Window {
            from_ms,
            to_ms,
            max_frames,
        },
    };
    match send_ping_and_request(&mut stream, WINDOW_NONCE, &req, deadline)? {
        Some(ServerMessage::Hello {
            protocol_version, ..
        }) if protocol_version == PROTOCOL_VERSION => {
            read_decoded_backfill_until(&mut stream, deadline)
        }
        Some(ServerMessage::Error { message }) if !is_legacy_unsupported(&message) => {
            Err(CollectError::Io(message))
        }
        Some(ServerMessage::Error { .. }) | None => {
            if deadline_expired(Some(deadline)) {
                return Err(CollectError::Io(String::from("timed out")));
            }
            fetch_backfill_window(std::slice::from_ref(ep), from_ms, to_ms, max_frames)
                .map(|batch| batch.frames)
        }
        Some(ServerMessage::History(HistoryReply::Rejected(rej))) => Err(CollectError::Parse(
            format!("history window rejected: {rej:?}"),
        )),
        Some(_) => Err(CollectError::Parse(String::from("expected server hello"))),
    }
}

/// Fetches the single latest snapshot respecting `deadline`.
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
            read_decoded_backfill_until(&mut stream, deadline)?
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
            fetch_latest_snapshot(std::slice::from_ref(ep))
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
                Some((from_ms, to_ms, max_frames)) => fetch_window_with_deadline(
                    &bounds.endpoint,
                    Some(from_ms),
                    Some(to_ms),
                    Some(max_frames),
                    deadline,
                )
                .map_err(|err| transport_error(target, &err))?,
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn remaining_until(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|d| d.saturating_duration_since(Instant::now()))
}

fn deadline_expired(deadline: Option<Instant>) -> bool {
    remaining_until(deadline).is_some_and(|r| r.is_zero())
}

// ---------------------------------------------------------------------------------------------
// Bounded deadline-aware NDJSON writer thread (prevents paused stdout pipes from hanging past timeout)
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
enum WriteOutcome {
    Written,
    Closed,
    TimedOut,
}

#[derive(Debug)]
struct WriterState {
    pending: Option<Vec<u8>>,
    in_flight: bool,
    eof: bool,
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
                eof: false,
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
        if deadline_expired(deadline) {
            return Ok(WriteOutcome::TimedOut);
        }
        st.pending = Some(buf);
        drop(st);
        self.shared.has_work.notify_one();

        let mut st = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while (st.pending.is_some() || st.in_flight) && !st.closed && st.io_error.is_none() {
            if let Some(d) = deadline {
                let rem = d.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Ok(WriteOutcome::TimedOut);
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
        } else {
            Ok(WriteOutcome::Written)
        }
    }

    /// Signals EOF and joins the writer thread unless it is blocked mid-write past `deadline`,
    /// in which case it is detached so timeout cancellation returns promptly.
    fn finish(mut self, deadline: Option<Instant>) {
        let should_join = {
            let mut st = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.eof = true;
            if deadline_expired(deadline) && st.in_flight {
                st.pending = None;
                false
            } else {
                true
            }
        };
        self.shared.has_work.notify_one();
        if should_join && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn writer_loop(shared: &WriterShared, out: &mut impl Write) {
    loop {
        let line = {
            let mut st = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            while st.pending.is_none() && !st.eof {
                st = shared
                    .has_work
                    .wait(st)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if let Some(bytes) = st.pending.take() {
                st.in_flight = true;
                bytes
            } else {
                break;
            }
        };
        let res = out.write_all(&line).and_then(|()| out.flush());
        let mut st = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight = false;
        match res {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::WriteZero
                ) =>
            {
                st.closed = true;
                st.pending = None;
                drop(st);
                shared.drained.notify_all();
                break;
            }
            Err(err) => {
                st.io_error = Some(err.to_string());
                st.pending = None;
                drop(st);
                shared.drained.notify_all();
                break;
            }
        }
        drop(st);
        shared.drained.notify_all();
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
            let (Some(oldest_ms), Some(latest_ms)) = (bounds.oldest_ts_ms, bounds.latest_ts_ms)
            else {
                return Err(AutomationError::new(
                    ErrorCode::NoRetainedHistory,
                    "No samples retained by the selected daemon yet. Wait for a tick and retry.",
                ));
            };
            if let Some(cursor) = &opts.cursor {
                cursor.ensure_host(&bounds.host_id)?;
            }
            let samples = fetch_initial_event_samples(
                target,
                &bounds,
                (oldest_ms, latest_ms),
                opts,
                rpc_end,
            )?;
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
                demo_sim: None,
                pinned_endpoint: Some(bounds.endpoint),
            })
        }
    }
}

fn fetch_initial_event_samples(
    target: &TelemetryTarget,
    bounds: &DaemonBounds,
    retained: (u64, u64),
    opts: &EventOptions,
    deadline: Instant,
) -> Result<Vec<SystemSnapshot>, AutomationError> {
    let ep = &bounds.endpoint;
    if opts.session.is_none() && opts.cursor.is_none() {
        let latest = fetch_latest_with_deadline(ep, deadline)
            .map_err(|err| transport_error(target, &err))?;
        return Ok(vec![latest]);
    }
    if let Some(cursor) = &opts.cursor
        && opts.session.is_none()
    {
        // Fetch the true immediately preceding retained sample strictly before `cursor.sample_ms`
        // regardless of configured `tick_ms`, then append all retained samples from `cursor` onward.
        let mut combined = Vec::new();
        if cursor.sample_ms > retained.0 {
            let pred = fetch_window_with_deadline(
                ep,
                None,
                Some(cursor.sample_ms.saturating_sub(1)),
                Some(1),
                deadline,
            )
            .map_err(|err| transport_error(target, &err))?;
            combined.extend(pred);
        }
        let tail_from = cursor.sample_ms.max(retained.0);
        if tail_from <= retained.1 {
            let tail = fetch_window_with_deadline(
                ep,
                Some(tail_from),
                None,
                Some(bounds.retention_cap()),
                deadline,
            )
            .map_err(|err| transport_error(target, &err))?;
            let last_ts = combined.last().map(|s| s.timestamp_ms);
            for frame in tail {
                if last_ts.is_none_or(|prev| frame.timestamp_ms > prev) {
                    combined.push(frame);
                }
            }
        }
        return Ok(combined);
    }
    fetch_window_with_deadline(
        ep,
        Some(retained.0),
        Some(retained.1),
        Some(bounds.retention_cap()),
        deadline,
    )
    .map_err(|err| transport_error(target, &err))
}

/// Streams `baro.events.v1` NDJSON to `out` until `max_events`, `timeout`, reader close, or a
/// terminal revocation/host-mismatch error.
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
    // One absolute deadline covers setup, replay, live streaming, writer flushing and cancellation.
    let deadline = opts.timeout.map(|t| Instant::now() + t);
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
                stop: StopReason::ReaderClosed,
            });
        }
        WriteOutcome::TimedOut => {
            writer.finish(deadline);
            return Ok(EventsOutcome {
                delivered: 0,
                dropped: 0,
                stop: StopReason::Timeout,
            });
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
                &shared,
                deadline,
            ) {
                return;
            }
            if let Some(sim) = initial.demo_sim {
                produce_demo(sim, stream, &shared, &opts, deadline);
            } else if let Some(endpoint) = initial.pinned_endpoint {
                produce_daemon(&target, endpoint, stream, &shared, &opts, deadline);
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
    shared: &Shared,
    deadline: Option<Instant>,
) -> bool {
    let plan = match stream.begin_replay(samples, cursor, interval_ms) {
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
            WriteOutcome::TimedOut => return Ok((delivered, StopReason::Timeout)),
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

fn produce_daemon(
    target: &TelemetryTarget,
    pinned_endpoint: Endpoint,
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
    let mut connection = ConnectionState::Connecting;
    let mut last_push = Instant::now();
    while !shared.stopped() && !deadline_expired(deadline) {
        let mut events = Vec::new();
        for update in manager.drain_updates() {
            if let Err(err) =
                apply_daemon_update(target, &mut stream, &mut connection, update, &mut events)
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
            let _ = shared.push_live([stream.heartbeat(connection, now_ms())]);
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
    connection: &mut ConnectionState,
    update: PeerUpdate,
    events: &mut Vec<EventEnvelope>,
) -> Result<(), AutomationError> {
    match update {
        PeerUpdate::Backfill { frames, status, .. } => {
            if status_denied(&status) {
                return Err(permission_denied_error(target));
            }
            note_status(stream, connection, &status, events);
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
            note_status(stream, connection, &status, events);
            events.extend(stream.ingest(&snapshot)?);
        }
        PeerUpdate::Status { status, .. } => {
            if status_denied(&status) {
                return Err(permission_denied_error(target));
            }
            note_status(stream, connection, &status, events);
        }
        PeerUpdate::StaleGap { gap, .. } => {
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
}
