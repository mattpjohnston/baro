//! Versioned `baro.diagnostics.v1` daemon and missing-metric diagnostics shared by the CLI,
//! TUI and GUI.
//!
//! Diagnostics are strictly read-only: building, fetching, validating or rendering a report
//! never changes settings or grants and never restarts a service. Every free-text field passes
//! through [`redact_diagnostic_text`] before it is stored, and [`DiagnosticsReport::validate`]
//! rejects any report that still carries credentials, command-line flags, paths, endpoint URIs
//! or private identifiers.

use std::collections::BTreeSet;
use std::fmt;
use std::marker::PhantomData;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::report_redact::{contains_private_or_cmdline_token, is_safe_host_alias};
use crate::types::SystemSnapshot;

/// Stable schema identifier carried by every exported diagnostics report.
pub const DIAGNOSTICS_SCHEMA_ID: &str = "baro.diagnostics.v1";
/// Default number of recent daemon log entries requested by clients.
pub const DEFAULT_DIAGNOSTIC_LOG_ENTRIES: u16 = 32;
/// Hard ceiling on daemon log entries carried by one payload or report.
pub const MAX_DIAGNOSTIC_LOG_ENTRIES: u16 = 64;
/// Maximum characters in any redacted free-text diagnostics field.
pub const MAX_DIAGNOSTIC_TEXT_CHARS: usize = 160;
/// Maximum UTF-8 bytes accepted for any single wire string inside a diagnostics payload.
const MAX_WIRE_STRING_BYTES: usize = MAX_DIAGNOSTIC_TEXT_CHARS * 4;
/// Maximum metric rows accepted in one diagnostics payload.
const MAX_WIRE_METRICS: usize = MetricId::ALL.len();
/// Maximum log entries accepted in one wire diagnostics payload.
const MAX_WIRE_LOGS: usize = MAX_DIAGNOSTIC_LOG_ENTRIES as usize;
/// Placeholder substituted for redacted words.
pub const REDACTED_WORD: &str = "[redacted]";

const MAX_LABEL_CHARS: usize = 48;
const MAX_VERSION_CHARS: usize = 32;
const MAX_RECOVERY_ITEMS: usize = 16;
const STALE_AFTER_TICKS: u64 = 3;
const MIN_STALE_AFTER_MS: u64 = 5_000;
const RECENT_COLLECTOR_ERROR_MS: u64 = 5 * 60 * 1_000;
const REDACTED_DETAILS: &str = "Details redacted";
const REDACTED_LABEL: &str = "redacted-host";

/// Current wall-clock time in Unix milliseconds (`0` if the clock predates the epoch).
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn deserialize_bounded_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedStrVisitor;

    impl Visitor<'_> for BoundedStrVisitor {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a string of at most {MAX_WIRE_STRING_BYTES} bytes")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            if v.len() > MAX_WIRE_STRING_BYTES {
                return Err(E::custom("diagnostic wire string exceeds byte limit"));
            }
            Ok(v.to_owned())
        }
    }

    deserializer.deserialize_str(BoundedStrVisitor)
}

fn deserialize_bounded_vec<'de, D, T, const MAX: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct BoundedVecVisitor<T, const MAX: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for BoundedVecVisitor<T, MAX> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a sequence of at most {MAX} items")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            if seq.size_hint().is_some_and(|hint| hint > MAX) {
                return Err(de::Error::custom("diagnostic wire sequence exceeds limit"));
            }
            let cap = seq.size_hint().unwrap_or(0).min(MAX);
            let mut out = Vec::with_capacity(cap);
            while let Some(item) = seq.next_element()? {
                if out.len() >= MAX {
                    return Err(de::Error::custom("diagnostic wire sequence exceeds limit"));
                }
                out.push(item);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(BoundedVecVisitor::<T, MAX>(PhantomData))
}

fn deserialize_bounded_metrics<'de, D>(deserializer: D) -> Result<Vec<MetricDiagnosis>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, MetricDiagnosis, MAX_WIRE_METRICS>(deserializer)
}

fn deserialize_bounded_logs<'de, D>(deserializer: D) -> Result<Vec<DiagnosticLogEntry>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, DiagnosticLogEntry, MAX_WIRE_LOGS>(deserializer)
}

/// Who observed a diagnostics fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactSource {
    /// Observed by this client (connection attempts, cached samples, legacy fallbacks).
    ClientLocal,
    /// Reported by the responding `barod` daemon.
    DaemonReported,
}

impl FactSource {
    /// Sentence-case label shared by every interface.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ClientLocal => "Observed by this client",
            Self::DaemonReported => "Reported by the daemon",
        }
    }
}

/// Metric or sensor family diagnosed by `baro diagnose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MetricId {
    #[serde(rename = "cpu.total")]
    CpuUsage,
    #[serde(rename = "cpu.psi")]
    CpuPressure,
    #[serde(rename = "cpu.irq_psi")]
    IrqPressure,
    #[serde(rename = "cpu.temp_c")]
    CpuTemperature,
    #[serde(rename = "cpu.power_w")]
    CpuPower,
    #[serde(rename = "memory.psi")]
    MemoryPressure,
    #[serde(rename = "storage.psi")]
    StoragePressure,
    #[serde(rename = "gpu")]
    Gpu,
    #[serde(rename = "gpu.power_w")]
    GpuPower,
    #[serde(rename = "gpu.temp_c")]
    GpuTemperature,
    #[serde(rename = "frame_pacing")]
    FramePacing,
}

impl MetricId {
    /// Every diagnosed metric in display order.
    pub const ALL: [Self; 11] = [
        Self::CpuUsage,
        Self::CpuPressure,
        Self::IrqPressure,
        Self::CpuTemperature,
        Self::CpuPower,
        Self::MemoryPressure,
        Self::StoragePressure,
        Self::Gpu,
        Self::GpuPower,
        Self::GpuTemperature,
        Self::FramePacing,
    ];

    /// Canonical dotted key (matches incident report sensor names).
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::CpuUsage => "cpu.total",
            Self::CpuPressure => "cpu.psi",
            Self::IrqPressure => "cpu.irq_psi",
            Self::CpuTemperature => "cpu.temp_c",
            Self::CpuPower => "cpu.power_w",
            Self::MemoryPressure => "memory.psi",
            Self::StoragePressure => "storage.psi",
            Self::Gpu => "gpu",
            Self::GpuPower => "gpu.power_w",
            Self::GpuTemperature => "gpu.temp_c",
            Self::FramePacing => "frame_pacing",
        }
    }

    /// Sentence-case label shared by every interface.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CpuUsage => "CPU usage",
            Self::CpuPressure => "CPU pressure",
            Self::IrqPressure => "IRQ pressure",
            Self::CpuTemperature => "CPU temperature",
            Self::CpuPower => "CPU power",
            Self::MemoryPressure => "Memory pressure",
            Self::StoragePressure => "Storage pressure",
            Self::Gpu => "GPU",
            Self::GpuPower => "GPU power",
            Self::GpuTemperature => "GPU temperature",
            Self::FramePacing => "Frame pacing",
        }
    }

    /// Parses a canonical key (`cpu.power_w`) or a case-insensitive label (`CPU power`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        Self::ALL
            .into_iter()
            .find(|m| m.key() == trimmed || m.label().eq_ignore_ascii_case(trimmed))
    }
}

/// Explicit availability classification for one metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricDiagnosticStatus {
    /// Fresh readings are arriving.
    Available,
    /// The daemon could not be reached, so no reading is available.
    UnreachableDaemon,
    /// Only an old cached reading is available.
    StaleCachedData,
    /// The host has no such sensor or the OS does not expose it.
    UnsupportedSensor,
    /// The sensor exists but the daemon lacks permission to read it.
    InsufficientPermissions,
    /// An opt-in telemetry provider is turned off.
    DisabledProvider,
}

impl MetricDiagnosticStatus {
    /// Sentence-case label shared by every interface.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Available => "Available",
            Self::UnreachableDaemon => "Daemon unreachable",
            Self::StaleCachedData => "Stale cached data",
            Self::UnsupportedSensor => "Unsupported sensor",
            Self::InsufficientPermissions => "Insufficient permissions",
            Self::DisabledProvider => "Provider disabled",
        }
    }

    /// Whether this status means a reading the user expects is missing (drives exit code `3`).
    ///
    /// Unsupported sensors and disabled opt-in providers are expected states and stay quiet.
    #[must_use]
    pub const fn is_missing(self) -> bool {
        matches!(
            self,
            Self::UnreachableDaemon | Self::StaleCachedData | Self::InsufficientPermissions
        )
    }

    /// Semantic tone used by every interface.
    #[must_use]
    pub const fn tone(self) -> DiagnosticTone {
        match self {
            Self::Available => DiagnosticTone::Normal,
            Self::UnsupportedSensor | Self::DisabledProvider => DiagnosticTone::Muted,
            Self::StaleCachedData | Self::InsufficientPermissions => DiagnosticTone::Warning,
            Self::UnreachableDaemon => DiagnosticTone::Error,
        }
    }
}

/// Semantic tone for rows; healthy facts stay quiet and only problems use warning colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticTone {
    Normal,
    Muted,
    Warning,
    Error,
}

/// One metric's availability with provenance and a redacted explanation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricDiagnosis {
    pub metric: MetricId,
    pub status: MetricDiagnosticStatus,
    pub source: FactSource,
    pub observed_at_ms: u64,
    #[serde(deserialize_with = "deserialize_bounded_string")]
    pub detail: String,
}

impl MetricDiagnosis {
    /// Builds a diagnosis, redacting `detail`.
    #[must_use]
    pub fn new(
        metric: MetricId,
        status: MetricDiagnosticStatus,
        source: FactSource,
        observed_at_ms: u64,
        detail: &str,
    ) -> Self {
        Self {
            metric,
            status,
            source,
            observed_at_ms,
            detail: redact_diagnostic_text(detail),
        }
    }
}

