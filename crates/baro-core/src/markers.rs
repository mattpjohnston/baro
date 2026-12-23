//! Optional scoped task boundary markers with malformed-input and flood protection.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};

use crate::types::DomainError;

/// Maximum retained task markers stored per host/session to bound memory.
pub const MAX_RETAINED_MARKERS: usize = 256;
/// Sliding window duration (10 seconds) for per-producer flood limiting.
pub const MARKER_FLOOD_WINDOW_MS: u64 = 10_000;
/// Maximum accepted markers from one producer within [`MARKER_FLOOD_WINDOW_MS`].
pub const MAX_MARKERS_PER_PRODUCER_WINDOW: usize = 32;
/// Maximum marker input payload size accepted from files or CLI streams (256 KiB).
pub const MAX_MARKER_INPUT_BYTES: usize = 256 * 1024;
/// Maximum single NDJSON marker line length in bytes (2 KiB).
pub const MAX_MARKER_LINE_BYTES: usize = 2 * 1024;
/// Maximum marker lines processed from a single input stream to bound flood parsing.
pub const MAX_MARKER_INPUT_LINES: usize = 2_048;

const MAX_PRODUCER_CHARS: usize = 64;
const MAX_SCOPE_CHARS: usize = 96;
const MAX_TASK_ID_CHARS: usize = 64;
const MAX_SUMMARY_CHARS: usize = 160;
const MAX_INGEST_WARNINGS: usize = 16;
const MAX_TRACKED_PRODUCERS: usize = 64;

/// Error constructing, parsing, or loading scoped task markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerError {
    Domain(DomainError),
    InvalidTimeRange { start_ms: u64, end_ms: u64 },
    InputTooLarge { bytes: usize, limit: usize },
    Io(String),
    Parse(String),
}

impl fmt::Display for MarkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(err) => err.fmt(f),
            Self::InvalidTimeRange { start_ms, end_ms } => {
                write!(
                    f,
                    "invalid marker time range: end_timestamp_ms ({end_ms}) < timestamp_ms ({start_ms})"
                )
            }
            Self::InputTooLarge { bytes, limit } => {
                write!(
                    f,
                    "marker input size ({bytes} bytes) exceeds limit ({limit} bytes)"
                )
            }
            Self::Io(msg) => write!(f, "marker I/O error: {msg}"),
            Self::Parse(msg) => write!(f, "malformed task marker: {msg}"),
        }
    }
}

impl std::error::Error for MarkerError {}

impl From<DomainError> for MarkerError {
    fn from(value: DomainError) -> Self {
        Self::Domain(value)
    }
}

fn validate_bounded_text(
    raw: &str,
    field: &'static str,
    max_chars: usize,
) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::EmptyIdentifier { field });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(DomainError::InvalidIdentifier {
            field,
            detail: "control characters are forbidden",
        });
    }
    if trimmed.chars().count() > max_chars {
        return Err(DomainError::InvalidIdentifier {
            field,
            detail: "exceeds maximum allowed length",
        });
    }
    Ok(trimmed.to_owned())
}

/// Validated explicit producer identifier (e.g. `cargo`, `ci-runner`, `pytorch`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct MarkerProducer(String);

impl MarkerProducer {
    /// Validates and constructs an explicit marker producer identifier.
    ///
    /// # Errors
    /// Returns [`DomainError`] if empty, oversized, or containing control characters.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        validate_bounded_text(raw.as_ref(), "producer", MAX_PRODUCER_CHARS).map(Self)
    }

    /// Borrowed producer identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for MarkerProducer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validated task marker scope (e.g. `build/workspace`, `eval/stage-2`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct MarkerScope(String);

impl MarkerScope {
    /// Validates and constructs a bounded task scope label.
    ///
    /// # Errors
    /// Returns [`DomainError`] if empty, oversized, or containing control characters.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        validate_bounded_text(raw.as_ref(), "scope", MAX_SCOPE_CHARS).map(Self)
    }

    /// Borrowed scope label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for MarkerScope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validated correlation ID tying task start, finish, and failure markers together.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct TaskId(String);

impl TaskId {
    /// Validates and constructs a task correlation identifier.
    ///
    /// # Errors
    /// Returns [`DomainError`] if empty, oversized, or containing control characters.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        validate_bounded_text(raw.as_ref(), "task_id", MAX_TASK_ID_CHARS).map(Self)
    }

    /// Borrowed task identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for TaskId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validated optional human-readable marker note (omitted from default reports unless approved).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct MarkerText(String);

impl MarkerText {
    /// Validates and constructs bounded marker text.
    ///
    /// # Errors
    /// Returns [`DomainError`] if empty, oversized, or containing control characters.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        validate_bounded_text(raw.as_ref(), "summary", MAX_SUMMARY_CHARS).map(Self)
    }

    /// Borrowed marker text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for MarkerText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Lifecycle phase recorded by a scoped task marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerKind {
    Start,
    Finish,
    Fail,
}

