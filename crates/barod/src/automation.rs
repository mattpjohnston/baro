//! Executes the read-only automation contract (`baro capabilities`, `baro query`, `baro events`)
//! against deterministic demo telemetry or a local/remote `barod`.
//!
//! Only telemetry and history reads are issued, which the default read-only monitoring grant
//! already permits. A target that cannot be reached is an error, never a silent fallback, and
//! policy or revocation denials terminate immediately without retrying or failing over.

use std::io::{self, Write};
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
    ClientRequest, HistoryQuery, HistoryQueryRejection, HistoryReply, PROTOCOL_VERSION,
    ServerMessage, read_frame_until, write_frame,
};
use baro_core::sim::{SIM_CADENCE_MS, SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{
    BarodStream, HistoryFetchError, ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate,
    connect_ordered, fetch_backfill_window, fetch_history_summary, fetch_latest_snapshot,
    resolve_target_endpoints,
};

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

const URI_SCHEME_PREFIXES: &[&str] =
    &["unix:", "tcp:", "ssh:", "pair:", "http:", "https:", "file:"];

/// Returns whether a raw host target looks like a URI or may carry embedded credentials, so
/// errors never echo untrusted values verbatim.
#[must_use]
pub fn is_uri_or_credential_like(value: &str) -> bool {
    if value.contains("://")
        || value.contains(['/', '\\', '@', ':', '?', '#'])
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
    /// any connection is attempted and redacting URI-like or credential-bearing inputs on error.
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
                String::from(
                    "Invalid endpoint URI for --host. Use unix://, tcp://, ssh:// or pair://.",
                )
            } else {
                format!("Unknown host {raw}. Add it with `baro hosts add` or pass an endpoint URI.")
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
/// `baro-net-pair` (`PairHelperError`), and OS sockets so automation exits `4` and never retries.
#[must_use]
pub fn is_permission_or_policy_error(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    lowered.contains("permission_denied")
        || lowered.contains("permission denied")
        || lowered.contains("not permitted")
        || lowered.contains("policy_disabled")
        || lowered.contains("pairing disabled by device policy")
        || lowered.contains("disabled by device policy")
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

/// Lightweight daemon metadata returned by `HistoryQuery::SessionInfo` (or `Summary` fallback)
/// paired with the single endpoint that answered.
#[derive(Debug, Clone)]
struct DaemonBounds {
    endpoint: Endpoint,
    host_id: String,
    tick_ms: u64,
    history_len: usize,
    oldest_ts_ms: Option<u64>,
    latest_ts_ms: Option<u64>,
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

/// Fetches lightweight `SessionInfo` from one endpoint without transferring full snapshots.
fn query_single_session_info(
    ep: &Endpoint,
    deadline: Instant,
) -> Result<DaemonBounds, CollectError> {
    let (mut stream, _) = connect_ordered(std::slice::from_ref(ep))?;
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(CollectError::Io(String::from("timed out")));
    }
    set_stream_timeouts(&stream, rem);
    let ping = ClientRequest::Ping {
        nonce: SESSION_INFO_NONCE,
    };
    let req = ClientRequest::RequestHistory {
        protocol_version: PROTOCOL_VERSION,
        query: HistoryQuery::SessionInfo,
    };
    write_frame(&mut stream, &ping).map_err(|err| CollectError::Io(err.to_string()))?;
    write_frame(&mut stream, &req).map_err(|err| CollectError::Io(err.to_string()))?;

    match read_frame_until::<_, ServerMessage>(&mut stream, deadline, None) {
        Ok(Some(ServerMessage::Pong { nonce, .. })) if nonce == SESSION_INFO_NONCE => {}
        Ok(Some(ServerMessage::Error { message })) => return Err(CollectError::Io(message)),
        Ok(Some(_)) => return Err(CollectError::Parse(String::from("unexpected ping reply"))),
        Ok(None) => return Err(CollectError::Io(String::from("peer closed during ping"))),
        Err(err) => return Err(CollectError::Io(err.to_string())),
    }

    match read_frame_until::<_, ServerMessage>(&mut stream, deadline, None) {
        Ok(Some(ServerMessage::History(HistoryReply::SessionInfo(info)))) => Ok(DaemonBounds {
            endpoint: ep.clone(),
            host_id: info.host_id.as_str().to_owned(),
            tick_ms: info.tick_ms.max(1),
            history_len: info.history_len,
            oldest_ts_ms: info.oldest_ts_ms,
            latest_ts_ms: info.latest_ts_ms,
        }),
        Ok(Some(ServerMessage::Error { message })) if !is_legacy_unsupported(&message) => {
            Err(CollectError::Io(message))
        }
        Ok(Some(ServerMessage::Error { .. }) | None) => query_legacy_summary_bounds(ep),
        Ok(Some(_)) => Err(CollectError::Parse(String::from(
            "expected session info reply",
        ))),
        Err(err) => Err(CollectError::Io(err.to_string())),
    }
}

fn query_legacy_summary_bounds(ep: &Endpoint) -> Result<DaemonBounds, CollectError> {
    match fetch_history_summary(std::slice::from_ref(ep), None, None) {
        Ok(summary) => Ok(DaemonBounds {
            endpoint: ep.clone(),
            host_id: summary.host_id.as_str().to_owned(),
            tick_ms: SIM_CADENCE_MS,
            history_len: summary.sample_count,
            oldest_ts_ms: (summary.sample_count > 0).then_some(summary.first_ms),
            latest_ts_ms: (summary.sample_count > 0).then_some(summary.last_ms),
        }),
        Err(HistoryFetchError::Rejected(HistoryQueryRejection::Empty)) => Ok(DaemonBounds {
            endpoint: ep.clone(),
            host_id: String::new(),
            tick_ms: SIM_CADENCE_MS,
            history_len: 0,
            oldest_ts_ms: None,
            latest_ts_ms: None,
        }),
        Err(HistoryFetchError::Transport(err)) => Err(err),
        Err(other) => Err(CollectError::Parse(other.to_string())),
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
        match query_single_session_info(ep, deadline) {
            Ok(bounds) => return Ok(bounds),
            Err(err) if is_permission_or_policy_error(&err.to_string()) => {
                return Err(permission_denied_error(target));
            }
            Err(err) => last_err = err,
        }
    }
    Err(transport_error(target, &last_err))
}

fn bounded_frame_cap(from_ms: u64, to_ms: u64, tick_ms: u64, history_len: usize) -> usize {
    let span_ms = to_ms.saturating_sub(from_ms);
    let est = usize::try_from(span_ms / tick_ms.max(1))
        .unwrap_or(usize::MAX)
        .saturating_add(4);
    est.min(history_len.max(1)).max(1)
}

/// Loads retained samples from `target`, validated for one host and increasing time.
///
/// # Errors
/// Returns a transport, permission or history error.
pub fn load_samples(target: &TelemetryTarget) -> Result<Vec<SystemSnapshot>, AutomationError> {
    let samples = match target {
        TelemetryTarget::Demo(scenario) => demo_collector(*scenario).1,
        TelemetryTarget::Daemon { endpoints, .. } => {
            let bounds = select_endpoint_bounds(target, endpoints, Instant::now() + RPC_DEADLINE)?;
            let (Some(oldest), Some(latest)) = (bounds.oldest_ts_ms, bounds.latest_ts_ms) else {
                return Err(AutomationError::new(
                    ErrorCode::NoRetainedHistory,
                    "No samples retained by the selected daemon yet. Wait for a tick and retry.",
                ));
            };
            fetch_backfill_window(
                &[bounds.endpoint],
                Some(oldest),
                Some(latest),
                Some(bounds.history_len.max(1)),
            )
            .map_err(|err| transport_error(target, &err))?
            .frames
        }
    };
    validate_samples(&samples)?;
    Ok(samples)
}

/// Runs `baro query` against `target`, bounding daemon backfill RPCs from lightweight
/// `SessionInfo` metadata rather than transferring the entire retained ring.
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
            let bounds = select_endpoint_bounds(target, endpoints, Instant::now() + RPC_DEADLINE)?;
            let (Some(oldest_ms), Some(latest_ms)) = (bounds.oldest_ts_ms, bounds.latest_ts_ms)
            else {
                return Err(AutomationError::new(
                    ErrorCode::NoRetainedHistory,
                    "No samples retained by the selected daemon yet. Wait for a tick and retry.",
                ));
            };
            let fetch_bounds = match request.time {
                TimeSelection::Between { from_ms, to_ms } => {
                    if to_ms < oldest_ms || from_ms > latest_ms {
                        None
                    } else {
                        let cap = bounded_frame_cap(
                            from_ms.max(oldest_ms),
                            to_ms.min(latest_ms),
                            bounds.tick_ms,
                            bounds.history_len,
                        );
                        Some((from_ms, to_ms, cap))
                    }
                }
                TimeSelection::Window { secs } => {
                    let from_ms = latest_ms.saturating_sub(secs.saturating_mul(1_000));
                    let cap = bounded_frame_cap(
                        from_ms.max(oldest_ms),
                        latest_ms,
                        bounds.tick_ms,
                        bounds.history_len,
                    );
                    Some((from_ms, latest_ms, cap))
                }
                TimeSelection::Retained => Some((oldest_ms, latest_ms, bounds.history_len.max(1))),
            };
            let frames = match fetch_bounds {
                None => Vec::new(),
                Some((from_ms, to_ms, cap)) => {
                    fetch_backfill_window(&[bounds.endpoint], Some(from_ms), Some(to_ms), Some(cap))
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

/// Writes one NDJSON line, treating a closed reader as graceful cancellation.
fn write_line(out: &mut impl Write, event: &EventEnvelope) -> Result<bool, AutomationError> {
    let result = serde_json::to_writer(&mut *out, event)
        .map_err(io::Error::from)
        .and_then(|()| writeln!(out))
        .and_then(|()| out.flush());
    match result {
        Ok(()) => Ok(true),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::WriteZero
            ) =>
        {
            Ok(false)
        }
        Err(err) => Err(AutomationError::new(
            ErrorCode::Io,
            format!("Cannot write events: {err}"),
        )),
    }
}

struct InitialEventsSource {
    host: String,
    samples: Vec<SystemSnapshot>,
    interval_ms: u64,
    demo_sim: Option<SimCollector>,
    pinned_endpoint: Option<Endpoint>,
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
            let samples =
                fetch_initial_event_samples(target, &bounds, (oldest_ms, latest_ms), opts)?;
            validate_samples(&samples)?;
            Ok(InitialEventsSource {
                host: bounds.host_id,
                samples,
                interval_ms: bounds.tick_ms,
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
) -> Result<Vec<SystemSnapshot>, AutomationError> {
    let ep = std::slice::from_ref(&bounds.endpoint);
    if opts.session.is_none() && opts.cursor.is_none() {
        let latest = fetch_latest_snapshot(ep).map_err(|err| transport_error(target, &err))?;
        return Ok(vec![latest]);
    }
    let (from_ms, to_ms) = if let Some(cursor) = &opts.cursor
        && opts.session.is_none()
    {
        // Include up to two ticks before the cursor so baseline health/workloads are restored.
        let lookback = bounds.tick_ms.max(1).saturating_mul(2);
        (
            cursor
                .sample_ms
                .saturating_sub(lookback)
                .clamp(retained.0, retained.1),
            retained.1,
        )
    } else {
        retained
    };
    let cap = bounded_frame_cap(from_ms, to_ms, bounds.tick_ms, bounds.history_len);
    fetch_backfill_window(ep, Some(from_ms), Some(to_ms), Some(cap))
        .map(|batch| batch.frames)
        .map_err(|err| transport_error(target, &err))
}

/// Streams `baro.events.v1` NDJSON to `out` until `max_events`, `timeout`, reader close, or a
/// terminal revocation/host-mismatch error.
///
/// # Errors
/// Returns a transport, permission, host-mismatch, cursor or output error. An unresolved
/// `--session` is reported in the `hello` line and ends the stream with
/// [`StopReason::SessionUnresolved`].
pub fn run_events(
    target: &TelemetryTarget,
    opts: &EventOptions,
    caller: &CallerContext,
    out: &mut impl Write,
) -> Result<EventsOutcome, AutomationError> {
    // One absolute deadline covers setup, replay, live streaming and cancellation.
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
    if !write_line(out, &hello)? {
        return Ok(EventsOutcome {
            delivered: 0,
            dropped: 0,
            stop: StopReason::ReaderClosed,
        });
    }
    if unresolved {
        return Ok(EventsOutcome {
            delivered: 1,
            dropped: 0,
            stop: StopReason::SessionUnresolved,
        });
    }
    if opts.max_events == Some(1) {
        return Ok(EventsOutcome {
            delivered: 1,
            dropped: 0,
            stop: StopReason::MaxEvents,
        });
    }
    if deadline_expired(deadline) {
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
    let result = consume(&shared, opts, deadline, out);
    shared.signal_stop();
    let _ = producer.join();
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
    out: &mut impl Write,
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
        if !write_line(out, &event)? {
            return Ok((delivered, StopReason::ReaderClosed));
        }
        delivered = delivered.saturating_add(1);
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
    manager.signal_shutdown();
    drop(manager);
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
    fn malformed_host_with_credentials_is_never_echoed() {
        let local = Endpoint::Unix("/nonexistent".into());
        for raw in [
            "ssh:user:dummy@host",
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