/// Severity of a recent daemon log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Info,
    Warning,
    Error,
}

impl LogLevel {
    /// Sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Error => "Error",
        }
    }
}

/// Subsystem that produced a log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogCategory {
    Daemon,
    Collector,
    /// Access decisions; withheld from remote read-only peers.
    Access,
    Protocol,
}

impl LogCategory {
    /// Sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Daemon => "Daemon",
            Self::Collector => "Collector",
            Self::Access => "Access",
            Self::Protocol => "Protocol",
        }
    }
}

/// One bounded, redacted Baro log entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticLogEntry {
    pub timestamp_ms: u64,
    pub level: LogLevel,
    pub category: LogCategory,
    #[serde(deserialize_with = "deserialize_bounded_string")]
    pub message: String,
}

impl DiagnosticLogEntry {
    /// Builds an entry, redacting `message`.
    #[must_use]
    pub fn new(timestamp_ms: u64, level: LogLevel, category: LogCategory, message: &str) -> Self {
        Self {
            timestamp_ms,
            level,
            category,
            message: redact_diagnostic_text(message),
        }
    }

    /// Case-insensitive match against level, category and message (TUI `/` and GUI filter).
    #[must_use]
    pub fn matches_filter(&self, query: &str) -> bool {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return true;
        }
        self.message.to_lowercase().contains(&needle)
            || self.level.label().to_lowercase().contains(&needle)
            || self.category.label().to_lowercase().contains(&needle)
    }
}

/// Access level the daemon applied when answering a diagnostics request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticsAccess {
    /// Local OS-protected socket: full detail.
    Local,
    /// Remote monitoring (read-only) peer: access log entries withheld.
    MonitoringReadOnly,
    /// Remote configuration peer.
    RemoteConfig,
}

impl DiagnosticsAccess {
    /// Sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::MonitoringReadOnly => "Monitoring (read-only)",
            Self::RemoteConfig => "Remote config",
        }
    }
}

/// Daemon service health reported by `barod`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonHealthSummary {
    pub observed_at_ms: u64,
    pub source: FactSource,
    #[serde(deserialize_with = "deserialize_bounded_string")]
    pub host_label: String,
    #[serde(deserialize_with = "deserialize_bounded_string")]
    pub daemon_version: String,
    pub protocol_version: u32,
    pub instance_id: u64,
    pub uptime_secs: u64,
    pub persistent_daemon: bool,
    pub tick_ms: u64,
    pub history_len: u32,
    pub history_capacity: u32,
    pub last_sample_ms: Option<u64>,
    pub collector_error_count: u64,
    pub last_collector_error_ms: Option<u64>,
    pub access: DiagnosticsAccess,
}

impl DaemonHealthSummary {
    /// Whether the daemon's newest sample is older than the staleness threshold.
    #[must_use]
    pub fn sample_is_stale(&self) -> bool {
        sample_is_stale(self.last_sample_ms, self.observed_at_ms, self.tick_ms)
    }

    /// Whether a collector error happened within the last five minutes of `observed_at_ms`.
    #[must_use]
    pub fn has_recent_collector_errors(&self) -> bool {
        self.collector_error_count > 0
            && self.last_collector_error_ms.is_some_and(|at| {
                self.observed_at_ms.saturating_sub(at) <= RECENT_COLLECTOR_ERROR_MS
            })
    }
}

/// Wire payload returned by `barod` for [`crate::protocol::ClientRequest::RequestDiagnostics`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonDiagnosticsPayload {
    pub health: DaemonHealthSummary,
    #[serde(deserialize_with = "deserialize_bounded_metrics")]
    pub metrics: Vec<MetricDiagnosis>,
    #[serde(deserialize_with = "deserialize_bounded_logs")]
    pub logs: Vec<DiagnosticLogEntry>,
    pub logs_omitted: u64,
}

impl DaemonDiagnosticsPayload {
    /// Re-applies client-side redaction and bounds so an untrusted or older daemon can never
    /// push unredacted text or unbounded lists into a report.
    #[must_use]
    pub fn sanitized(mut self, max_log_entries: u16) -> Self {
        let limit = usize::from(max_log_entries.min(MAX_DIAGNOSTIC_LOG_ENTRIES));
        self.health.source = FactSource::DaemonReported;
        self.health.host_label = safe_target_label(&self.health.host_label);
        if !is_safe_version(&self.health.daemon_version) {
            self.health.daemon_version = String::from("unknown");
        }
        for metric in &mut self.metrics {
            metric.source = FactSource::DaemonReported;
            metric.detail = redact_diagnostic_text(&metric.detail);
        }
        self.metrics = normalize_metrics(self.metrics);
        let total = self.logs.len();
        if total > limit {
            let drop = total - limit;
            let _ = self.logs.drain(..drop);
            self.logs_omitted = self.logs_omitted.saturating_add(drop as u64);
        }
        for entry in &mut self.logs {
            entry.message = redact_diagnostic_text(&entry.message);
        }
        self
    }
}

/// Whether diagnostics target this machine or a remote host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Local,
    Remote,
}

/// Transport family used to reach the daemon (never the endpoint address itself).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Unix,
    Tcp,
    Pair,
    Ssh,
    Demo,
}

impl TransportKind {
    /// Maps a transport label (`unix`, `tcp`, `pair-relay`, `ssh`) to its family.
    #[must_use]
    pub fn from_label(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.starts_with("unix") || lower.starts_with("pipe") {
            Some(Self::Unix)
        } else if lower.starts_with("tcp") {
            Some(Self::Tcp)
        } else if lower.starts_with("pair") {
            Some(Self::Pair)
        } else if lower.starts_with("ssh") {
            Some(Self::Ssh)
        } else if lower.starts_with("demo") {
            Some(Self::Demo)
        } else {
            None
        }
    }

    /// Short lowercase label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unix => "unix",
            Self::Tcp => "tcp",
            Self::Pair => "pair",
            Self::Ssh => "ssh",
            Self::Demo => "demo",
        }
    }
}

/// Connection outcome observed by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Connected,
    Unreachable,
    AuthorizationDenied,
    AccessRevoked,
    /// Imported-inactive saved host that was intentionally not dialed.
    InactiveHost,
}

impl ConnectionState {
    /// Sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connected => "Connected",
            Self::Unreachable => "Unreachable",
            Self::AuthorizationDenied => "Access denied",
            Self::AccessRevoked => "Access revoked",
            Self::InactiveHost => "Inactive host, not contacted",
        }
    }
}

/// Whether the daemon answered the diagnostics request natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonCapability {
    /// Daemon returned a full `baro.diagnostics.v1` payload.
    Full,
    /// Daemon predates diagnostics; report uses client-observed facts only.
    LegacyUnsupported,
    /// Daemon was not queried (unreachable, denied or inactive).
    NotQueried,
}

/// Facts observed by this client, with explicit provenance and time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientObservedFacts {
    pub observed_at_ms: u64,
    pub source: FactSource,
    pub target_label: String,
    pub target_kind: TargetKind,
    pub transport: Option<TransportKind>,
    pub connection: ConnectionState,
    pub daemon_capability: DaemonCapability,
    pub rtt_ms: Option<u32>,
    pub last_sample_ms: Option<u64>,
    pub error: Option<String>,
}

impl ClientObservedFacts {
    /// Builds client facts, redacting the label and error text.
    #[must_use]
    pub fn new(
        observed_at_ms: u64,
        target_label: &str,
        target_kind: TargetKind,
        connection: ConnectionState,
    ) -> Self {
        Self {
            observed_at_ms,
            source: FactSource::ClientLocal,
            target_label: safe_target_label(target_label),
            target_kind,
            transport: None,
            connection,
            daemon_capability: DaemonCapability::NotQueried,
            rtt_ms: None,
            last_sample_ms: None,
            error: None,
        }
    }

    /// Sets the transport family.
    #[must_use]
    pub const fn with_transport(mut self, transport: Option<TransportKind>) -> Self {
        self.transport = transport;
        self
    }

    /// Records a redacted error explanation.
    #[must_use]
    pub fn with_error(mut self, raw: &str) -> Self {
        self.error = Some(redact_diagnostic_text(raw));
        self
    }

    /// Sets the newest sample timestamp the client has seen.
    #[must_use]
    pub const fn with_last_sample(mut self, last_sample_ms: Option<u64>) -> Self {
        self.last_sample_ms = last_sample_ms;
        self
    }

    /// Age of the newest client-seen sample relative to `observed_at_ms`.
    #[must_use]
    pub fn last_sample_age_ms(&self) -> Option<u64> {
        self.last_sample_ms
            .map(|ts| self.observed_at_ms.saturating_sub(ts))
    }
}

/// Canonical recovery guidance codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryCode {
    StartLocalDaemon,
    CheckRemoteConnection,
    RequestAccess,
    PairAgain,
    EnableInactiveHost,
    UpgradeDaemon,
    CollectorStalled,
    ReviewCollectorErrors,
    GrantSensorAccess,
    EnableProvider,
}

