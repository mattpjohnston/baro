//! Executes the read-only automation contract (`baro capabilities`, `baro query`, `baro events`)
//! against deterministic demo telemetry or a local/remote `barod`.
//!
//! Only telemetry and history reads are issued, which the default read-only monitoring grant
//! already permits. A target that cannot be reached is an error, never a silent fallback.

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::automation::{
    AutomationError, CallerContext, ConnectionState, DEFAULT_EVENT_BUFFER, DEFAULT_HEARTBEAT_MS,
    ErrorCode, EventCursor, EventEnvelope, EventQueue, EventStream, HelloData, QueryReport,
    QueryRequest, SessionFilter, SourceKind, group_samples, resolve_session, run_query,
    session_tag_from_env, validate_samples,
};
use baro_core::collector::{CollectError, Collector};
use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus};
use baro_core::sim::{SIM_CADENCE_MS, SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{
    ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate, fetch_backfill_window,
    resolve_target_endpoints,
};

/// Seed and preseed length shared with `baro --demo` so every interface shows the same samples.
pub const DEMO_SEED: u64 = 7;
pub const DEMO_PRESEED: usize = 120;
/// Wall-clock pacing of simulated demo ticks in `baro events --demo`.
pub const DEMO_EVENT_INTERVAL: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Builds the caller identity for `--session self` from this process.
#[must_use]
pub fn caller_context(telemetry_is_local: bool) -> CallerContext {
    CallerContext {
        pid: std::process::id(),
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
    /// any connection is attempted.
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
            let message = if raw.contains("://") {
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
        // Unix sockets are local by construction; every other route reaches another daemon.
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
            Self::Daemon { label, .. } => format!("host {}", label.as_str()),
        }
    }
}

fn demo_collector(scenario: SimScenario) -> (SimCollector, Vec<SystemSnapshot>) {
    let mut sim = SimCollector::with_scenario(DEMO_SEED, scenario);
    let samples = sim.preseed_history(DEMO_PRESEED);
    (sim, samples)
}

fn is_permission_or_policy_error(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    lowered.contains("permission_denied")
        || lowered.contains("permission denied")
        || lowered.contains("not permitted")
        || lowered.contains("policy_disabled")
        || lowered.contains("peer_revoked")
        || lowered.contains("unauthorized")
        || lowered.contains("forbidden")
}

fn transport_error(target: &TelemetryTarget, err: &CollectError) -> AutomationError {
    if is_permission_or_policy_error(&err.to_string()) {
        return AutomationError::new(
            ErrorCode::PermissionDenied,
            format!(
                "{} refused the read-only telemetry request. Check the pairing grant with `baro pair grants`.",
                target.describe()
            ),
        );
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

/// Loads every retained sample from the target, validated for one host and increasing time.
///
/// # Errors
/// Returns a transport, permission or history error.
pub fn load_samples(target: &TelemetryTarget) -> Result<Vec<SystemSnapshot>, AutomationError> {
    let samples = match target {
        TelemetryTarget::Demo(scenario) => demo_collector(*scenario).1,
        TelemetryTarget::Daemon { endpoints, .. } => {
            fetch_backfill_window(endpoints, None, None, None)
                .map_err(|err| transport_error(target, &err))?
                .frames
        }
    };
    validate_samples(&samples)?;
    Ok(samples)
}

/// Runs `baro query` against `target`.
///
/// # Errors
/// Returns a transport, permission or history error; unresolved sessions and empty ranges are
/// reported inside the returned document instead.
pub fn execute_query(
    target: &TelemetryTarget,
    request: &QueryRequest,
    caller: &CallerContext,
) -> Result<QueryReport, AutomationError> {
    let samples = load_samples(target)?;
    run_query(&samples, target.source(), request, caller)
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

#[derive(Debug)]
struct Shared {
    queue: Mutex<EventQueue>,
    ready: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn push_all(&self, events: impl IntoIterator<Item = EventEnvelope>) -> bool {
        let mut pushed = false;
        {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            for event in events {
                queue.push(event);
                pushed = true;
            }
        }
        if pushed {
            self.ready.notify_all();
        }
        pushed
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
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

/// Streams `baro.events.v1` NDJSON to `out` until `max_events`, `timeout` or the reader closes.
///
/// A producer thread feeds a bounded [`EventQueue`]; a slow reader loses the oldest events and
/// sees one `dropped` notice instead of memory growing without bound.
///
/// # Errors
/// Returns a transport, cursor or output error. An unresolved `--session` is reported in the
/// `hello` line and ends the stream with [`StopReason::SessionUnresolved`].
pub fn run_events(
    target: &TelemetryTarget,
    opts: &EventOptions,
    caller: &CallerContext,
    out: &mut impl Write,
) -> Result<EventsOutcome, AutomationError> {
    let (demo_sim, samples) = match target {
        TelemetryTarget::Demo(scenario) => {
            let (sim, samples) = demo_collector(*scenario);
            (Some(sim), samples)
        }
        TelemetryTarget::Daemon { .. } => (None, load_samples(target)?),
    };
    validate_samples(&samples)?;
    let host = samples
        .first()
        .map_or_else(String::new, |s| s.host.id.as_str().to_owned());
    if let Some(cursor) = &opts.cursor {
        cursor.ensure_host(&host)?;
    }
    let session = opts
        .session
        .as_ref()
        .map(|filter| resolve_session(filter, &group_samples(&samples), caller));
    let scope_tag = session
        .as_ref()
        .filter(|r| r.is_resolved())
        .and_then(|r| r.session_tag.clone());
    let unresolved = session.as_ref().is_some_and(|r| !r.is_resolved());
    let mut stream = EventStream::new(host, scope_tag);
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
    let interval_ms = match target {
        TelemetryTarget::Demo(_) => SIM_CADENCE_MS,
        TelemetryTarget::Daemon { .. } => median_interval_ms(&samples),
    };
    let replay = stream.replay(&samples, opts.cursor.as_ref(), interval_ms);
    let initial_cursor = opts.cursor.as_ref().map(EventCursor::encode);
    let shared = Arc::new(Shared {
        queue: Mutex::new(EventQueue::with_initial_cursor(
            opts.max_buffer,
            initial_cursor,
        )),
        ready: Condvar::new(),
        stop: AtomicBool::new(false),
    });
    let _ = shared.push_all(replay);
    let producer = {
        let shared = Arc::clone(&shared);
        let target = target.clone();
        let opts = opts.clone();
        thread::Builder::new()
            .name(String::from("baro-events"))
            .spawn(move || match demo_sim {
                Some(sim) => produce_demo(sim, stream, &shared, &opts),
                None => produce_daemon(&target, stream, &shared, &opts),
            })
            .map_err(|err| {
                AutomationError::new(ErrorCode::Io, format!("Cannot start event stream: {err}"))
            })?
    };
    let result = consume(&shared, opts, out);
    shared.stop.store(true, Ordering::Release);
    shared.ready.notify_all();
    let _ = producer.join();
    let dropped = shared
        .queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .total_dropped();
    result.map(|(delivered, stop)| EventsOutcome {
        delivered: delivered.saturating_add(1),
        dropped,
        stop,
    })
}

fn median_interval_ms(samples: &[SystemSnapshot]) -> u64 {
    let mut deltas: Vec<u64> = samples
        .iter()
        .zip(samples.iter().skip(1))
        .map(|(a, b)| b.timestamp_ms.saturating_sub(a.timestamp_ms))
        .collect();
    deltas.sort_unstable();
    deltas
        .get(deltas.len() / 2)
        .copied()
        .unwrap_or(SIM_CADENCE_MS)
}

fn consume(
    shared: &Shared,
    opts: &EventOptions,
    out: &mut impl Write,
) -> Result<(u64, StopReason), AutomationError> {
    let started = Instant::now();
    let mut delivered = 0_u64;
    // The hello line already counts toward --max-events.
    let limit = opts.max_events.map(|n| n.saturating_sub(1));
    loop {
        if limit.is_some_and(|limit| delivered >= limit) {
            return Ok((delivered, StopReason::MaxEvents));
        }
        let remaining = opts.timeout.map(|t| t.saturating_sub(started.elapsed()));
        if remaining.is_some_and(|r| r.is_zero()) {
            return Ok((delivered, StopReason::Timeout));
        }
        let next = {
            let mut queue = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.is_empty() {
                let wait = remaining.map_or(POLL_INTERVAL, |r| r.min(POLL_INTERVAL));
                queue = shared
                    .ready
                    .wait_timeout(queue, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            queue.pop()
        };
        let Some(event) = next else {
            continue;
        };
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
) {
    let mut last_push = Instant::now();
    while !shared.stopped() {
        thread::sleep(opts.demo_interval);
        if shared.stopped() {
            break;
        }
        match sim.collect() {
            Ok(sample) => {
                if shared.push_all(stream.ingest(&sample)) {
                    last_push = Instant::now();
                }
            }
            Err(_) => break,
        }
        if last_push.elapsed() >= opts.heartbeat {
            let _ = shared.push_all([stream.heartbeat(ConnectionState::Simulated, now_ms())]);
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

fn produce_daemon(
    target: &TelemetryTarget,
    mut stream: EventStream,
    shared: &Shared,
    opts: &EventOptions,
) {
    let TelemetryTarget::Daemon {
        label, endpoints, ..
    } = target
    else {
        return;
    };
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: label.clone(),
            endpoints: endpoints.clone(),
        }],
        opts.manager,
    );
    let mut connection = ConnectionState::Connecting;
    let mut last_push = Instant::now();
    while !shared.stopped() {
        let mut events = Vec::new();
        for update in manager.drain_updates() {
            match update {
                PeerUpdate::Backfill { frames, status, .. } => {
                    note_status(&mut stream, &mut connection, &status, &mut events);
                    for frame in &frames {
                        events.extend(stream.ingest(frame));
                    }
                }
                PeerUpdate::Tick {
                    snapshot, status, ..
                } => {
                    note_status(&mut stream, &mut connection, &status, &mut events);
                    events.extend(stream.ingest(&snapshot));
                }
                PeerUpdate::Status { status, .. } => {
                    note_status(&mut stream, &mut connection, &status, &mut events);
                }
                PeerUpdate::StaleGap { gap, .. } => {
                    events.push(stream.gap(gap.from_ts_ms, gap.to_ts_ms, gap.reason.into()));
                }
                PeerUpdate::Provenance { .. } => {}
            }
        }
        if shared.push_all(events) {
            last_push = Instant::now();
        } else if last_push.elapsed() >= opts.heartbeat {
            let _ = shared.push_all([stream.heartbeat(connection, now_ms())]);
            last_push = Instant::now();
        }
        thread::sleep(POLL_INTERVAL);
    }
    // Dropping the manager stops its workers and reaps any SSH or pairing helper children.
    drop(manager);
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

    #[test]
    fn transport_errors_distinguish_policy_refusals_from_outages() {
        let target = TelemetryTarget::Daemon {
            label: HostId::new("lab").expect("host id"),
            endpoints: vec![Endpoint::parse("tcp://127.0.0.1:7878").expect("ep")],
            source: SourceKind::RemoteDaemon,
        };
        for raw in [
            "permission_denied: peer_revoked",
            "policy_disabled: remote pairing off",
            "Permission denied (os error 13)",
            "unauthorized grant",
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
}