impl MarkerKind {
    /// Sentence-case label for UI and report display.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Finish => "Finish",
            Self::Fail => "Failure",
        }
    }
}

/// Single validated task boundary annotation emitted by an explicit producer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskMarker {
    pub producer: MarkerProducer,
    pub scope: MarkerScope,
    pub task_id: TaskId,
    pub kind: MarkerKind,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<MarkerText>,
    #[serde(default)]
    pub approved_for_export: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskMarker {
    producer: MarkerProducer,
    scope: MarkerScope,
    task_id: TaskId,
    kind: MarkerKind,
    timestamp_ms: u64,
    #[serde(default)]
    end_timestamp_ms: Option<u64>,
    #[serde(default)]
    summary: Option<MarkerText>,
    #[serde(default)]
    approved_for_export: bool,
}

impl<'de> Deserialize<'de> for TaskMarker {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawTaskMarker::deserialize(deserializer)?;
        let mut marker = Self::new(
            raw.producer,
            raw.scope,
            raw.task_id,
            raw.kind,
            raw.timestamp_ms,
        );
        if let Some(end_ms) = raw.end_timestamp_ms {
            marker = marker
                .with_end_timestamp_ms(end_ms)
                .map_err(serde::de::Error::custom)?;
        }
        if let Some(summary) = raw.summary {
            marker = marker.with_summary(summary, raw.approved_for_export);
        } else {
            marker.approved_for_export = raw.approved_for_export;
        }
        Ok(marker)
    }
}

impl TaskMarker {
    /// Constructs a validated point-in-time [`TaskMarker`] with unapproved text omitted by default.
    #[must_use]
    pub const fn new(
        producer: MarkerProducer,
        scope: MarkerScope,
        task_id: TaskId,
        kind: MarkerKind,
        timestamp_ms: u64,
    ) -> Self {
        Self {
            producer,
            scope,
            task_id,
            kind,
            timestamp_ms,
            end_timestamp_ms: None,
            summary: None,
            approved_for_export: false,
        }
    }

    /// Attaches an inclusive end timestamp, ensuring `end_ms >= timestamp_ms`.
    ///
    /// # Errors
    /// Returns [`MarkerError::InvalidTimeRange`] if `end_ms < self.timestamp_ms`.
    pub fn with_end_timestamp_ms(mut self, end_ms: u64) -> Result<Self, MarkerError> {
        if end_ms < self.timestamp_ms {
            return Err(MarkerError::InvalidTimeRange {
                start_ms: self.timestamp_ms,
                end_ms,
            });
        }
        self.end_timestamp_ms = Some(end_ms);
        Ok(self)
    }

    /// Attaches optional task text and whether it is explicitly approved for redacted export.
    #[must_use]
    pub fn with_summary(mut self, summary: MarkerText, approved_for_export: bool) -> Self {
        self.summary = Some(summary);
        self.approved_for_export = approved_for_export;
        self
    }

    /// Parses one JSON marker record strictly (rejecting unknown fields, oversized lines, or invalid ranges).
    ///
    /// # Errors
    /// Returns [`MarkerError`] when the input exceeds size limits or fails schema validation.
    pub fn parse_json_line(line: &str) -> Result<Self, MarkerError> {
        if line.len() > MAX_MARKER_LINE_BYTES {
            return Err(MarkerError::InputTooLarge {
                bytes: line.len(),
                limit: MAX_MARKER_LINE_BYTES,
            });
        }
        serde_json::from_str::<Self>(line).map_err(|err| MarkerError::Parse(err.to_string()))
    }

    /// Inclusive end timestamp (`end_timestamp_ms` if provided, else `timestamp_ms`).
    #[must_use]
    pub fn effective_end_ms(&self) -> u64 {
        self.end_timestamp_ms.unwrap_or(self.timestamp_ms)
    }

    /// Whether this marker overlaps the inclusive interval `[start_ms, end_ms]`.
    #[must_use]
    pub fn overlaps_range(&self, start_ms: u64, end_ms: u64) -> bool {
        let (lo, hi) = if start_ms <= end_ms {
            (start_ms, end_ms)
        } else {
            (end_ms, start_ms)
        };
        self.timestamp_ms <= hi && self.effective_end_ms() >= lo
    }
}

/// Outcome of attempting to ingest one validated marker into [`TaskMarkerStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerIngestStatus {
    Accepted,
    AcceptedEvictedOldest,
    DuplicateIgnored,
    DroppedFloodLimit,
}

/// Summary of parsing and ingesting an optional NDJSON stream of task markers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkerIngestSummary {
    pub accepted: usize,
    pub duplicate_ignored: usize,
    pub rejected_malformed: usize,
    pub dropped_flood: usize,
    pub evicted_oldest: usize,
    pub truncated_input_lines: usize,
    pub warnings: Vec<String>,
}

