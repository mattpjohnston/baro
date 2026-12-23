//! Versioned, strictly redacted offline incident reports with baseline comparison,
//! contradictory evidence, uncertainties, replay provenance, and optional task markers.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};

use crate::history::HistoryStore;
use crate::lens::{EvaluatedView, SubsystemStates, evaluate};
use crate::markers::{MarkerKind, TaskMarker, TaskMarkerStore};
use crate::types::{AttentionBucket, DomainError, HealthState, Lens, SystemSnapshot};
use crate::workloads::{PressureDomain, StabilizedWorkload, classify_historical, group_workloads};

/// Canonical schema identifier verified on every offline reopen.
pub const REPORT_SCHEMA_ID: &str = "baro.incident_report.v1";
/// Supported report schema version.
pub const REPORT_SCHEMA_VERSION: u32 = 1;
/// Hard byte ceiling for exported and reopened JSON incident reports (512 KiB).
pub const MAX_REPORT_JSON_BYTES: usize = 512 * 1024;
/// Maximum workload associations included in one redacted report.
pub const MAX_REPORT_WORKLOADS: usize = 16;
/// Maximum redacted timeline samples preserved for offline pressure-ribbon replay.
pub const MAX_REPORT_TIMELINE_POINTS: usize = 180;
/// Maximum sampling gaps enumerated per report.
pub const MAX_REPORT_GAPS: usize = 32;
/// Maximum task markers included per report.
pub const MAX_REPORT_MARKERS: usize = 64;