impl RecoveryCode {
    const fn text(self) -> (&'static str, &'static str, Option<&'static str>) {
        match self {
            Self::StartLocalDaemon => (
                "Start the Baro daemon",
                "The local daemon is not answering. Start it on this machine, then diagnose again.",
                Some("baro server start"),
            ),
            Self::CheckRemoteConnection => (
                "Check the remote connection",
                "The host did not answer. Confirm it is online and its daemon is running, then diagnose again.",
                Some("baro hosts check"),
            ),
            Self::RequestAccess => (
                "Ask the host owner for access",
                "The host refused this request. Ask its owner to grant monitoring access or allow it in device policy.",
                Some("baro pair status"),
            ),
            Self::PairAgain => (
                "Pair this device again",
                "The host owner revoked access for this device. Pair again if you still need to monitor it.",
                Some("baro pair status"),
            ),
            Self::EnableInactiveHost => (
                "Enable the restored host",
                "This saved host was restored inactive and was not contacted. Enable it to connect.",
                Some("baro hosts enable"),
            ),
            Self::UpgradeDaemon => (
                "Update the host daemon",
                "The host daemon predates diagnostics. Update Baro on that host to see collector errors and logs.",
                None,
            ),
            Self::CollectorStalled => (
                "Check the collector",
                "The daemon is running but its newest sample is old. Review recent errors before restarting it yourself.",
                None,
            ),
            Self::ReviewCollectorErrors => (
                "Review collector errors",
                "The collector reported recent read failures. Check the recent log entries for the affected source.",
                None,
            ),
            Self::GrantSensorAccess => (
                "Grant sensor read access",
                "Some sensors exist but the daemon cannot read them. Run the daemon with access to those counters.",
                None,
            ),
            Self::EnableProvider => (
                "Enable the optional provider",
                "An opt-in telemetry provider is turned off. Enable it on the host if you need these readings.",
                None,
            ),
        }
    }
}

/// Structured, interface-neutral recovery guidance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryGuidance {
    pub code: RecoveryCode,
    pub metrics: Vec<MetricId>,
    pub summary: String,
    pub detail: String,
    /// Equivalent noninteractive command, shown by the CLI only.
    pub cli_hint: Option<String>,
}

impl RecoveryGuidance {
    /// Builds canonical guidance for `code` affecting `metrics`.
    #[must_use]
    pub fn new(code: RecoveryCode, metrics: &[MetricId]) -> Self {
        let (summary, detail, cli_hint) = code.text();
        let mut sorted: Vec<MetricId> = metrics.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        Self {
            code,
            metrics: sorted,
            summary: String::from(summary),
            detail: String::from(detail),
            cli_hint: cli_hint.map(String::from),
        }
    }
}

/// Overall diagnostics verdict and exit-code mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticsVerdict {
    /// Daemon answered fully, samples are fresh and no expected metric is missing (exit `0`).
    Healthy,
    /// Stale, missing, partial (legacy or inactive) or recent collector errors (exit `3`).
    Degraded,
    /// Daemon could not be reached (exit `1`).
    Unreachable,
    /// Access was denied or revoked (exit `1`).
    Denied,
}

impl DiagnosticsVerdict {
    /// Documented `baro diagnose` exit code.
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Degraded => 3,
            Self::Unreachable | Self::Denied => 1,
        }
    }

    /// Sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::Degraded => "Degraded",
            Self::Unreachable => "Unreachable",
            Self::Denied => "Access denied",
        }
    }

    /// Semantic tone.
    #[must_use]
    pub const fn tone(self) -> DiagnosticTone {
        match self {
            Self::Healthy => DiagnosticTone::Normal,
            Self::Degraded => DiagnosticTone::Warning,
            Self::Unreachable | Self::Denied => DiagnosticTone::Error,
        }
    }
}

/// Inputs gathered by a local or remote diagnostics collector.
#[derive(Debug, Clone)]
pub struct DiagnosticsInput<'a> {
    pub generated_at_ms: u64,
    pub client: ClientObservedFacts,
    pub daemon: Option<DaemonDiagnosticsPayload>,
    /// Newest snapshot this client already holds (live cache or legacy fetch).
    pub cached_snapshot: Option<&'a SystemSnapshot>,
    /// Caller's requested maximum number of log entries (clamped to `MAX_DIAGNOSTIC_LOG_ENTRIES`).
    pub max_log_entries: u16,
    /// Optional client-observed capability note (for example read-only deferral when a helper is idle).
    pub capability_note: Option<String>,
}

/// Complete read-only `baro.diagnostics.v1` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsReport {
    pub schema: String,
    pub generated_at_ms: u64,
    pub verdict: DiagnosticsVerdict,
    /// Always `true`: diagnostics never change settings or grants or restart a service.
    pub read_only: bool,
    pub client: ClientObservedFacts,
    pub daemon: Option<DaemonHealthSummary>,
    pub metrics: Vec<MetricDiagnosis>,
    pub logs: Vec<DiagnosticLogEntry>,
    pub logs_omitted: u64,
    pub capability_note: Option<String>,
    pub recovery: Vec<RecoveryGuidance>,
}

/// Invariant violation found by [`DiagnosticsReport::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsError {
    Schema,
    NotReadOnly,
    Provenance(&'static str),
    Bounds(&'static str),
    Unredacted(&'static str),
    DuplicateMetric(MetricId),
    NonCanonicalRecovery(RecoveryCode),
    Inconsistent(&'static str),
}

impl fmt::Display for DiagnosticsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Schema => write!(f, "diagnostics schema must be {DIAGNOSTICS_SCHEMA_ID}"),
            Self::NotReadOnly => f.write_str("diagnostics reports must be read-only"),
            Self::Provenance(field) => write!(f, "diagnostics field `{field}` has wrong source"),
            Self::Bounds(field) => write!(f, "diagnostics field `{field}` exceeds its bound"),
            Self::Unredacted(field) => {
                write!(f, "diagnostics field `{field}` contains unredacted data")
            }
            Self::DuplicateMetric(metric) => {
                write!(f, "diagnostics metric `{}` appears twice", metric.key())
            }
            Self::NonCanonicalRecovery(code) => {
                write!(f, "diagnostics recovery `{code:?}` is not canonical")
            }
            Self::Inconsistent(what) => write!(f, "diagnostics report is inconsistent: {what}"),
        }
    }
}

impl std::error::Error for DiagnosticsError {}

/// One labelled fact row shared by CLI text, TUI and GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticRow {
    pub label: &'static str,
    pub value: String,
    pub tone: DiagnosticTone,
}

impl DiagnosticRow {
    fn new(label: &'static str, value: impl Into<String>, tone: DiagnosticTone) -> Self {
        Self {
            label,
            value: value.into(),
            tone,
        }
    }
}

impl DiagnosticsReport {
    /// Builds a validated-shape report from collected inputs.
    #[must_use]
    pub fn build(input: DiagnosticsInput<'_>) -> Self {
        let DiagnosticsInput {
            generated_at_ms,
            mut client,
            daemon,
            cached_snapshot,
            max_log_entries,
            capability_note,
        } = input;
        client.source = FactSource::ClientLocal;
        if client.last_sample_ms.is_none() {
            client.last_sample_ms = cached_snapshot.map(|s| s.timestamp_ms);
        }
        let mut report = match client.connection {
            ConnectionState::AuthorizationDenied | ConnectionState::AccessRevoked => {
                Self::denied(generated_at_ms, client)
            }
            ConnectionState::Unreachable | ConnectionState::InactiveHost => {
                Self::offline(generated_at_ms, client, cached_snapshot)
            }
            ConnectionState::Connected => match daemon {
                Some(payload) => Self::connected(generated_at_ms, client, payload, max_log_entries),
                None => Self::legacy(generated_at_ms, client, cached_snapshot),
            },
        };
        if report.capability_note.is_none()
            && let Some(note) = capability_note
        {
            report.capability_note = Some(redact_diagnostic_text(&note));
        }
        report
    }

    fn empty(generated_at_ms: u64, client: ClientObservedFacts) -> Self {
        Self {
            schema: String::from(DIAGNOSTICS_SCHEMA_ID),
            generated_at_ms,
            verdict: DiagnosticsVerdict::Healthy,
            read_only: true,
            client,
            daemon: None,
            metrics: Vec::new(),
            logs: Vec::new(),
            logs_omitted: 0,
            capability_note: None,
            recovery: Vec::new(),
        }
    }

    fn denied(generated_at_ms: u64, mut client: ClientObservedFacts) -> Self {
        client.daemon_capability = DaemonCapability::NotQueried;
        let code = if client.connection == ConnectionState::AccessRevoked {
            RecoveryCode::PairAgain
        } else {
            RecoveryCode::RequestAccess
        };
        let mut report = Self::empty(generated_at_ms, client);
        report.verdict = DiagnosticsVerdict::Denied;
        report.recovery = vec![RecoveryGuidance::new(code, &[])];
        report
    }

    fn offline(
        generated_at_ms: u64,
        mut client: ClientObservedFacts,
        cached: Option<&SystemSnapshot>,
    ) -> Self {
        client.daemon_capability = DaemonCapability::NotQueried;
        let inactive = client.connection == ConnectionState::InactiveHost;
        let metrics = cached.map_or_else(
            || {
                let detail = if inactive {
                    "Host is inactive and was not contacted"
                } else {
                    "No reading because the daemon did not answer"
                };
                MetricId::ALL
                    .into_iter()
                    .map(|metric| {
                        MetricDiagnosis::new(
                            metric,
                            MetricDiagnosticStatus::UnreachableDaemon,
                            FactSource::ClientLocal,
                            client.observed_at_ms,
                            detail,
                        )
                    })
                    .collect()
            },
            |snap| {
                classify_snapshot_metrics(snap, snap.timestamp_ms, FactSource::ClientLocal)
                    .into_iter()
                    .map(|mut m| {
                        if m.status == MetricDiagnosticStatus::Available {
                            m.status = MetricDiagnosticStatus::StaleCachedData;
                            m.detail =
                                String::from("Showing the last reading cached by this client");
                        }
                        m
                    })
                    .collect()
            },
        );
        let code = if inactive {
            RecoveryCode::EnableInactiveHost
        } else if client.target_kind == TargetKind::Local {
            RecoveryCode::StartLocalDaemon
        } else {
            RecoveryCode::CheckRemoteConnection
        };
        let mut report = Self::empty(generated_at_ms, client);
        report.verdict = if inactive {
            DiagnosticsVerdict::Degraded
        } else {
            DiagnosticsVerdict::Unreachable
        };
        report.metrics = normalize_metrics(metrics);
        report.recovery = vec![RecoveryGuidance::new(code, &[])];
        report
    }