impl MarkerIngestSummary {
    fn push_warning(&mut self, msg: String) {
        if self.warnings.len() < MAX_INGEST_WARNINGS {
            self.warnings.push(msg);
        }
    }
}

/// Bounded, flood-protected storage for optional scoped task markers.
#[derive(Debug, Clone)]
pub struct TaskMarkerStore {
    markers: VecDeque<TaskMarker>,
    capacity: usize,
    max_per_producer_window: usize,
    flood_window_ms: u64,
    producer_windows: HashMap<String, VecDeque<u64>>,
    rejected_malformed_total: usize,
    dropped_flood_total: usize,
}

impl Default for TaskMarkerStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskMarkerStore {
    /// Creates an empty store using default capacity (`256`) and flood limits (`32 / 10s` per producer).
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            MAX_RETAINED_MARKERS,
            MAX_MARKERS_PER_PRODUCER_WINDOW,
            MARKER_FLOOD_WINDOW_MS,
        )
    }

    /// Creates an empty store with explicit bounded capacity and per-producer flood window limits.
    #[must_use]
    pub fn with_limits(
        capacity: usize,
        max_per_producer_window: usize,
        flood_window_ms: u64,
    ) -> Self {
        Self {
            markers: VecDeque::new(),
            capacity: capacity.clamp(1, MAX_RETAINED_MARKERS),
            max_per_producer_window: max_per_producer_window.max(1),
            flood_window_ms: flood_window_ms.max(1),
            producer_windows: HashMap::new(),
            rejected_malformed_total: 0,
            dropped_flood_total: 0,
        }
    }

    /// Number of retained markers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.markers.len()
    }

    /// Whether no markers are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.markers.is_empty()
    }

    /// Total malformed lines rejected across NDJSON ingests.
    #[must_use]
    pub const fn rejected_malformed_total(&self) -> usize {
        self.rejected_malformed_total
    }

    /// Total markers dropped by per-producer flood protection.
    #[must_use]
    pub const fn dropped_flood_total(&self) -> usize {
        self.dropped_flood_total
    }

    /// Records a single validated marker with duplicate filtering, per-producer flood limiting, and bounded eviction.
    pub fn ingest(&mut self, marker: TaskMarker) -> MarkerIngestStatus {
        if self.markers.iter().any(|existing| {
            existing.producer == marker.producer
                && existing.scope == marker.scope
                && existing.task_id == marker.task_id
                && existing.kind == marker.kind
                && existing.timestamp_ms == marker.timestamp_ms
                && existing.end_timestamp_ms == marker.end_timestamp_ms
        }) {
            return MarkerIngestStatus::DuplicateIgnored;
        }

        let key = marker.producer.as_str().to_owned();
        if !self.producer_windows.contains_key(&key)
            && self.producer_windows.len() >= MAX_TRACKED_PRODUCERS
        {
            // Evict the stalest producer window whose newest marker is older than the active flood window;
            // otherwise treat excessive distinct-producer bursts as a flood to bound memory.
            let stale_key = self
                .producer_windows
                .iter()
                .filter_map(|(prod, win)| {
                    let newest = win.back().copied().unwrap_or(0);
                    (marker.timestamp_ms.saturating_sub(newest) > self.flood_window_ms)
                        .then_some((newest, prod.clone()))
                })
                .min_by_key(|(ts, _)| *ts)
                .map(|(_, prod)| prod);
            if let Some(evict) = stale_key {
                let _ = self.producer_windows.remove(&evict);
            } else {
                self.dropped_flood_total = self.dropped_flood_total.saturating_add(1);
                return MarkerIngestStatus::DroppedFloodLimit;
            }
        }
        let win = self.producer_windows.entry(key).or_default();
        // Keep the per-producer rate window anchored to the newest seen timestamp so backdated floods cannot bypass caps.
        let latest_ts = win.back().copied().unwrap_or(marker.timestamp_ms);
        let anchor_ts = latest_ts.max(marker.timestamp_ms);
        let min_window_ts = anchor_ts.saturating_sub(self.flood_window_ms);
        while win.front().is_some_and(|&ts| ts < min_window_ts) {
            let _ = win.pop_front();
        }
        if win.len() >= self.max_per_producer_window {
            self.dropped_flood_total = self.dropped_flood_total.saturating_add(1);
            return MarkerIngestStatus::DroppedFloodLimit;
        }
        let insert_pos = win.partition_point(|&ts| ts <= marker.timestamp_ms);
        win.insert(insert_pos, marker.timestamp_ms);

        let mut evicted = false;
        if self.markers.len() >= self.capacity {
            let _ = self.markers.pop_front();
            evicted = true;
        }
        self.markers.push_back(marker);
        if evicted {
            MarkerIngestStatus::AcceptedEvictedOldest
        } else {
            MarkerIngestStatus::Accepted
        }
    }

    /// Parses and ingests optional newline-delimited JSON markers safely, bounding line count and rejecting malformed lines.
    pub fn ingest_ndjson(&mut self, raw: &str) -> MarkerIngestSummary {
        let mut summary = MarkerIngestSummary::default();
        if raw.len() > MAX_MARKER_INPUT_BYTES {
            self.rejected_malformed_total = self.rejected_malformed_total.saturating_add(1);
            summary.rejected_malformed = summary.rejected_malformed.saturating_add(1);
            summary.push_warning(format!(
                "marker input exceeds maximum size ({} > {} bytes); ignored",
                raw.len(),
                MAX_MARKER_INPUT_BYTES
            ));
            return summary;
        }

        for (idx, raw_line) in raw.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if idx >= MAX_MARKER_INPUT_LINES {
                summary.truncated_input_lines = summary.truncated_input_lines.saturating_add(1);
                self.dropped_flood_total = self.dropped_flood_total.saturating_add(1);
                summary.dropped_flood = summary.dropped_flood.saturating_add(1);
                if summary.truncated_input_lines == 1 {
                    summary.push_warning(format!(
                        "marker stream truncated past {MAX_MARKER_INPUT_LINES} lines"
                    ));
                }
                continue;
            }
            match TaskMarker::parse_json_line(line) {
                Ok(marker) => match self.ingest(marker) {
                    MarkerIngestStatus::Accepted => {
                        summary.accepted = summary.accepted.saturating_add(1);
                    }
                    MarkerIngestStatus::AcceptedEvictedOldest => {
                        summary.accepted = summary.accepted.saturating_add(1);
                        summary.evicted_oldest = summary.evicted_oldest.saturating_add(1);
                    }
                    MarkerIngestStatus::DuplicateIgnored => {
                        summary.duplicate_ignored = summary.duplicate_ignored.saturating_add(1);
                    }
                    MarkerIngestStatus::DroppedFloodLimit => {
                        summary.dropped_flood = summary.dropped_flood.saturating_add(1);
                        if summary.dropped_flood == 1 {
                            summary.push_warning(String::from(
                                "producer exceeded marker flood rate limit; excess markers dropped",
                            ));
                        }
                    }
                },
                Err(err) => {
                    self.rejected_malformed_total = self.rejected_malformed_total.saturating_add(1);
                    summary.rejected_malformed = summary.rejected_malformed.saturating_add(1);
                    summary.push_warning(format!("line {}: {err}", idx + 1));
                }
            }
        }
        summary
    }

    /// Reads an optional bounded NDJSON marker file from disk without panicking or allocating unbounded memory.
    ///
    /// # Errors
    /// Returns [`MarkerError::Io`] or [`MarkerError::InputTooLarge`] if the file cannot be read or exceeds 256 KiB.
    pub fn load_ndjson_file(&mut self, path: &Path) -> Result<MarkerIngestSummary, MarkerError> {
        let file = File::open(path).map_err(|err| MarkerError::Io(err.to_string()))?;
        let mut buf = Vec::new();
        file.take((MAX_MARKER_INPUT_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|err| MarkerError::Io(err.to_string()))?;
        if buf.len() > MAX_MARKER_INPUT_BYTES {
            return Err(MarkerError::InputTooLarge {
                bytes: buf.len(),
                limit: MAX_MARKER_INPUT_BYTES,
            });
        }
        let raw = String::from_utf8(buf)
            .map_err(|err| MarkerError::Parse(format!("marker file is not valid UTF-8: {err}")))?;
        Ok(self.ingest_ndjson(&raw))
    }

    /// Returns retained markers overlapping `[start_ms, end_ms]` in deterministic chronological order.
    #[must_use]
    pub fn markers_in_range(&self, start_ms: u64, end_ms: u64) -> Vec<&TaskMarker> {
        let mut matched: Vec<&TaskMarker> = self
            .markers
            .iter()
            .filter(|m| m.overlaps_range(start_ms, end_ms))
            .collect();
        matched.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| a.producer.cmp(&b.producer))
                .then_with(|| a.scope.cmp(&b.scope))
                .then_with(|| a.task_id.cmp(&b.task_id))
                .then_with(|| a.kind.cmp(&b.kind))
        });
        matched
    }

    /// Iterates all retained markers in chronological order.
    #[must_use]
    pub fn all_sorted(&self) -> Vec<&TaskMarker> {
        self.markers_in_range(0, u64::MAX)
    }

    /// Clears all retained markers and flood counters.
    pub fn clear(&mut self) {
        self.markers.clear();
        self.producer_windows.clear();
        self.rejected_malformed_total = 0;
        self.dropped_flood_total = 0;
    }
}
