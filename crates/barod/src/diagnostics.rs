//! Daemon-side diagnostics state (bounded redacted log ring, collector error counters and
//! platform capability probes) and the client-side local/remote diagnostics collector behind
//! `baro diagnose`, the TUI diagnostics view and the GUI diagnostics drawer.
//!
//! Everything here is read-only: probes only inspect file metadata or open counters for
//! reading, and the collector only issues read-only RPCs. Nothing changes settings or grants
//! or restarts a service.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use baro_core::collector::CollectError;
use baro_core::diagnostics::{
    ClientObservedFacts, ConnectionState, DaemonDiagnosticsPayload, DaemonHealthSummary,
    DiagnosticLogEntry, DiagnosticsAccess, DiagnosticsInput, DiagnosticsReport, FactSource,
    LogCategory, LogLevel, MAX_DIAGNOSTIC_LOG_ENTRIES, MetricDiagnosis, MetricDiagnosticStatus,
    MetricId, TargetKind, TransportKind, classify_snapshot_metrics, now_unix_ms,
    redact_diagnostic_text, safe_target_label,
};
use baro_core::hosts::{Endpoint, HostRegistry};
use baro_core::protocol::PROTOCOL_VERSION;
use baro_core::types::{HostId, SystemSnapshot};

use crate::client::{
    DiagnosticsFetch, LocalAuthFetchError, fetch_diagnostics_cancellable,
    fetch_local_authenticated_diagnostics_with_auth,
};

/// Number of recent daemon log entries retained in memory.
const DAEMON_LOG_CAPACITY: usize = 128;

#[derive(Debug, Clone)]
struct LoggedEvent {
    at: Instant,
    level: LogLevel,
    category: LogCategory,
    message: String,
}

/// Bounded in-memory ring of recent redacted daemon events and collector error counters.
///
/// Times are kept as [`Instant`]s and projected onto the sample clock when a payload is built,
/// so simulated and real daemons report consistent ages.
#[derive(Debug)]
pub(crate) struct DaemonDiagnosticsLog {
    events: VecDeque<LoggedEvent>,
    dropped: u64,
    collector_errors: u64,
    last_collector_error: Option<Instant>,
    last_sample: Option<Instant>,
}

impl DaemonDiagnosticsLog {
    /// Creates a ring whose first entry records daemon startup.
    pub(crate) fn started(now: Instant, tick_ms: u64, history_capacity: usize) -> Self {
        let mut log = Self::new(now);
        log.record_at(
            now,
            LogLevel::Info,
            LogCategory::Daemon,
            &format!(
                "Daemon started, sampling every {tick_ms} ms with {history_capacity} frames of history"
            ),
        );
        log
    }

    pub(crate) fn new(now: Instant) -> Self {
        Self {
            events: VecDeque::with_capacity(DAEMON_LOG_CAPACITY),
            dropped: 0,
            collector_errors: 0,
            last_collector_error: None,
            last_sample: Some(now),
        }
    }

    /// Records one event, redacting `message` before it is stored.
    pub(crate) fn record(&mut self, level: LogLevel, category: LogCategory, message: &str) {
        self.record_at(Instant::now(), level, category, message);
    }