    fn legacy(
        generated_at_ms: u64,
        mut client: ClientObservedFacts,
        cached: Option<&SystemSnapshot>,
    ) -> Self {
        client.daemon_capability = DaemonCapability::LegacyUnsupported;
        let observed = client.observed_at_ms;
        let metrics = cached.map_or_else(Vec::new, |snap| {
            let mut metrics =
                classify_snapshot_metrics(snap, snap.timestamp_ms, FactSource::ClientLocal);
            if sample_is_stale(Some(snap.timestamp_ms), observed, 0) {
                mark_available_stale(&mut metrics, "Newest sample from this daemon is old");
            }
            metrics
        });
        let mut report = Self::empty(generated_at_ms, client);
        report.metrics = normalize_metrics(metrics);
        report.capability_note = Some(String::from(
            "This daemon predates diagnostics, so only facts observed by this client are shown",
        ));
        report.recovery = recovery_for_metrics(&report.metrics);
        report
            .recovery
            .insert(0, RecoveryGuidance::new(RecoveryCode::UpgradeDaemon, &[]));
        report.verdict = DiagnosticsVerdict::Degraded;
        report
    }

    fn connected(
        generated_at_ms: u64,
        mut client: ClientObservedFacts,
        payload: DaemonDiagnosticsPayload,
        max_log_entries: u16,
    ) -> Self {
        client.daemon_capability = DaemonCapability::Full;
        let bound = max_log_entries.clamp(1, MAX_DIAGNOSTIC_LOG_ENTRIES);
        let payload = payload.sanitized(bound);
        let health = payload.health;
        let mut metrics = payload.metrics;
        let stale = health.sample_is_stale();
        if stale {
            mark_available_stale(
                &mut metrics,
                "Daemon is running but its newest sample is old",
            );
        }
        let incomplete_metrics = metrics.len() < MetricId::ALL.len()
            || !metrics.iter().any(|m| m.metric == MetricId::CpuUsage);
        let mut recovery = Vec::new();
        if stale {
            recovery.push(RecoveryGuidance::new(RecoveryCode::CollectorStalled, &[]));
        }
        let recent_errors = health.has_recent_collector_errors();
        if recent_errors {
            recovery.push(RecoveryGuidance::new(
                RecoveryCode::ReviewCollectorErrors,
                &[],
            ));
        }
        recovery.extend(recovery_for_metrics(&metrics));
        let degraded = stale
            || recent_errors
            || incomplete_metrics
            || metrics.iter().any(|m| m.status.is_missing());
        let mut report = Self::empty(generated_at_ms, client);
        report.verdict = if degraded {
            DiagnosticsVerdict::Degraded
        } else {
            DiagnosticsVerdict::Healthy
        };
        report.daemon = Some(health);
        report.metrics = metrics;
        report.logs = payload.logs;
        report.logs_omitted = payload.logs_omitted;
        if incomplete_metrics {
            report.capability_note = Some(String::from(
                "The daemon returned an incomplete metric list",
            ));
        }
        report.recovery = recovery;
        report
    }

    /// Documented `baro diagnose` exit code for this report.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.verdict.exit_code()
    }

    /// Metrics whose readings the user would expect but are missing or stale.
    pub fn missing_metrics(&self) -> impl Iterator<Item = &MetricDiagnosis> {
        self.metrics.iter().filter(|m| m.status.is_missing())
    }

    /// Diagnosis for one metric, if present.
    #[must_use]
    pub fn metric(&self, metric: MetricId) -> Option<&MetricDiagnosis> {
        self.metrics.iter().find(|m| m.metric == metric)
    }

    /// Log entries matching a case-insensitive filter (empty matches all).
    pub fn logs_matching<'a>(
        &'a self,
        query: &'a str,
    ) -> impl Iterator<Item = &'a DiagnosticLogEntry> + 'a {
        self.logs.iter().filter(move |e| e.matches_filter(query))
    }

    /// Relative age of a log entry on the daemon's own clock (`12s ago`).
    #[must_use]
    pub fn log_age_label(&self, entry: &DiagnosticLogEntry) -> String {
        let reference = self
            .daemon
            .as_ref()
            .map_or(self.generated_at_ms, |d| d.observed_at_ms);
        format!(
            "{} ago",
            format_duration_ms(reference.saturating_sub(entry.timestamp_ms))
        )
    }

    /// Human-readable source and observation timestamp for the metrics section.
    #[must_use]
    pub fn metrics_provenance_label(&self) -> Option<String> {
        let first = self.metrics.first()?;
        let source = if self.metrics.iter().all(|m| m.source == first.source) {
            first.source.label()
        } else {
            "Mixed sources"
        };
        let newest = self
            .metrics
            .iter()
            .map(|m| m.observed_at_ms)
            .max()
            .unwrap_or(self.generated_at_ms);
        Some(format!("{source}, {}", format_utc_timestamp_ms(newest)))
    }

    /// Service health fact rows shared by every interface.
    #[must_use]
    pub fn health_rows(&self) -> Vec<DiagnosticRow> {
        let mut rows = Vec::with_capacity(12);
        let transport = self.client.transport.map_or("", |t| t.label());
        let kind = match self.client.target_kind {
            TargetKind::Local => "local",
            TargetKind::Remote => "remote",
        };
        let target = if transport.is_empty() {
            format!("{} ({kind})", self.client.target_label)
        } else {
            format!("{} ({kind}, {transport})", self.client.target_label)
        };
        rows.push(DiagnosticRow::new("Target", target, DiagnosticTone::Normal));
        rows.push(DiagnosticRow::new(
            "Status",
            self.verdict.label(),
            self.verdict.tone(),
        ));
        let conn_tone = match self.client.connection {
            ConnectionState::Connected => DiagnosticTone::Normal,
            ConnectionState::InactiveHost => DiagnosticTone::Muted,
            _ => DiagnosticTone::Error,
        };
        let mut conn = String::from(self.client.connection.label());
        if let Some(rtt) = self.client.rtt_ms {
            use std::fmt::Write as _;
            let _ = write!(conn, ", {rtt} ms");
        }
        rows.push(DiagnosticRow::new("Connection", conn, conn_tone));
        if let Some(err) = &self.client.error {
            rows.push(DiagnosticRow::new(
                "Error",
                err.clone(),
                DiagnosticTone::Error,
            ));
        }
        if let Some(d) = &self.daemon {
            self.push_daemon_rows(&mut rows, d);
        } else {
            self.push_client_only_rows(&mut rows);
        }
        rows
    }

    fn push_client_only_rows(&self, rows: &mut Vec<DiagnosticRow>) {
        let (service, service_tone) = match (self.client.connection, self.client.daemon_capability)
        {
            (ConnectionState::AuthorizationDenied, _) => ("Access refused", DiagnosticTone::Error),
            (ConnectionState::AccessRevoked, _) => ("Access revoked", DiagnosticTone::Error),
            (ConnectionState::InactiveHost, _) => {
                ("Not contacted (inactive host)", DiagnosticTone::Muted)
            }
            (_, DaemonCapability::LegacyUnsupported) => {
                ("Running, diagnostics unsupported", DiagnosticTone::Muted)
            }
            _ => ("Not reachable", DiagnosticTone::Error),
        };
        rows.push(DiagnosticRow::new("Service", service, service_tone));
        rows.push(DiagnosticRow::new(
            "Observed",
            format!(
                "{} ({})",
                format_utc_timestamp_ms(self.client.observed_at_ms),
                self.client.source.label().to_lowercase()
            ),
            DiagnosticTone::Muted,
        ));
        let last = match (self.client.last_sample_ms, self.client.last_sample_age_ms()) {
            (Some(ts), Some(age)) => format!(
                "{} ago (cached {})",
                format_duration_ms(age),
                format_utc_timestamp_ms(ts)
            ),
            _ => String::from("No samples"),
        };
        rows.push(DiagnosticRow::new(
            "Last sample",
            last,
            DiagnosticTone::Muted,
        ));
    }

    fn push_daemon_rows(&self, rows: &mut Vec<DiagnosticRow>, d: &DaemonHealthSummary) {
        let mode = if d.persistent_daemon {
            "persistent"
        } else {
            "session only"
        };
        rows.push(DiagnosticRow::new(
            "Service",
            format!(
                "Running, {mode}, up {}",
                format_duration_secs(d.uptime_secs)
            ),
            DiagnosticTone::Normal,
        ));
        rows.push(DiagnosticRow::new(
            "Observed",
            format!(
                "{} ({})",
                format_utc_timestamp_ms(d.observed_at_ms),
                d.source.label().to_lowercase()
            ),
            DiagnosticTone::Muted,
        ));
        rows.push(DiagnosticRow::new(
            "Version",
            format!("{} (protocol {})", d.daemon_version, d.protocol_version),
            DiagnosticTone::Normal,
        ));
        let age = d
            .last_sample_ms
            .map(|ts| d.observed_at_ms.saturating_sub(ts));
        let stale_tone = if d.sample_is_stale() {
            DiagnosticTone::Warning
        } else {
            DiagnosticTone::Normal
        };
        rows.push(DiagnosticRow::new(
            "Last sample",
            format_last_sample(age),
            stale_tone,
        ));
        rows.push(DiagnosticRow::new(
            "Sampling",
            format!(
                "Every {} ms, {} of {} frames",
                d.tick_ms, d.history_len, d.history_capacity
            ),
            DiagnosticTone::Normal,
        ));
        let (errors, tone) = if d.collector_error_count == 0 {
            (String::from("None"), DiagnosticTone::Normal)
        } else {
            let ago = d.last_collector_error_ms.map_or_else(String::new, |at| {
                format!(
                    ", last {} ago",
                    format_duration_ms(d.observed_at_ms.saturating_sub(at))
                )
            });
            let tone = if d.has_recent_collector_errors() {
                DiagnosticTone::Warning
            } else {
                DiagnosticTone::Muted
            };
            (format!("{}{ago}", d.collector_error_count), tone)
        };
        rows.push(DiagnosticRow::new("Collector errors", errors, tone));
        let missing: Vec<&str> = self
            .metrics
            .iter()
            .filter(|m| m.status == MetricDiagnosticStatus::InsufficientPermissions)
            .map(|m| m.metric.label())
            .collect();
        let (perm, perm_tone) = if missing.is_empty() {
            (String::from("None"), DiagnosticTone::Normal)
        } else {
            (missing.join(", "), DiagnosticTone::Warning)
        };
        rows.push(DiagnosticRow::new("Missing permissions", perm, perm_tone));
        rows.push(DiagnosticRow::new(
            "Access",
            d.access.label(),
            DiagnosticTone::Normal,
        ));
    }

    /// Validates schema, provenance, bounds, redaction and recovery invariants.
    ///
    /// # Errors
    /// Returns the first [`DiagnosticsError`] found.
    pub fn validate(&self) -> Result<(), DiagnosticsError> {
        if self.schema != DIAGNOSTICS_SCHEMA_ID {
            return Err(DiagnosticsError::Schema);
        }
        if !self.read_only {
            return Err(DiagnosticsError::NotReadOnly);
        }
        self.validate_client()?;
        if let Some(d) = &self.daemon {
            validate_daemon(d)?;
        }
        validate_metrics(&self.metrics)?;
        self.validate_logs()?;
        if let Some(note) = &self.capability_note {
            check_text("capability_note", note)?;
        }
        if self.recovery.len() > MAX_RECOVERY_ITEMS {
            return Err(DiagnosticsError::Bounds("recovery"));
        }
        for item in &self.recovery {
            if *item != RecoveryGuidance::new(item.code, &item.metrics) {
                return Err(DiagnosticsError::NonCanonicalRecovery(item.code));
            }
        }
        self.validate_consistency()
    }

    fn validate_client(&self) -> Result<(), DiagnosticsError> {
        let c = &self.client;
        if c.source != FactSource::ClientLocal {
            return Err(DiagnosticsError::Provenance("client.source"));
        }
        check_label("client.target_label", &c.target_label)?;
        if let Some(err) = &c.error {
            check_text("client.error", err)?;
        }
        Ok(())
    }

    fn validate_logs(&self) -> Result<(), DiagnosticsError> {
        if self.logs.len() > usize::from(MAX_DIAGNOSTIC_LOG_ENTRIES) {
            return Err(DiagnosticsError::Bounds("logs"));
        }
        for entry in &self.logs {
            check_text("logs.message", &entry.message)?;
        }
        Ok(())
    }

    fn validate_consistency(&self) -> Result<(), DiagnosticsError> {
        let conn = self.client.connection;
        let denied = matches!(
            conn,
            ConnectionState::AuthorizationDenied | ConnectionState::AccessRevoked
        );
        if denied != (self.verdict == DiagnosticsVerdict::Denied) {
            return Err(DiagnosticsError::Inconsistent("denied verdict"));
        }
        if denied && (self.daemon.is_some() || !self.metrics.is_empty() || !self.logs.is_empty()) {
            return Err(DiagnosticsError::Inconsistent(
                "denied report carries host details",
            ));
        }
        if (conn == ConnectionState::Unreachable)
            != (self.verdict == DiagnosticsVerdict::Unreachable)
        {
            return Err(DiagnosticsError::Inconsistent("unreachable verdict"));
        }
        if conn != ConnectionState::Connected && (self.daemon.is_some() || !self.logs.is_empty()) {
            return Err(DiagnosticsError::Inconsistent(
                "offline report carries daemon facts",
            ));
        }
        let full = self.client.daemon_capability == DaemonCapability::Full;
        if full != self.daemon.is_some() {
            return Err(DiagnosticsError::Inconsistent("daemon capability"));
        }
        if self.verdict == DiagnosticsVerdict::Healthy {
            let Some(d) = &self.daemon else {
                return Err(DiagnosticsError::Inconsistent("healthy without daemon"));
            };
            if self.metrics.len() < MetricId::ALL.len()
                || self.metrics.iter().any(|m| m.status.is_missing())
                || d.sample_is_stale()
                || d.has_recent_collector_errors()
            {
                return Err(DiagnosticsError::Inconsistent(
                    "healthy verdict with incomplete or degraded facts",
                ));
            }
        }
        Ok(())
    }
}

