//! Versioned, strictly redacted offline incident reports with baseline comparison,
//! contradictory evidence, uncertainties, replay provenance, and optional task markers.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};

use crate::history::{HistoryStore, snapshot_pressure_score};
use crate::lens::{EvaluatedView, SubsystemStates, evaluate};
use crate::markers::{MarkerKind, TaskMarker, TaskMarkerStore};
use crate::report_redact::{
    apply_no_follow_nonblock_flags, contains_private_or_cmdline_token, has_sensitive_dot_suffix,
    is_safe_host_alias, is_safe_identifier_label, is_safe_scope_label, open_regular_file_readonly,
    sanitize_json_error, script_runtime_label, validate_complete_report,
};
use crate::sim::SIM_CADENCE_MS;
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
const SHORT_BASELINE_MIN_SAMPLES: usize = 5;
const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
const BARO_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_REPLAY_HINT: &str = "Reopen offline with baro report inspect";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Error building, validating, serializing, exporting, or reopening an [`IncidentReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportError {
    Domain(DomainError),
    InvalidRange { from_ms: u64, to_ms: u64 },
    SizeLimitExceeded { bytes: usize, limit: usize },
    UnsupportedSchema { version: u32 },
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
                    "invalid time range: start ({from_ms} ms) conflicts with end ({to_ms} ms)"
                )
            }
            Self::SizeLimitExceeded { bytes, limit } => {
                write!(
                    f,
                    "incident report size ({bytes} bytes) exceeds limit ({limit} bytes)"
                )
            }
            Self::UnsupportedSchema { version } => {
                write!(
                    f,
                    "unsupported incident report schema or version v{version} (expected {REPORT_SCHEMA_ID} v{REPORT_SCHEMA_VERSION})"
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
        if !is_safe_host_alias(trimmed, MAX_HOST_ALIAS_CHARS) {
            return Err(DomainError::InvalidIdentifier {
                field: "host_alias",
                detail: "must be 1..48 ASCII letters, digits, hyphens, or underscores starting with an alphanumeric character",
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct RedactedHostContext {
    pub os_name: String,
    pub logical_cores: u32,
    pub hardware_summary: String,
}

/// Requested query window and lens recorded alongside actual observed coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestedRange {
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub target_ms: Option<u64>,
    pub pinned_baseline_ms: Option<u64>,
    pub requested_lens: Lens,
}

/// Actual retained timestamps available when generating the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct SamplingGap {
    pub from_ms: u64,
    pub to_ms: u64,
    pub gap_ms: u64,
}

/// Explicit coverage accounting preserving partial, compacted, expired, and unavailable telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_irq_psi_some10: Option<MeasuredValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_irq_psi_full10: Option<MeasuredValue>,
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct ContradictoryEvidence {
    pub code: String,
    pub summary: String,
    pub detail: String,
}

/// Explicit analytical or telemetry uncertainty note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct ReplayProvenance {
    pub source_kind: ReplaySourceKind,
    pub reproducible_offline: bool,
    pub baro_version: String,
    pub cadence_ms: Option<u64>,
    pub history_capacity_frames: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_history_capacity_frames: Option<usize>,
    pub history_retained_frames: usize,
    pub replay_hint: String,
}

/// Redacted per-sample timeline entry preserving pressure-ribbon fidelity with zero process/path metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct RedactedTaskMarker {
    pub producer: String,
    #[serde(default)]
    pub producer_redacted: bool,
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
#[serde(deny_unknown_fields)]
pub struct TaskMarkersSection {
    pub present: bool,
    pub markers: Vec<RedactedTaskMarker>,
    pub omitted_text_count: usize,
    pub rejected_malformed_count: usize,
    pub dropped_flood_count: usize,
    pub truncated_count: usize,
    #[serde(default)]
    pub evicted_count: usize,
    #[serde(default)]
    pub dropped_lower_priority_count: usize,
    #[serde(default)]
    pub stale_source: bool,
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
    pub source_history_capacity_frames: Option<usize>,
    pub advertised_cadence_ms: Option<u64>,
    pub replay_hint: Option<String>,
    pub custom_thresholds_active: bool,
}

impl Default for ReportBuildOptions {
    fn default() -> Self {
        Self {
            host_alias: HostAlias::default_alias(),
            requested_lens: Lens::General,
            from_ms: None,
            to_ms: None,
            target_ms: None,
            baseline_ms: None,
            source_kind: ReplaySourceKind::LocalCollector,
            history_capacity_frames: 0,
            source_history_capacity_frames: None,
            advertised_cadence_ms: None,
            replay_hint: None,
            custom_thresholds_active: false,
        }
    }
}

/// Complete, versioned, strictly redacted incident report portable for offline inspection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
        let frames: Vec<SystemSnapshot> =
            history.iter().map(std::borrow::Cow::into_owned).collect();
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
        validate_requested_bounds(options.from_ms, options.to_ms, options.target_ms)?;

        let mut ordered: Vec<&SystemSnapshot> = snapshots.iter().collect();
        ordered.sort_by_key(|s| s.timestamp_ms);

        // Simulated snapshots (including `barod --demo`) always disclose demo provenance
        // and use their simulated timestamp spacing rather than transport polling interval.
        let mut options = options;
        let is_simulated = ordered
            .iter()
            .any(|s| s.host.hardware_summary.ends_with("(simulated)"));
        if is_simulated {
            options.source_kind = ReplaySourceKind::DemoSimulation;
        }

        let retained_earliest_ms = ordered.first().map(|s| s.timestamp_ms);
        let retained_latest_ms = ordered.last().map(|s| s.timestamp_ms);
        let cadence_ms = if is_simulated {
            Some(SIM_CADENCE_MS)
        } else {
            options
                .advertised_cadence_ms
                .filter(|&ms| ms > 0)
                .or_else(|| estimate_cadence_ms(&ordered))
        };
        let history_capacity = if options.history_capacity_frames > 0 {
            options.history_capacity_frames
        } else {
            ordered.len()
        };

        let requested_range = RequestedRange {
            from_ms: options.from_ms,
            to_ms: options.to_ms,
            target_ms: options.target_ms,
            pinned_baseline_ms: options.baseline_ms,
            requested_lens: options.requested_lens,
        };

        if ordered.is_empty() {
            let report = build_empty_report(options, requested_range, markers, history_capacity);
            report.validate()?;
            return Ok(report);
        }

        let earliest = retained_earliest_ms.unwrap_or(0);
        let latest = retained_latest_ms.unwrap_or(earliest);
        let req_from = options.from_ms.unwrap_or(earliest);
        let req_to = options.to_ms.unwrap_or(latest);
        let expired_before_retention = options.from_ms.is_some_and(|f| f < earliest)
            || options.to_ms.is_some_and(|t| t < earliest)
            || options.target_ms.is_some_and(|t| t < earliest);
        let missing_after_retention = options.to_ms.is_some_and(|t| t > latest)
            || options.from_ms.is_some_and(|f| f > latest)
            || options.target_ms.is_some_and(|t| t > latest);

        let window_indices: Vec<usize> = ordered
            .iter()
            .enumerate()
            .filter(|(_, s)| s.timestamp_ms >= req_from && s.timestamp_ms <= req_to)
            .map(|(i, _)| i)
            .collect();

        if window_indices.is_empty() {
            let report = build_expired_window_report(
                &ordered,
                options,
                requested_range,
                markers,
                cadence_ms,
                history_capacity,
                (expired_before_retention, missing_after_retention),
            );
            report.validate()?;
            return Ok(report);
        }

        let target_resolution = select_target_index(
            &ordered,
            &window_indices,
            options.target_ms,
            options.requested_lens,
            cadence_ms,
        );
        let report = assemble_populated_report(
            &ordered,
            &window_indices,
            target_resolution,
            markers,
            options,
            (cadence_ms, history_capacity),
            (expired_before_retention, missing_after_retention),
        );
        report.validate()?;
        Ok(report)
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
        let report: Self = serde_json::from_str(raw)
            .map_err(|err| ReportError::Codec(sanitize_json_error(&err)))?;
        report.validate()?;
        Ok(report)
    }

    /// Validates schema version, bounds, redaction guarantees, text safety, and numeric finiteness.
    ///
    /// # Errors
    /// Returns [`ReportError`] if any invariant is violated.
    pub fn validate(&self) -> Result<(), ReportError> {
        validate_complete_report(self)
    }

    /// Refreshes only the redacted task-marker section and marker uncertainties from `markers`
    /// while preserving this report's frozen telemetry window, baseline, measurements, and deltas.
    ///
    /// # Errors
    /// Returns [`ReportError`] if the refreshed report fails strict redaction validation.
    pub fn refresh_markers(&mut self, markers: &TaskMarkerStore) -> Result<(), ReportError> {
        let (marker_start, marker_end) =
            compute_marker_range(&self.requested_range, &self.observed_range);
        let target_ts_ms = self
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms)
            .or(self.requested_range.target_ms);
        let mut candidate = self.clone();
        let base_redacted = candidate
            .redaction
            .redacted_items_count
            .saturating_sub(marker_redacted_item_count(&candidate.task_markers));
        let mut next_redacted = base_redacted;
        candidate.task_markers = build_redacted_markers(
            Some(markers),
            marker_start,
            marker_end,
            target_ts_ms,
            &mut next_redacted,
        );
        candidate.redaction.redacted_items_count = next_redacted;
        candidate.uncertainties.retain(|note| {
            !matches!(
                note.code.as_str(),
                "task_marker_drops"
                    | "task_markers_truncated"
                    | "task_markers_evicted"
                    | "task_markers_lower_priority_dropped"
                    | "task_markers_stale_source"
            )
        });
        append_marker_uncertainties(&candidate.task_markers, &mut candidate.uncertainties);
        candidate.validate()?;
        *self = candidate;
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
        let src_cap_note = self
            .provenance
            .source_history_capacity_frames
            .filter(|&cap| cap != self.provenance.history_capacity_frames)
            .map_or_else(String::new, |cap| format!("  source_cap={cap}"));
        let _ = writeln!(
            out,
            "\nReplay provenance: offline={}  retained={}/{} frames{src_cap_note}  hint={}",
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
            baseline_label(&self.baseline),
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
            let trunc_note = if self.task_markers.truncated_count > 0 {
                format!(", {} truncated", self.task_markers.truncated_count)
            } else {
                String::new()
            };
            let evict_note = if self.task_markers.evicted_count > 0 {
                format!(", {} evicted", self.task_markers.evicted_count)
            } else {
                String::new()
            };
            let prio_drop_note = if self.task_markers.dropped_lower_priority_count > 0 {
                format!(
                    ", {} lower-priority dropped",
                    self.task_markers.dropped_lower_priority_count
                )
            } else {
                String::new()
            };
            let stale_note = if self.task_markers.stale_source {
                ", stale source"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "\nTask markers ({} shown{trunc_note}{evict_note}{prio_drop_note}{stale_note}, {} text omitted, {} malformed rejected, {} flood dropped):",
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
        if !meta.file_type().is_file() {
            return Err(ReportError::Io(String::from(
                "report export destination must be a regular file",
            )));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_path = write_private_temp_report(parent, &payload)?;

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ReportError::Io(err.to_string()));
    }

    Ok(payload.len().saturating_add(1))
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Atomically exports a redacted incident report into `dir` under a unique neutral filename
/// without ever overwriting an existing saved report or exposing partial JSON on interruption.
///
/// # Errors
/// Returns [`ReportError`] if validation fails, `dir` is unsafe, the filesystem lacks atomic
/// no-replace link support, no unique suffix is available, or file I/O fails.
pub fn save_incident_report_unique_in_dir(
    dir: &Path,
    report: &IncidentReport,
) -> Result<(PathBuf, usize), ReportError> {
    let payload = report.to_json_pretty()?;
    if let Ok(meta) = fs::symlink_metadata(dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(ReportError::Io(String::from(
            "report export directory must be a non-symlink directory",
        )));
    }
    let tmp_guard = TempFileGuard(write_private_temp_report(dir, &payload)?);
    let bytes = payload.len().saturating_add(1);
    let stamp = report
        .observed_range
        .end_ms
        .or(report.requested_range.to_ms)
        .unwrap_or(0);
    let base = format!("baro-incident-{stamp}");

    for suffix in 1_u32..=999 {
        let candidate = if suffix == 1 {
            dir.join(format!("{base}.json"))
        } else {
            dir.join(format!("{base}-{suffix}.json"))
        };
        match fs::hard_link(&tmp_guard.0, &candidate) {
            Ok(()) => {
                return Ok((candidate, bytes));
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) if err.kind() == ErrorKind::Unsupported => {
                return Err(ReportError::Io(String::from(
                    "filesystem does not support atomic no-replace report export",
                )));
            }
            Err(_) => {
                return Err(ReportError::Io(String::from(
                    "unable to publish unique local incident report",
                )));
            }
        }
    }

    Err(ReportError::Io(String::from(
        "unable to allocate unique incident report filename after 999 collisions",
    )))
}

fn write_private_temp_report(parent: &Path, payload: &str) -> Result<PathBuf, ReportError> {
    fs::create_dir_all(parent)
        .map_err(|_| ReportError::Io(String::from("unable to create report export directory")))?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_path = parent.join(format!(".baro-report.{stamp}.{seq}.tmp"));
    if !write_new_exclusive_file(&tmp_path, payload)? {
        return Err(ReportError::Io(String::from(
            "temporary incident report path collided",
        )));
    }
    Ok(tmp_path)
}

fn write_new_exclusive_file(path: &Path, payload: &str) -> Result<bool, ReportError> {
    let mut open_opts = OpenOptions::new();
    let _ = open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = open_opts.mode(0o600);
    }
    apply_no_follow_nonblock_flags(&mut open_opts);

    let mut file = match open_opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(_) => {
            return Err(ReportError::Io(String::from(
                "unable to create local incident report file",
            )));
        }
    };
    let write_res = (|| -> Result<(), ReportError> {
        file.write_all(payload.as_bytes())
            .map_err(|_| ReportError::Io(String::from("unable to write report payload")))?;
        file.write_all(b"\n")
            .map_err(|_| ReportError::Io(String::from("unable to write report terminator")))?;
        file.sync_all()
            .map_err(|_| ReportError::Io(String::from("unable to flush report file")))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(true)
}

/// Reads and strictly validates an offline redacted incident report file (bounded to 512 KiB).
///
/// Opens without following symlinks or blocking on named pipes/FIFOs, verifies the opened
/// handle is a regular file, and enforces strict schema and redaction invariants.
///
/// # Errors
/// Returns [`ReportError`] if the file is unsafe, cannot be read, exceeds 512 KiB, or fails schema validation.
pub fn load_incident_report_file(path: &Path) -> Result<IncidentReport, ReportError> {
    let (file, file_len) =
        open_regular_file_readonly(path).map_err(|msg| ReportError::Io(String::from(msg)))?;
    if file_len > MAX_REPORT_JSON_BYTES as u64 {
        return Err(ReportError::SizeLimitExceeded {
            bytes: usize::try_from(file_len).unwrap_or(usize::MAX),
            limit: MAX_REPORT_JSON_BYTES,
        });
    }
    let mut buf = Vec::new();
    file.take((MAX_REPORT_JSON_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| ReportError::Io(String::from("unable to read incident report file")))?;
    if buf.len() > MAX_REPORT_JSON_BYTES {
        return Err(ReportError::SizeLimitExceeded {
            bytes: buf.len(),
            limit: MAX_REPORT_JSON_BYTES,
        });
    }
    let raw = String::from_utf8(buf)
        .map_err(|_| ReportError::Codec(String::from("report file is not valid UTF-8")))?;
    IncidentReport::from_json_str(&raw)
}

/// Resolves the default local directory for saved redacted incident reports.
#[must_use]
pub fn default_reports_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("baro").join("reports");
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA")
        && !local_app.trim().is_empty()
    {
        return PathBuf::from(local_app).join("baro").join("reports");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("baro")
            .join("reports");
    }
    std::env::temp_dir().join("baro-reports")
}

/// Generates a collision-free neutral filename (`baro-incident-<stamp>.json`) independent of host aliases.
#[must_use]
pub fn neutral_report_export_path(dir: &Path, report: &IncidentReport) -> PathBuf {
    let stamp = report
        .observed_range
        .end_ms
        .or(report.requested_range.to_ms)
        .unwrap_or(0);
    let base = format!("baro-incident-{stamp}");
    let first = dir.join(format!("{base}.json"));
    if !first.exists() {
        return first;
    }
    for suffix in 2_u32..=999 {
        let candidate = dir.join(format!("{base}-{suffix}.json"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

/// Scans at most 256 entries in `dir` for the newest saved `baro-incident-*.json` regular file.
#[must_use]
pub fn find_latest_report_in_dir(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, String, PathBuf)> = None;
    for entry in entries.take(256).flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("baro-incident-")
            || !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let key = (modified, name.to_owned(), path);
        let is_newer = best
            .as_ref()
            .is_none_or(|cur| (key.0, &key.1) > (cur.0, &cur.1));
        if is_newer {
            best = Some(key);
        }
    }
    best.map(|(_, _, path)| path)
}

fn validate_requested_bounds(
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    target_ms: Option<u64>,
) -> Result<(), ReportError> {
    if let (Some(from), Some(to)) = (from_ms, to_ms)
        && from > to
    {
        return Err(ReportError::InvalidRange {
            from_ms: from,
            to_ms: to,
        });
    }
    if let (Some(from), Some(target)) = (from_ms, target_ms)
        && target < from
    {
        return Err(ReportError::InvalidRange {
            from_ms: from,
            to_ms: target,
        });
    }
    if let (Some(to), Some(target)) = (to_ms, target_ms)
        && target > to
    {
        return Err(ReportError::InvalidRange {
            from_ms: target,
            to_ms: to,
        });
    }
    Ok(())
}

fn build_empty_report(
    options: ReportBuildOptions,
    requested_range: RequestedRange,
    markers: Option<&TaskMarkerStore>,
    history_capacity: usize,
) -> IncidentReport {
    let observed_range = ObservedRange {
        start_ms: None,
        end_ms: None,
        duration_ms: 0,
        retained_earliest_ms: None,
        retained_latest_ms: None,
    };
    let (marker_start, marker_end) = compute_marker_range(&requested_range, &observed_range);
    let mut redacted_items_count = 0_usize;
    let task_markers = build_redacted_markers(
        markers,
        marker_start,
        marker_end,
        options.target_ms,
        &mut redacted_items_count,
    );
    let mut uncertainties = vec![UncertaintyNote {
        code: String::from("no_retained_samples"),
        summary: String::from("No retained samples available"),
        detail: String::from(
            "Zero snapshots were retained for this host when the report was generated.",
        ),
    }];
    append_marker_uncertainties(&task_markers, &mut uncertainties);
    append_custom_threshold_uncertainty(options.custom_thresholds_active, &mut uncertainties);
    let empty_cadence = options.advertised_cadence_ms.filter(|&ms| ms > 0);
    let expected_sample_count = match (options.from_ms, options.to_ms) {
        (Some(from), Some(to)) => {
            expected_empty_window_samples((from, to), empty_cadence, None, true)
        }
        _ => 0,
    };
    IncidentReport {
        schema: String::from(REPORT_SCHEMA_ID),
        schema_version: REPORT_SCHEMA_VERSION,
        exported_by: format!("baro {BARO_VERSION}"),
        redaction: RedactionSummary::strict_default(redacted_items_count),
        host_alias: options.host_alias,
        host_context: None,
        requested_range,
        observed_range,
        coverage: HistoryCoverage {
            status: CoverageStatus::Unavailable,
            sample_count: 0,
            expected_sample_count,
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
        uncertainties,
        provenance: ReplayProvenance {
            source_kind: options.source_kind,
            reproducible_offline: true,
            baro_version: String::from(BARO_VERSION),
            cadence_ms: options.advertised_cadence_ms.filter(|&ms| ms > 0),
            history_capacity_frames: history_capacity,
            source_history_capacity_frames: options.source_history_capacity_frames,
            history_retained_frames: 0,
            replay_hint: sanitize_inline_text(
                options
                    .replay_hint
                    .as_deref()
                    .unwrap_or(DEFAULT_REPLAY_HINT),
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
    let observed_range = ObservedRange {
        start_ms: None,
        end_ms: None,
        duration_ms: 0,
        retained_earliest_ms: earliest,
        retained_latest_ms: latest,
    };
    let (marker_start, marker_end) = compute_marker_range(&requested_range, &observed_range);
    let mut redacted_items_count = 1_usize;
    let task_markers = build_redacted_markers(
        markers,
        marker_start,
        marker_end,
        options.target_ms,
        &mut redacted_items_count,
    );
    let req_from = options.from_ms.unwrap_or(earliest.unwrap_or(0));
    let req_to = options.to_ms.unwrap_or(latest.unwrap_or(req_from));
    let purely_before = options
        .to_ms
        .is_some_and(|to| earliest.is_some_and(|e| to < e));
    let purely_after = options
        .from_ms
        .is_some_and(|from| latest.is_some_and(|l| from > l));

    let (status, sampling_gaps, primary_uncertainty) = classify_empty_window_reason(
        ordered,
        earliest,
        latest,
        (req_from, req_to),
        (purely_before, purely_after),
        cadence_ms,
    );
    let mut uncertainties = vec![primary_uncertainty];
    append_marker_uncertainties(&task_markers, &mut uncertainties);
    append_custom_threshold_uncertainty(options.custom_thresholds_active, &mut uncertainties);

    let host_context = ordered.last().map(|snap| redacted_host_context(snap));

    let sim_anchor_ms = ordered
        .first()
        .filter(|s| s.host.hardware_summary.ends_with("(simulated)"))
        .map(|s| s.timestamp_ms);
    let expected_sample_count = expected_empty_window_samples(
        (req_from, req_to),
        cadence_ms,
        sim_anchor_ms,
        !sampling_gaps.is_empty() || purely_before || purely_after,
    );

    let provenance = build_provenance(&options, cadence_ms, history_capacity, ordered.len());

    IncidentReport {
        schema: String::from(REPORT_SCHEMA_ID),
        schema_version: REPORT_SCHEMA_VERSION,
        exported_by: format!("baro {BARO_VERSION}"),
        redaction: RedactionSummary::strict_default(redacted_items_count),
        host_alias: options.host_alias,
        host_context,
        requested_range,
        observed_range,
        coverage: HistoryCoverage {
            status,
            sample_count: 0,
            expected_sample_count,
            compacted_frame_count: 0,
            total_omitted_processes: 0,
            expired_before_retention: purely_before || expired_before_retention,
            missing_after_retention: purely_after || missing_after_retention,
            sampling_gaps,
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
        provenance,
        timeline: Vec::new(),
        task_markers,
    }
}

fn count_aligned_ticks_in_range(start_ms: u64, end_ms: u64, anchor_ms: u64, step_ms: u64) -> usize {
    if step_ms == 0 || end_ms < start_ms {
        return 0;
    }
    let phase = anchor_ms % step_ms;
    let rem = start_ms % step_ms;
    let offset = (phase + step_ms - rem) % step_ms;
    let first_tick = start_ms.saturating_add(offset);
    if first_tick > end_ms {
        return 0;
    }
    usize::try_from((end_ms - first_tick) / step_ms)
        .unwrap_or(usize::MAX)
        .saturating_add(1)
}

fn expected_empty_window_samples(
    req_bounds: (u64, u64),
    cadence_ms: Option<u64>,
    phase_anchor_ms: Option<u64>,
    has_missing_or_gap: bool,
) -> usize {
    let Some(step) = cadence_ms.filter(|&s| s > 0) else {
        return 0;
    };
    let (req_from, req_to) = req_bounds;
    if req_to < req_from {
        return 0;
    }
    if let Some(anchor) = phase_anchor_ms {
        return count_aligned_ticks_in_range(req_from, req_to, anchor, step);
    }
    let span = req_to.saturating_sub(req_from);
    if span >= step {
        usize::try_from(span / step)
            .unwrap_or(usize::MAX)
            .saturating_add(1)
    } else {
        usize::from(has_missing_or_gap)
    }
}

fn classify_empty_window_reason(
    ordered: &[&SystemSnapshot],
    earliest: Option<u64>,
    latest: Option<u64>,
    req_bounds: (u64, u64),
    boundary_flags: (bool, bool),
    cadence_ms: Option<u64>,
) -> (CoverageStatus, Vec<SamplingGap>, UncertaintyNote) {
    let (req_from, req_to) = req_bounds;
    let (purely_before, purely_after) = boundary_flags;
    if purely_before {
        return (
            CoverageStatus::Expired,
            Vec::new(),
            UncertaintyNote {
                code: String::from("requested_window_outside_retention"),
                summary: String::from("Requested range expired before retained ring buffer"),
                detail: format!(
                    "Retained snapshots span {} to {} ms; requested range ended before retention.",
                    earliest.unwrap_or(0),
                    latest.unwrap_or(0)
                ),
            },
        );
    }
    if purely_after {
        return (
            CoverageStatus::Unavailable,
            Vec::new(),
            UncertaintyNote {
                code: String::from("requested_window_after_retention"),
                summary: String::from("Requested range begins after latest retained sample"),
                detail: format!(
                    "Retained snapshots span {} to {} ms; no snapshots exist for the later requested range.",
                    earliest.unwrap_or(0),
                    latest.unwrap_or(0)
                ),
            },
        );
    }
    let gap_threshold = cadence_ms.unwrap_or(1_000).saturating_mul(3).max(5_000);
    let before_ts = ordered
        .iter()
        .rev()
        .find(|s| s.timestamp_ms < req_from)
        .map(|s| s.timestamp_ms);
    let after_ts = ordered
        .iter()
        .find(|s| s.timestamp_ms > req_to)
        .map(|s| s.timestamp_ms);
    if let (Some(a), Some(b)) = (before_ts, after_ts) {
        let span = b.saturating_sub(a);
        if span > gap_threshold {
            return (
                CoverageStatus::Unavailable,
                vec![SamplingGap {
                    from_ms: a,
                    to_ms: b,
                    gap_ms: span,
                }],
                UncertaintyNote {
                    code: String::from("requested_window_in_sampling_gap"),
                    summary: String::from("Requested range fell inside a sampling outage"),
                    detail: format!(
                        "Retained snapshots exist at {a} ms and {b} ms ({span} ms apart), exceeding sampling cadence across {req_from} to {req_to} ms."
                    ),
                },
            );
        }
    }
    (
        CoverageStatus::Unavailable,
        Vec::new(),
        UncertaintyNote {
            code: String::from("requested_window_between_samples"),
            summary: String::from("Requested range fell strictly between normal-cadence samples"),
            detail: format!(
                "No snapshot timestamp landed within {req_from} to {req_to} ms, though surrounding telemetry remained on normal cadence."
            ),
        },
    )
}

#[derive(Debug, Clone, Copy)]
enum TargetResolution {
    Found(usize),
    Unavailable {
        requested_ms: u64,
        nearest_dist_ms: u64,
    },
}

fn select_target_index(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    target_ms: Option<u64>,
    requested_lens: Lens,
    cadence_ms: Option<u64>,
) -> TargetResolution {
    if let Some(ts) = target_ms {
        let tolerance = cadence_ms.unwrap_or(1_000).saturating_mul(2).max(2_500);
        if let Some(best_idx) = window_indices.iter().copied().min_by_key(|&idx| {
            ordered
                .get(idx)
                .map_or(u64::MAX, |s| s.timestamp_ms.abs_diff(ts))
        }) && let Some(snap) = ordered.get(best_idx)
        {
            let dist = snap.timestamp_ms.abs_diff(ts);
            if dist <= tolerance {
                return TargetResolution::Found(best_idx);
            }
            return TargetResolution::Unavailable {
                requested_ms: ts,
                nearest_dist_ms: dist,
            };
        }
        return TargetResolution::Unavailable {
            requested_ms: ts,
            nearest_dist_ms: u64::MAX,
        };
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
            let ha = ordered
                .get(a)
                .map_or(HealthState::Healthy, |s| evaluate(s, requested_lens).health);
            let hb = ordered
                .get(b)
                .map_or(HealthState::Healthy, |s| evaluate(s, requested_lens).health);
            let score = |idx: usize, health: HealthState| -> f32 {
                ordered.get(idx).map_or(0.0_f32, |s| {
                    if health == HealthState::Notice {
                        s.network.peak_counter_rate() as f32
                    } else {
                        snapshot_pressure_score(s)
                    }
                })
            };
            ha.cmp(&hb)
                .then_with(|| score(a, ha).total_cmp(&score(b, hb)))
                .then_with(|| a.cmp(&b))
        });
    let chosen = peak_spike.unwrap_or_else(|| window_indices.last().copied().unwrap_or(0));
    TargetResolution::Found(chosen)
}

fn select_baseline(
    ordered: &[&SystemSnapshot],
    target_idx: usize,
    pinned_baseline_ms: Option<u64>,
    requested_lens: Lens,
    cadence_ms: Option<u64>,
) -> (BaselineSelection, Option<usize>) {
    if let Some(pin_ts) = pinned_baseline_ms {
        return select_pinned_baseline(ordered, target_idx, pin_ts, requested_lens, cadence_ms);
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

    if let Some(found) = select_preceding_healthy_baseline(ordered, target_idx, requested_lens) {
        return found;
    }

    let preceding: Vec<usize> = (0..target_idx).collect();
    let chosen = preceding
        .iter()
        .copied()
        .min_by(|&a, &b| {
            let sa = ordered
                .get(a)
                .map_or(f32::MAX, |s| snapshot_pressure_score(s));
            let sb = ordered
                .get(b)
                .map_or(f32::MAX, |s| snapshot_pressure_score(s));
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

fn unavailable_baseline(rationale: String) -> (BaselineSelection, Option<usize>) {
    (
        BaselineSelection {
            strategy: BaselineStrategy::Unavailable,
            period_start_ms: None,
            period_end_ms: None,
            candidate_sample_count: 0,
            selected_timestamp_ms: None,
            selected_health: None,
            rationale,
        },
        None,
    )
}

fn select_pinned_baseline(
    ordered: &[&SystemSnapshot],
    target_idx: usize,
    pin_ts: u64,
    requested_lens: Lens,
    cadence_ms: Option<u64>,
) -> (BaselineSelection, Option<usize>) {
    let earliest = ordered.first().map_or(0, |s| s.timestamp_ms);
    let latest = ordered.last().map_or(0, |s| s.timestamp_ms);
    if pin_ts < earliest || pin_ts > latest {
        return unavailable_baseline(format!(
            "Pinned baseline {pin_ts} ms falls outside retained history ({earliest} to {latest} ms)."
        ));
    }
    let target_ts = ordered.get(target_idx).map(|s| s.timestamp_ms);
    if let Some(t_ts) = target_ts
        && pin_ts >= t_ts
    {
        return unavailable_baseline(format!(
            "Pinned baseline {pin_ts} ms does not precede the selected target ({t_ts} ms)."
        ));
    }
    let tolerance = cadence_ms.unwrap_or(1_000).saturating_mul(2).max(2_500);
    let chosen = ordered
        .iter()
        .enumerate()
        .min_by_key(|(_, s)| s.timestamp_ms.abs_diff(pin_ts))
        .map(|(i, _)| i);
    if let Some(idx) = chosen
        && let Some(snap) = ordered.get(idx)
    {
        if let Some(t_ts) = target_ts
            && snap.timestamp_ms >= t_ts
        {
            return unavailable_baseline(format!(
                "Nearest retained baseline sample ({} ms) does not precede the selected target ({t_ts} ms).",
                snap.timestamp_ms
            ));
        }
        let dist = snap.timestamp_ms.abs_diff(pin_ts);
        if dist > tolerance {
            return unavailable_baseline(format!(
                "Pinned baseline {pin_ts} ms fell inside a sampling outage ({dist} ms from nearest retained sample)."
            ));
        }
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
    unavailable_baseline(String::from(
        "Pinned baseline reading could not be resolved.",
    ))
}

impl BaselineSelection {
    /// Returns the human-readable baseline provenance label shared across CLI, TUI, and GUI.
    #[must_use]
    pub fn label(&self) -> &'static str {
        baseline_label(self)
    }
}

/// Formats a truthful sentence-case baseline provenance label distinguishing short,
/// Notice-bearing unconstrained, and contiguous healthy baselines.
#[must_use]
pub fn baseline_label(baseline: &BaselineSelection) -> &'static str {
    if baseline.strategy == BaselineStrategy::PrecedingContiguousHealthy {
        if baseline.rationale.starts_with("Short baseline:") {
            return "Short preceding baseline";
        }
        if baseline.selected_health != Some(HealthState::Healthy)
            || baseline.rationale.contains("unconstrained")
        {
            return "Preceding unconstrained period";
        }
    }
    baseline.strategy.label()
}

fn select_preceding_healthy_baseline(
    ordered: &[&SystemSnapshot],
    target_idx: usize,
    requested_lens: Lens,
) -> Option<(BaselineSelection, Option<usize>)> {
    let selection = crate::comparison::preceding_healthy_snapshots(ordered, target_idx)?;
    let selected_snap = ordered.get(selection.index).copied();
    let target_host = ordered.get(target_idx).map(|s| &s.host.id);
    let selected_ts = selected_snap.map(|s| s.timestamp_ms);
    let selected_health = selected_snap.map(|s| evaluate(s, requested_lens).health);
    let all_period_healthy = ordered
        .get(..target_idx)
        .into_iter()
        .flatten()
        .filter(|s| {
            target_host.is_none_or(|host| &s.host.id == host)
                && s.timestamp_ms >= selection.period.first_ms
                && s.timestamp_ms <= selection.period.last_ms
        })
        .all(|s| evaluate(s, requested_lens).health == HealthState::Healthy);
    let has_earlier_on_host = ordered.get(..target_idx).into_iter().flatten().any(|s| {
        target_host.is_none_or(|host| &s.host.id == host)
            && s.timestamp_ms < selection.period.first_ms
    });
    let strategy = if selection.period.short_history
        && selection.period.sample_count == 1
        && !has_earlier_on_host
    {
        BaselineStrategy::ShortHistoryEarliest
    } else {
        BaselineStrategy::PrecedingContiguousHealthy
    };
    let qualifier = if all_period_healthy {
        "healthy"
    } else {
        "unconstrained"
    };
    let ts = selected_ts.unwrap_or(0);
    let count = selection.period.sample_count;
    let rationale = if selection.period.short_history {
        if count == 1 && has_earlier_on_host {
            format!(
                "Short baseline: selected the sole sample in the latest preceding {qualifier} period at {ts} ms (too short for a median representative)."
            )
        } else if count == 1 {
            format!(
                "Short baseline: selected the sole preceding {qualifier} sample at {ts} ms (too short for a median representative)."
            )
        } else {
            format!(
                "Short baseline: selected latest of {count} contiguous {qualifier} samples at {ts} ms (too short for a median representative)."
            )
        }
    } else if all_period_healthy {
        format!(
            "Selected representative reading at {ts} ms from {count} contiguous healthy samples."
        )
    } else {
        format!(
            "Selected representative reading at {ts} ms from {count} contiguous unconstrained samples (includes Notice readings)."
        )
    };
    Some((
        BaselineSelection {
            strategy,
            period_start_ms: Some(selection.period.first_ms),
            period_end_ms: Some(selection.period.last_ms),
            candidate_sample_count: count,
            selected_timestamp_ms: selected_ts,
            selected_health,
            rationale,
        },
        Some(selection.index),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuSensorCoverage {
    Complete,
    Partial,
    Missing,
}

impl GpuSensorCoverage {
    const fn from_counts(present: usize, total: usize) -> Self {
        if total == 0 || present == total {
            Self::Complete
        } else if present == 0 {
            Self::Missing
        } else {
            Self::Partial
        }
    }
}

struct GpuSummaryValues {
    max_busy: Option<MeasuredValue>,
    vram_used: Option<MeasuredValue>,
    vram_total: Option<MeasuredValue>,
    max_temp: Option<MeasuredValue>,
    total_power: Option<MeasuredValue>,
    power_coverage: GpuSensorCoverage,
    temp_coverage: GpuSensorCoverage,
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
    let temp_count = snap
        .gpus
        .iter()
        .filter(|g| g.junction_temp_c.or(g.temp_c).is_some())
        .count();
    let temp_coverage = GpuSensorCoverage::from_counts(temp_count, snap.gpus.len());
    let max_temp = (!snap.gpus.is_empty() && temp_coverage == GpuSensorCoverage::Complete)
        .then(|| {
            snap.gpus
                .iter()
                .filter_map(|g| g.junction_temp_c.or(g.temp_c).map(|t| f64::from(t.value())))
                .reduce(f64::max)
                .map(|v| MeasuredValue::new(v, "degC"))
        })
        .flatten();
    let power_count = snap.gpus.iter().filter(|g| g.power_w.is_some()).count();
    let power_coverage = GpuSensorCoverage::from_counts(power_count, snap.gpus.len());
    let total_power = (!snap.gpus.is_empty() && power_coverage == GpuSensorCoverage::Complete)
        .then(|| {
            let power_sum: f64 = snap
                .gpus
                .iter()
                .filter_map(|g| g.power_w.map(|w| f64::from(w.value())))
                .sum();
            MeasuredValue::new(power_sum, "W")
        });
    GpuSummaryValues {
        max_busy,
        vram_used,
        vram_total,
        max_temp,
        total_power,
        power_coverage,
        temp_coverage,
    }
}

fn mib_value(bytes: u64) -> MeasuredValue {
    MeasuredValue::new(bytes as f64 / BYTES_PER_MIB, "MiB")
}

fn mib_rate_value(bytes_per_sec: u64) -> MeasuredValue {
    MeasuredValue::new(bytes_per_sec as f64 / BYTES_PER_MIB, "MiB/s")
}

fn psi_some_pct(psi: Option<crate::types::PsiMetric>) -> Option<MeasuredValue> {
    psi.and_then(|p| p.some_avg10)
        .map(|v| MeasuredValue::new(f64::from(v.value()), "%"))
}

fn psi_full_pct(psi: Option<crate::types::PsiMetric>) -> Option<MeasuredValue> {
    psi.map(|p| MeasuredValue::new(f64::from(p.full_avg10.value()), "%"))
}

fn complete_host_total_power(
    snap: &SystemSnapshot,
    gpu: &GpuSummaryValues,
) -> Option<MeasuredValue> {
    match (snap.cpu.power_w, snap.gpus.is_empty(), &gpu.total_power) {
        (Some(cpu_w), true, _) => Some(MeasuredValue::new(f64::from(cpu_w.value()), "W")),
        (Some(cpu_w), false, Some(gpu_w)) => Some(MeasuredValue::new(
            f64::from(cpu_w.value()) + gpu_w.value,
            "W",
        )),
        _ => None,
    }
}

fn redacted_anomaly_detail(snap: &SystemSnapshot, title: &str, detail: &str) -> String {
    if title.starts_with("Network") {
        // Omit OS interface names (such as Linux MAC-derived `enx...`) from exported reports.
        let detail = snap
            .network
            .evidence
            .as_ref()
            .filter(|e| e.health != HealthState::Healthy)
            .map_or_else(
                || {
                    format!(
                        "{}/s drops, {}/s errors (packet denominator unavailable)",
                        snap.network.drops_per_sec, snap.network.errs_per_sec
                    )
                },
                crate::network::NetworkEvidence::redacted_detail,
            );
        return sanitize_inline_text(&detail, 180);
    }
    let clean = sanitize_inline_text(detail, 180);
    if crate::report_redact::contains_private_or_cmdline_token(&clean) {
        sanitize_inline_text(&crate::diagnostics::redact_diagnostic_text(&clean), 180)
    } else {
        clean
    }
}

fn extract_measurements(snap: &SystemSnapshot, eval: &EvaluatedView) -> IncidentMeasurements {
    let gpu = extract_gpu_summary(snap);
    let complete_total_power = complete_host_total_power(snap, &gpu);
    let banner = crate::explain::banner_verdict(eval);
    let active_banner = (banner.state != HealthState::Healthy).then_some(banner);

    IncidentMeasurements {
        timestamp_ms: snap.timestamp_ms,
        health: eval.health,
        effective_lens: eval.effective_lens,
        subsystems: eval.subsystems,
        anomaly_title: active_banner.map(|b| sanitize_inline_text(b.title, 128)),
        anomaly_detail: active_banner.map(|b| redacted_anomaly_detail(snap, b.title, b.detail)),
        cpu_total: MeasuredValue::new(f64::from(snap.cpu.total_pct.value()), "%"),
        cpu_run_queue: MeasuredValue::new(f64::from(snap.cpu.run_queue_len), "count"),
        cpu_psi_some10: psi_some_pct(snap.cpu.psi),
        cpu_psi_full10: psi_full_pct(snap.cpu.psi),
        cpu_irq_psi_some10: psi_some_pct(snap.cpu.irq_psi),
        cpu_irq_psi_full10: psi_full_pct(snap.cpu.irq_psi),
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
        memory_pressure: MeasuredValue::new(f64::from(snap.memory.pressure_pct.value()), "pts"),
        memory_psi_some10: psi_some_pct(snap.memory.psi),
        memory_psi_full10: psi_full_pct(snap.memory.psi),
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
        storage_psi_some10: psi_some_pct(snap.storage.psi),
        storage_psi_full10: psi_full_pct(snap.storage.psi),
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
        total_power: complete_total_power,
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
            "pts",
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
    append_optional_deltas(baseline, target, &mut deltas);
    deltas
}

fn append_optional_deltas(
    baseline: Option<&IncidentMeasurements>,
    target: &IncidentMeasurements,
    deltas: &mut Vec<MetricDelta>,
) {
    if let Some(irq_full) = &target.cpu_irq_psi_full10 {
        deltas.push(make_delta(
            "cpu.irq_psi_full10",
            "%",
            baseline.and_then(|b| b.cpu_irq_psi_full10.as_ref().map(|v| v.value)),
            irq_full.value,
        ));
    }
    let same_gpu_count = baseline.is_some_and(|b| b.gpu_count == target.gpu_count);
    if let Some(gpu_busy) = &target.gpu_max_busy {
        deltas.push(make_delta(
            "gpu.max_busy",
            "%",
            same_gpu_count
                .then(|| baseline.and_then(|b| b.gpu_max_busy.as_ref().map(|v| v.value)))
                .flatten(),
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
        let same_power_components = same_gpu_count
            && baseline.is_some_and(|b| {
                b.cpu_power.is_some() == target.cpu_power.is_some()
                    && b.gpu_total_power.is_some() == target.gpu_total_power.is_some()
            });
        deltas.push(make_delta(
            "power.total",
            "W",
            same_power_components
                .then(|| baseline.and_then(|b| b.total_power.as_ref().map(|v| v.value)))
                .flatten(),
            power.value,
        ));
    } else if let Some(gpu_power) = &target.gpu_total_power {
        deltas.push(make_delta(
            "power.gpu_total",
            "W",
            same_gpu_count
                .then(|| baseline.and_then(|b| b.gpu_total_power.as_ref().map(|v| v.value)))
                .flatten(),
            gpu_power.value,
        ));
    }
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

    let target_compacted = target_snap.compacted_omitted_procs > 0;
    let baseline_compacted = baseline_snap.is_some_and(|b| b.compacted_omitted_procs > 0);
    let any_endpoint_compacted = target_compacted || baseline_compacted;
    let mut out = Vec::with_capacity(target_groups.len().min(MAX_REPORT_WORKLOADS));

    for (idx, item) in target_groups
        .into_iter()
        .take(MAX_REPORT_WORKLOADS)
        .enumerate()
    {
        let base = (!any_endpoint_compacted)
            .then(|| baseline_map.get(&item.group.id))
            .flatten();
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

        let (association_strength, note) = classify_workload_association(
            &item,
            target_eval.pressure_context.domain,
            target_compacted,
            baseline_compacted,
        );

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
    target_compacted: bool,
    baseline_compacted: bool,
) -> (AssociationStrength, String) {
    let any_compacted = target_compacted || baseline_compacted;
    if item.bucket == AttentionBucket::Pressured {
        let domain_text = match domain {
            PressureDomain::Cpu => "CPU saturation",
            PressureDomain::Memory => "memory pressure",
            PressureDomain::Gpu => "GPU pressure",
            PressureDomain::Io => "storage I/O pressure",
            PressureDomain::None => "system pressure",
        };
        if any_compacted {
            return (
                AssociationStrength::UncertainCompacted,
                format!(
                    "Elevated during {domain_text}; aged compaction omitted lower-ranked processes so workload deltas are omitted (correlational)"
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
        let strength = if any_compacted {
            AssociationStrength::UncertainCompacted
        } else {
            AssociationStrength::ConcurrentElevated
        };
        let note = if any_compacted {
            String::from(
                "Active during the incident window; workload deltas omitted due to aged process compaction",
            )
        } else {
            String::from(
                "Active during the incident window without crossing primary domain actor threshold",
            )
        };
        return (strength, note);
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
    req_bounds: (u64, u64),
    retention_flags: (bool, bool),
) -> HistoryCoverage {
    let (req_from, req_to) = req_bounds;
    let (expired_before_retention, missing_after_retention) = retention_flags;
    let mut compacted_frame_count = 0_usize;
    let mut total_omitted_processes = 0_u64;
    let mut sampling_gaps = Vec::new();
    let gap_threshold = cadence_ms.unwrap_or(1_000).saturating_mul(3).max(5_000);

    // Check leading boundary outage intersecting the requested interval `[req_from, req_to]`.
    if let Some(&first_idx) = window_indices.first()
        && first_idx > 0
        && let (Some(prev), Some(first)) = (ordered.get(first_idx - 1), ordered.get(first_idx))
        && first.timestamp_ms > req_from
    {
        let delta = first.timestamp_ms.saturating_sub(prev.timestamp_ms);
        if delta > gap_threshold && sampling_gaps.len() < MAX_REPORT_GAPS {
            sampling_gaps.push(SamplingGap {
                from_ms: prev.timestamp_ms,
                to_ms: first.timestamp_ms,
                gap_ms: delta,
            });
        }
    }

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

    // Check trailing boundary outage intersecting `[req_from, req_to]`.
    if let Some(&last_idx) = window_indices.last()
        && let (Some(last), Some(next)) = (ordered.get(last_idx), ordered.get(last_idx + 1))
        && last.timestamp_ms < req_to
    {
        let delta = next.timestamp_ms.saturating_sub(last.timestamp_ms);
        if delta > gap_threshold && sampling_gaps.len() < MAX_REPORT_GAPS {
            sampling_gaps.push(SamplingGap {
                from_ms: last.timestamp_ms,
                to_ms: next.timestamp_ms,
                gap_ms: delta,
            });
        }
    }

    let expected_sample_count =
        compute_expected_sample_count(ordered, window_indices, req_bounds, cadence_ms);
    let unavailable_sensors = collect_unavailable_sensors(target_snap);

    let is_simulated = target_snap.host.hardware_summary.ends_with("(simulated)");
    let missing_expected = if is_simulated {
        window_indices.len() < expected_sample_count
    } else {
        let jitter_allowance = (expected_sample_count / 10).max(2);
        expected_sample_count > window_indices.len().saturating_add(jitter_allowance)
    };

    let status = if expired_before_retention {
        CoverageStatus::PartiallyExpired
    } else if compacted_frame_count > 0 {
        CoverageStatus::PartialCompacted
    } else if window_indices.len() < 3
        || missing_expected
        || !sampling_gaps.is_empty()
        || missing_after_retention
    {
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

fn compute_expected_sample_count(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    req_bounds: (u64, u64),
    cadence_ms: Option<u64>,
) -> usize {
    let Some(step) = cadence_ms.filter(|&s| s > 0) else {
        return window_indices.len();
    };
    let (Some(first), Some(last)) = (
        window_indices.first().and_then(|&i| ordered.get(i)),
        window_indices.last().and_then(|&i| ordered.get(i)),
    ) else {
        return window_indices.len();
    };
    let effective_start = req_bounds.0.min(first.timestamp_ms);
    let effective_end = req_bounds.1.max(last.timestamp_ms);
    if first.host.hardware_summary.ends_with("(simulated)") {
        // Align simulated tick count to the simulator's actual sample phase so mid-interval
        // requested bounds (e.g. `0.5s..=5.5s`) count the exact scheduled ticks (`1s..=5s` = 5).
        return count_aligned_ticks_in_range(
            effective_start,
            effective_end,
            first.timestamp_ms,
            step,
        )
        .max(window_indices.len());
    }
    let span = effective_end.saturating_sub(effective_start);
    usize::try_from(span / step)
        .unwrap_or(window_indices.len())
        .saturating_add(1)
        .max(window_indices.len())
}

fn collect_unavailable_sensors(target_snap: &SystemSnapshot) -> Vec<String> {
    let mut unavailable_sensors = Vec::new();
    if target_snap.cpu.psi.is_none() {
        unavailable_sensors.push(String::from("cpu.psi"));
    }
    if target_snap.cpu.irq_psi.is_none() {
        unavailable_sensors.push(String::from("cpu.irq_psi"));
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
    let gpu_summary = extract_gpu_summary(target_snap);
    if target_snap.gpus.is_empty() {
        unavailable_sensors.push(String::from("gpu"));
    } else {
        match gpu_summary.power_coverage {
            GpuSensorCoverage::Missing => unavailable_sensors.push(String::from("gpu.power_w")),
            GpuSensorCoverage::Partial => {
                unavailable_sensors.push(String::from("gpu.power_w_partial"));
            }
            GpuSensorCoverage::Complete => {}
        }
        match gpu_summary.temp_coverage {
            GpuSensorCoverage::Missing => unavailable_sensors.push(String::from("gpu.temp_c")),
            GpuSensorCoverage::Partial => {
                unavailable_sensors.push(String::from("gpu.temp_c_partial"));
            }
            GpuSensorCoverage::Complete => {}
        }
        let has_cpu_p = target_snap.cpu.power_w.is_some();
        let has_full_gpu_p = gpu_summary.total_power.is_some();
        if has_cpu_p != has_full_gpu_p {
            unavailable_sensors.push(String::from("power.total_w_partial"));
        }
    }
    if target_snap.frame.is_none() {
        unavailable_sensors.push(String::from("frame_pacing"));
    }
    unavailable_sensors
}

fn build_redacted_timeline(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    target_global_idx: Option<usize>,
    cadence_ms: Option<u64>,
) -> Vec<RedactedTimelinePoint> {
    let total = window_indices.len();
    if total == 0 {
        return Vec::new();
    }
    let gap_threshold = cadence_ms.unwrap_or(1_000).saturating_mul(3).max(5_000);

    // Detect gaps on raw consecutive samples BEFORE downsampling so bucket spacing never fabricates gaps.
    let mut raw_gaps: Vec<Option<u64>> = Vec::with_capacity(total);
    let mut prev_raw_ts: Option<u64> = None;
    for &idx in window_indices {
        let gap = ordered.get(idx).and_then(|snap| {
            let g = prev_raw_ts.and_then(|prev| {
                let delta = snap.timestamp_ms.saturating_sub(prev);
                (delta > gap_threshold).then_some(delta)
            });
            prev_raw_ts = Some(snap.timestamp_ms);
            g
        });
        raw_gaps.push(gap);
    }

    let chosen_with_gaps: Vec<(usize, Option<u64>)> = if total <= MAX_REPORT_TIMELINE_POINTS {
        window_indices.iter().copied().zip(raw_gaps).collect()
    } else {
        downsample_timeline_indices(ordered, window_indices, &raw_gaps, target_global_idx)
    };

    let mut out = Vec::with_capacity(chosen_with_gaps.len());
    for (idx, gap_before_ms) in chosen_with_gaps {
        let Some(snap) = ordered.get(idx) else {
            continue;
        };
        let ev = evaluate(snap, Lens::Auto);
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

fn downsample_timeline_indices(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    raw_gaps: &[Option<u64>],
    target_global_idx: Option<usize>,
) -> Vec<(usize, Option<u64>)> {
    let total = window_indices.len();
    let target_window_pos =
        target_global_idx.and_then(|tgt| window_indices.iter().position(|&idx| idx == tgt));
    let mut selected_positions = Vec::with_capacity(MAX_REPORT_TIMELINE_POINTS);
    for bucket in 0..MAX_REPORT_TIMELINE_POINTS {
        let lo = (bucket * total) / MAX_REPORT_TIMELINE_POINTS;
        let hi = (((bucket + 1) * total) / MAX_REPORT_TIMELINE_POINTS)
            .max(lo + 1)
            .min(total);
        let chosen_pos = if bucket == 0 {
            0
        } else if bucket + 1 == MAX_REPORT_TIMELINE_POINTS {
            total.saturating_sub(1)
        } else if let Some(tpos) = target_window_pos
            && tpos >= lo
            && tpos < hi
        {
            tpos
        } else {
            pick_bucket_peak_position(ordered, window_indices, lo, hi)
        };
        selected_positions.push(chosen_pos);
    }
    selected_positions.sort_unstable();
    selected_positions.dedup();

    // Guarantee explicit incident target frame is always present alongside start/end endpoints.
    if let Some(tpos) = target_window_pos
        && !selected_positions.contains(&tpos)
    {
        let last_pos = total.saturating_sub(1);
        if selected_positions.len() < MAX_REPORT_TIMELINE_POINTS {
            selected_positions.push(tpos);
        } else if let Some(replace_slot) = selected_positions
            .iter()
            .enumerate()
            .filter(|(_, p)| **p != 0 && **p != last_pos)
            .min_by_key(|(_, p)| p.abs_diff(tpos))
            .map(|(i, _)| i)
            && let Some(slot) = selected_positions.get_mut(replace_slot)
        {
            *slot = tpos;
        }
        selected_positions.sort_unstable();
        selected_positions.dedup();
    }

    // Attach each real raw sampling gap strictly between consecutive selected samples (never onto point 0).
    let mut sampled = Vec::with_capacity(selected_positions.len());
    for (k, &pos) in selected_positions.iter().enumerate() {
        let gap_before = if k == 0 {
            None
        } else {
            let prev_pos = selected_positions.get(k - 1).copied().unwrap_or(0);
            ((prev_pos.saturating_add(1))..=pos)
                .filter_map(|p| raw_gaps.get(p).copied().flatten())
                .max()
        };
        if let Some(&idx) = window_indices.get(pos) {
            sampled.push((idx, gap_before));
        }
    }
    sampled
}

fn pick_bucket_peak_position(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    lo: usize,
    hi: usize,
) -> usize {
    (lo..hi)
        .max_by(|&pa, &pb| {
            let ia = window_indices.get(pa).copied().unwrap_or(0);
            let ib = window_indices.get(pb).copied().unwrap_or(0);
            let ha = ordered
                .get(ia)
                .map_or(HealthState::Healthy, |s| evaluate(s, Lens::Auto).health);
            let hb = ordered
                .get(ib)
                .map_or(HealthState::Healthy, |s| evaluate(s, Lens::Auto).health);
            let sa = ordered
                .get(ia)
                .map_or(0.0_f32, |s| snapshot_pressure_score(s));
            let sb = ordered
                .get(ib)
                .map_or(0.0_f32, |s| snapshot_pressure_score(s));
            ha.cmp(&hb)
                .then_with(|| sa.total_cmp(&sb))
                .then_with(|| ia.cmp(&ib))
        })
        .unwrap_or(lo)
}

fn compute_marker_range(requested: &RequestedRange, observed: &ObservedRange) -> (u64, u64) {
    match (observed.start_ms, observed.end_ms) {
        (Some(obs_start), Some(obs_end)) => {
            let earliest = observed.retained_earliest_ms.unwrap_or(obs_start);
            let latest = observed.retained_latest_ms.unwrap_or(obs_end);
            let req_from = requested.from_ms.unwrap_or(earliest);
            let req_to = requested.to_ms.unwrap_or(latest);
            (req_from.min(obs_start), req_to.max(obs_end))
        }
        _ => (
            requested.from_ms.unwrap_or(0),
            requested.to_ms.unwrap_or(u64::MAX),
        ),
    }
}

fn marker_redacted_item_count(section: &TaskMarkersSection) -> usize {
    section.markers.iter().fold(0_usize, |acc, m| {
        acc.saturating_add(1)
            .saturating_add(usize::from(m.producer_redacted))
            .saturating_add(usize::from(m.scope_redacted))
            .saturating_add(usize::from(m.text_redacted))
    })
}

fn build_redacted_markers(
    store: Option<&TaskMarkerStore>,
    start_ms: u64,
    end_ms: u64,
    target_ts_ms: Option<u64>,
    redacted_items_count: &mut usize,
) -> TaskMarkersSection {
    let Some(store) = store else {
        return TaskMarkersSection::default();
    };
    let (history_tokens, token_index_overflowed) = store.private_token_history();
    let all_store_markers = store.all_sorted();
    let mut forbidden_tokens: Vec<&str> = history_tokens.iter().map(String::as_str).collect();
    forbidden_tokens.extend(collect_all_private_marker_tokens(&all_store_markers));
    let in_range = store.markers_in_range(start_ms, end_ms);
    let truncated_count = in_range.len().saturating_sub(MAX_REPORT_MARKERS);
    let selected = select_priority_report_markers(in_range, target_ts_ms);

    let mut producer_aliases: HashMap<String, String> = HashMap::new();
    let mut task_aliases: HashMap<String, String> = HashMap::new();
    let mut scope_aliases: HashMap<String, String> = HashMap::new();
    let mut omitted_text_count = 0_usize;
    let mut markers = Vec::with_capacity(selected.len());

    for marker in selected {
        let raw_producer = marker.producer.as_str();
        let raw_scope = marker.scope.as_str();
        let raw_task_id = marker.task_id.as_str();

        // Namespace task aliases per producer so independent producers using the same local ID never collide.
        let namespaced_task_key = format!("{raw_producer}\0{raw_task_id}");
        let task_alias = next_deterministic_alias(&mut task_aliases, &namespaced_task_key, "task");
        *redacted_items_count = redacted_items_count.saturating_add(1);

        let (producer, producer_redacted) = redact_marker_producer(
            raw_producer,
            &forbidden_tokens,
            token_index_overflowed,
            &mut producer_aliases,
        );
        if producer_redacted {
            *redacted_items_count = redacted_items_count.saturating_add(1);
        }

        let (scope, scope_redacted) = redact_marker_scope(
            raw_scope,
            &forbidden_tokens,
            token_index_overflowed,
            &mut scope_aliases,
        );
        if scope_redacted {
            *redacted_items_count = redacted_items_count.saturating_add(1);
        }

        let (approved_summary, text_redacted) = redact_marker_text(
            marker,
            &forbidden_tokens,
            token_index_overflowed,
            producer_redacted.then_some(raw_producer),
            scope_redacted.then_some(raw_scope),
        );
        if text_redacted {
            omitted_text_count = omitted_text_count.saturating_add(1);
            *redacted_items_count = redacted_items_count.saturating_add(1);
        }

        let duration_ms = marker
            .end_timestamp_ms
            .map(|end| end.saturating_sub(marker.timestamp_ms));

        markers.push(RedactedTaskMarker {
            producer,
            producer_redacted,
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

    let evicted_count = store.evicted_total();
    let dropped_lower_priority_count = store.dropped_lower_priority_total();
    let stale_source = store.is_attached_file_stale();
    let present = !markers.is_empty()
        || store.rejected_malformed_total() > 0
        || store.dropped_flood_total() > 0
        || evicted_count > 0
        || dropped_lower_priority_count > 0
        || stale_source;
    TaskMarkersSection {
        present,
        markers,
        omitted_text_count,
        rejected_malformed_count: store.rejected_malformed_total(),
        dropped_flood_count: store.dropped_flood_total(),
        truncated_count,
        evicted_count,
        dropped_lower_priority_count,
        stale_source,
    }
}

fn collect_all_private_marker_tokens<'a>(markers: &[&'a TaskMarker]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(markers.len());
    for m in markers {
        let tid = m.task_id.as_str();
        if !tid.is_empty() {
            out.push(tid);
        }
        let prod = m.producer.as_str();
        if !is_safe_identifier_label(prod, 48) {
            out.push(prod);
        }
        let scope = m.scope.as_str();
        if !is_safe_scope_label(scope, 64) {
            out.push(scope);
        }
    }
    out
}

fn select_priority_report_markers(
    mut in_range: Vec<&TaskMarker>,
    target_ts_ms: Option<u64>,
) -> Vec<&TaskMarker> {
    if in_range.len() <= MAX_REPORT_MARKERS {
        return in_range;
    }
    let kind_priority = |kind: MarkerKind| -> u8 {
        match kind {
            MarkerKind::Fail => 2,
            MarkerKind::Finish => 1,
            MarkerKind::Start => 0,
        }
    };
    in_range.sort_by(|a, b| {
        kind_priority(b.kind)
            .cmp(&kind_priority(a.kind))
            .then_with(|| match target_ts_ms {
                Some(tgt) => a
                    .timestamp_ms
                    .abs_diff(tgt)
                    .cmp(&b.timestamp_ms.abs_diff(tgt)),
                None => b.timestamp_ms.cmp(&a.timestamp_ms),
            })
            .then_with(|| a.timestamp_ms.cmp(&b.timestamp_ms))
    });
    in_range.truncate(MAX_REPORT_MARKERS);
    in_range.sort_by(|a, b| {
        a.timestamp_ms
            .cmp(&b.timestamp_ms)
            .then_with(|| a.producer.cmp(&b.producer))
            .then_with(|| a.scope.cmp(&b.scope))
            .then_with(|| a.task_id.cmp(&b.task_id))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    in_range
}

fn next_deterministic_alias(map: &mut HashMap<String, String>, raw: &str, prefix: &str) -> String {
    if let Some(existing) = map.get(raw) {
        return existing.clone();
    }
    let next = format!("{prefix}-{}", map.len() + 1);
    let _ = map.insert(raw.to_owned(), next.clone());
    next
}

fn contains_forbidden_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let hay = haystack.to_ascii_lowercase();
    let ned = needle.to_ascii_lowercase();
    if ned.len() >= 4 {
        return hay.contains(&ned);
    }
    let bytes = hay.as_bytes();
    for (idx, _) in hay.match_indices(&ned) {
        let left_ok = idx == 0 || !bytes.get(idx - 1).is_some_and(u8::is_ascii_alphanumeric);
        let right_idx = idx.saturating_add(ned.len());
        let right_ok = right_idx >= bytes.len()
            || !bytes.get(right_idx).is_some_and(u8::is_ascii_alphanumeric);
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

fn redact_marker_producer(
    raw: &str,
    forbidden_tokens: &[&str],
    token_index_overflowed: bool,
    producer_aliases: &mut HashMap<String, String>,
) -> (String, bool) {
    if !token_index_overflowed
        && is_safe_identifier_label(raw, 48)
        && !forbidden_tokens
            .iter()
            .any(|tok| contains_forbidden_token(raw, tok))
    {
        (raw.to_owned(), false)
    } else {
        let alias = next_deterministic_alias(producer_aliases, raw, "producer");
        (alias, true)
    }
}

fn redact_marker_scope(
    raw: &str,
    forbidden_tokens: &[&str],
    token_index_overflowed: bool,
    scope_aliases: &mut HashMap<String, String>,
) -> (String, bool) {
    if !token_index_overflowed
        && is_safe_scope_label(raw, 64)
        && !forbidden_tokens
            .iter()
            .any(|tok| contains_forbidden_token(raw, tok))
    {
        (raw.to_owned(), false)
    } else {
        let alias = next_deterministic_alias(scope_aliases, raw, "scope");
        (alias, true)
    }
}

fn redact_marker_text(
    marker: &TaskMarker,
    forbidden_tokens: &[&str],
    token_index_overflowed: bool,
    redacted_producer: Option<&str>,
    redacted_scope: Option<&str>,
) -> (Option<String>, bool) {
    let Some(summary) = &marker.summary else {
        return (None, false);
    };
    if !marker.approved_for_export || token_index_overflowed {
        return (None, true);
    }
    let text = summary.as_str();
    if contains_private_or_cmdline_token(text)
        || forbidden_tokens
            .iter()
            .any(|tok| contains_forbidden_token(text, tok))
        || redacted_producer.is_some_and(|p| contains_forbidden_token(text, p))
        || redacted_scope.is_some_and(|s| contains_forbidden_token(text, s))
    {
        // Even approved text never overrides mandatory redaction of paths, IDs, flags, or secrets.
        return (None, true);
    }
    (Some(text.to_owned()), false)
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
            summary: String::from("Network drop or error counters lack per-workload proof"),
            detail: format!(
                "Observed {}/s drops and {}/s errors; interface counters alone do not identify a responsible workload or end-to-end packet loss.",
                target_snap.network.drops_per_sec, target_snap.network.errs_per_sec
            ),
        });
    }

    out
}

fn append_custom_threshold_uncertainty(
    custom_thresholds_active: bool,
    out: &mut Vec<UncertaintyNote>,
) {
    if !custom_thresholds_active {
        return;
    }
    out.push(UncertaintyNote {
        code: String::from("custom_lens_preset_thresholds"),
        summary: String::from("Health evaluated with built-in preset thresholds"),
        detail: String::from(
            "The active client lens had custom warning thresholds; this report recalculated health using built-in preset thresholds for reproducibility and privacy.",
        ),
    });
}

fn collect_uncertainties(
    coverage: &HistoryCoverage,
    baseline: &BaselineSelection,
    compaction_flags: (bool, bool),
    task_markers: &TaskMarkersSection,
    pinned_baseline_ms: Option<u64>,
    retained_bounds: (u64, u64),
    requested_to_ms: Option<u64>,
) -> Vec<UncertaintyNote> {
    let (baseline_compacted, target_compacted) = compaction_flags;
    let (retained_earliest_ms, retained_latest_ms) = retained_bounds;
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
    if coverage.missing_after_retention {
        let req_end = requested_to_ms.unwrap_or(retained_latest_ms);
        out.push(UncertaintyNote {
            code: String::from("partial_missing_after_retention"),
            summary: String::from("Requested range extends past latest retained sample"),
            detail: format!(
                "Requested range ended at {req_end} ms, while retained history stops at {retained_latest_ms} ms."
            ),
        });
    }
    if coverage.compacted_frame_count > 0 || target_compacted || baseline_compacted {
        out.push(UncertaintyNote {
            code: String::from("aged_process_compaction"),
            summary: String::from("Aged frames omitted low-priority processes"),
            detail: format!(
                "{} frames in window were compacted ({} omitted process entries); baseline or target workload deltas may be incomplete.",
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
    append_baseline_uncertainties(baseline, pinned_baseline_ms, retained_earliest_ms, &mut out);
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

fn append_baseline_uncertainties(
    baseline: &BaselineSelection,
    pinned_baseline_ms: Option<u64>,
    retained_earliest_ms: u64,
    out: &mut Vec<UncertaintyNote>,
) {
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
            let unconstrained = baseline.selected_health != Some(HealthState::Healthy)
                || baseline.rationale.contains("unconstrained");
            let (summary, qualifier) = if unconstrained {
                ("Short unconstrained baseline window", "unconstrained")
            } else {
                ("Short healthy baseline window", "healthy")
            };
            out.push(UncertaintyNote {
                code: String::from("short_baseline_window"),
                summary: String::from(summary),
                detail: format!(
                    "Baseline came from only {} {qualifier} sample(s); variance may be underestimated.",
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
    if task_markers.truncated_count > 0 {
        out.push(UncertaintyNote {
            code: String::from("task_markers_truncated"),
            summary: String::from("Optional task markers exceeded the 64-marker report cap"),
            detail: format!(
                "{} lower-priority marker(s) were omitted after preserving failure and incident-adjacent boundaries.",
                task_markers.truncated_count
            ),
        });
    }
    if task_markers.evicted_count > 0 {
        out.push(UncertaintyNote {
            code: String::from("task_markers_evicted"),
            summary: String::from("Older low-priority task markers were evicted before export"),
            detail: format!(
                "{} earlier task marker(s) were evicted by bounded retention limits while prioritizing failure boundaries.",
                task_markers.evicted_count
            ),
        });
    }
    if task_markers.dropped_lower_priority_count > 0 {
        out.push(UncertaintyNote {
            code: String::from("task_markers_lower_priority_dropped"),
            summary: String::from(
                "Lower-priority task markers were discarded to preserve higher-priority boundaries",
            ),
            detail: format!(
                "{} incoming lower-priority task marker(s) were discarded so existing higher-priority boundaries stayed intact.",
                task_markers.dropped_lower_priority_count
            ),
        });
    }
    if task_markers.stale_source {
        out.push(UncertaintyNote {
            code: String::from("task_markers_stale_source"),
            summary: String::from("Attached task marker file failed its latest refresh"),
            detail: String::from(
                "The attached local marker file became missing, unsafe, or exceeded 256 KiB; shown markers may be stale.",
            ),
        });
    }
}

fn assemble_populated_report(
    ordered: &[&SystemSnapshot],
    window_indices: &[usize],
    target_resolution: TargetResolution,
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
    let retained_earliest_ms = ordered.first().map(|s| s.timestamp_ms);
    let retained_latest_ms = ordered.last().map(|s| s.timestamp_ms);
    let earliest = retained_earliest_ms.unwrap_or(0);
    let req_from = options.from_ms.unwrap_or(earliest);
    let req_to = options
        .to_ms
        .unwrap_or(retained_latest_ms.unwrap_or(earliest));
    let observed_range = build_observed_range(
        ordered,
        window_indices,
        retained_earliest_ms,
        retained_latest_ms,
    );
    let (marker_start, marker_end) = compute_marker_range(&requested_range, &observed_range);

    let (target_global_idx, missing_target_note) = unpack_target_resolution(target_resolution);

    let Some(&sensor_ref_snap) = target_global_idx
        .and_then(|idx| ordered.get(idx))
        .or_else(|| window_indices.last().and_then(|&i| ordered.get(i)))
        .or_else(|| ordered.first())
    else {
        return build_empty_report(options, requested_range, markers, history_capacity);
    };

    let mut redacted_items_count = 1_usize;
    let coverage = build_coverage(
        ordered,
        window_indices,
        sensor_ref_snap,
        cadence_ms,
        (req_from, req_to),
        (expired_before_retention, missing_after_retention),
    );
    let timeline = build_redacted_timeline(ordered, window_indices, target_global_idx, cadence_ms);
    let target_ts_ms = target_global_idx
        .and_then(|idx| ordered.get(idx))
        .map(|s| s.timestamp_ms)
        .or(options.target_ms);
    let task_markers = build_redacted_markers(
        markers,
        marker_start,
        marker_end,
        target_ts_ms,
        &mut redacted_items_count,
    );

    let comparison = build_target_comparison(
        ordered,
        target_global_idx,
        options.baseline_ms,
        options.requested_lens,
        cadence_ms,
        &mut redacted_items_count,
    );

    let latest = retained_latest_ms.unwrap_or(earliest);
    let mut uncertainties = collect_uncertainties(
        &coverage,
        &comparison.baseline,
        (comparison.baseline_compacted, comparison.target_compacted),
        &task_markers,
        options.baseline_ms,
        (earliest, latest),
        options.to_ms.or(options.target_ms),
    );
    if let Some(note) = missing_target_note {
        uncertainties.push(note);
    }
    append_custom_threshold_uncertainty(options.custom_thresholds_active, &mut uncertainties);
    let provenance = build_provenance(&options, cadence_ms, history_capacity, ordered.len());

    IncidentReport {
        schema: String::from(REPORT_SCHEMA_ID),
        schema_version: REPORT_SCHEMA_VERSION,
        exported_by: format!("baro {BARO_VERSION}"),
        redaction: RedactionSummary::strict_default(redacted_items_count),
        host_alias: options.host_alias,
        host_context: Some(redacted_host_context(sensor_ref_snap)),
        requested_range,
        observed_range,
        coverage,
        baseline: comparison.baseline,
        baseline_measurements: comparison.baseline_measurements,
        target_measurements: comparison.target_measurements,
        deltas: comparison.deltas,
        workloads: comparison.workloads,
        contradictory_evidence: comparison.contradictory_evidence,
        uncertainties,
        provenance,
        timeline,
        task_markers,
    }
}

struct TargetComparison {
    baseline: BaselineSelection,
    baseline_measurements: Option<IncidentMeasurements>,
    target_measurements: Option<IncidentMeasurements>,
    deltas: Vec<MetricDelta>,
    workloads: Vec<WorkloadAssociation>,
    contradictory_evidence: Vec<ContradictoryEvidence>,
    baseline_compacted: bool,
    target_compacted: bool,
}

fn unpack_target_resolution(res: TargetResolution) -> (Option<usize>, Option<UncertaintyNote>) {
    match res {
        TargetResolution::Found(idx) => (Some(idx), None),
        TargetResolution::Unavailable {
            requested_ms,
            nearest_dist_ms,
        } => (
            None,
            Some(UncertaintyNote {
                code: String::from("requested_target_unavailable"),
                summary: String::from("Requested target timestamp had no matching retained sample"),
                detail: format!(
                    "Requested target {requested_ms} ms was {nearest_dist_ms} ms away from the nearest retained sample; target measurements were omitted."
                ),
            }),
        ),
    }
}

fn build_target_comparison(
    ordered: &[&SystemSnapshot],
    target_global_idx: Option<usize>,
    pinned_baseline_ms: Option<u64>,
    requested_lens: Lens,
    cadence_ms: Option<u64>,
    redacted_items_count: &mut usize,
) -> TargetComparison {
    let Some(target_idx) = target_global_idx else {
        return TargetComparison {
            baseline: BaselineSelection {
                strategy: BaselineStrategy::Unavailable,
                period_start_ms: None,
                period_end_ms: None,
                candidate_sample_count: 0,
                selected_timestamp_ms: None,
                selected_health: None,
                rationale: String::from(
                    "Baseline comparison omitted because requested target timestamp had no matching sample.",
                ),
            },
            baseline_measurements: None,
            target_measurements: None,
            deltas: Vec::new(),
            workloads: Vec::new(),
            contradictory_evidence: Vec::new(),
            baseline_compacted: false,
            target_compacted: false,
        };
    };
    let Some(&target_snap) = ordered.get(target_idx) else {
        return TargetComparison {
            baseline: BaselineSelection {
                strategy: BaselineStrategy::Unavailable,
                period_start_ms: None,
                period_end_ms: None,
                candidate_sample_count: 0,
                selected_timestamp_ms: None,
                selected_health: None,
                rationale: String::from("Target reading was unavailable."),
            },
            baseline_measurements: None,
            target_measurements: None,
            deltas: Vec::new(),
            workloads: Vec::new(),
            contradictory_evidence: Vec::new(),
            baseline_compacted: false,
            target_compacted: false,
        };
    };
    let target_eval = evaluate(target_snap, requested_lens);
    let (base_sel, base_idx) = select_baseline(
        ordered,
        target_idx,
        pinned_baseline_ms,
        requested_lens,
        cadence_ms,
    );
    let base_snap = base_idx.and_then(|idx| ordered.get(idx).copied());
    let base_eval = base_snap.map(|s| evaluate(s, requested_lens));
    let base_meas = base_snap
        .zip(base_eval.as_ref())
        .map(|(s, ev)| extract_measurements(s, ev));
    let tgt_meas = extract_measurements(target_snap, &target_eval);
    let deltas = compute_deltas(base_meas.as_ref(), &tgt_meas);
    let workloads = build_redacted_workloads(
        base_snap,
        base_eval.as_ref(),
        target_snap,
        &target_eval,
        redacted_items_count,
    );
    let contradictory_evidence = detect_contradictions(target_snap, &target_eval, &workloads);
    TargetComparison {
        baseline: base_sel,
        baseline_measurements: base_meas,
        target_measurements: Some(tgt_meas),
        deltas,
        workloads,
        contradictory_evidence,
        baseline_compacted: base_snap.is_some_and(|b| b.compacted_omitted_procs > 0),
        target_compacted: target_snap.compacted_omitted_procs > 0,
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
        .unwrap_or(DEFAULT_REPLAY_HINT);
    ReplayProvenance {
        source_kind: options.source_kind,
        reproducible_offline: true,
        baro_version: String::from(BARO_VERSION),
        cadence_ms,
        history_capacity_frames,
        source_history_capacity_frames: options.source_history_capacity_frames,
        history_retained_frames,
        replay_hint: sanitize_inline_text(hint, 128),
    }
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
    // Use lower median so a single outage in a 3-sample slice never inflates cadence,
    // and treat a solitary multi-second span (> 5s) as unknown cadence rather than normal polling.
    let med = diffs.get((diffs.len() - 1) / 2).copied()?;
    if diffs.len() == 1 && med > 5_000 {
        return None;
    }
    Some(med)
}

fn sanitize_app_basename(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("://") {
        return String::from("unknown-app");
    }
    // Inspect the full trimmed basename (after the last separator, stripped of control chars)
    // before splitting on whitespace so filenames with spaces like `payroll (1).py` or
    // `my secret.env` map safely instead of leaking the leading token.
    let whole_base: String = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if whole_base.is_empty() || whole_base.starts_with('.') {
        return String::from("unknown-app");
    }
    if let Some(runtime) = script_runtime_label(&whole_base) {
        return String::from(runtime);
    }
    if has_sensitive_dot_suffix(&whole_base) {
        return String::from("unknown-app");
    }

    // Strip any whitespace-separated command-line arguments if a label ever contained them.
    let first_tok = trimmed.split_whitespace().next().unwrap_or("");
    let full_base: String = first_tok
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if full_base.is_empty() || full_base.starts_with('.') {
        return String::from("unknown-app");
    }
    // Check script extensions and sensitive suffixes on the complete basename before truncation
    // or punctuation splitting so `payroll(1).py`, Unicode `客户.py`, and >64-char names never leak.
    if let Some(runtime) = script_runtime_label(&full_base) {
        return String::from(runtime);
    }
    if has_sensitive_dot_suffix(&full_base) || contains_private_or_cmdline_token(&full_base) {
        return String::from("unknown-app");
    }
    let truncated: String = full_base.chars().take(MAX_APP_NAME_CHARS).collect();
    if truncated.is_empty()
        || truncated.starts_with('.')
        || script_runtime_label(&truncated).is_some()
        || has_sensitive_dot_suffix(&truncated)
        || contains_private_or_cmdline_token(&truncated)
    {
        return String::from("unknown-app");
    }
    truncated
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
    if contains_private_or_cmdline_token(&cleaned) {
        return String::from("redacted");
    }
    cleaned
}

fn round3(val: f64) -> f64 {
    if !val.is_finite() {
        return 0.0;
    }
    let rounded = (val * 1000.0).round() / 1000.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}