    fn record_at(&mut self, at: Instant, level: LogLevel, category: LogCategory, message: &str) {
        if self.events.len() >= DAEMON_LOG_CAPACITY {
            let _ = self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.events.push_back(LoggedEvent {
            at,
            level,
            category,
            message: redact_diagnostic_text(message),
        });
    }

    /// Notes that the collector stored a fresh sample.
    pub(crate) fn note_sample(&mut self) {
        self.last_sample = Some(Instant::now());
    }

    /// Counts a collector failure and logs a redacted summary.
    pub(crate) fn note_collector_error(&mut self, err: &CollectError) {
        let now = Instant::now();
        self.collector_errors = self.collector_errors.saturating_add(1);
        self.last_collector_error = Some(now);
        let (level, text) = match err {
            CollectError::Io(msg) => (LogLevel::Error, format!("Collector read failed: {msg}")),
            CollectError::Parse(msg) => (LogLevel::Error, format!("Collector parse failed: {msg}")),
            CollectError::Unsupported(msg) => (
                LogLevel::Warning,
                format!("Collector source unsupported: {msg}"),
            ),
        };
        self.record_at(now, level, LogCategory::Collector, &text);
    }
}

/// Facts the server snapshots under its state lock for one diagnostics reply.
#[derive(Debug)]
pub(crate) struct DaemonFacts {
    pub(crate) host_id: HostId,
    pub(crate) instance_id: u64,
    pub(crate) persistent_daemon: bool,
    pub(crate) tick_ms: u64,
    pub(crate) history_len: usize,
    pub(crate) history_capacity: usize,
    pub(crate) uptime_secs: u64,
    pub(crate) latest: Option<SystemSnapshot>,
    pub(crate) collector_hints: Vec<(MetricId, MetricDiagnosticStatus, String)>,
    pub(crate) access: DiagnosticsAccess,
}

fn project(observed_at_ms: u64, now: Instant, at: Instant) -> u64 {
    let ago = now.saturating_duration_since(at).as_millis();
    observed_at_ms.saturating_sub(u64::try_from(ago).unwrap_or(u64::MAX))
}

/// Builds the bounded, redacted payload for one authorized diagnostics request.
///
/// Access log entries are withheld from every client except the local OS-protected socket.
pub(crate) fn build_daemon_payload(
    facts: &DaemonFacts,
    log: &DaemonDiagnosticsLog,
    max_log_entries: u16,
) -> DaemonDiagnosticsPayload {
    let now = Instant::now();
    let last_sample_ms = facts.latest.as_ref().map(|s| s.timestamp_ms);
    // Observed time lives on the sample clock (`last sample + time since it was stored`) so
    // simulated daemons with historical timestamps are not reported as stale.
    let observed_at_ms = match (last_sample_ms, log.last_sample) {
        (Some(ts), Some(at)) => ts.saturating_add(
            u64::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX),
        ),
        _ => now_unix_ms(),
    };
    let limit = usize::from(max_log_entries.min(MAX_DIAGNOSTIC_LOG_ENTRIES));
    let visible: Vec<&LoggedEvent> = log
        .events
        .iter()
        .filter(|e| facts.access == DiagnosticsAccess::Local || e.category != LogCategory::Access)
        .collect();
    let skip = visible.len().saturating_sub(limit);
    let logs = visible
        .iter()
        .skip(skip)
        .map(|e| DiagnosticLogEntry {
            timestamp_ms: project(observed_at_ms, now, e.at),
            level: e.level,
            category: e.category,
            message: e.message.clone(),
        })
        .collect();
    let metrics = daemon_metric_diagnoses(
        facts.latest.as_ref(),
        &facts.collector_hints,
        observed_at_ms,
    );
    DaemonDiagnosticsPayload {
        health: DaemonHealthSummary {
            observed_at_ms,
            source: FactSource::DaemonReported,
            host_label: safe_target_label(facts.host_id.as_str()),
            daemon_version: String::from(env!("CARGO_PKG_VERSION")),
            protocol_version: PROTOCOL_VERSION,
            instance_id: facts.instance_id,
            uptime_secs: facts.uptime_secs,
            persistent_daemon: facts.persistent_daemon,
            tick_ms: facts.tick_ms,
            history_len: u32::try_from(facts.history_len).unwrap_or(u32::MAX),
            history_capacity: u32::try_from(facts.history_capacity).unwrap_or(u32::MAX),
            last_sample_ms,
            collector_error_count: log.collector_errors,
            last_collector_error_ms: log
                .last_collector_error
                .map(|at| project(observed_at_ms, now, at)),
            access: facts.access,
        },
        metrics,
        logs,
        logs_omitted: log.dropped.saturating_add(skip as u64),
    }
}

/// Classifies daemon capabilities from the newest sample, refined by real collector backend
/// hints and (on non-simulated Linux hosts) read-only kernel counter probes.
fn daemon_metric_diagnoses(
    latest: Option<&SystemSnapshot>,
    collector_hints: &[(MetricId, MetricDiagnosticStatus, String)],
    observed_at_ms: u64,
) -> Vec<MetricDiagnosis> {
    let Some(snap) = latest else {
        return MetricId::ALL
            .into_iter()
            .map(|metric| {
                MetricDiagnosis::new(
                    metric,
                    MetricDiagnosticStatus::StaleCachedData,
                    FactSource::DaemonReported,
                    observed_at_ms,
                    "The daemon has not stored a sample yet",
                )
            })
            .collect();
    };
    let mut metrics =
        classify_snapshot_metrics(snap, snap.timestamp_ms, FactSource::DaemonReported);
    if !snap.host.hardware_summary.ends_with("(simulated)") {
        baro_collectors::refine_platform_metrics(&mut metrics);
    }
    for (metric, status, detail) in collector_hints {
        if let Some(slot) = metrics.iter_mut().find(|m| m.metric == *metric)
            && slot.status != MetricDiagnosticStatus::Available
        {
            slot.status = *status;
            slot.detail = redact_diagnostic_text(detail);
        }
    }
    metrics
}