fn validate_daemon(d: &DaemonHealthSummary) -> Result<(), DiagnosticsError> {
    if d.source != FactSource::DaemonReported {
        return Err(DiagnosticsError::Provenance("daemon.source"));
    }
    check_label("daemon.host_label", &d.host_label)?;
    if !is_safe_version(&d.daemon_version) {
        return Err(DiagnosticsError::Unredacted("daemon.daemon_version"));
    }
    if d.history_len > d.history_capacity {
        return Err(DiagnosticsError::Bounds("daemon.history_len"));
    }
    Ok(())
}

fn validate_metrics(metrics: &[MetricDiagnosis]) -> Result<(), DiagnosticsError> {
    let mut seen = BTreeSet::new();
    for m in metrics {
        if !seen.insert(m.metric) {
            return Err(DiagnosticsError::DuplicateMetric(m.metric));
        }
        check_text("metrics.detail", &m.detail)?;
    }
    Ok(())
}

fn check_text(field: &'static str, text: &str) -> Result<(), DiagnosticsError> {
    if text.chars().count() > MAX_DIAGNOSTIC_TEXT_CHARS {
        return Err(DiagnosticsError::Bounds(field));
    }
    if contains_private_or_cmdline_token(text) {
        return Err(DiagnosticsError::Unredacted(field));
    }
    Ok(())
}

fn check_label(field: &'static str, label: &str) -> Result<(), DiagnosticsError> {
    if label == REDACTED_LABEL || is_safe_host_alias(label, MAX_LABEL_CHARS) {
        Ok(())
    } else {
        Err(DiagnosticsError::Unredacted(field))
    }
}