const MAX_HOST_ALIAS_CHARS: usize = 48;
const MAX_APP_NAME_CHARS: usize = 64;
const MAX_BASELINE_WINDOW_FRAMES: usize = 60;
const SHORT_BASELINE_MIN_SAMPLES: usize = 5;
const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
const BARO_VERSION: &str = env!("CARGO_PKG_VERSION");

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Error building, validating, serializing, exporting, or reopening an [`IncidentReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportError {
    Domain(DomainError),
    InvalidRange { from_ms: u64, to_ms: u64 },
    SizeLimitExceeded { bytes: usize, limit: usize },
    UnsupportedSchema { schema: String, version: u32 },
    InvalidData(String),
    Codec(String),
    Io(String),
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(err) => err.fmt(f),
            Self::InvalidRange { from_ms, to_ms } => {
                write!(
                    f,
                    "invalid time range: from_ms ({from_ms}) > to_ms ({to_ms})"
                )
            }
            Self::SizeLimitExceeded { bytes, limit } => {
                write!(
                    f,
                    "incident report size ({bytes} bytes) exceeds limit ({limit} bytes)"
                )
            }
            Self::UnsupportedSchema { schema, version } => {
                write!(
                    f,
                    "unsupported incident report schema `{schema}` v{version} (expected `{REPORT_SCHEMA_ID}` v{REPORT_SCHEMA_VERSION})"
                )
            }
            Self::InvalidData(msg) => write!(f, "invalid incident report data: {msg}"),
            Self::Codec(msg) => write!(f, "incident report JSON error: {msg}"),
            Self::Io(msg) => write!(f, "incident report I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ReportError {}

impl From<DomainError> for ReportError {
    fn from(value: DomainError) -> Self {
        Self::Domain(value)
    }
}

/// Privacy-safe host alias (rejects paths, URIs, credentials, IP literals, and control chars).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct HostAlias(String);

impl HostAlias {
    /// Default anonymous host alias used when no safe alias is supplied.
    #[must_use]
    pub fn default_alias() -> Self {
        Self(String::from("host-1"))
    }

    /// Validates a privacy-safe host alias for redacted report export.
    ///
    /// # Errors
    /// Returns [`DomainError`] if empty, oversized, an IP literal, or containing unsafe characters.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyIdentifier {
                field: "host_alias",
            });
        }
        if trimmed.chars().count() > MAX_HOST_ALIAS_CHARS {
            return Err(DomainError::InvalidIdentifier {
                field: "host_alias",
                detail: "exceeds 48 characters",
            });
        }
        if trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '@' | ':' | '?' | '#' | '&' | ';'))
        {
            return Err(DomainError::InvalidIdentifier {
                field: "host_alias",
                detail: "must not contain control characters, paths, URIs, or user@host tokens",
            });
        }
        if trimmed.parse::<IpAddr>().is_ok() {
            return Err(DomainError::InvalidIdentifier {
                field: "host_alias",
                detail: "must be a privacy-safe alias rather than an IP address",
            });
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Borrowed safe host alias.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for HostAlias {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Redaction posture applied to an exported incident report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionMode {
    /// Default strict redaction omitting command lines, absolute paths, private IDs, and unapproved task text.
    #[default]
    StrictDefault,
}

/// Categories of sensitive fields omitted by default strict redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactedFieldCategory {
    CommandLines,
    AbsolutePaths,
    PrivateIds,
    UnapprovedTaskText,
}

/// Explicit receipt recording which sensitive fields were omitted during export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionSummary {
    pub mode: RedactionMode,
    pub omitted_categories: Vec<RedactedFieldCategory>,
    pub automatic_upload: bool,
    pub redacted_items_count: usize,
}

impl RedactionSummary {
    /// Default strict redaction receipt omitting command lines, paths, private IDs, and unapproved task text.
    #[must_use]
    pub fn strict_default(redacted_items_count: usize) -> Self {
        Self {
            mode: RedactionMode::StrictDefault,
            omitted_categories: vec![
                RedactedFieldCategory::CommandLines,
                RedactedFieldCategory::AbsolutePaths,
                RedactedFieldCategory::PrivateIds,
                RedactedFieldCategory::UnapprovedTaskText,
            ],
            automatic_upload: false,
            redacted_items_count,
        }
    }

    /// Whether a specific category is recorded as omitted.
    #[must_use]
    pub fn omits(&self, category: RedactedFieldCategory) -> bool {
        self.omitted_categories.contains(&category)
    }
}

/// Redacted static host capabilities without hostname, IP, or filesystem paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedHostContext {
    pub os_name: String,
    pub logical_cores: u32,
    pub hardware_summary: String,
}

/// Requested query window and lens recorded alongside actual observed coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestedRange {
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub target_ms: Option<u64>,
    pub pinned_baseline_ms: Option<u64>,
    pub requested_lens: Lens,
}

/// Actual retained timestamps available when generating the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedRange {
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    pub duration_ms: u64,
    pub retained_earliest_ms: Option<u64>,
    pub retained_latest_ms: Option<u64>,
}

/// Completeness classification distinguishing full, compacted, partial, expired, and unavailable data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    Complete,
    PartialCompacted,
    PartiallyExpired,
    Expired,
    Sparse,
    Unavailable,
}

impl CoverageStatus {
    /// Sentence-case label for summaries and desktop preview.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Complete => "Complete",
            Self::PartialCompacted => "Partial (aged processes compacted)",
            Self::PartiallyExpired => "Partially expired",
            Self::Expired => "Expired before retention window",
            Self::Sparse => "Sparse history",
            Self::Unavailable => "Unavailable",
        }
    }
}

/// Discontinuity detected between consecutive retained snapshots in the incident window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplingGap {
    pub from_ms: u64,
    pub to_ms: u64,
    pub gap_ms: u64,
}

/// Explicit coverage accounting preserving partial, compacted, expired, and unavailable telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCoverage {
    pub status: CoverageStatus,
    pub sample_count: usize,
    pub expected_sample_count: usize,
    pub compacted_frame_count: usize,
    pub total_omitted_processes: u64,
    pub expired_before_retention: bool,
    pub missing_after_retention: bool,
    pub sampling_gaps: Vec<SamplingGap>,
    pub unavailable_sensors: Vec<String>,
}

/// Strategy used to pick the representative baseline reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaselineStrategy {
    PrecedingContiguousHealthy,
    ExplicitPin,
    ShortHistoryEarliest,
    FallbackLowestPressure,
    Unavailable,
}

impl BaselineStrategy {
    /// Sentence-case explanation label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PrecedingContiguousHealthy => "Preceding contiguous healthy period",
            Self::ExplicitPin => "Explicitly pinned baseline",
            Self::ShortHistoryEarliest => "Short-history earliest sample",
            Self::FallbackLowestPressure => "Lowest-pressure fallback (no healthy period)",
            Self::Unavailable => "Unavailable",
        }
    }
}

/// Provenance of the selected baseline reading used for deltas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineSelection {
    pub strategy: BaselineStrategy,
    pub period_start_ms: Option<u64>,
    pub period_end_ms: Option<u64>,
    pub candidate_sample_count: usize,
    pub selected_timestamp_ms: Option<u64>,
    pub selected_health: Option<HealthState>,
    pub rationale: String,
}

/// Raw numeric measurement paired explicitly with its canonical unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasuredValue {
    pub value: f64,
    pub unit: String,
}

impl MeasuredValue {
    fn new(value: f64, unit: &'static str) -> Self {
        let safe = if value.is_finite() {
            round3(value)
        } else {
            0.0
        };
        Self {
            value: safe,
            unit: String::from(unit),
        }
    }
}

/// Point-in-time redacted raw measurements with explicit units for baseline or target snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentMeasurements {
    pub timestamp_ms: u64,
    pub health: HealthState,
    pub effective_lens: Lens,
    pub subsystems: SubsystemStates,
    pub anomaly_title: Option<String>,
    pub anomaly_detail: Option<String>,
    pub cpu_total: MeasuredValue,
    pub cpu_run_queue: MeasuredValue,
    pub cpu_psi_some10: Option<MeasuredValue>,
    pub cpu_psi_full10: Option<MeasuredValue>,
    pub cpu_temp: Option<MeasuredValue>,
    pub cpu_power: Option<MeasuredValue>,
    pub memory_used: MeasuredValue,
    pub memory_available: MeasuredValue,
    pub memory_total: MeasuredValue,
    pub memory_active_anon: MeasuredValue,
    pub memory_cache: MeasuredValue,
    pub memory_swap_used: MeasuredValue,
    pub memory_pressure: MeasuredValue,
    pub memory_psi_some10: Option<MeasuredValue>,
    pub memory_psi_full10: Option<MeasuredValue>,
    pub gpu_count: usize,
    pub gpu_max_busy: Option<MeasuredValue>,
    pub gpu_total_vram_used: Option<MeasuredValue>,
    pub gpu_total_vram_total: Option<MeasuredValue>,
    pub gpu_max_temp: Option<MeasuredValue>,
    pub gpu_total_power: Option<MeasuredValue>,
    pub gpu_any_throttled: bool,
    pub storage_read_rate: MeasuredValue,
    pub storage_write_rate: MeasuredValue,
    pub storage_busy: MeasuredValue,
    pub storage_await: MeasuredValue,
    pub storage_psi_some10: Option<MeasuredValue>,
    pub storage_psi_full10: Option<MeasuredValue>,
    pub network_recv_rate: MeasuredValue,
    pub network_send_rate: MeasuredValue,
    pub network_drops_rate: MeasuredValue,
    pub network_errs_rate: MeasuredValue,
    pub frame_frametime: Option<MeasuredValue>,
    pub frame_gpu_busy: Option<MeasuredValue>,
    pub frame_one_pct_low: Option<MeasuredValue>,
    pub total_power: Option<MeasuredValue>,
    pub compacted_omitted_procs: u32,
}

/// Direction of change from baseline to target measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaDirection {
    Increased,
    Decreased,
    Unchanged,
    Unavailable,
}

/// Explicit baseline-to-target metric delta with unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDelta {
    pub metric: String,
    pub unit: String,
    pub baseline: Option<f64>,
    pub target: f64,
    pub delta: Option<f64>,
    pub direction: DeltaDirection,
}

/// Strength of correlation between a workload group and the active incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssociationStrength {
    PrimaryDomainActor,
    ConcurrentElevated,
    Background,
    UncertainCompacted,
}

/// Redacted workload association (structurally omits command lines, absolute paths, PIDs, and session IDs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadAssociation {
    pub workload_alias: String,
    pub application: String,
    pub bucket: AttentionBucket,
    pub proc_count: usize,
    pub cpu: MeasuredValue,
    pub cpu_delta_pp: Option<f64>,
    pub rss: MeasuredValue,
    pub rss_delta_mib: Option<f64>,
    pub vram: MeasuredValue,
    pub vram_delta_mib: Option<f64>,
    pub io_rate: MeasuredValue,
    pub io_delta_mib_per_sec: Option<f64>,
    pub path_redacted: bool,
    pub private_id_redacted: bool,
    pub association_strength: AssociationStrength,
    pub note: String,
}

/// Contradictory or competing evidence surfaced to prevent overconfident attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContradictoryEvidence {
    pub code: String,
    pub summary: String,
    pub detail: String,
}

/// Explicit analytical or telemetry uncertainty note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UncertaintyNote {
    pub code: String,
    pub summary: String,
    pub detail: String,
}

/// Origin of the telemetry recorded in the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplaySourceKind {
    LiveDaemon,
    LocalCollector,
    DemoSimulation,
    ReopenedReport,
}

impl ReplaySourceKind {
    /// Sentence-case provenance label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LiveDaemon => "Live barod daemon",
            Self::LocalCollector => "Local OS collector",
            Self::DemoSimulation => "Deterministic demo simulation",
            Self::ReopenedReport => "Reopened offline report",
        }
    }
}

/// Offline replay metadata allowing recipients to reproduce or verify without original host access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayProvenance {
    pub source_kind: ReplaySourceKind,
    pub reproducible_offline: bool,
    pub baro_version: String,
    pub cadence_ms: Option<u64>,
    pub history_capacity_frames: usize,
    pub history_retained_frames: usize,
    pub replay_hint: String,
}

/// Redacted per-sample timeline entry preserving pressure-ribbon fidelity with zero process/path metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedactedTimelinePoint {
    pub timestamp_ms: u64,
    pub health: HealthState,
    pub subsystems: SubsystemStates,
    pub cpu_pct: f64,
    pub memory_used_pct: f64,
    pub memory_pressure_pct: f64,
    pub gpu_max_busy_pct: Option<f64>,
    pub frametime_ms: Option<f64>,
    pub storage_busy_pct: f64,
    pub storage_await_ms: f64,
    pub compacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_before_ms: Option<u64>,
}

/// Redacted task boundary marker inside an incident report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedTaskMarker {
    pub producer: String,
    pub scope: String,
    pub scope_redacted: bool,
    pub task_alias: String,
    pub kind: MarkerKind,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_summary: Option<String>,
    pub text_redacted: bool,
}

/// Optional scoped task markers section in an exported report.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskMarkersSection {
    pub present: bool,
    pub markers: Vec<RedactedTaskMarker>,
    pub omitted_text_count: usize,
    pub rejected_malformed_count: usize,
    pub dropped_flood_count: usize,
    pub truncated_count: usize,
}

/// Options controlling incident report generation from retained snapshots.
#[derive(Debug, Clone)]
pub struct ReportBuildOptions {
    pub host_alias: HostAlias,
    pub requested_lens: Lens,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub target_ms: Option<u64>,
    pub baseline_ms: Option<u64>,
    pub source_kind: ReplaySourceKind,
    pub history_capacity_frames: usize,
    pub replay_hint: Option<String>,
}

impl Default for ReportBuildOptions {
    fn default() -> Self {
        Self {
            host_alias: HostAlias::default_alias(),
            requested_lens: Lens::Auto,
            from_ms: None,
            to_ms: None,
            target_ms: None,
            baseline_ms: None,
            source_kind: ReplaySourceKind::LocalCollector,
            history_capacity_frames: 0,
            replay_hint: None,
        }
    }
}

/// Complete, versioned, strictly redacted incident report portable for offline inspection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentReport {
    pub schema: String,
    pub schema_version: u32,
    pub exported_by: String,
    pub redaction: RedactionSummary,
    pub host_alias: HostAlias,
    pub host_context: Option<RedactedHostContext>,
    pub requested_range: RequestedRange,
    pub observed_range: ObservedRange,
    pub coverage: HistoryCoverage,
    pub baseline: BaselineSelection,
    pub baseline_measurements: Option<IncidentMeasurements>,
    pub target_measurements: Option<IncidentMeasurements>,
    pub deltas: Vec<MetricDelta>,
    pub workloads: Vec<WorkloadAssociation>,
    pub contradictory_evidence: Vec<ContradictoryEvidence>,
    pub uncertainties: Vec<UncertaintyNote>,
    pub provenance: ReplayProvenance,
    pub timeline: Vec<RedactedTimelinePoint>,
    pub task_markers: TaskMarkersSection,
}

impl IncidentReport {
    /// Builds a strictly redacted incident report from a [`HistoryStore`] and optional [`TaskMarkerStore`].
    ///
    /// # Errors
    /// Returns [`ReportError::InvalidRange`] when `from_ms > to_ms`.
    pub fn from_history(
        history: &HistoryStore,
        markers: Option<&TaskMarkerStore>,
        mut options: ReportBuildOptions,
    ) -> Result<Self, ReportError> {
        let frames: Vec<SystemSnapshot> = history.iter().cloned().collect();
        if options.history_capacity_frames == 0 {
            options.history_capacity_frames = history.capacity();
        }
        Self::from_snapshots(&frames, markers, options)
    }

    /// Builds a strictly redacted incident report from chronological snapshots and optional task markers.
    ///
    /// # Errors
    /// Returns [`ReportError::InvalidRange`] when `from_ms > to_ms`.
    pub fn from_snapshots(
        snapshots: &[SystemSnapshot],
        markers: Option<&TaskMarkerStore>,
        options: ReportBuildOptions,
    ) -> Result<Self, ReportError> {
        if let (Some(from), Some(to)) = (options.from_ms, options.to_ms)
            && from > to
        {
            return Err(ReportError::InvalidRange {
                from_ms: from,
                to_ms: to,
            });
        }

        let mut ordered: Vec<&SystemSnapshot> = snapshots.iter().collect();
        ordered.sort_by_key(|s| s.timestamp_ms);

        let retained_earliest_ms = ordered.first().map(|s| s.timestamp_ms);
        let retained_latest_ms = ordered.last().map(|s| s.timestamp_ms);
        let cadence_ms = estimate_cadence_ms(&ordered);
        let history_capacity = options.history_capacity_frames.max(ordered.len());

        let requested_range = RequestedRange {
            from_ms: options.from_ms,
            to_ms: options.to_ms,
            target_ms: options.target_ms,
            pinned_baseline_ms: options.baseline_ms,
            requested_lens: options.requested_lens,
        };

        if ordered.is_empty() {
            return Ok(build_empty_report(
                options,
                requested_range,
                markers,
                history_capacity,
            ));
        }

        let earliest = retained_earliest_ms.unwrap_or(0);
        let latest = retained_latest_ms.unwrap_or(earliest);
        let req_from = options.from_ms.unwrap_or(earliest);
        let req_to = options.to_ms.unwrap_or(latest);
        let expired_before_retention = options.from_ms.is_some_and(|f| f < earliest)
            || options.target_ms.is_some_and(|t| t < earliest);
        let missing_after_retention = options.to_ms.is_some_and(|t| t > latest)
            || options.target_ms.is_some_and(|t| t > latest);

        let window_indices: Vec<usize> = ordered
            .iter()
            .enumerate()
            .filter(|(_, s)| s.timestamp_ms >= req_from && s.timestamp_ms <= req_to)
            .map(|(i, _)| i)
            .collect();

        if window_indices.is_empty() {
            return Ok(build_expired_window_report(
                &ordered,
                options,
                requested_range,
                markers,
                cadence_ms,
                history_capacity,
                (expired_before_retention, missing_after_retention),
            ));
        }

        let target_global_idx = select_target_index(
            &ordered,
            &window_indices,
            options.target_ms,
            options.requested_lens,
        );
        if ordered.get(target_global_idx).is_none() {
            return Ok(build_empty_report(
                options,
                requested_range,
                markers,
                history_capacity,
            ));
        }
        Ok(assemble_populated_report(
            &ordered,
            &window_indices,
            target_global_idx,
            markers,
            options,
            (cadence_ms, history_capacity),
            (expired_before_retention, missing_after_retention),
        ))
    }

    /// Serializes this report as pretty-printed JSON while enforcing [`MAX_REPORT_JSON_BYTES`].
    ///
    /// # Errors
    /// Returns [`ReportError`] if validation fails, JSON encoding fails, or output exceeds 512 KiB.
    pub fn to_json_pretty(&self) -> Result<String, ReportError> {
        self.validate()?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| ReportError::Codec(err.to_string()))?;
        // Reserve 1 byte for trailing newline when written to files so exported files always reopen within limit.
        if json.len().saturating_add(1) > MAX_REPORT_JSON_BYTES {
            return Err(ReportError::SizeLimitExceeded {
                bytes: json.len().saturating_add(1),
                limit: MAX_REPORT_JSON_BYTES,
            });
        }
        Ok(json)
    }

    /// Parses and strictly validates an offline redacted incident report from JSON text.
    ///
    /// # Errors
    /// Returns [`ReportError`] if input exceeds 512 KiB, fails JSON decoding, or violates schema invariants.
    pub fn from_json_str(raw: &str) -> Result<Self, ReportError> {
        if raw.len() > MAX_REPORT_JSON_BYTES {
            return Err(ReportError::SizeLimitExceeded {
                bytes: raw.len(),
                limit: MAX_REPORT_JSON_BYTES,
            });
        }
        let report: Self =
            serde_json::from_str(raw).map_err(|err| ReportError::Codec(err.to_string()))?;
        report.validate()?;
        Ok(report)
    }

    /// Validates schema version, bounds, redaction guarantees, and numeric finiteness.
    ///
    /// # Errors
    /// Returns [`ReportError`] if any invariant is violated.
    pub fn validate(&self) -> Result<(), ReportError> {
        if self.schema != REPORT_SCHEMA_ID || self.schema_version != REPORT_SCHEMA_VERSION {
            return Err(ReportError::UnsupportedSchema {
                schema: self.schema.clone(),
                version: self.schema_version,
            });
        }
        if self.redaction.automatic_upload {
            return Err(ReportError::InvalidData(String::from(
                "automatic_upload must always be false",
            )));
        }
        self.validate_bounds_and_ranges()?;
        validate_task_markers(&self.task_markers.markers)?;
        validate_numeric_sections(self)?;
        Ok(())
    }

    fn validate_bounds_and_ranges(&self) -> Result<(), ReportError> {
        if self.workloads.len() > MAX_REPORT_WORKLOADS
            || self.timeline.len() > MAX_REPORT_TIMELINE_POINTS
            || self.coverage.sampling_gaps.len() > MAX_REPORT_GAPS
            || self.task_markers.markers.len() > MAX_REPORT_MARKERS
        {
            return Err(ReportError::InvalidData(String::from(
                "collection length exceeds report bound",
            )));
        }
        if let (Some(a), Some(b)) = (self.requested_range.from_ms, self.requested_range.to_ms)
            && a > b
        {
            return Err(ReportError::InvalidRange {
                from_ms: a,
                to_ms: b,
            });
        }
        if let (Some(a), Some(b)) = (self.observed_range.start_ms, self.observed_range.end_ms)
            && a > b
        {
            return Err(ReportError::InvalidRange {
                from_ms: a,
                to_ms: b,
            });
        }
        Ok(())
    }

    /// Renders a calm, sentence-case text summary for desktop preview, clipboard copy, and CLI output.
    #[must_use]
    pub fn render_text_summary(&self) -> String {
        let mut out = String::with_capacity(1024);
        self.write_summary_header(&mut out);
        self.write_summary_deltas(&mut out);
        self.write_summary_workloads(&mut out);
        self.write_summary_notes_and_markers(&mut out);
        let _ = writeln!(
            out,
            "\nReplay provenance: offline={}  retained={}/{} frames  hint={}",
            self.provenance.reproducible_offline,
            self.provenance.history_retained_frames,
            self.provenance.history_capacity_frames,
            self.provenance.replay_hint
        );
        out
    }

    fn write_summary_header(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "Baro redacted incident report (v{}, {})",
            self.schema_version, self.schema
        );
        let _ = writeln!(
            out,
            "Host alias: {}  |  Source: {}  |  Upload: disabled (local only)",
            self.host_alias.as_str(),
            self.provenance.source_kind.label()
        );
        if let Some(ctx) = &self.host_context {
            let _ = writeln!(
                out,
                "Environment: {} ({} logical cores) — {}",
                ctx.os_name, ctx.logical_cores, ctx.hardware_summary
            );
        }
        let _ = writeln!(
            out,
            "Redaction: command lines omitted, absolute paths omitted, private IDs omitted, unapproved task text omitted ({} items redacted)",
            self.redaction.redacted_items_count
        );
        let range_line = match (self.observed_range.start_ms, self.observed_range.end_ms) {
            (Some(s), Some(e)) => format!(
                "{s}..={e} ms ({:.1}s, {} samples)",
                self.observed_range.duration_ms as f64 / 1000.0,
                self.coverage.sample_count
            ),
            _ => String::from("no retained samples in requested window"),
        };
        let _ = writeln!(out, "Observed range: {range_line}");
        let _ = writeln!(
            out,
            "Coverage: {} (compacted frames: {}, sampling gaps: {})",
            self.coverage.status.label(),
            self.coverage.compacted_frame_count,
            self.coverage.sampling_gaps.len()
        );
        if !self.coverage.unavailable_sensors.is_empty() {
            let _ = writeln!(
                out,
                "Unavailable sensors: {}",
                self.coverage.unavailable_sensors.join(", ")
            );
        }
        let _ = writeln!(
            out,
            "Baseline: {} ({} candidates) — {}",
            self.baseline.strategy.label(),
            self.baseline.candidate_sample_count,
            self.baseline.rationale
        );
        if let Some(target) = &self.target_measurements {
            let _ = writeln!(
                out,
                "Incident reading: {} ms  |  Health: {}  |  Lens: {}",
                target.timestamp_ms,
                target.health.label(),
                target.effective_lens.label()
            );
            if let (Some(title), Some(detail)) = (&target.anomaly_title, &target.anomaly_detail) {
                let _ = writeln!(out, "Primary diagnosis: {title} — {detail}");
            }
        }
    }

    fn write_summary_deltas(&self, out: &mut String) {
        if self.deltas.is_empty() {
            return;
        }
        let _ = writeln!(out, "\nMetric deltas:");
        for d in &self.deltas {
            match (d.baseline, d.delta) {
                (Some(base), Some(diff)) => {
                    let _ = writeln!(
                        out,
                        "  {}: {:.1} -> {:.1} {} ({:+.1} {})",
                        d.metric, base, d.target, d.unit, diff, d.unit
                    );
                }
                _ => {
                    let _ = writeln!(
                        out,
                        "  {}: {:.1} {} (baseline unavailable)",
                        d.metric, d.target, d.unit
                    );
                }
            }
        }
    }

    fn write_summary_workloads(&self, out: &mut String) {
        if self.workloads.is_empty() {
            return;
        }
        let _ = writeln!(out, "\nAssociated workloads (redacted):");
        for wl in &self.workloads {
            let _ = writeln!(
                out,
                "  {} [{}] {} ({} procs): CPU {:.1}%, RSS {:.1} {}, VRAM {:.1} {}, I/O {:.1} {} — {}",
                wl.workload_alias,
                wl.bucket.label(),
                wl.application,
                wl.proc_count,
                wl.cpu.value,
                wl.rss.value,
                wl.rss.unit,
                wl.vram.value,
                wl.vram.unit,
                wl.io_rate.value,
                wl.io_rate.unit,
                wl.note
            );
        }
    }

    fn write_summary_notes_and_markers(&self, out: &mut String) {
        if !self.contradictory_evidence.is_empty() {
            let _ = writeln!(out, "\nContradictory evidence:");
            for item in &self.contradictory_evidence {
                let _ = writeln!(out, "  - {}: {}", item.summary, item.detail);
            }
        }
        if !self.uncertainties.is_empty() {
            let _ = writeln!(out, "\nUncertainties:");
            for item in &self.uncertainties {
                let _ = writeln!(out, "  - {}: {}", item.summary, item.detail);
            }
        }
        if self.task_markers.present {
            let _ = writeln!(
                out,
                "\nTask markers ({} shown, {} text omitted, {} malformed rejected, {} flood dropped):",
                self.task_markers.markers.len(),
                self.task_markers.omitted_text_count,
                self.task_markers.rejected_malformed_count,
                self.task_markers.dropped_flood_count
            );
            for mk in &self.task_markers.markers {
                let dur = mk
                    .duration_ms
                    .map_or_else(String::new, |ms| format!(" ({ms} ms)"));
                let note = mk
                    .approved_summary
                    .as_deref()
                    .map_or_else(String::new, |s| format!(" — {s}"));
                let _ = writeln!(
                    out,
                    "  [{} ms{dur}] {} {} ({} / {}){note}",
                    mk.timestamp_ms,
                    mk.producer,
                    mk.kind.label(),
                    mk.scope,
                    mk.task_alias
                );
            }
        }
    }
}

/// Atomically writes a redacted incident report JSON file (`0o600` on Unix) while rejecting symlinks.
///
/// # Errors
/// Returns [`ReportError`] if validation, size limits, parent creation, symlink checks, or I/O fail.
pub fn save_incident_report_file(
    path: &Path,
    report: &IncidentReport,
) -> Result<usize, ReportError> {
    let payload = report.to_json_pretty()?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(ReportError::Io(String::from(
                "refusing to write incident report through a symlink",
            )));
        }
        if meta.is_dir() {
            return Err(ReportError::Io(String::from(
                "report export path points to a directory",
            )));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| ReportError::Io(err.to_string()))?;

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let file_name = path.file_name().map_or_else(
        || String::from("report.json"),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp_path = parent.join(format!(".{file_name}.{stamp}.{seq}.tmp"));

    let mut open_opts = OpenOptions::new();
    let _ = open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = open_opts.mode(0o600);
    }

    let write_res = (|| -> Result<(), ReportError> {
        let mut file = open_opts
            .open(&tmp_path)
            .map_err(|err| ReportError::Io(err.to_string()))?;
        file.write_all(payload.as_bytes())
            .map_err(|err| ReportError::Io(err.to_string()))?;
        file.write_all(b"\n")
            .map_err(|err| ReportError::Io(err.to_string()))?;
        file.sync_all()
            .map_err(|err| ReportError::Io(err.to_string()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ReportError::Io(err.to_string()));
    }

    Ok(payload.len().saturating_add(1))
}

/// Reads and strictly validates an offline redacted incident report file (bounded to 512 KiB).
///
/// # Errors
/// Returns [`ReportError`] if the file cannot be read, exceeds 512 KiB, or fails schema validation.
pub fn load_incident_report_file(path: &Path) -> Result<IncidentReport, ReportError> {
    let file = File::open(path).map_err(|err| ReportError::Io(err.to_string()))?;
    let mut buf = Vec::new();
    file.take((MAX_REPORT_JSON_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| ReportError::Io(err.to_string()))?;
    if buf.len() > MAX_REPORT_JSON_BYTES {
        return Err(ReportError::SizeLimitExceeded {
            bytes: buf.len(),
            limit: MAX_REPORT_JSON_BYTES,
        });
    }
    let raw = String::from_utf8(buf)
        .map_err(|err| ReportError::Codec(format!("report file is not valid UTF-8: {err}")))?;
    IncidentReport::from_json_str(&raw)
}

fn build_empty_report(
    options: ReportBuildOptions,
    requested_range: RequestedRange,
    markers: Option<&TaskMarkerStore>,
    history_capacity: usize,
) -> IncidentReport {
    let mut redacted_items_count = 0_usize;
    let task_markers = build_redacted_markers(
        markers,
        options.from_ms.unwrap_or(0),
        options.to_ms.unwrap_or(u64::MAX),
        &mut redacted_items_count,
    );
    IncidentReport {
        schema: String::from(REPORT_SCHEMA_ID),
        schema_version: REPORT_SCHEMA_VERSION,
        exported_by: format!("baro {BARO_VERSION}"),
        redaction: RedactionSummary::strict_default(redacted_items_count),
        host_alias: options.host_alias,
        host_context: None,
        requested_range,
        observed_range: ObservedRange {
            start_ms: None,
            end_ms: None,
            duration_ms: 0,
            retained_earliest_ms: None,
            retained_latest_ms: None,
        },
        coverage: HistoryCoverage {
            status: CoverageStatus::Unavailable,
            sample_count: 0,
            expected_sample_count: 0,
            compacted_frame_count: 0,
            total_omitted_processes: 0,
            expired_before_retention: false,
            missing_after_retention: false,
            sampling_gaps: Vec::new(),
            unavailable_sensors: vec![String::from("all_telemetry")],
        },
        baseline: BaselineSelection {
            strategy: BaselineStrategy::Unavailable,
            period_start_ms: None,
            period_end_ms: None,
            candidate_sample_count: 0,
            selected_timestamp_ms: None,
            selected_health: None,
            rationale: String::from("No retained telemetry frames were available."),
        },
        baseline_measurements: None,
        target_measurements: None,
        deltas: Vec::new(),
        workloads: Vec::new(),
        contradictory_evidence: Vec::new(),
        uncertainties: vec![UncertaintyNote {
            code: String::from("no_retained_samples"),
            summary: String::from("No retained samples available"),
            detail: String::from(
                "Zero snapshots were retained for this host when the report was generated.",
            ),
        }],
        provenance: ReplayProvenance {
            source_kind: options.source_kind,
            reproducible_offline: true,
            baro_version: String::from(BARO_VERSION),
            cadence_ms: None,
            history_capacity_frames: history_capacity,
            history_retained_frames: 0,
            replay_hint: sanitize_inline_text(
                options
                    .replay_hint
                    .as_deref()
                    .unwrap_or("baro report inspect <report-file.json>"),
                128,
            ),
        },
        timeline: Vec::new(),
        task_markers,
    }
}

fn build_expired_window_report(
    ordered: &[&SystemSnapshot],
    options: ReportBuildOptions,
    requested_range: RequestedRange,
    markers: Option<&TaskMarkerStore>,
    cadence_ms: Option<u64>,
    history_capacity: usize,
    retention_flags: (bool, bool),
) -> IncidentReport {
    let (expired_before_retention, missing_after_retention) = retention_flags;
    let earliest = ordered.first().map(|s| s.timestamp_ms);
    let latest = ordered.last().map(|s| s.timestamp_ms);
    let mut redacted_items_count = 1_usize;
    let task_markers = build_redacted_markers(
        markers,
        options.from_ms.unwrap_or(0),
        options.to_ms.unwrap_or(u64::MAX),
        &mut redacted_items_count,
    );
    let status = if expired_before_retention {
        CoverageStatus::Expired
    } else {
        CoverageStatus::Unavailable
    };
    let mut uncertainties = vec![UncertaintyNote {
        code: String::from("requested_window_outside_retention"),
        summary: String::from("Requested range fell outside retained ring buffer"),
        detail: format!(
            "Retained snapshots span {earliest:?}..={latest:?} ms; zero frames overlapped the requested range."
        ),
    }];
    append_marker_uncertainties(&task_markers, &mut uncertainties);

    let host_context = ordered.last().map(|snap| RedactedHostContext {
        os_name: sanitize_inline_text(&snap.host.os_name, 32),
        logical_cores: snap.host.logical_cores,
        hardware_summary: sanitize_inline_text(&snap.host.hardware_summary, 96),
    });

    IncidentReport {
        schema: String::from(REPORT_SCHEMA_ID),
        schema_version: REPORT_SCHEMA_VERSION,
        exported_by: format!("baro {BARO_VERSION}"),
        redaction: RedactionSummary::strict_default(redacted_items_count),
        host_alias: options.host_alias,
        host_context,
        requested_range,
        observed_range: ObservedRange {
            start_ms: None,
            end_ms: None,
            duration_ms: 0,
            retained_earliest_ms: earliest,
            retained_latest_ms: latest,
        },
        coverage: HistoryCoverage {
            status,
            sample_count: 0,
            expected_sample_count: 0,
            compacted_frame_count: 0,
            total_omitted_processes: 0,
            expired_before_retention,
            missing_after_retention,
            sampling_gaps: Vec::new(),
            unavailable_sensors: Vec::new(),
        },
        baseline: BaselineSelection {
            strategy: BaselineStrategy::Unavailable,
            period_start_ms: None,
            period_end_ms: None,
            candidate_sample_count: 0,
            selected_timestamp_ms: None,
            selected_health: None,
            rationale: String::from("Target range expired or had no overlapping retained frames."),
        },
        baseline_measurements: None,
        target_measurements: None,
        deltas: Vec::new(),
        workloads: Vec::new(),
        contradictory_evidence: Vec::new(),
        uncertainties,
        provenance: ReplayProvenance {
            source_kind: options.source_kind,
            reproducible_offline: true,
            baro_version: String::from(BARO_VERSION),
            cadence_ms,
            history_capacity_frames: history_capacity,
            history_retained_frames: ordered.len(),
            replay_hint: sanitize_inline_text(
                options
                    .replay_hint
                    .as_deref()
                    .unwrap_or("baro report inspect <report-file.json>"),
                128,
            ),
        },
        timeline: Vec::new(),
        task_markers,
    }
}

fn select_target_index(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    target_ms: Option<u64>,
    requested_lens: Lens,
) -> usize {
    if let Some(ts) = target_ms {
        return window_indices
            .iter()
            .copied()
            .min_by_key(|&idx| {
                ordered
                    .get(idx)
                    .map_or(u64::MAX, |s| s.timestamp_ms.abs_diff(ts))
            })
            .unwrap_or_else(|| window_indices.last().copied().unwrap_or(0));
    }
    let peak_spike = window_indices
        .iter()
        .copied()
        .filter(|&idx| {
            ordered
                .get(idx)
                .is_some_and(|s| evaluate(s, requested_lens).health != HealthState::Healthy)
        })
        .max_by(|&a, &b| {
            let sa = ordered.get(a).map_or(0.0, |s| composite_pressure(s));
            let sb = ordered.get(b).map_or(0.0, |s| composite_pressure(s));
            sa.total_cmp(&sb).then_with(|| a.cmp(&b))
        });
    peak_spike.unwrap_or_else(|| window_indices.last().copied().unwrap_or(0))
}

fn select_baseline(
    ordered: &[&SystemSnapshot],
    target_idx: usize,
    pinned_baseline_ms: Option<u64>,
    requested_lens: Lens,
    cadence_ms: Option<u64>,
) -> (BaselineSelection, Option<usize>) {
    if let Some(pin_ts) = pinned_baseline_ms {
        return select_pinned_baseline(ordered, pin_ts, requested_lens);
    }
    if target_idx == 0 {
        return (
            BaselineSelection {
                strategy: BaselineStrategy::Unavailable,
                period_start_ms: None,
                period_end_ms: None,
                candidate_sample_count: 0,
                selected_timestamp_ms: None,
                selected_health: None,
                rationale: String::from(
                    "No earlier snapshot precedes the selected incident reading.",
                ),
            },
            None,
        );
    }

    if let Some(found) =
        select_preceding_healthy_baseline(ordered, target_idx, requested_lens, cadence_ms)
    {
        return found;
    }

    let preceding: Vec<usize> = (0..target_idx).collect();
    let chosen = preceding
        .iter()
        .copied()
        .min_by(|&a, &b| {
            let sa = ordered.get(a).map_or(f64::MAX, |s| composite_pressure(s));
            let sb = ordered.get(b).map_or(f64::MAX, |s| composite_pressure(s));
            sa.total_cmp(&sb).then_with(|| a.cmp(&b))
        })
        .unwrap_or(0);
    let snap = ordered.get(chosen).copied();
    let health = snap.map(|s| evaluate(s, requested_lens).health);
    (
        BaselineSelection {
            strategy: BaselineStrategy::FallbackLowestPressure,
            period_start_ms: ordered.first().map(|s| s.timestamp_ms),
            period_end_ms: ordered
                .get(target_idx.saturating_sub(1))
                .map(|s| s.timestamp_ms),
            candidate_sample_count: preceding.len(),
            selected_timestamp_ms: snap.map(|s| s.timestamp_ms),
            selected_health: health,
            rationale: String::from(
                "No preceding healthy period existed; fell back to lowest-pressure earlier sample.",
            ),
        },
        Some(chosen),
    )
}

fn select_pinned_baseline(
    ordered: &[&SystemSnapshot],
    pin_ts: u64,
    requested_lens: Lens,
) -> (BaselineSelection, Option<usize>) {
    let earliest = ordered.first().map_or(0, |s| s.timestamp_ms);
    let latest = ordered.last().map_or(0, |s| s.timestamp_ms);
    if pin_ts < earliest || pin_ts > latest {
        return (
            BaselineSelection {
                strategy: BaselineStrategy::Unavailable,
                period_start_ms: None,
                period_end_ms: None,
                candidate_sample_count: 0,
                selected_timestamp_ms: None,
                selected_health: None,
                rationale: format!(
                    "Pinned baseline {pin_ts} ms falls outside retained history ({earliest}..={latest} ms)."
                ),
            },
            None,
        );
    }
    let chosen = ordered
        .iter()
        .enumerate()
        .min_by_key(|(_, s)| s.timestamp_ms.abs_diff(pin_ts))
        .map(|(i, _)| i);
    if let Some(idx) = chosen
        && let Some(snap) = ordered.get(idx)
    {
        let health = evaluate(snap, requested_lens).health;
        return (
            BaselineSelection {
                strategy: BaselineStrategy::ExplicitPin,
                period_start_ms: Some(snap.timestamp_ms),
                period_end_ms: Some(snap.timestamp_ms),
                candidate_sample_count: 1,
                selected_timestamp_ms: Some(snap.timestamp_ms),
                selected_health: Some(health),
                rationale: format!(
                    "Explicitly pinned baseline reading at {} ms.",
                    snap.timestamp_ms
                ),
            },
            Some(idx),
        );
    }
    (
        BaselineSelection {
            strategy: BaselineStrategy::Unavailable,
            period_start_ms: None,
            period_end_ms: None,
            candidate_sample_count: 0,
            selected_timestamp_ms: None,
            selected_health: None,
            rationale: String::from("Pinned baseline reading could not be resolved."),
        },
        None,
    )
}

fn select_preceding_healthy_baseline(
    ordered: &[&SystemSnapshot],
    target_idx: usize,
    requested_lens: Lens,
    cadence_ms: Option<u64>,
) -> Option<(BaselineSelection, Option<usize>)> {
    let gap_threshold = cadence_ms.unwrap_or(1_000).saturating_mul(3).max(5_000);
    let mut cursor = target_idx.saturating_sub(1);
    while cursor > 0 {
        if ordered
            .get(cursor)
            .is_some_and(|s| evaluate(s, requested_lens).health == HealthState::Healthy)
        {
            break;
        }
        cursor = cursor.saturating_sub(1);
    }
    if ordered
        .get(cursor)
        .is_none_or(|s| evaluate(s, requested_lens).health != HealthState::Healthy)
    {
        return None;
    }

    let healthy_end = cursor;
    let mut healthy_start = healthy_end;
    while healthy_start > 0 && healthy_end - healthy_start + 1 < MAX_BASELINE_WINDOW_FRAMES {
        let prev = healthy_start - 1;
        let (Some(p_snap), Some(c_snap)) = (ordered.get(prev), ordered.get(healthy_start)) else {
            break;
        };
        let delta = c_snap.timestamp_ms.saturating_sub(p_snap.timestamp_ms);
        if delta > gap_threshold || evaluate(p_snap, requested_lens).health != HealthState::Healthy
        {
            break;
        }
        healthy_start = prev;
    }
    let candidates: Vec<usize> = (healthy_start..=healthy_end).collect();
    let chosen = pick_median_representative(ordered, &candidates);
    let selected_ts = ordered.get(chosen).map(|s| s.timestamp_ms);
    let strategy = if candidates.len() == 1 && target_idx <= 2 {
        BaselineStrategy::ShortHistoryEarliest
    } else {
        BaselineStrategy::PrecedingContiguousHealthy
    };
    Some((
        BaselineSelection {
            strategy,
            period_start_ms: ordered.get(healthy_start).map(|s| s.timestamp_ms),
            period_end_ms: ordered.get(healthy_end).map(|s| s.timestamp_ms),
            candidate_sample_count: candidates.len(),
            selected_timestamp_ms: selected_ts,
            selected_health: Some(HealthState::Healthy),
            rationale: format!(
                "Selected representative reading at {} ms from {} contiguous healthy samples.",
                selected_ts.unwrap_or(0),
                candidates.len()
            ),
        },
        Some(chosen),
    ))
}

fn pick_median_representative(ordered: &[&SystemSnapshot], candidates: &[usize]) -> usize {
    let mut scored: Vec<(usize, f64)> = candidates
        .iter()
        .copied()
        .map(|idx| {
            let score = ordered.get(idx).map_or(0.0, |s| {
                f64::from(s.cpu.total_pct.value())
                    + f64::from(s.memory.pressure_pct.value())
                    + f64::from(s.storage.busy_pct.value())
                    + composite_pressure(s)
            });
            (idx, score)
        })
        .collect();
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored
        .get(scored.len() / 2)
        .map_or_else(|| candidates.first().copied().unwrap_or(0), |&(idx, _)| idx)
}

struct GpuSummaryValues {
    max_busy: Option<MeasuredValue>,
    vram_used: Option<MeasuredValue>,
    vram_total: Option<MeasuredValue>,
    max_temp: Option<MeasuredValue>,
    total_power: Option<MeasuredValue>,
}

fn extract_gpu_summary(snap: &SystemSnapshot) -> GpuSummaryValues {
    let max_busy = snap
        .gpus
        .iter()
        .map(|g| f64::from(g.busy_pct.value()))
        .reduce(f64::max)
        .map(|v| MeasuredValue::new(v, "%"));
    let vram_used = (!snap.gpus.is_empty()).then(|| {
        let bytes: u64 = snap.gpus.iter().map(|g| g.vram_used.as_u64()).sum();
        MeasuredValue::new(bytes as f64 / BYTES_PER_MIB, "MiB")
    });
    let vram_total = (!snap.gpus.is_empty()).then(|| {
        let bytes: u64 = snap.gpus.iter().map(|g| g.vram_total.as_u64()).sum();
        MeasuredValue::new(bytes as f64 / BYTES_PER_MIB, "MiB")
    });
    let max_temp = snap
        .gpus
        .iter()
        .filter_map(|g| g.junction_temp_c.or(g.temp_c).map(|t| f64::from(t.value())))
        .reduce(f64::max)
        .map(|v| MeasuredValue::new(v, "degC"));
    let power_sum: f64 = snap
        .gpus
        .iter()
        .filter_map(|g| g.power_w.map(|w| f64::from(w.value())))
        .sum();
    let total_power = snap
        .gpus
        .iter()
        .any(|g| g.power_w.is_some())
        .then(|| MeasuredValue::new(power_sum, "W"));
    GpuSummaryValues {
        max_busy,
        vram_used,
        vram_total,
        max_temp,
        total_power,
    }
}

fn mib_value(bytes: u64) -> MeasuredValue {
    MeasuredValue::new(bytes as f64 / BYTES_PER_MIB, "MiB")
}

fn mib_rate_value(bytes_per_sec: u64) -> MeasuredValue {
    MeasuredValue::new(bytes_per_sec as f64 / BYTES_PER_MIB, "MiB/s")
}

fn extract_measurements(snap: &SystemSnapshot, eval: &EvaluatedView) -> IncidentMeasurements {
    let gpu = extract_gpu_summary(snap);

    IncidentMeasurements {
        timestamp_ms: snap.timestamp_ms,
        health: eval.health,
        effective_lens: eval.effective_lens,
        subsystems: eval.subsystems,
        anomaly_title: eval.anomaly.as_ref().map(|a| a.title.clone()),
        anomaly_detail: eval
            .anomaly
            .as_ref()
            .map(|a| sanitize_inline_text(&a.detail, 160)),
        cpu_total: MeasuredValue::new(f64::from(snap.cpu.total_pct.value()), "%"),
        cpu_run_queue: MeasuredValue::new(f64::from(snap.cpu.run_queue_len), "count"),
        cpu_psi_some10: snap
            .cpu
            .psi
            .map(|p| MeasuredValue::new(f64::from(p.primary_some().value()), "%")),
        cpu_psi_full10: snap
            .cpu
            .psi
            .map(|p| MeasuredValue::new(f64::from(p.full_avg10.value()), "%")),
        cpu_temp: snap
            .cpu
            .temp_c
            .map(|t| MeasuredValue::new(f64::from(t.value()), "degC")),
        cpu_power: snap
            .cpu
            .power_w
            .map(|w| MeasuredValue::new(f64::from(w.value()), "W")),
        memory_used: MeasuredValue::new(f64::from(snap.memory.used_pct.value()), "%"),
        memory_available: mib_value(snap.memory.available.as_u64()),
        memory_total: mib_value(snap.memory.total.as_u64()),
        memory_active_anon: mib_value(snap.memory.active_anon.as_u64()),
        memory_cache: mib_value(snap.memory.cache.as_u64()),
        memory_swap_used: mib_value(snap.memory.swap_used.as_u64()),
        memory_pressure: MeasuredValue::new(f64::from(snap.memory.pressure_pct.value()), "%"),
        memory_psi_some10: snap
            .memory
            .psi
            .map(|p| MeasuredValue::new(f64::from(p.primary_some().value()), "%")),
        memory_psi_full10: snap
            .memory
            .psi
            .map(|p| MeasuredValue::new(f64::from(p.full_avg10.value()), "%")),
        gpu_count: snap.gpus.len(),
        gpu_max_busy: gpu.max_busy,
        gpu_total_vram_used: gpu.vram_used,
        gpu_total_vram_total: gpu.vram_total,
        gpu_max_temp: gpu.max_temp,
        gpu_total_power: gpu.total_power,
        gpu_any_throttled: snap.gpus.iter().any(|g| g.throttled),
        storage_read_rate: mib_rate_value(snap.storage.read_bytes_per_sec),
        storage_write_rate: mib_rate_value(snap.storage.write_bytes_per_sec),
        storage_busy: MeasuredValue::new(f64::from(snap.storage.busy_pct.value()), "%"),
        storage_await: MeasuredValue::new(f64::from(snap.storage.await_ms.value()), "ms"),
        storage_psi_some10: snap
            .storage
            .psi
            .map(|p| MeasuredValue::new(f64::from(p.primary_some().value()), "%")),
        storage_psi_full10: snap
            .storage
            .psi
            .map(|p| MeasuredValue::new(f64::from(p.full_avg10.value()), "%")),
        network_recv_rate: mib_rate_value(snap.network.recv_bytes_per_sec),
        network_send_rate: mib_rate_value(snap.network.send_bytes_per_sec),
        network_drops_rate: MeasuredValue::new(snap.network.drops_per_sec as f64, "count/s"),
        network_errs_rate: MeasuredValue::new(snap.network.errs_per_sec as f64, "count/s"),
        frame_frametime: snap
            .frame
            .as_ref()
            .map(|f| MeasuredValue::new(f64::from(f.frametime_ms.value()), "ms")),
        frame_gpu_busy: snap
            .frame
            .as_ref()
            .map(|f| MeasuredValue::new(f64::from(f.gpu_busy_ms.value()), "ms")),
        frame_one_pct_low: snap
            .frame
            .as_ref()
            .map(|f| MeasuredValue::new(f64::from(f.one_pct_low_fps.value()), "fps")),
        total_power: eval
            .total_power_w
            .map(|w| MeasuredValue::new(f64::from(w.value()), "W")),
        compacted_omitted_procs: snap.compacted_omitted_procs,
    }
}

fn compute_deltas(
    baseline: Option<&IncidentMeasurements>,
    target: &IncidentMeasurements,
) -> Vec<MetricDelta> {
    let mut deltas = vec![
        make_delta(
            "cpu.total",
            "%",
            baseline.map(|b| b.cpu_total.value),
            target.cpu_total.value,
        ),
        make_delta(
            "memory.used",
            "%",
            baseline.map(|b| b.memory_used.value),
            target.memory_used.value,
        ),
        make_delta(
            "memory.pressure",
            "%",
            baseline.map(|b| b.memory_pressure.value),
            target.memory_pressure.value,
        ),
        make_delta(
            "storage.busy",
            "%",
            baseline.map(|b| b.storage_busy.value),
            target.storage_busy.value,
        ),
        make_delta(
            "storage.await",
            "ms",
            baseline.map(|b| b.storage_await.value),
            target.storage_await.value,
        ),
        make_delta(
            "storage.read_rate",
            "MiB/s",
            baseline.map(|b| b.storage_read_rate.value),
            target.storage_read_rate.value,
        ),
        make_delta(
            "network.drops_rate",
            "count/s",
            baseline.map(|b| b.network_drops_rate.value),
            target.network_drops_rate.value,
        ),
    ];

    if let Some(gpu_busy) = &target.gpu_max_busy {
        deltas.push(make_delta(
            "gpu.max_busy",
            "%",
            baseline.and_then(|b| b.gpu_max_busy.as_ref().map(|v| v.value)),
            gpu_busy.value,
        ));
    }
    if let Some(io_some) = &target.storage_psi_some10 {
        deltas.push(make_delta(
            "storage.psi_some10",
            "%",
            baseline.and_then(|b| b.storage_psi_some10.as_ref().map(|v| v.value)),
            io_some.value,
        ));
    }
    if let Some(ft) = &target.frame_frametime {
        deltas.push(make_delta(
            "frame.frametime",
            "ms",
            baseline.and_then(|b| b.frame_frametime.as_ref().map(|v| v.value)),
            ft.value,
        ));
    }
    if let Some(power) = &target.total_power {
        deltas.push(make_delta(
            "power.total",
            "W",
            baseline.and_then(|b| b.total_power.as_ref().map(|v| v.value)),
            power.value,
        ));
    }
    deltas
}

fn make_delta(
    metric: &'static str,
    unit: &'static str,
    baseline: Option<f64>,
    target: f64,
) -> MetricDelta {
    let target_r = round3(target);
    match baseline {
        Some(base_raw) => {
            let base = round3(base_raw);
            let diff = round3(target_r - base);
            let direction = if diff > 0.05 {
                DeltaDirection::Increased
            } else if diff < -0.05 {
                DeltaDirection::Decreased
            } else {
                DeltaDirection::Unchanged
            };
            MetricDelta {
                metric: String::from(metric),
                unit: String::from(unit),
                baseline: Some(base),
                target: target_r,
                delta: Some(diff),
                direction,
            }
        }
        None => MetricDelta {
            metric: String::from(metric),
            unit: String::from(unit),
            baseline: None,
            target: target_r,
            delta: None,
            direction: DeltaDirection::Unavailable,
        },
    }
}

fn build_redacted_workloads(
    baseline_snap: Option<&SystemSnapshot>,
    baseline_eval: Option<&EvaluatedView>,
    target_snap: &SystemSnapshot,
    target_eval: &EvaluatedView,
    redacted_items_count: &mut usize,
) -> Vec<WorkloadAssociation> {
    let target_groups = classify_historical(
        group_workloads(&target_snap.processes),
        target_eval.pressure_context,
    );
    let baseline_map: HashMap<String, StabilizedWorkload> = baseline_snap
        .zip(baseline_eval)
        .map_or_default(|(snap, ev)| {
            classify_historical(group_workloads(&snap.processes), ev.pressure_context)
                .into_iter()
                .map(|w| (w.group.id.clone(), w))
                .collect()
        });

    let compacted = target_snap.compacted_omitted_procs > 0;
    let mut out = Vec::with_capacity(target_groups.len().min(MAX_REPORT_WORKLOADS));

    for (idx, item) in target_groups
        .into_iter()
        .take(MAX_REPORT_WORKLOADS)
        .enumerate()
    {
        let base = baseline_map.get(&item.group.id);
        let path_redacted = !item.group.directory.is_empty() && item.group.directory != "-";
        let private_id_redacted = true;
        if path_redacted {
            *redacted_items_count = redacted_items_count.saturating_add(1);
        }
        // Count omitted process command lines + private PIDs/group IDs.
        *redacted_items_count = redacted_items_count
            .saturating_add(item.group.members.len())
            .saturating_add(1);

        let cpu_val = f64::from(item.group.cpu_pct.value());
        let rss_mib = item.group.rss.as_u64() as f64 / BYTES_PER_MIB;
        let vram_mib = item.group.vram.as_u64() as f64 / BYTES_PER_MIB;
        let io_mib = item.group.io_bytes_per_sec as f64 / BYTES_PER_MIB;

        let cpu_delta_pp = base.map(|b| round3(cpu_val - f64::from(b.group.cpu_pct.value())));
        let rss_delta_mib =
            base.map(|b| round3(rss_mib - (b.group.rss.as_u64() as f64 / BYTES_PER_MIB)));
        let vram_delta_mib =
            base.map(|b| round3(vram_mib - (b.group.vram.as_u64() as f64 / BYTES_PER_MIB)));
        let io_delta_mib_per_sec =
            base.map(|b| round3(io_mib - (b.group.io_bytes_per_sec as f64 / BYTES_PER_MIB)));

        let (association_strength, note) =
            classify_workload_association(&item, target_eval.pressure_context.domain, compacted);

        out.push(WorkloadAssociation {
            workload_alias: format!("workload-{}", idx + 1),
            application: sanitize_app_basename(&item.group.label),
            bucket: item.bucket,
            proc_count: item.group.proc_count,
            cpu: MeasuredValue::new(cpu_val, "%"),
            cpu_delta_pp,
            rss: MeasuredValue::new(rss_mib, "MiB"),
            rss_delta_mib,
            vram: MeasuredValue::new(vram_mib, "MiB"),
            vram_delta_mib,
            io_rate: MeasuredValue::new(io_mib, "MiB/s"),
            io_delta_mib_per_sec,
            path_redacted,
            private_id_redacted,
            association_strength,
            note,
        });
    }
    out
}

fn classify_workload_association(
    item: &StabilizedWorkload,
    domain: PressureDomain,
    compacted: bool,
) -> (AssociationStrength, String) {
    if item.bucket == AttentionBucket::Pressured {
        let domain_text = match domain {
            PressureDomain::Cpu => "CPU saturation",
            PressureDomain::Memory => "memory pressure",
            PressureDomain::Gpu => "GPU pressure",
            PressureDomain::Io => "storage I/O pressure",
            PressureDomain::None => "system pressure",
        };
        if compacted {
            return (
                AssociationStrength::UncertainCompacted,
                format!(
                    "Elevated during {domain_text}; aged frame omitted lower-ranked processes (correlational)"
                ),
            );
        }
        return (
            AssociationStrength::PrimaryDomainActor,
            format!(
                "Co-occurring elevated load during {domain_text} (correlational, not sole proof)"
            ),
        );
    }
    if item.bucket == AttentionBucket::Active {
        let strength = if compacted {
            AssociationStrength::UncertainCompacted
        } else {
            AssociationStrength::ConcurrentElevated
        };
        return (
            strength,
            String::from(
                "Active during the incident window without crossing primary domain actor threshold",
            ),
        );
    }
    (
        AssociationStrength::Background,
        String::from("Background workload during the incident window"),
    )
}

fn build_coverage(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    target_snap: &SystemSnapshot,
    cadence_ms: Option<u64>,
    expired_before_retention: bool,
    missing_after_retention: bool,
) -> HistoryCoverage {
    let mut compacted_frame_count = 0_usize;
    let mut total_omitted_processes = 0_u64;
    let mut sampling_gaps = Vec::new();
    let gap_threshold = cadence_ms.unwrap_or(1_000).saturating_mul(3).max(5_000);

    let mut prev_ts: Option<u64> = None;
    for &idx in window_indices {
        let Some(snap) = ordered.get(idx) else {
            continue;
        };
        if snap.compacted_omitted_procs > 0 {
            compacted_frame_count = compacted_frame_count.saturating_add(1);
            total_omitted_processes =
                total_omitted_processes.saturating_add(u64::from(snap.compacted_omitted_procs));
        }
        if let Some(prev) = prev_ts {
            let delta = snap.timestamp_ms.saturating_sub(prev);
            if delta > gap_threshold && sampling_gaps.len() < MAX_REPORT_GAPS {
                sampling_gaps.push(SamplingGap {
                    from_ms: prev,
                    to_ms: snap.timestamp_ms,
                    gap_ms: delta,
                });
            }
        }
        prev_ts = Some(snap.timestamp_ms);
    }

    let expected_sample_count = match (
        window_indices.first().and_then(|&i| ordered.get(i)),
        window_indices.last().and_then(|&i| ordered.get(i)),
        cadence_ms,
    ) {
        (Some(first), Some(last), Some(step)) if step > 0 => {
            let span = last.timestamp_ms.saturating_sub(first.timestamp_ms);
            usize::try_from(span / step)
                .unwrap_or(window_indices.len())
                .saturating_add(1)
        }
        _ => window_indices.len(),
    };

    let mut unavailable_sensors = Vec::new();
    if target_snap.cpu.psi.is_none() {
        unavailable_sensors.push(String::from("cpu.psi"));
    }
    if target_snap.cpu.temp_c.is_none() {
        unavailable_sensors.push(String::from("cpu.temp_c"));
    }
    if target_snap.cpu.power_w.is_none() {
        unavailable_sensors.push(String::from("cpu.power_w"));
    }
    if target_snap.memory.psi.is_none() {
        unavailable_sensors.push(String::from("memory.psi"));
    }
    if target_snap.storage.psi.is_none() {
        unavailable_sensors.push(String::from("storage.psi"));
    }
    if target_snap.gpus.is_empty() {
        unavailable_sensors.push(String::from("gpu"));
    }
    if target_snap.frame.is_none() {
        unavailable_sensors.push(String::from("frame_pacing"));
    }

    let status = if expired_before_retention {
        CoverageStatus::PartiallyExpired
    } else if compacted_frame_count > 0 {
        CoverageStatus::PartialCompacted
    } else if window_indices.len() < 3 || !sampling_gaps.is_empty() || missing_after_retention {
        CoverageStatus::Sparse
    } else {
        CoverageStatus::Complete
    };

    HistoryCoverage {
        status,
        sample_count: window_indices.len(),
        expected_sample_count,
        compacted_frame_count,
        total_omitted_processes,
        expired_before_retention,
        missing_after_retention,
        sampling_gaps,
        unavailable_sensors,
    }
}

fn build_redacted_timeline(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    cadence_ms: Option<u64>,
) -> Vec<RedactedTimelinePoint> {
    let total = window_indices.len();
    if total == 0 {
        return Vec::new();
    }
    let gap_threshold = cadence_ms.unwrap_or(1_000).saturating_mul(3).max(5_000);

    let chosen_indices: Vec<usize> = if total <= MAX_REPORT_TIMELINE_POINTS {
        window_indices.to_vec()
    } else {
        let mut sampled = Vec::with_capacity(MAX_REPORT_TIMELINE_POINTS);
        for bucket in 0..MAX_REPORT_TIMELINE_POINTS {
            let lo = (bucket * total) / MAX_REPORT_TIMELINE_POINTS;
            let hi = (((bucket + 1) * total) / MAX_REPORT_TIMELINE_POINTS)
                .max(lo + 1)
                .min(total);
            // Keep the highest-pressure snapshot in each bucket so spikes are never smoothed away.
            let best = (lo..hi)
                .filter_map(|pos| window_indices.get(pos).copied())
                .max_by(|&a, &b| {
                    let sa = ordered.get(a).map_or(0.0, |s| composite_pressure(s));
                    let sb = ordered.get(b).map_or(0.0, |s| composite_pressure(s));
                    sa.total_cmp(&sb).then_with(|| a.cmp(&b))
                });
            if let Some(idx) = best {
                sampled.push(idx);
            }
        }
        sampled
    };

    let mut out = Vec::with_capacity(chosen_indices.len());
    let mut prev_ts: Option<u64> = None;
    for idx in chosen_indices {
        let Some(snap) = ordered.get(idx) else {
            continue;
        };
        let ev = evaluate(snap, Lens::Auto);
        let gap_before_ms = prev_ts.and_then(|prev| {
            let delta = snap.timestamp_ms.saturating_sub(prev);
            (delta > gap_threshold).then_some(delta)
        });
        prev_ts = Some(snap.timestamp_ms);
        let gpu_max_busy_pct = snap
            .gpus
            .iter()
            .map(|g| round3(f64::from(g.busy_pct.value())))
            .reduce(f64::max);
        out.push(RedactedTimelinePoint {
            timestamp_ms: snap.timestamp_ms,
            health: ev.health,
            subsystems: ev.subsystems,
            cpu_pct: round3(f64::from(snap.cpu.total_pct.value())),
            memory_used_pct: round3(f64::from(snap.memory.used_pct.value())),
            memory_pressure_pct: round3(f64::from(snap.memory.pressure_pct.value())),
            gpu_max_busy_pct,
            frametime_ms: snap
                .frame
                .as_ref()
                .map(|f| round3(f64::from(f.frametime_ms.value()))),
            storage_busy_pct: round3(f64::from(snap.storage.busy_pct.value())),
            storage_await_ms: round3(f64::from(snap.storage.await_ms.value())),
            compacted: snap.compacted_omitted_procs > 0,
            gap_before_ms,
        });
    }
    out
}

fn build_redacted_markers(
    store: Option<&TaskMarkerStore>,
    start_ms: u64,
    end_ms: u64,
    redacted_items_count: &mut usize,
) -> TaskMarkersSection {
    let Some(store) = store else {
        return TaskMarkersSection::default();
    };
    let in_range = store.markers_in_range(start_ms, end_ms);
    let truncated_count = in_range.len().saturating_sub(MAX_REPORT_MARKERS);
    let mut task_aliases: HashMap<String, String> = HashMap::new();
    let mut scope_aliases: HashMap<String, String> = HashMap::new();
    let mut omitted_text_count = 0_usize;
    let mut markers = Vec::with_capacity(in_range.len().min(MAX_REPORT_MARKERS));

    for marker in in_range.into_iter().take(MAX_REPORT_MARKERS) {
        let task_alias =
            next_deterministic_alias(&mut task_aliases, marker.task_id.as_str(), "task");
        *redacted_items_count = redacted_items_count.saturating_add(1);

        let (scope, scope_redacted) =
            redact_marker_scope(marker.scope.as_str(), &mut scope_aliases);
        if scope_redacted {
            *redacted_items_count = redacted_items_count.saturating_add(1);
        }

        let (approved_summary, text_redacted) = redact_marker_text(marker);
        if text_redacted {
            omitted_text_count = omitted_text_count.saturating_add(1);
            *redacted_items_count = redacted_items_count.saturating_add(1);
        }

        let duration_ms = marker
            .end_timestamp_ms
            .map(|end| end.saturating_sub(marker.timestamp_ms));

        markers.push(RedactedTaskMarker {
            producer: marker.producer.as_str().to_owned(),
            scope,
            scope_redacted,
            task_alias,
            kind: marker.kind,
            timestamp_ms: marker.timestamp_ms,
            end_timestamp_ms: marker.end_timestamp_ms,
            duration_ms,
            approved_summary,
            text_redacted,
        });
    }

    let present = !markers.is_empty()
        || store.rejected_malformed_total() > 0
        || store.dropped_flood_total() > 0;
    TaskMarkersSection {
        present,
        markers,
        omitted_text_count,
        rejected_malformed_count: store.rejected_malformed_total(),
        dropped_flood_count: store.dropped_flood_total(),
        truncated_count,
    }
}

fn next_deterministic_alias(map: &mut HashMap<String, String>, raw: &str, prefix: &str) -> String {
    if let Some(existing) = map.get(raw) {
        return existing.clone();
    }
    let next = format!("{prefix}-{}", map.len() + 1);
    let _ = map.insert(raw.to_owned(), next.clone());
    next
}

fn redact_marker_scope(raw: &str, scope_aliases: &mut HashMap<String, String>) -> (String, bool) {
    if contains_private_token(raw) {
        let alias = next_deterministic_alias(scope_aliases, raw, "scope");
        (alias, true)
    } else {
        (raw.to_owned(), false)
    }
}

fn redact_marker_text(marker: &TaskMarker) -> (Option<String>, bool) {
    let Some(summary) = &marker.summary else {
        return (None, false);
    };
    if !marker.approved_for_export {
        return (None, true);
    }
    if contains_private_token(summary.as_str()) {
        // Even approved text never leaks paths, IPs, credentials, or URIs.
        return (None, true);
    }
    (Some(summary.as_str().to_owned()), false)
}

fn detect_contradictions(
    target_snap: &SystemSnapshot,
    target_eval: &EvaluatedView,
    workloads: &[WorkloadAssociation],
) -> Vec<ContradictoryEvidence> {
    let mut out = Vec::new();
    let subs = target_eval.subsystems;

    // 1. High CPU utilization without CPU saturation (USE method distinction).
    if target_snap.cpu.total_pct.value() >= 85.0 && subs.cpu == HealthState::Healthy {
        out.push(ContradictoryEvidence {
            code: String::from("high_cpu_without_saturation"),
            summary: String::from("High CPU utilization with healthy saturation"),
            detail: format!(
                "CPU busy reached {:.1}%, yet CPU pressure remained Healthy (work was active rather than stalled).",
                target_snap.cpu.total_pct.value()
            ),
        });
    }

    // 2. Non-healthy incident without any Pressured workload group.
    if target_eval.health != HealthState::Healthy
        && !workloads
            .iter()
            .any(|w| w.bucket == AttentionBucket::Pressured)
    {
        out.push(ContradictoryEvidence {
            code: String::from("pressure_without_pressured_workload"),
            summary: String::from("System pressure without a matching pressured workload"),
            detail: String::from(
                "Telemetry crossed a pressure or stall threshold, but no retained user-space workload crossed the domain actor threshold (possible kernel work, brief process exit, or aged compaction).",
            ),
        });
    }

    // 3. Competing simultaneous subsystem warnings.
    let mut degraded = Vec::new();
    if subs.cpu != HealthState::Healthy {
        degraded.push("CPU");
    }
    if subs.memory != HealthState::Healthy {
        degraded.push("Memory");
    }
    if subs.gpu != HealthState::Healthy {
        degraded.push("GPU");
    }
    if subs.storage != HealthState::Healthy {
        degraded.push("Storage");
    }
    if subs.network != HealthState::Healthy {
        degraded.push("Network");
    }
    if degraded.len() >= 2 {
        out.push(ContradictoryEvidence {
            code: String::from("competing_subsystem_warnings"),
            summary: String::from("Multiple subsystems pressured simultaneously"),
            detail: format!(
                "Simultaneous non-healthy states across {} prevent isolating one subsystem from a single frame alone.",
                degraded.join(", ")
            ),
        });
    }

    // 4. Network drops/errors without proven workload causation.
    if target_snap.network.drops_per_sec > 0 || target_snap.network.errs_per_sec > 0 {
        out.push(ContradictoryEvidence {
            code: String::from("network_drops_not_workload_causal"),
            summary: String::from("Network drop/error counters lack per-workload proof"),
            detail: format!(
                "Observed {}/s drops and {}/s errors; interface counters alone do not identify a responsible workload or end-to-end packet loss.",
                target_snap.network.drops_per_sec, target_snap.network.errs_per_sec
            ),
        });
    }

    out
}

fn collect_uncertainties(
    coverage: &HistoryCoverage,
    baseline: &BaselineSelection,
    target_snap: &SystemSnapshot,
    task_markers: &TaskMarkersSection,
    pinned_baseline_ms: Option<u64>,
    retained_earliest_ms: u64,
) -> Vec<UncertaintyNote> {
    let mut out = Vec::new();

    if coverage.expired_before_retention {
        out.push(UncertaintyNote {
            code: String::from("partial_expired_history"),
            summary: String::from("Part of requested history expired before retention"),
            detail: format!(
                "Ring buffer begins at {retained_earliest_ms} ms; earlier samples were already evicted."
            ),
        });
    }
    if coverage.compacted_frame_count > 0 || target_snap.compacted_omitted_procs > 0 {
        out.push(UncertaintyNote {
            code: String::from("aged_process_compaction"),
            summary: String::from("Aged frames omitted low-priority processes"),
            detail: format!(
                "{} frames in window were compacted ({} omitted process entries); secondary workloads may be incomplete.",
                coverage.compacted_frame_count, coverage.total_omitted_processes
            ),
        });
    }
    if !coverage.sampling_gaps.is_empty() {
        out.push(UncertaintyNote {
            code: String::from("sampling_gaps"),
            summary: String::from("Sampling discontinuities detected in window"),
            detail: format!(
                "Observed {} gap(s) exceeding 3x expected cadence; transient spikes inside gaps cannot be ruled out.",
                coverage.sampling_gaps.len()
            ),
        });
    }
    match baseline.strategy {
        BaselineStrategy::FallbackLowestPressure => {
            out.push(UncertaintyNote {
                code: String::from("no_healthy_baseline"),
                summary: String::from("No unconstrained healthy baseline preceded the incident"),
                detail: String::from(
                    "Deltas compare against the lowest-pressure prior frame rather than a confirmed healthy steady state.",
                ),
            });
        }
        BaselineStrategy::ShortHistoryEarliest | BaselineStrategy::Unavailable => {
            out.push(UncertaintyNote {
                code: String::from("insufficient_baseline_history"),
                summary: String::from("Insufficient baseline history"),
                detail: baseline.rationale.clone(),
            });
        }
        BaselineStrategy::PrecedingContiguousHealthy
            if baseline.candidate_sample_count < SHORT_BASELINE_MIN_SAMPLES =>
        {
            out.push(UncertaintyNote {
                code: String::from("short_baseline_window"),
                summary: String::from("Short healthy baseline window"),
                detail: format!(
                    "Baseline came from only {} healthy sample(s); variance may be underestimated.",
                    baseline.candidate_sample_count
                ),
            });
        }
        _ => {}
    }
    if let Some(pin) = pinned_baseline_ms
        && pin < retained_earliest_ms
    {
        out.push(UncertaintyNote {
            code: String::from("pinned_baseline_expired"),
            summary: String::from("Pinned baseline timestamp expired"),
            detail: format!(
                "Requested baseline {pin} ms predates retained history ({retained_earliest_ms} ms)."
            ),
        });
    }
    if !coverage.unavailable_sensors.is_empty() {
        out.push(UncertaintyNote {
            code: String::from("unavailable_sensors"),
            summary: String::from("Some hardware or OS pressure sensors were unavailable"),
            detail: format!(
                "Missing counters ({}) are reported as unavailable rather than healthy zeroes.",
                coverage.unavailable_sensors.join(", ")
            ),
        });
    }
    append_marker_uncertainties(task_markers, &mut out);
    out
}

fn append_marker_uncertainties(task_markers: &TaskMarkersSection, out: &mut Vec<UncertaintyNote>) {
    if task_markers.rejected_malformed_count > 0 || task_markers.dropped_flood_count > 0 {
        out.push(UncertaintyNote {
            code: String::from("task_marker_drops"),
            summary: String::from("Some optional task markers were rejected or rate-limited"),
            detail: format!(
                "Rejected {} malformed marker line(s) and dropped {} flood-limited marker(s).",
                task_markers.rejected_malformed_count, task_markers.dropped_flood_count
            ),
        });
    }
}

fn assemble_populated_report(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    target_global_idx: usize,
    markers: Option<&TaskMarkerStore>,
    options: ReportBuildOptions,
    cadence_and_cap: (Option<u64>, usize),
    retention_flags: (bool, bool),
) -> IncidentReport {
    let (cadence_ms, history_capacity) = cadence_and_cap;
    let (expired_before_retention, missing_after_retention) = retention_flags;
    let requested_range = RequestedRange {
        from_ms: options.from_ms,
        to_ms: options.to_ms,
        target_ms: options.target_ms,
        pinned_baseline_ms: options.baseline_ms,
        requested_lens: options.requested_lens,
    };
    let Some(&target_snap) = ordered.get(target_global_idx).or_else(|| ordered.first()) else {
        return build_empty_report(options, requested_range, markers, history_capacity);
    };
    let retained_earliest_ms = ordered.first().map(|s| s.timestamp_ms);
    let retained_latest_ms = ordered.last().map(|s| s.timestamp_ms);
    let earliest = retained_earliest_ms.unwrap_or(0);
    let req_from = options.from_ms.unwrap_or(earliest);
    let req_to = options
        .to_ms
        .unwrap_or(retained_latest_ms.unwrap_or(earliest));

    let target_eval = evaluate(target_snap, options.requested_lens);
    let (baseline_selection, baseline_global_idx) = select_baseline(
        ordered,
        target_global_idx,
        options.baseline_ms,
        options.requested_lens,
        cadence_ms,
    );
    let baseline_snap = baseline_global_idx.and_then(|idx| ordered.get(idx).copied());
    let baseline_eval = baseline_snap.map(|s| evaluate(s, options.requested_lens));

    let baseline_measurements = baseline_snap
        .zip(baseline_eval.as_ref())
        .map(|(s, ev)| extract_measurements(s, ev));
    let target_measurements = extract_measurements(target_snap, &target_eval);
    let deltas = compute_deltas(baseline_measurements.as_ref(), &target_measurements);

    let mut redacted_items_count = 1_usize;
    let workloads = build_redacted_workloads(
        baseline_snap,
        baseline_eval.as_ref(),
        target_snap,
        &target_eval,
        &mut redacted_items_count,
    );
    let observed_range = build_observed_range(
        ordered,
        window_indices,
        retained_earliest_ms,
        retained_latest_ms,
    );
    let coverage = build_coverage(
        ordered,
        window_indices,
        target_snap,
        cadence_ms,
        expired_before_retention,
        missing_after_retention,
    );
    let timeline = build_redacted_timeline(ordered, window_indices, cadence_ms);
    let task_markers = build_redacted_markers(
        markers,
        observed_range.start_ms.unwrap_or(req_from),
        observed_range.end_ms.unwrap_or(req_to),
        &mut redacted_items_count,
    );
    let contradictory_evidence = detect_contradictions(target_snap, &target_eval, &workloads);
    let uncertainties = collect_uncertainties(
        &coverage,
        &baseline_selection,
        target_snap,
        &task_markers,
        options.baseline_ms,
        earliest,
    );
    let provenance = build_provenance(&options, cadence_ms, history_capacity, ordered.len());

    IncidentReport {
        schema: String::from(REPORT_SCHEMA_ID),
        schema_version: REPORT_SCHEMA_VERSION,
        exported_by: format!("baro {BARO_VERSION}"),
        redaction: RedactionSummary::strict_default(redacted_items_count),
        host_alias: options.host_alias,
        host_context: Some(redacted_host_context(target_snap)),
        requested_range,
        observed_range,
        coverage,
        baseline: baseline_selection,
        baseline_measurements,
        target_measurements: Some(target_measurements),
        deltas,
        workloads,
        contradictory_evidence,
        uncertainties,
        provenance,
        timeline,
        task_markers,
    }
}

fn build_observed_range(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    retained_earliest_ms: Option<u64>,
    retained_latest_ms: Option<u64>,
) -> ObservedRange {
    let start_ms = window_indices
        .first()
        .and_then(|&i| ordered.get(i))
        .map(|s| s.timestamp_ms);
    let end_ms = window_indices
        .last()
        .and_then(|&i| ordered.get(i))
        .map(|s| s.timestamp_ms);
    let duration_ms = match (start_ms, end_ms) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    };
    ObservedRange {
        start_ms,
        end_ms,
        duration_ms,
        retained_earliest_ms,
        retained_latest_ms,
    }
}

fn redacted_host_context(snap: &SystemSnapshot) -> RedactedHostContext {
    RedactedHostContext {
        os_name: sanitize_inline_text(&snap.host.os_name, 32),
        logical_cores: snap.host.logical_cores,
        hardware_summary: sanitize_inline_text(&snap.host.hardware_summary, 96),
    }
}

fn build_provenance(
    options: &ReportBuildOptions,
    cadence_ms: Option<u64>,
    history_capacity_frames: usize,
    history_retained_frames: usize,
) -> ReplayProvenance {
    let hint = options
        .replay_hint
        .as_deref()
        .unwrap_or("baro report inspect <report-file.json>");
    ReplayProvenance {
        source_kind: options.source_kind,
        reproducible_offline: true,
        baro_version: String::from(BARO_VERSION),
        cadence_ms,
        history_capacity_frames,
        history_retained_frames,
        replay_hint: sanitize_inline_text(hint, 128),
    }
}

fn validate_task_markers(markers: &[RedactedTaskMarker]) -> Result<(), ReportError> {
    for mk in markers {
        if let Some(end) = mk.end_timestamp_ms
            && end < mk.timestamp_ms
        {
            return Err(ReportError::InvalidData(String::from(
                "task marker end_timestamp_ms precedes timestamp_ms",
            )));
        }
        if mk.producer.chars().any(char::is_control)
            || mk.scope.chars().any(char::is_control)
            || mk.task_alias.chars().any(char::is_control)
            || mk
                .approved_summary
                .as_deref()
                .is_some_and(|s| s.chars().any(char::is_control))
        {
            return Err(ReportError::InvalidData(String::from(
                "control characters are forbidden in task marker fields",
            )));
        }
    }
    Ok(())
}

fn validate_numeric_sections(report: &IncidentReport) -> Result<(), ReportError> {
    for delta in &report.deltas {
        if !delta.target.is_finite()
            || delta.baseline.is_some_and(|v| !v.is_finite())
            || delta.delta.is_some_and(|v| !v.is_finite())
        {
            return Err(ReportError::InvalidData(String::from(
                "non-finite numeric value in metric deltas",
            )));
        }
    }
    for pt in &report.timeline {
        let finite = pt.cpu_pct.is_finite()
            && pt.memory_used_pct.is_finite()
            && pt.memory_pressure_pct.is_finite()
            && pt.storage_busy_pct.is_finite()
            && pt.storage_await_ms.is_finite()
            && pt.gpu_max_busy_pct.is_none_or(f64::is_finite)
            && pt.frametime_ms.is_none_or(f64::is_finite);
        if !finite {
            return Err(ReportError::InvalidData(String::from(
                "non-finite numeric value in timeline",
            )));
        }
    }
    if let Some(m) = &report.baseline_measurements {
        validate_measurements(m)?;
    }
    if let Some(m) = &report.target_measurements {
        validate_measurements(m)?;
    }
    for wl in &report.workloads {
        let finite = wl.cpu.value.is_finite()
            && wl.rss.value.is_finite()
            && wl.vram.value.is_finite()
            && wl.io_rate.value.is_finite()
            && wl.cpu_delta_pp.is_none_or(f64::is_finite)
            && wl.rss_delta_mib.is_none_or(f64::is_finite)
            && wl.vram_delta_mib.is_none_or(f64::is_finite)
            && wl.io_delta_mib_per_sec.is_none_or(f64::is_finite);
        if !finite
            || wl.workload_alias.chars().any(char::is_control)
            || wl.application.chars().any(char::is_control)
        {
            return Err(ReportError::InvalidData(String::from(
                "invalid workload association field",
            )));
        }
    }
    Ok(())
}

fn validate_measurements(m: &IncidentMeasurements) -> Result<(), ReportError> {
    let vals = [
        Some(m.cpu_total.value),
        Some(m.cpu_run_queue.value),
        m.cpu_psi_some10.as_ref().map(|v| v.value),
        m.cpu_psi_full10.as_ref().map(|v| v.value),
        m.cpu_temp.as_ref().map(|v| v.value),
        m.cpu_power.as_ref().map(|v| v.value),
        Some(m.memory_used.value),
        Some(m.memory_available.value),
        Some(m.memory_total.value),
        Some(m.memory_active_anon.value),
        Some(m.memory_cache.value),
        Some(m.memory_swap_used.value),
        Some(m.memory_pressure.value),
        m.memory_psi_some10.as_ref().map(|v| v.value),
        m.memory_psi_full10.as_ref().map(|v| v.value),
        m.gpu_max_busy.as_ref().map(|v| v.value),
        m.gpu_total_vram_used.as_ref().map(|v| v.value),
        m.gpu_total_vram_total.as_ref().map(|v| v.value),
        m.gpu_max_temp.as_ref().map(|v| v.value),
        m.gpu_total_power.as_ref().map(|v| v.value),
        Some(m.storage_read_rate.value),
        Some(m.storage_write_rate.value),
        Some(m.storage_busy.value),
        Some(m.storage_await.value),
        m.storage_psi_some10.as_ref().map(|v| v.value),
        m.storage_psi_full10.as_ref().map(|v| v.value),
        Some(m.network_recv_rate.value),
        Some(m.network_send_rate.value),
        Some(m.network_drops_rate.value),
        Some(m.network_errs_rate.value),
        m.frame_frametime.as_ref().map(|v| v.value),
        m.frame_gpu_busy.as_ref().map(|v| v.value),
        m.frame_one_pct_low.as_ref().map(|v| v.value),
        m.total_power.as_ref().map(|v| v.value),
    ];
    if vals.into_iter().flatten().any(|v| !v.is_finite()) {
        return Err(ReportError::InvalidData(String::from(
            "non-finite numeric value in measurements",
        )));
    }
    Ok(())
}

fn estimate_cadence_ms(ordered: &[&SystemSnapshot]) -> Option<u64> {
    if ordered.len() < 2 {
        return None;
    }
    let mut diffs: Vec<u64> = ordered
        .windows(2)
        .filter_map(|pair| {
            let (Some(a), Some(b)) = (pair.first(), pair.get(1)) else {
                return None;
            };
            let d = b.timestamp_ms.saturating_sub(a.timestamp_ms);
            (d > 0).then_some(d)
        })
        .collect();
    if diffs.is_empty() {
        return None;
    }
    diffs.sort_unstable();
    diffs.get(diffs.len() / 2).copied()
}

fn composite_pressure(snap: &SystemSnapshot) -> f64 {
    let cpu_psi = snap.cpu.psi.map_or(0.0, |p| {
        f64::from(p.primary_some().value()) + f64::from(p.full_avg10.value()) * 2.0
    });
    let mem_psi = snap.memory.psi.map_or(0.0, |p| {
        f64::from(p.primary_some().value()) + f64::from(p.full_avg10.value()) * 2.0
    });
    let io_psi = snap.storage.psi.map_or(0.0, |p| {
        f64::from(p.primary_some().value()) + f64::from(p.full_avg10.value()) * 2.0
    });
    let await_pen = (f64::from(snap.storage.await_ms.value()) - 10.0).max(0.0) * 1.5;
    let throttle_pen = if snap.gpus.iter().any(|g| g.throttled) {
        100.0
    } else {
        0.0
    };
    let frame_pen = snap.frame.as_ref().map_or(0.0, |f| {
        (f64::from(f.frametime_ms.value()) - 10.0).max(0.0) * 3.0
    });
    cpu_psi
        + mem_psi
        + io_psi
        + f64::from(snap.memory.pressure_pct.value()) * 0.4
        + await_pen
        + throttle_pen
        + frame_pen
}

fn sanitize_app_basename(raw: &str) -> String {
    let trimmed = raw.trim();
    // Strip any whitespace-separated command-line arguments if a label ever contained them.
    let first_tok = trimmed.split_whitespace().next().unwrap_or("");
    let base = first_tok
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_APP_NAME_CHARS)
        .collect::<String>();
    if base.is_empty() || contains_private_token(&base) {
        String::from("unknown-app")
    } else {
        base
    }
}

fn sanitize_inline_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    if cleaned.is_empty() {
        return String::from("unavailable");
    }
    if contains_private_token(&cleaned) {
        return String::from("[redacted]");
    }
    cleaned
}

/// Detects absolute/home paths, Windows drive/UNC paths, URIs, credentials, emails, IPs, or secret key-value patterns.
fn contains_private_token(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("://")
        || lower.contains("bearer ")
        || lower.contains("token=")
        || lower.contains("secret=")
        || lower.contains("password=")
        || lower.contains("api_key=")
        || lower.contains("apikey=")
        || lower.contains("passwd=")
        || lower.contains("authorization:")
        || lower.contains("~/")
        || lower.contains("~\\")
        || lower.contains("\\\\")
    {
        return true;
    }
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':'
            && idx > 0
            && bytes.get(idx - 1).is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(idx + 1).is_some_and(|&n| n == b'\\' || n == b'/')
        {
            return true;
        }
    }
    let mut seen_tokens: HashSet<&str> = HashSet::new();
    for raw_tok in text.split(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'' | '=')
    }) {
        let tok = raw_tok.trim();
        if tok.is_empty() || !seen_tokens.insert(tok) {
            continue;
        }
        if tok.starts_with('/') && tok.len() > 1 {
            return true;
        }
        if tok.contains('@') {
            return true;
        }
        if tok.parse::<IpAddr>().is_ok() {
            return true;
        }
        if let Some((host, _port)) = tok.rsplit_once(':')
            && host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
        {
            return true;
        }
    }
    false
}

fn round3(val: f64) -> f64 {
    if !val.is_finite() {
        return 0.0;
    }
    let rounded = (val * 1000.0).round() / 1000.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}