/// Explicit diagnostics target chosen by the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsTarget {
    /// The local daemon on its default (or explicit) Unix socket / loopback TCP port.
    Local { socket: Option<PathBuf> },
    /// A daemon at an explicit TCP address (`host:port` or `tcp://host:port`).
    Tcp(String),
    /// A saved host label or endpoint URI.
    Host(String),
    /// Explicit ordered failover endpoints for a live ad-hoc or aliased peer.
    Endpoints {
        label: String,
        endpoints: Vec<Endpoint>,
    },
}

/// Single-owner cancellation slot shared by interactive TUI and GUI diagnostics views.
#[derive(Debug, Default)]
pub struct DiagnosticsCancelSlot {
    active: Option<Arc<AtomicBool>>,
}

impl DiagnosticsCancelSlot {
    /// Signals any active diagnostics request to stop and clears the slot.
    pub fn cancel(&mut self) {
        if let Some(flag) = self.active.take() {
            flag.store(true, Ordering::Release);
        }
    }

    /// Cancels any previous request and returns a fresh cancellation flag for a new run.
    pub fn arm(&mut self) -> Arc<AtomicBool> {
        self.cancel();
        let flag = Arc::new(AtomicBool::new(false));
        self.active = Some(Arc::clone(&flag));
        flag
    }

    /// Clears the slot after a run finishes normally without cancelling it.
    pub fn clear(&mut self) {
        self.active = None;
    }
}

/// One read-only diagnostics request.
#[derive(Debug, Clone)]
pub struct DiagnoseRequest {
    pub target: DiagnosticsTarget,
    pub max_log_entries: u16,
    /// Dial an imported-inactive saved host anyway (otherwise it is reported without dialing).
    pub dial_inactive: bool,
    /// Newest snapshot the caller already holds for this host (live clients pass their cache).
    pub cached_snapshot: Option<SystemSnapshot>,
}

/// Target resolution failure (maps to CLI exit code `2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnoseTargetError(pub String);

impl std::fmt::Display for DiagnoseTargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DiagnoseTargetError {}

struct ResolvedTarget {
    label: String,
    kind: TargetKind,
    endpoints: Vec<Endpoint>,
    inactive: bool,
    redact_daemon_host_label: bool,
    local_auth_path: Option<PathBuf>,
    allow_unauthenticated_fallback: bool,
}

impl ResolvedTarget {
    const fn standard(
        label: String,
        kind: TargetKind,
        endpoints: Vec<Endpoint>,
        inactive: bool,
        redact_daemon_host_label: bool,
    ) -> Self {
        Self {
            label,
            kind,
            endpoints,
            inactive,
            redact_daemon_host_label,
            local_auth_path: None,
            allow_unauthenticated_fallback: false,
        }
    }
}

fn local_endpoint(socket: Option<PathBuf>) -> Result<Endpoint, DiagnoseTargetError> {
    if cfg!(unix) {
        return Ok(Endpoint::Unix(
            socket.unwrap_or_else(crate::server::default_socket_path),
        ));
    }
    Endpoint::parse(&format!("tcp://{}", crate::server::default_tcp_addr()))
        .map_err(|err| DiagnoseTargetError(err.to_string()))
}