fn is_safe_version(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_VERSION_CHARS
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

fn mark_available_stale(metrics: &mut [MetricDiagnosis], detail: &str) {
    for m in metrics {
        if m.status == MetricDiagnosticStatus::Available {
            m.status = MetricDiagnosticStatus::StaleCachedData;
            m.detail = redact_diagnostic_text(detail);
        }
    }
}

fn recovery_for_metrics(metrics: &[MetricDiagnosis]) -> Vec<RecoveryGuidance> {
    let affected = |status: MetricDiagnosticStatus| -> Vec<MetricId> {
        metrics
            .iter()
            .filter(|m| m.status == status)
            .map(|m| m.metric)
            .collect()
    };
    let mut out = Vec::new();
    let perms = affected(MetricDiagnosticStatus::InsufficientPermissions);
    if !perms.is_empty() {
        out.push(RecoveryGuidance::new(
            RecoveryCode::GrantSensorAccess,
            &perms,
        ));
    }
    let disabled = affected(MetricDiagnosticStatus::DisabledProvider);
    if !disabled.is_empty() {
        out.push(RecoveryGuidance::new(
            RecoveryCode::EnableProvider,
            &disabled,
        ));
    }
    out
}

/// Sorts metrics into display order and drops duplicates (first wins).
#[must_use]
pub fn normalize_metrics(mut metrics: Vec<MetricDiagnosis>) -> Vec<MetricDiagnosis> {
    metrics.sort_by_key(|m| m.metric);
    metrics.dedup_by_key(|m| m.metric);
    metrics
}

/// Whether `last_sample_ms` is older than `max(3 × tick, 5 s)` at `now_ms`.
#[must_use]
pub fn sample_is_stale(last_sample_ms: Option<u64>, now_ms: u64, tick_ms: u64) -> bool {
    let threshold = tick_ms
        .saturating_mul(STALE_AFTER_TICKS)
        .max(MIN_STALE_AFTER_MS);
    last_sample_ms.is_none_or(|ts| now_ms.saturating_sub(ts) > threshold)
}

/// Operating system family inferred from a snapshot's `os_name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsFamily {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl OsFamily {
    /// Infers the family from `HostInfo::os_name`.
    #[must_use]
    pub fn from_os_name(raw: &str) -> Self {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("windows") {
            Self::Windows
        } else if lower.contains("mac") || lower.contains("darwin") {
            Self::MacOs
        } else if lower.contains("linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }
}

/// Classifies every metric from one snapshot conservatively.
///
/// Snapshot-only classification never fabricates permission errors or disabled providers;
/// real daemon collectors override missing entries with observed backend outcomes.
#[must_use]
pub fn classify_snapshot_metrics(
    snap: &SystemSnapshot,
    observed_at_ms: u64,
    source: FactSource,
) -> Vec<MetricDiagnosis> {
    let os = OsFamily::from_os_name(&snap.host.os_name);
    let has_gpu = !snap.gpus.is_empty();
    MetricId::ALL
        .into_iter()
        .map(|metric| {
            let present = match metric {
                MetricId::CpuUsage => true,
                MetricId::CpuPressure => snap.cpu.psi.is_some(),
                MetricId::IrqPressure => snap.cpu.irq_psi.is_some(),
                MetricId::CpuTemperature => snap.cpu.temp_c.is_some(),
                MetricId::CpuPower => snap.cpu.power_w.is_some(),
                MetricId::MemoryPressure => snap.memory.psi.is_some(),
                MetricId::StoragePressure => snap.storage.psi.is_some(),
                MetricId::Gpu => has_gpu,
                MetricId::GpuPower => has_gpu && snap.gpus.iter().any(|g| g.power_w.is_some()),
                MetricId::GpuTemperature => has_gpu && snap.gpus.iter().any(|g| g.temp_c.is_some()),
                MetricId::FramePacing => snap.frame.is_some(),
            };
            let (status, detail) = if present {
                (MetricDiagnosticStatus::Available, "Readings are arriving")
            } else {
                missing_metric_reason(metric, os, has_gpu)
            };
            MetricDiagnosis::new(metric, status, source, observed_at_ms, detail)
        })
        .collect()
}

/// Conservative reason for a metric absent from a snapshot when no collector hint is available.
#[must_use]
pub const fn missing_metric_reason(
    metric: MetricId,
    os: OsFamily,
    has_gpu: bool,
) -> (MetricDiagnosticStatus, &'static str) {
    use MetricDiagnosticStatus::UnsupportedSensor;
    match (metric, os) {
        (MetricId::CpuPower, OsFamily::Linux | OsFamily::MacOs) => (
            UnsupportedSensor,
            "CPU power was not reported in this sample",
        ),
        (MetricId::FramePacing, OsFamily::Windows) => (
            UnsupportedSensor,
            "No active frame pacing stream was reported",
        ),
        (MetricId::FramePacing, _) => (
            UnsupportedSensor,
            "No frame timing provider is available on this OS yet",
        ),
        (
            MetricId::CpuPressure
            | MetricId::IrqPressure
            | MetricId::MemoryPressure
            | MetricId::StoragePressure,
            OsFamily::Linux,
        ) => (
            UnsupportedSensor,
            "The kernel does not expose pressure stall information",
        ),
        (
            MetricId::CpuPressure
            | MetricId::IrqPressure
            | MetricId::MemoryPressure
            | MetricId::StoragePressure,
            _,
        ) => (
            UnsupportedSensor,
            "Pressure stall information is a Linux kernel feature",
        ),
        (MetricId::GpuPower | MetricId::GpuTemperature, _) if has_gpu => (
            UnsupportedSensor,
            "The GPU driver does not report this sensor",
        ),
        (MetricId::Gpu | MetricId::GpuPower | MetricId::GpuTemperature, _) => {
            (UnsupportedSensor, "No supported GPU was found")
        }
        (MetricId::CpuTemperature, _) => (
            UnsupportedSensor,
            "No readable CPU temperature sensor was found",
        ),
        (MetricId::CpuPower, _) => (UnsupportedSensor, "CPU power is not exposed on this OS"),
        (MetricId::CpuUsage, _) => (UnsupportedSensor, "CPU usage is not available"),
    }
}

fn introduces_credential_value(word: &str) -> bool {
    let trimmed = word
        .trim_matches(|c: char| matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':'))
        .to_ascii_lowercase();
    matches!(
        trimmed.as_str(),
        "authorization"
            | "bearer"
            | "token"
            | "secret"
            | "password"
            | "passwd"
            | "apikey"
            | "api_key"
            | "cookie"
            | "jwt"
    )
}

fn is_chained_auth_scheme(word: &str) -> bool {
    let trimmed = word
        .trim_matches(|c: char| matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':'))
        .to_ascii_lowercase();
    matches!(trimmed.as_str(), "bearer" | "basic" | "digest" | "token")
}

/// Returns true when `word` leaves a credential value pending on the next whitespace token
/// (e.g., `Authorization:`, `Authorization:Bearer`, `Authorization:Basic`, `token`, `=`, `:`).
fn continues_credential_value(
    word: &str,
    is_flag: bool,
    was_redact_next: bool,
    matched_sensitive: bool,
) -> bool {
    let trimmed =
        word.trim_matches(|c: char| matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ','));
    if matches!(trimmed, "=" | ":") {
        return was_redact_next;
    }
    if matched_sensitive {
        if is_flag && (!trimmed.contains('=') || trimmed.ends_with('=')) {
            return true;
        }
        if trimmed.ends_with(':') || trimmed.ends_with('=') || introduces_credential_value(trimmed)
        {
            return true;
        }
        if let Some((lhs, rhs)) = trimmed.split_once(':')
            && introduces_credential_value(lhs)
            && (rhs.is_empty() || is_chained_auth_scheme(rhs))
        {
            return true;
        }
        if let Some((lhs, rhs)) = trimmed.split_once('=')
            && introduces_credential_value(lhs)
            && rhs.is_empty()
        {
            return true;
        }
    }
    was_redact_next && is_chained_auth_scheme(trimmed)
}

/// Redacts credentials, flags and their values, paths, endpoint URIs, emails, IPs, hostnames
/// and private IDs word by word, collapses whitespace and bounds length. Falls back to a
/// generic placeholder when the result still trips the strict incident-report detector.
#[must_use]
pub fn redact_diagnostic_text(raw: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut redact_next = false;
    for word in raw.split_whitespace() {
        let is_flag = word.starts_with('-')
            && word
                .trim_start_matches('-')
                .starts_with(|c: char| c.is_ascii_alphabetic());
        let matched_sensitive =
            is_flag || contains_private_or_cmdline_token(word) || introduces_credential_value(word);
        if redact_next || matched_sensitive {
            if out.last() != Some(&REDACTED_WORD) {
                out.push(REDACTED_WORD);
            }
            redact_next = continues_credential_value(word, is_flag, redact_next, matched_sensitive);
            continue;
        }
        redact_next = false;
        out.push(word);
    }
    let mut joined = out.join(" ");
    if joined.chars().count() > MAX_DIAGNOSTIC_TEXT_CHARS {
        joined = joined
            .chars()
            .take(MAX_DIAGNOSTIC_TEXT_CHARS.saturating_sub(1))
            .collect();
        joined.push('…');
    }
    if joined.is_empty() || contains_private_or_cmdline_token(&joined) {
        return String::from(REDACTED_DETAILS);
    }
    joined
}

/// Returns `raw` when it is a conservative host alias, otherwise a fixed placeholder.
#[must_use]
pub fn safe_target_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_safe_host_alias(trimmed, MAX_LABEL_CHARS) {
        trimmed.to_owned()
    } else {
        String::from(REDACTED_LABEL)
    }
}

fn format_last_sample(age_ms: Option<u64>) -> String {
    age_ms.map_or_else(
        || String::from("No samples"),
        |age| format!("{} ago", format_duration_ms(age)),
    )
}

/// Compact human duration for milliseconds (`850 ms`, `12s`, `3m 4s`, `2h 5m`).
#[must_use]
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format_duration_secs(ms / 1_000)
    }
}

/// Formats Unix milliseconds as `YYYY-MM-DD HH:MM:SS UTC` (no external time crate needed).
#[must_use]
pub fn format_utc_timestamp_ms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar, epoch 1970-01-01).
    let z = (total_secs / 86_400).saturating_add(719_468);
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Compact human duration for seconds (`12s`, `3m 4s`, `2h 5m`, `3d 4h`).
#[must_use]
pub fn format_duration_secs(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m {}s", secs / 60, secs % 60),
        3_600..86_400 => format!("{}h {}m", secs / 3_600, (secs % 3_600) / 60),
        _ => format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3_600),
    }
}

/// Deterministic diagnostics scenarios for `--demo` across CLI, TUI and GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DemoDiagnosticsScenario {
    #[default]
    Healthy,
    Degraded,
    Stale,
    Disconnected,
    Legacy,
    Denied,
    Revoked,
}

impl DemoDiagnosticsScenario {
    /// Every scenario.
    pub const ALL: [Self; 7] = [
        Self::Healthy,
        Self::Degraded,
        Self::Stale,
        Self::Disconnected,
        Self::Legacy,
        Self::Denied,
        Self::Revoked,
    ];

    /// Default scenario for a built-in demo host (`mbp-m4` shows a missing permission).
    #[must_use]
    pub fn for_demo_host(host_label: &str) -> Self {
        if host_label.starts_with("mbp") {
            Self::Degraded
        } else {
            Self::Healthy
        }
    }
}

/// Builds a deterministic demo report from a simulated snapshot without any network access.
#[must_use]
pub fn demo_report(
    scenario: DemoDiagnosticsScenario,
    host_label: &str,
    target_kind: TargetKind,
    snap: &SystemSnapshot,
) -> DiagnosticsReport {
    demo_report_with_max_logs(
        scenario,
        host_label,
        target_kind,
        snap,
        DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
    )
}

/// Builds a deterministic demo report enforcing the caller's requested `max_log_entries` bound.
#[must_use]
pub fn demo_report_with_max_logs(
    scenario: DemoDiagnosticsScenario,
    host_label: &str,
    target_kind: TargetKind,
    snap: &SystemSnapshot,
    max_log_entries: u16,
) -> DiagnosticsReport {
    use DemoDiagnosticsScenario as S;
    let now = snap.timestamp_ms.saturating_add(400);
    let connection = match scenario {
        S::Healthy | S::Degraded | S::Stale | S::Legacy => ConnectionState::Connected,
        S::Disconnected => ConnectionState::Unreachable,
        S::Denied => ConnectionState::AuthorizationDenied,
        S::Revoked => ConnectionState::AccessRevoked,
    };
    let mut client = ClientObservedFacts::new(now, host_label, target_kind, connection)
        .with_transport(Some(TransportKind::Demo));
    match scenario {
        S::Disconnected => client = client.with_error("Connection refused"),
        S::Denied => client = client.with_error("Host refused diagnostics for this device"),
        S::Revoked => client = client.with_error("Host revoked access for this device"),
        S::Healthy | S::Degraded | S::Stale | S::Legacy => client.rtt_ms = Some(2),
    }
    let daemon = matches!(scenario, S::Healthy | S::Degraded | S::Stale)
        .then(|| demo_payload(scenario, host_label, snap, now));
    let cached = (scenario != S::Stale).then_some(snap);
    DiagnosticsReport::build(DiagnosticsInput {
        generated_at_ms: now,
        client,
        daemon,
        cached_snapshot: cached,
        max_log_entries,
        capability_note: None,
    })
}

fn demo_payload(
    scenario: DemoDiagnosticsScenario,
    host_label: &str,
    snap: &SystemSnapshot,
    now: u64,
) -> DaemonDiagnosticsPayload {
    let stale = scenario == DemoDiagnosticsScenario::Stale;
    let last_sample = if stale {
        snap.timestamp_ms.saturating_sub(95_000)
    } else {
        snap.timestamp_ms
    };
    let mut metrics = classify_snapshot_metrics(snap, last_sample, FactSource::DaemonReported);
    let start = now.saturating_sub(3_600_000);
    let mut logs = vec![
        DiagnosticLogEntry::new(start, LogLevel::Info, LogCategory::Daemon, "Daemon started"),
        DiagnosticLogEntry::new(
            start.saturating_add(120),
            LogLevel::Info,
            LogCategory::Collector,
            "Collector ready, sampling every 1000 ms",
        ),
        DiagnosticLogEntry::new(
            now.saturating_sub(60_000),
            LogLevel::Info,
            LogCategory::Protocol,
            "Client subscribed to live samples",
        ),
    ];
    let mut errors = 0;
    let mut last_error = None;
    if scenario == DemoDiagnosticsScenario::Degraded {
        if let Some(m) = metrics.iter_mut().find(|m| m.metric == MetricId::CpuPower) {
            m.status = MetricDiagnosticStatus::InsufficientPermissions;
            m.detail = String::from("Host energy counter denied read access");
        }
        errors = 3;
        let at = now.saturating_sub(12_000);
        last_error = Some(at);
        logs.push(DiagnosticLogEntry::new(
            at,
            LogLevel::Warning,
            LogCategory::Collector,
            "Power counter read failed: permission denied",
        ));
    }
    if stale {
        errors = 1;
        let at = now.saturating_sub(90_000);
        last_error = Some(at);
        logs.push(DiagnosticLogEntry::new(
            at,
            LogLevel::Error,
            LogCategory::Collector,
            "Collector read timed out, retrying",
        ));
    }
    DaemonDiagnosticsPayload {
        health: DaemonHealthSummary {
            observed_at_ms: now,
            source: FactSource::DaemonReported,
            host_label: safe_target_label(host_label),
            daemon_version: String::from(env!("CARGO_PKG_VERSION")),
            protocol_version: crate::protocol::PROTOCOL_VERSION,
            instance_id: 0x5eed_0001,
            uptime_secs: 3_600,
            persistent_daemon: true,
            tick_ms: 1_000,
            history_len: 120,
            history_capacity: 900,
            last_sample_ms: Some(last_sample),
            collector_error_count: errors,
            last_collector_error_ms: last_error,
            access: DiagnosticsAccess::Local,
        },
        metrics,
        logs,
        logs_omitted: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::Collector;
    use crate::sim::{SimCollector, SimScenario};

    fn sim_snapshot(scenario: SimScenario) -> SystemSnapshot {
        let mut sim = SimCollector::with_scenario(7, scenario);
        sim.collect().expect("sim snapshot")
    }

    #[test]
    fn every_demo_scenario_validates_and_maps_documented_exit_codes() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let expected = [
            (DemoDiagnosticsScenario::Healthy, 0),
            (DemoDiagnosticsScenario::Degraded, 3),
            (DemoDiagnosticsScenario::Stale, 3),
            (DemoDiagnosticsScenario::Disconnected, 1),
            (DemoDiagnosticsScenario::Legacy, 3),
            (DemoDiagnosticsScenario::Denied, 1),
            (DemoDiagnosticsScenario::Revoked, 1),
        ];
        for (scenario, code) in expected {
            let report = demo_report(scenario, "linux-ml", TargetKind::Local, &snap);
            assert_eq!(report.validate(), Ok(()), "{scenario:?}");
            assert_eq!(report.exit_code(), code, "{scenario:?}");
            assert!(report.read_only);
            let json = serde_json::to_string(&report).expect("json");
            let back: DiagnosticsReport = serde_json::from_str(&json).expect("roundtrip");
            assert_eq!(back, report);
        }
    }

    #[test]
    fn statuses_are_explicitly_distinguished() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let degraded = demo_report(
            DemoDiagnosticsScenario::Degraded,
            "mbp-m4",
            TargetKind::Remote,
            &snap,
        );
        assert_eq!(
            degraded.metric(MetricId::CpuPower).map(|m| m.status),
            Some(MetricDiagnosticStatus::InsufficientPermissions)
        );
        assert!(
            degraded
                .recovery
                .iter()
                .any(|r| r.code == RecoveryCode::GrantSensorAccess)
        );
        let stale = demo_report(
            DemoDiagnosticsScenario::Stale,
            "linux-ml",
            TargetKind::Local,
            &snap,
        );
        assert_eq!(
            stale.metric(MetricId::CpuUsage).map(|m| m.status),
            Some(MetricDiagnosticStatus::StaleCachedData)
        );
        let offline = demo_report(
            DemoDiagnosticsScenario::Disconnected,
            "lab",
            TargetKind::Remote,
            &snap,
        );
        assert_eq!(offline.verdict, DiagnosticsVerdict::Unreachable);
        assert!(
            offline
                .metrics
                .iter()
                .all(|m| m.source == FactSource::ClientLocal)
        );
        assert_eq!(
            offline.recovery.first().map(|r| r.code),
            Some(RecoveryCode::CheckRemoteConnection)
        );

        // Snapshot-only classification never fabricates disabled providers or permission errors.
        let mut win = sim_snapshot(SimScenario::GamingStutter);
        win.frame = None;
        let metrics = classify_snapshot_metrics(&win, 1, FactSource::ClientLocal);
        let frame = metrics
            .iter()
            .find(|m| m.metric == MetricId::FramePacing)
            .map(|m| m.status);
        assert_eq!(frame, Some(MetricDiagnosticStatus::UnsupportedSensor));

        let mut mac = sim_snapshot(SimScenario::AgentsMemory);
        mac.cpu.power_w = None;
        let mac_metrics = classify_snapshot_metrics(&mac, 1, FactSource::ClientLocal);
        let mac_power = mac_metrics
            .iter()
            .find(|m| m.metric == MetricId::CpuPower)
            .map(|m| m.status);
        assert_eq!(mac_power, Some(MetricDiagnosticStatus::UnsupportedSensor));
    }

    #[test]
    fn denied_and_revoked_reports_never_carry_host_details() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        for (state, code) in [
            (
                ConnectionState::AuthorizationDenied,
                RecoveryCode::RequestAccess,
            ),
            (ConnectionState::AccessRevoked, RecoveryCode::PairAgain),
        ] {
            let client = ClientObservedFacts::new(10, "lab", TargetKind::Remote, state);
            let report = DiagnosticsReport::build(DiagnosticsInput {
                generated_at_ms: 10,
                client,
                daemon: Some(demo_payload(
                    DemoDiagnosticsScenario::Healthy,
                    "lab",
                    &snap,
                    10,
                )),
                cached_snapshot: Some(&snap),
                max_log_entries: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
                capability_note: None,
            });
            assert!(report.daemon.is_none());
            assert_eq!(report.metrics, Vec::new());
            assert_eq!(report.logs, Vec::new());
            assert_eq!(report.recovery.first().map(|r| r.code), Some(code));
            let service_row = report
                .health_rows()
                .into_iter()
                .find(|r| r.label == "Service")
                .map(|r| r.value);
            assert_ne!(service_row.as_deref(), Some("Not reachable"));
            report.validate().expect("denied report validates");
        }
    }

    #[test]
    fn inactive_hosts_report_offline_client_facts_without_daemon_details() {
        let client =
            ClientObservedFacts::new(10, "lab", TargetKind::Remote, ConnectionState::InactiveHost);
        let report = DiagnosticsReport::build(DiagnosticsInput {
            generated_at_ms: 10,
            client,
            daemon: None,
            cached_snapshot: None,
            max_log_entries: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
            capability_note: None,
        });
        assert_eq!(report.verdict, DiagnosticsVerdict::Degraded);
        assert_eq!(report.exit_code(), 3);
        assert_eq!(
            report.recovery.first().map(|r| r.code),
            Some(RecoveryCode::EnableInactiveHost)
        );
        report.validate().expect("inactive report validates");
    }

    #[test]
    fn redaction_strips_credentials_flags_paths_endpoints_and_ids() {
        let cases = [
            "connect failed: tcp://10.0.0.5:47621 refused",
            "ssh alice@lab.example.com exited 255",
            "spawn barod --token sk-abc123def456 failed",
            "open /home/alice/.config/baro/hosts.json: denied",
            "Authorization: Bearer abcdef0123456789",
            "Authorization: Bearer DEMO_VALUE",
            "Authorization:Bearer DEMO_VALUE",
            "Authorization:Basic DEMO_VALUE",
            "Authorization : Bearer DEMO_VALUE",
            "Bearer DEMO_VALUE",
            "Authorization: Basic DEMO_VALUE",
            "token DEMO_VALUE",
            "token = DEMO_VALUE",
            "password : DEMO_VALUE",
            "--token= DEMO_VALUE",
            "python train.py --api-key=hunter2 -p 8080",
            "password: hunter2",
        ];
        for raw in cases {
            let redacted = redact_diagnostic_text(raw);
            assert!(
                !contains_private_or_cmdline_token(&redacted),
                "{raw:?} -> {redacted:?}"
            );
            for secret in [
                "10.0.0.5",
                "alice",
                "sk-abc123def456",
                "/home",
                "hunter2",
                "abcdef0123456789",
                "DEMO_VALUE",
                "8080",
                "--token",
            ] {
                assert!(
                    !redacted.contains(secret),
                    "{raw:?} leaked {secret}: {redacted:?}"
                );
            }
        }
        assert_eq!(
            redact_diagnostic_text("Collector ready, basic sensor readings every 1000 ms"),
            "Collector ready, basic sensor readings every 1000 ms"
        );
        assert_eq!(safe_target_label("lab"), "lab");
        assert_eq!(safe_target_label("10.0.0.5"), REDACTED_LABEL);
        assert_eq!(safe_target_label("tcp://lab:1"), REDACTED_LABEL);
        let long = "word ".repeat(100);
        assert!(redact_diagnostic_text(&long).chars().count() <= MAX_DIAGNOSTIC_TEXT_CHARS);
    }

    #[test]
    fn untrusted_daemon_payload_is_resanitized_and_bounded() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let mut payload = demo_payload(DemoDiagnosticsScenario::Healthy, "lab", &snap, 10);
        payload.health.host_label = String::from("alice@lab.example.com");
        payload.health.daemon_version = String::from("1.0 --evil");
        payload.health.source = FactSource::ClientLocal;
        payload.logs = (0..200)
            .map(|i| DiagnosticLogEntry {
                timestamp_ms: i,
                level: LogLevel::Info,
                category: LogCategory::Daemon,
                message: format!("leak /etc/shadow token=abc{i}"),
            })
            .collect();
        let client =
            ClientObservedFacts::new(10, "lab", TargetKind::Remote, ConnectionState::Connected);
        let report = DiagnosticsReport::build(DiagnosticsInput {
            generated_at_ms: 10,
            client,
            daemon: Some(payload),
            cached_snapshot: None,
            max_log_entries: MAX_DIAGNOSTIC_LOG_ENTRIES,
            capability_note: None,
        });
        report.validate().expect("sanitized report validates");
        assert_eq!(report.logs.len(), usize::from(MAX_DIAGNOSTIC_LOG_ENTRIES));
        assert_eq!(
            report.logs_omitted,
            200 - u64::from(MAX_DIAGNOSTIC_LOG_ENTRIES)
        );
        let json = serde_json::to_string(&report).expect("json");
        assert!(!json.contains("/etc/shadow"));
        assert!(!json.contains("alice"));
        assert!(!json.contains("--evil"));
    }

    #[test]
    fn caller_max_logs_and_wire_deserialization_bounds_are_enforced() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        for scenario in [
            DemoDiagnosticsScenario::Healthy,
            DemoDiagnosticsScenario::Degraded,
        ] {
            let report =
                demo_report_with_max_logs(scenario, "linux-ml", TargetKind::Local, &snap, 1);
            assert_eq!(report.logs.len(), 1, "{scenario:?}");
            assert!(report.logs_omitted >= 2, "{scenario:?}");
            report.validate().expect("bounded demo report validates");
        }

        // Live payload is bounded to caller's requested max_log_entries (e.g. 2), not hardcoded 64.
        let payload = demo_payload(DemoDiagnosticsScenario::Degraded, "lab", &snap, 10);
        let client =
            ClientObservedFacts::new(10, "lab", TargetKind::Remote, ConnectionState::Connected);
        let live_bounded = DiagnosticsReport::build(DiagnosticsInput {
            generated_at_ms: 10,
            client,
            daemon: Some(payload.clone()),
            cached_snapshot: None,
            max_log_entries: 2,
            capability_note: None,
        });
        assert_eq!(live_bounded.logs.len(), 2);
        assert_eq!(live_bounded.logs_omitted, 2);

        // Oversized wire vectors and strings are rejected during deserialization.
        let mut oversized_logs = payload.clone();
        oversized_logs.logs = (0..=usize::from(MAX_DIAGNOSTIC_LOG_ENTRIES))
            .map(|i| DiagnosticLogEntry::new(i as u64, LogLevel::Info, LogCategory::Daemon, "ok"))
            .collect();
        let bytes = postcard::to_stdvec(&oversized_logs).expect("encode oversized logs");
        assert!(postcard::from_bytes::<DaemonDiagnosticsPayload>(&bytes).is_err());

        let mut oversized_str = payload;
        oversized_str.health.host_label = "a".repeat(MAX_WIRE_STRING_BYTES + 1);
        let str_bytes = postcard::to_stdvec(&oversized_str).expect("encode oversized str");
        assert!(postcard::from_bytes::<DaemonDiagnosticsPayload>(&str_bytes).is_err());
    }

    #[test]
    fn incomplete_metric_payloads_cannot_be_healthy_and_provenance_is_visible() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let mut empty_metrics = demo_payload(DemoDiagnosticsScenario::Healthy, "lab", &snap, 10);
        empty_metrics.metrics.clear();
        let client =
            ClientObservedFacts::new(10, "lab", TargetKind::Remote, ConnectionState::Connected);
        let report = DiagnosticsReport::build(DiagnosticsInput {
            generated_at_ms: 10,
            client,
            daemon: Some(empty_metrics),
            cached_snapshot: None,
            max_log_entries: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
            capability_note: None,
        });
        assert_eq!(report.verdict, DiagnosticsVerdict::Degraded);
        assert!(report.capability_note.is_some());
        report
            .validate()
            .expect("degraded incomplete report validates");

        // Tampering an incomplete report to Healthy must fail validation.
        let mut tampered = report;
        tampered.verdict = DiagnosticsVerdict::Healthy;
        assert!(matches!(
            tampered.validate(),
            Err(DiagnosticsError::Inconsistent(_))
        ));

        // Offline report exposes both observation time and cached sample timestamp + source.
        let offline = demo_report(
            DemoDiagnosticsScenario::Disconnected,
            "lab",
            TargetKind::Remote,
            &snap,
        );
        let rows = offline.health_rows();
        assert!(rows.iter().any(|r| r.label == "Observed"
            && r.value.contains("UTC")
            && r.value.contains("observed by this client")));
        assert!(
            rows.iter()
                .any(|r| r.label == "Last sample" && r.value.contains("cached"))
        );
        let prov = offline.metrics_provenance_label().expect("provenance");
        assert!(prov.contains("Observed by this client") && prov.contains("UTC"));
        assert_eq!(format_utc_timestamp_ms(0), "1970-01-01 00:00:00 UTC");
    }

    #[test]
    fn validate_rejects_tampered_reports() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let good = demo_report(
            DemoDiagnosticsScenario::Degraded,
            "lab",
            TargetKind::Remote,
            &snap,
        );
        let mut bad = good.clone();
        bad.read_only = false;
        assert_eq!(bad.validate(), Err(DiagnosticsError::NotReadOnly));
        let mut bad = good.clone();
        bad.schema = String::from("baro.diagnostics.v0");
        assert_eq!(bad.validate(), Err(DiagnosticsError::Schema));
        let mut bad = good.clone();
        if let Some(entry) = bad.logs.first_mut() {
            entry.message = String::from("token=abc123");
        }
        assert!(matches!(
            bad.validate(),
            Err(DiagnosticsError::Unredacted(_))
        ));
        let mut bad = good.clone();
        if let Some(item) = bad.recovery.first_mut() {
            item.detail = String::from("Run rm everything");
        }
        assert!(matches!(
            bad.validate(),
            Err(DiagnosticsError::NonCanonicalRecovery(_))
        ));
        let mut bad = good.clone();
        if let Some(first) = bad.metrics.first().cloned() {
            bad.metrics.push(first);
        }
        assert!(matches!(
            bad.validate(),
            Err(DiagnosticsError::DuplicateMetric(_))
        ));
        let mut bad = good;
        bad.client.connection = ConnectionState::AccessRevoked;
        assert!(matches!(
            bad.validate(),
            Err(DiagnosticsError::Inconsistent(_))
        ));
    }

    #[test]
    fn payload_survives_postcard_wire_roundtrip() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let payload = demo_payload(DemoDiagnosticsScenario::Degraded, "lab", &snap, 10);
        let bytes = postcard::to_stdvec(&payload).expect("encode");
        let back: DaemonDiagnosticsPayload = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, payload);
    }

    #[test]
    fn health_rows_and_filters_share_one_vocabulary() {
        let snap = sim_snapshot(SimScenario::MlDataloader);
        let report = demo_report(
            DemoDiagnosticsScenario::Degraded,
            "mbp-m4",
            TargetKind::Remote,
            &snap,
        );
        let rows = report.health_rows();
        let labels: Vec<&str> = rows.iter().map(|r| r.label).collect();
        for expected in [
            "Target",
            "Status",
            "Connection",
            "Service",
            "Observed",
            "Version",
            "Last sample",
            "Collector errors",
            "Missing permissions",
            "Access",
        ] {
            assert!(labels.contains(&expected), "missing row {expected}");
        }
        assert!(
            rows.iter()
                .any(|r| r.label == "Missing permissions" && r.value == "CPU power")
        );
        assert_eq!(report.logs_matching("permission").count(), 1);
        assert_eq!(report.logs_matching("").count(), report.logs.len());
        assert_eq!(report.logs_matching("warning").count(), 1);
        assert_eq!(MetricId::parse("CPU power"), Some(MetricId::CpuPower));
        assert_eq!(MetricId::parse("cpu.power_w"), Some(MetricId::CpuPower));
        assert!(sample_is_stale(Some(0), 10_000, 1_000));
        assert!(!sample_is_stale(Some(9_000), 10_000, 1_000));
        assert!(sample_is_stale(None, 10_000, 1_000));
    }
}