fn resolve(
    target: &DiagnosticsTarget,
    registry: &HostRegistry,
) -> Result<ResolvedTarget, DiagnoseTargetError> {
    match target {
        DiagnosticsTarget::Local { socket } => {
            #[cfg(unix)]
            let (local_auth_path, allow_unauthenticated_fallback) = (None, false);
            #[cfg(not(unix))]
            let (local_auth_path, allow_unauthenticated_fallback) = {
                let default_sock = crate::server::default_socket_path();
                let effective_sock = socket.clone().unwrap_or_else(|| default_sock.clone());
                let allow_fallback = socket.as_ref().is_none_or(|s| s == &default_sock);
                (
                    Some(crate::server::local_auth_path_for(&effective_sock)),
                    allow_fallback,
                )
            };
            Ok(ResolvedTarget {
                label: String::from("local"),
                kind: TargetKind::Local,
                endpoints: vec![local_endpoint(socket.clone())?],
                inactive: false,
                redact_daemon_host_label: false,
                local_auth_path,
                allow_unauthenticated_fallback,
            })
        }
        DiagnosticsTarget::Tcp(raw) => {
            let trimmed = raw.trim();
            if trimmed.contains("://") && !trimmed.starts_with("tcp://") {
                return Err(DiagnoseTargetError(String::from(
                    "invalid `--tcp` endpoint address: expected host:port or tcp://host:port",
                )));
            }
            let normalized = if trimmed.starts_with("tcp://") {
                trimmed.to_owned()
            } else {
                format!("tcp://{trimmed}")
            };
            let ep = Endpoint::parse(&normalized).map_err(|_| {
                DiagnoseTargetError(String::from("invalid `--tcp` endpoint address"))
            })?;
            let Endpoint::Tcp { .. } = ep else {
                return Err(DiagnoseTargetError(String::from(
                    "invalid `--tcp` endpoint address: expected TCP endpoint",
                )));
            };
            let (label, kind) = redacted_adhoc_target_identity(std::slice::from_ref(&ep));
            Ok(ResolvedTarget::standard(
                String::from(label),
                kind,
                vec![ep],
                false,
                true,
            ))
        }
        DiagnosticsTarget::Host(spec) => {
            if let Some(entry) = registry.get(spec) {
                return Ok(ResolvedTarget::standard(
                    entry.label.as_str().to_owned(),
                    TargetKind::Remote,
                    entry.endpoints.clone(),
                    registry.is_inactive(spec),
                    false,
                ));
            }
            if spec.eq_ignore_ascii_case("local") {
                return resolve(&DiagnosticsTarget::Local { socket: None }, registry);
            }
            let (_derived_label, endpoints) =
                crate::client::resolve_target_endpoints(spec, registry).map_err(|_| {
                    DiagnoseTargetError(String::from(
                        "unknown host (add it with `baro hosts add` or pass an endpoint URI)",
                    ))
                })?;
            let (label, kind) = redacted_adhoc_target_identity(&endpoints);
            Ok(ResolvedTarget::standard(
                String::from(label),
                kind,
                endpoints,
                false,
                true,
            ))
        }
        DiagnosticsTarget::Endpoints { label, endpoints } => {
            if endpoints.is_empty() {
                return Err(DiagnoseTargetError(String::from(
                    "no endpoints configured for target",
                )));
            }
            let redact_daemon_host_label = matches!(
                label.as_str(),
                "tcp-host" | "ssh-host" | "paired-host" | "remote-host"
            ) || label == redacted_adhoc_target_label(endpoints);
            Ok(ResolvedTarget::standard(
                label.clone(),
                TargetKind::Remote,
                endpoints.clone(),
                false,
                redact_daemon_host_label,
            ))
        }
    }
}

/// Classifies a transport or server error into the connection state shown to users.
#[must_use]
pub fn classify_connection_error(message: &str) -> ConnectionState {
    let lower = message.to_ascii_lowercase();
    if lower.contains("revoked") {
        ConnectionState::AccessRevoked
    } else if lower.contains("permission_denied")
        || lower.contains("permission denied")
        || lower.contains("policy_disabled")
        || lower.contains("device policy")
        || lower.contains("device-policy")
        || lower.contains("not allowlisted")
        || lower.contains("pairing disabled")
        || lower.contains("remote_pairing_enabled")
        || lower.contains("grant expired")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
    {
        ConnectionState::AuthorizationDenied
    } else {
        ConnectionState::Unreachable
    }
}

/// Returns a generic redacted target label (and local/remote kind) for ad-hoc endpoint URIs
/// so private hostnames, SSH targets, socket paths, and pairing endpoint IDs never leak into
/// diagnostic reports or interactive headers.
#[must_use]
pub fn redacted_adhoc_target_identity(endpoints: &[Endpoint]) -> (&'static str, TargetKind) {
    match endpoints.first() {
        Some(Endpoint::Tcp { host, .. }) => {
            let loopback = host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if loopback {
                ("local", TargetKind::Local)
            } else {
                ("tcp-host", TargetKind::Remote)
            }
        }
        Some(Endpoint::Ssh { .. }) => ("ssh-host", TargetKind::Remote),
        Some(Endpoint::Pair { .. }) => ("paired-host", TargetKind::Remote),
        Some(Endpoint::Unix(_)) => ("local", TargetKind::Local),
        None => ("remote-host", TargetKind::Remote),
    }
}

/// Returns only the generic redacted label for an ad-hoc endpoint list.
#[must_use]
pub fn redacted_adhoc_target_label(endpoints: &[Endpoint]) -> &'static str {
    redacted_adhoc_target_identity(endpoints).0
}

fn transport_kind(endpoints: &[Endpoint]) -> Option<TransportKind> {
    endpoints
        .first()
        .and_then(|ep| TransportKind::from_label(ep.transport_name()))
}

/// Runs one read-only diagnostics pass against the requested target.
///
/// Inactive restored hosts are reported from client facts only and are never dialed unless
/// `dial_inactive` is set. Network failures, denials and legacy daemons all produce a report;
/// only an unresolvable target returns an error.
///
/// # Errors
/// Returns [`DiagnoseTargetError`] when the target label or URI cannot be resolved.
pub fn diagnose(
    request: &DiagnoseRequest,
    registry: &HostRegistry,
) -> Result<DiagnosticsReport, DiagnoseTargetError> {
    diagnose_cancellable(request, registry, None)
}

/// Like [`diagnose`], stopping early when `cancel` becomes `true`.
///
/// # Errors
/// Returns [`DiagnoseTargetError`] when the target label or URI cannot be resolved.
pub fn diagnose_cancellable(
    request: &DiagnoseRequest,
    registry: &HostRegistry,
    cancel: Option<&AtomicBool>,
) -> Result<DiagnosticsReport, DiagnoseTargetError> {
    let resolved = resolve(&request.target, registry)?;
    let transport = transport_kind(&resolved.endpoints);
    let cached = request.cached_snapshot.as_ref();
    if resolved.inactive && !request.dial_inactive {
        let client = ClientObservedFacts::new(
            now_unix_ms(),
            &resolved.label,
            resolved.kind,
            ConnectionState::InactiveHost,
        )
        .with_transport(transport);
        return Ok(build(client, None, cached, request.max_log_entries, None));
    }
    let fetched = fetch_for_target(&resolved, request.max_log_entries, cancel);
    let observed = now_unix_ms();
    let report = match fetched {
        Ok(DiagnosticsFetch::Supported {
            mut payload,
            transport: label,
            rtt_ms,
        }) => {
            if resolved.redact_daemon_host_label {
                payload.health.host_label.clone_from(&resolved.label);
            }
            let mut client = ClientObservedFacts::new(
                observed,
                &resolved.label,
                resolved.kind,
                ConnectionState::Connected,
            )
            .with_transport(TransportKind::from_label(&label).or(transport));
            client.rtt_ms = Some(rtt_ms);
            build(
                client,
                Some(*payload),
                cached,
                request.max_log_entries,
                None,
            )
        }
        Ok(DiagnosticsFetch::Legacy {
            probe,
            latest_snapshot,
        }) => {
            let mut client = ClientObservedFacts::new(
                observed,
                &resolved.label,
                resolved.kind,
                ConnectionState::Connected,
            )
            .with_transport(TransportKind::from_label(&probe.transport).or(transport));
            client.rtt_ms = Some(probe.rtt_ms);
            build(
                client,
                None,
                latest_snapshot.as_deref(),
                request.max_log_entries,
                None,
            )
        }
        Err(err) => {
            let message = err.to_string();
            let capability_note = message
                .contains("read_only_deferred:")
                .then(|| {
                    String::from(
                        "Pairing helper was not running or had stale targets; read-only diagnostics did not start or restart it",
                    )
                });
            let client = ClientObservedFacts::new(
                observed,
                &resolved.label,
                resolved.kind,
                classify_connection_error(&message),
            )
            .with_transport(transport)
            .with_error(&message);
            build(
                client,
                None,
                cached,
                request.max_log_entries,
                capability_note,
            )
        }
    };
    Ok(report)
}

fn fetch_for_target(
    resolved: &ResolvedTarget,
    max_log_entries: u16,
    cancel: Option<&AtomicBool>,
) -> Result<DiagnosticsFetch, CollectError> {
    let Some(ref auth_path) = resolved.local_auth_path else {
        return fetch_diagnostics_cancellable(&resolved.endpoints, max_log_entries, cancel);
    };
    match crate::server::read_local_auth_file(auth_path) {
        Ok(auth) => {
            match fetch_local_authenticated_diagnostics_with_auth(&auth, max_log_entries, cancel) {
                Ok(fetch) => Ok(fetch),
                Err(LocalAuthFetchError::ConnectUnreachable(_))
                    if resolved.allow_unauthenticated_fallback =>
                {
                    fetch_diagnostics_cancellable(&resolved.endpoints, max_log_entries, cancel)
                }
                Err(
                    LocalAuthFetchError::Substantive(err)
                    | LocalAuthFetchError::ConnectUnreachable(err),
                ) => Err(err),
            }
        }
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && resolved.allow_unauthenticated_fallback =>
        {
            fetch_diagnostics_cancellable(&resolved.endpoints, max_log_entries, cancel)
        }
        Err(err) => Err(CollectError::Io(format!("tcp: {err}"))),
    }
}

fn build(
    client: ClientObservedFacts,
    daemon: Option<DaemonDiagnosticsPayload>,
    cached: Option<&SystemSnapshot>,
    max_log_entries: u16,
    capability_note: Option<String>,
) -> DiagnosticsReport {
    DiagnosticsReport::build(DiagnosticsInput {
        generated_at_ms: client.observed_at_ms,
        client,
        daemon,
        cached_snapshot: cached,
        max_log_entries,
        capability_note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_ring_is_bounded_redacted_and_counts_drops() {
        let mut log = DaemonDiagnosticsLog::new(Instant::now());
        for i in 0..(DAEMON_LOG_CAPACITY + 10) {
            log.record(
                LogLevel::Info,
                LogCategory::Daemon,
                &format!("event {i} --token sk-secret{i} at /home/alice/x"),
            );
        }
        assert_eq!(log.events.len(), DAEMON_LOG_CAPACITY);
        assert_eq!(log.dropped, 10);
        assert!(log.events.iter().all(|e| !e.message.contains("sk-secret")
            && !e.message.contains("/home")
            && !e.message.contains("--token")));
    }

    #[test]
    fn connection_errors_distinguish_denied_revoked_and_unreachable() {
        assert_eq!(
            classify_connection_error("pair: permission denied: peer_revoked: access was revoked"),
            ConnectionState::AccessRevoked
        );
        assert_eq!(
            classify_connection_error("tcp: permission_denied: device policy"),
            ConnectionState::AuthorizationDenied
        );
        assert_eq!(
            classify_connection_error(
                "pair: pairing disabled by device policy: non-regular policy file"
            ),
            ConnectionState::AuthorizationDenied
        );
        assert_eq!(
            classify_connection_error("unix: Connection refused (os error 111)"),
            ConnectionState::Unreachable
        );
    }

    #[test]
    fn inactive_saved_hosts_are_reported_without_dialing() {
        let mut registry = HostRegistry::default();
        registry.upsert(baro_core::hosts::HostEntry {
            label: HostId::new("lab").expect("label"),
            // Unroutable TEST-NET address: a dial attempt would hang until the RPC timeout.
            endpoints: vec![Endpoint::parse("tcp://192.0.2.1:47621").expect("endpoint")],
            icon: None,
        });
        registry.mark_inactive("lab");
        let started = Instant::now();
        let report = diagnose(
            &DiagnoseRequest {
                target: DiagnosticsTarget::Host(String::from("lab")),
                max_log_entries: 8,
                dial_inactive: false,
                cached_snapshot: None,
            },
            &registry,
        )
        .expect("report");
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert_eq!(report.client.connection, ConnectionState::InactiveHost);
        assert_eq!(report.client.transport, Some(TransportKind::Tcp));
        assert!(report.daemon.is_none());
        report.validate().expect("valid");
        let unknown = diagnose(
            &DiagnoseRequest {
                target: DiagnosticsTarget::Host(String::from("nope")),
                max_log_entries: 8,
                dial_inactive: false,
                cached_snapshot: None,
            },
            &registry,
        );
        assert!(unknown.is_err());
    }
}
