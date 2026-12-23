//! Optional scoped task boundary markers with malformed-input and flood protection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize};

use crate::report_redact::{
    is_safe_identifier_label, is_safe_scope_label, open_regular_file_readonly,
    open_regular_file_rw_create, sanitize_json_error,
};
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
const MAX_RETAINED_PER_PRODUCER: usize = 64;
const MAX_TRACKED_TIMESTAMPS_PER_PRODUCER: usize = 128;
const MAX_TRACKED_PRIVATE_TOKENS: usize = 1_024;

/// Opens or creates a local regular task-marker file read-write (`0o600` on Unix) without
/// following symlinks or blocking on named pipes/FIFOs.
///
/// # Errors
/// Returns [`MarkerError::Io`] if the path is a symlink, special file, or cannot be opened safely.
pub fn open_regular_file_for_append(path: &Path) -> Result<File, MarkerError> {
    open_regular_file_rw_create(path).map_err(|msg| MarkerError::Io(String::from(msg)))
}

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
        serde_json::from_str::<Self>(line)
            .map_err(|err| MarkerError::Parse(sanitize_json_error(&err)))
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
    DroppedLowerPriority,
}

/// Summary of parsing and ingesting an optional NDJSON stream of task markers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkerIngestSummary {
    pub accepted: usize,
    pub duplicate_ignored: usize,
    pub rejected_malformed: usize,
    pub dropped_flood: usize,
    pub evicted_oldest: usize,
    pub dropped_lower_priority: usize,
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

#[derive(Debug, Clone)]
struct ProducerRateState {
    high_water_ms: u64,
    recent_accepted: VecDeque<u64>,
    evicted_history: bool,
}

impl ProducerRateState {
    fn new(first_ts: u64) -> Self {
        Self {
            high_water_ms: first_ts,
            recent_accepted: VecDeque::new(),
            evicted_history: false,
        }
    }

    fn try_admit(
        &mut self,
        ts: u64,
        retained_ts: &[u64],
        max_per_window: usize,
        flood_window_ms: u64,
    ) -> bool {
        let min_active = self.high_water_ms.saturating_sub(flood_window_ms);
        if self.evicted_history && ts < min_active {
            return false;
        }
        if would_exceed_sliding_window(
            retained_ts.iter().copied(),
            ts,
            max_per_window,
            flood_window_ms,
        ) || would_exceed_sliding_window(
            self.recent_accepted.iter().copied(),
            ts,
            max_per_window,
            flood_window_ms,
        ) {
            return false;
        }
        if ts > self.high_water_ms {
            self.high_water_ms = ts;
        }
        let history_cap = MAX_TRACKED_TIMESTAMPS_PER_PRODUCER
            .max(max_per_window.saturating_mul(4))
            .min(512);
        if self.recent_accepted.len() >= history_cap {
            let _ = self.recent_accepted.pop_front();
            self.evicted_history = true;
        }
        self.recent_accepted.push_back(ts);
        true
    }
}

fn would_exceed_sliding_window(
    timestamps: impl IntoIterator<Item = u64>,
    candidate: u64,
    max_per_window: usize,
    window_ms: u64,
) -> bool {
    let lo = candidate.saturating_sub(window_ms);
    let hi = candidate.saturating_add(window_ms);
    let mut nearby: Vec<u64> = timestamps
        .into_iter()
        .filter(|&t| t >= lo && t <= hi)
        .collect();
    nearby.push(candidate);
    nearby.sort_unstable();
    let mut left = 0_usize;
    for right in 0..nearby.len() {
        let right_val = nearby.get(right).copied().unwrap_or(0);
        while right_val.saturating_sub(nearby.get(left).copied().unwrap_or(0)) > window_ms {
            left = left.saturating_add(1);
        }
        if right.saturating_sub(left).saturating_add(1) > max_per_window {
            return true;
        }
    }
    false
}

/// Bounded, flood-protected storage for optional scoped task markers.
#[derive(Debug, Clone)]
pub struct TaskMarkerStore {
    markers: VecDeque<TaskMarker>,
    capacity: usize,
    max_per_producer_window: usize,
    flood_window_ms: u64,
    producer_windows: HashMap<String, ProducerRateState>,
    rejected_malformed_total: usize,
    dropped_flood_total: usize,
    evicted_total: usize,
    dropped_lower_priority_total: usize,
    seen_private_tokens: Vec<String>,
    seen_private_token_set: HashSet<String>,
    private_tokens_overflowed: bool,
    attached_file: Option<MarkerFileWatcher>,
    attached_file_stale: bool,
    revision: u64,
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
            evicted_total: 0,
            dropped_lower_priority_total: 0,
            seen_private_tokens: Vec::new(),
            seen_private_token_set: HashSet::new(),
            private_tokens_overflowed: false,
            attached_file: None,
            attached_file_stale: false,
            revision: 0,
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

    /// Total previously accepted markers evicted by store or per-producer retention bounds.
    #[must_use]
    pub const fn evicted_total(&self) -> usize {
        self.evicted_total
    }

    /// Total incoming lower-priority markers discarded to preserve higher-priority retained boundaries.
    #[must_use]
    pub const fn dropped_lower_priority_total(&self) -> usize {
        self.dropped_lower_priority_total
    }

    /// Whether the last refresh of an attached marker file failed (file missing, unsafe, or oversized).
    #[must_use]
    pub const fn is_attached_file_stale(&self) -> bool {
        self.attached_file_stale
    }

    /// Monotonic revision incremented whenever retained markers, stale state, or overflow state change.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns bounded private marker tokens observed across retention and eviction, plus whether the index overflowed.
    #[must_use]
    pub(crate) fn private_token_history(&self) -> (&[String], bool) {
        (&self.seen_private_tokens, self.private_tokens_overflowed)
    }

    fn record_private_tokens_for(&mut self, marker: &TaskMarker) {
        self.record_private_token(marker.task_id.as_str());
        let prod = marker.producer.as_str();
        if !is_safe_identifier_label(prod, 48) {
            self.record_private_token(prod);
        }
        let scope = marker.scope.as_str();
        if !is_safe_scope_label(scope, 64) {
            self.record_private_token(scope);
        }
    }

    fn record_private_token(&mut self, token: &str) {
        if token.is_empty() {
            return;
        }
        if token.len() > 256 {
            self.private_tokens_overflowed = true;
            return;
        }
        let key = token.to_ascii_lowercase();
        if self.seen_private_token_set.contains(&key) {
            return;
        }
        if self.seen_private_tokens.len() >= MAX_TRACKED_PRIVATE_TOKENS {
            self.private_tokens_overflowed = true;
            return;
        }
        let _ = self.seen_private_token_set.insert(key);
        self.seen_private_tokens.push(token.to_owned());
    }

    fn record_malformed_field_value(&mut self, key: &str, val: &serde_json::Value) {
        match val {
            serde_json::Value::Null => {}
            serde_json::Value::String(raw) => self.record_malformed_scalar(key, raw),
            serde_json::Value::Number(num) => self.record_malformed_scalar(key, &num.to_string()),
            _ => {
                self.private_tokens_overflowed = true;
            }
        }
    }

    fn record_malformed_scalar(&mut self, key: &str, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let should_record = match key {
            "task_id" => true,
            "producer" => !is_safe_identifier_label(trimmed, 48),
            "scope" => !is_safe_scope_label(trimmed, 64),
            _ => false,
        };
        if should_record {
            self.record_private_token(trimmed);
        }
    }

    fn record_private_tokens_from_malformed_line(&mut self, line: &str) {
        self.scan_raw_private_fields(line);
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(line)
        {
            for key in ["task_id", "producer", "scope"] {
                if let Some(val) = map.get(key) {
                    self.record_malformed_field_value(key, val);
                }
            }
        }
    }

    fn scan_raw_private_fields(&mut self, line: &str) {
        for key in ["task_id", "producer", "scope"] {
            let extracted = extract_all_raw_json_fields(line, key);
            for raw in extracted.scalars {
                self.record_malformed_scalar(key, &raw);
            }
            if extracted.incomplete_or_complex {
                self.private_tokens_overflowed = true;
            }
        }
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

        // Record validated private tokens before flood-limit checks so even flood-dropped
        // markers cannot have their private IDs leaked by later approved summaries.
        self.record_private_tokens_for(&marker);

        let key = marker.producer.as_str().to_owned();
        if !self.producer_windows.contains_key(&key)
            && self.producer_windows.len() >= MAX_TRACKED_PRODUCERS
        {
            // Evict the stalest producer window whose high-water timestamp is older than the active flood window;
            // otherwise treat excessive distinct-producer bursts as a flood to bound memory.
            let stale_key = self
                .producer_windows
                .iter()
                .filter_map(|(prod, state)| {
                    (marker.timestamp_ms.saturating_sub(state.high_water_ms) > self.flood_window_ms)
                        .then_some((state.high_water_ms, prod.clone()))
                })
                .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
                .map(|(_, prod)| prod);
            if let Some(evict) = stale_key {
                let _ = self.producer_windows.remove(&evict);
            } else {
                self.dropped_flood_total = self.dropped_flood_total.saturating_add(1);
                self.revision = self.revision.saturating_add(1);
                return MarkerIngestStatus::DroppedFloodLimit;
            }
        }
        let retained_for_producer: Vec<u64> = self
            .markers
            .iter()
            .filter(|existing| existing.producer == marker.producer)
            .map(|existing| existing.timestamp_ms)
            .collect();
        let rate_state = self
            .producer_windows
            .entry(key)
            .or_insert_with(|| ProducerRateState::new(marker.timestamp_ms));
        if !rate_state.try_admit(
            marker.timestamp_ms,
            &retained_for_producer,
            self.max_per_producer_window,
            self.flood_window_ms,
        ) {
            self.dropped_flood_total = self.dropped_flood_total.saturating_add(1);
            self.revision = self.revision.saturating_add(1);
            return MarkerIngestStatus::DroppedFloodLimit;
        }

        let per_producer_cap = MAX_RETAINED_PER_PRODUCER.min(self.capacity);
        let producer_owned = self
            .markers
            .iter()
            .filter(|existing| existing.producer == marker.producer)
            .count();
        let eviction_scope = if producer_owned >= per_producer_cap {
            Some(Some(&marker.producer))
        } else if self.markers.len() >= self.capacity {
            Some(None)
        } else {
            None
        };
        let evicted = if let Some(filter) = eviction_scope {
            if let Some(pos) = select_eviction_index(&self.markers, filter) {
                let victim_rank = self
                    .markers
                    .get(pos)
                    .map_or(0, |existing| marker_kind_rank(existing.kind));
                if marker_kind_rank(marker.kind) < victim_rank {
                    // Never allow an incoming lower-priority marker to displace higher-priority retained boundaries.
                    self.dropped_lower_priority_total =
                        self.dropped_lower_priority_total.saturating_add(1);
                    self.revision = self.revision.saturating_add(1);
                    return MarkerIngestStatus::DroppedLowerPriority;
                }
                let _ = self.markers.remove(pos);
                true
            } else {
                false
            }
        } else {
            false
        };
        if evicted {
            self.evicted_total = self.evicted_total.saturating_add(1);
        }
        self.markers.push_back(marker);
        self.revision = self.revision.saturating_add(1);
        if evicted {
            MarkerIngestStatus::AcceptedEvictedOldest
        } else {
            MarkerIngestStatus::Accepted
        }
    }

    /// Parses and ingests optional newline-delimited JSON markers safely, bounding line count and rejecting malformed lines.
    pub fn ingest_ndjson(&mut self, raw: &str) -> MarkerIngestSummary {
        self.ingest_ndjson_bytes(raw.as_bytes())
    }

    /// Parses bounded raw NDJSON bytes line-by-line so one invalid UTF-8 line never aborts valid markers.
    pub fn ingest_ndjson_bytes(&mut self, raw: &[u8]) -> MarkerIngestSummary {
        let mut summary = MarkerIngestSummary::default();
        if raw.len() > MAX_MARKER_INPUT_BYTES {
            self.private_tokens_overflowed = true;
            self.rejected_malformed_total = self.rejected_malformed_total.saturating_add(1);
            self.revision = self.revision.saturating_add(1);
            summary.rejected_malformed = summary.rejected_malformed.saturating_add(1);
            summary.push_warning(format!(
                "marker input exceeds maximum size ({} > {} bytes); ignored",
                raw.len(),
                MAX_MARKER_INPUT_BYTES
            ));
            return summary;
        }

        let mut non_empty_lines = 0_usize;
        for (idx, raw_line) in raw.split(|&b| b == b'\n').enumerate() {
            let trimmed_bytes = trim_ascii_line(raw_line);
            if trimmed_bytes.is_empty() || trimmed_bytes.first() == Some(&b'#') {
                continue;
            }
            if non_empty_lines >= MAX_MARKER_INPUT_LINES {
                // Truncated lines could carry unindexed private IDs; fail closed on producer/scope/summary.
                self.private_tokens_overflowed = true;
                summary.truncated_input_lines = summary.truncated_input_lines.saturating_add(1);
                self.dropped_flood_total = self.dropped_flood_total.saturating_add(1);
                self.revision = self.revision.saturating_add(1);
                summary.dropped_flood = summary.dropped_flood.saturating_add(1);
                if summary.truncated_input_lines == 1 {
                    summary.push_warning(format!(
                        "marker stream truncated past {MAX_MARKER_INPUT_LINES} lines"
                    ));
                }
                continue;
            }
            non_empty_lines = non_empty_lines.saturating_add(1);

            let Ok(line) = std::str::from_utf8(trimmed_bytes) else {
                let lossy = String::from_utf8_lossy(trimmed_bytes);
                self.record_private_tokens_from_malformed_line(&lossy);
                self.rejected_malformed_total = self.rejected_malformed_total.saturating_add(1);
                self.revision = self.revision.saturating_add(1);
                summary.rejected_malformed = summary.rejected_malformed.saturating_add(1);
                summary.push_warning(format!("line {}: invalid UTF-8", idx + 1));
                continue;
            };
            // Guard against duplicate private keys in valid JSON (e.g. `{"task_id":"a","task_id":"b",...}`),
            // since serde keeps only the last value during deserialization.
            if line.matches("\"task_id\"").count() > 1
                || line.matches("\"producer\"").count() > 1
                || line.matches("\"scope\"").count() > 1
            {
                self.scan_raw_private_fields(line);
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
                    MarkerIngestStatus::DroppedLowerPriority => {
                        summary.dropped_lower_priority =
                            summary.dropped_lower_priority.saturating_add(1);
                    }
                },
                Err(err) => {
                    self.record_private_tokens_from_malformed_line(line);
                    self.rejected_malformed_total = self.rejected_malformed_total.saturating_add(1);
                    self.revision = self.revision.saturating_add(1);
                    summary.rejected_malformed = summary.rejected_malformed.saturating_add(1);
                    summary.push_warning(format!("line {}: {err}", idx + 1));
                }
            }
        }
        summary
    }

    /// Reads an optional bounded NDJSON marker file from disk safely (rejecting symlinks, pipes, and oversized files).
    ///
    /// # Errors
    /// Returns [`MarkerError::Io`] or [`MarkerError::InputTooLarge`] if the file is unsafe, unreadable, or exceeds 256 KiB.
    pub fn load_ndjson_file(&mut self, path: &Path) -> Result<MarkerIngestSummary, MarkerError> {
        let (file, file_len) =
            open_regular_file_readonly(path).map_err(|msg| MarkerError::Io(String::from(msg)))?;
        if file_len > MAX_MARKER_INPUT_BYTES as u64 {
            self.private_tokens_overflowed = true;
            self.revision = self.revision.saturating_add(1);
            return Err(MarkerError::InputTooLarge {
                bytes: usize::try_from(file_len).unwrap_or(usize::MAX),
                limit: MAX_MARKER_INPUT_BYTES,
            });
        }
        let mut buf = Vec::new();
        file.take((MAX_MARKER_INPUT_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|_| MarkerError::Io(String::from("unable to read task marker file")))?;
        if buf.len() > MAX_MARKER_INPUT_BYTES {
            self.private_tokens_overflowed = true;
            self.revision = self.revision.saturating_add(1);
            return Err(MarkerError::InputTooLarge {
                bytes: buf.len(),
                limit: MAX_MARKER_INPUT_BYTES,
            });
        }
        Ok(self.ingest_ndjson_bytes(&buf))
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

    /// Attaches an optional local NDJSON marker file for initial load and bounded live refresh.
    ///
    /// # Errors
    /// Returns [`MarkerError`] if the file fails safety, size, or read checks.
    pub fn attach_file(&mut self, path: PathBuf) -> Result<MarkerIngestSummary, MarkerError> {
        let stamp = regular_file_stamp(&path);
        let summary = self.load_ndjson_file(&path)?;
        self.attached_file = Some(MarkerFileWatcher {
            path,
            last_stamp: stamp,
        });
        self.attached_file_stale = false;
        Ok(summary)
    }

    /// Reloads the attached NDJSON marker file only when its size or modification time changed.
    ///
    /// Replaces retained markers and counters cleanly on reload without double-counting
    /// malformed or flood-dropped entries. If the attached file disappears, becomes unsafe,
    /// or exceeds size bounds, marks the store stale so exported reports explicitly disclose it.
    pub fn refresh_attached_file(&mut self) -> bool {
        let Some(attached) = self.attached_file.as_ref() else {
            return false;
        };
        let Some(next_stamp) = regular_file_stamp(&attached.path) else {
            if !self.attached_file_stale {
                self.attached_file_stale = true;
                self.revision = self.revision.saturating_add(1);
            }
            return false;
        };
        if attached.last_stamp == Some(next_stamp) && !self.attached_file_stale {
            return false;
        }
        let next_rev = self.revision.saturating_add(1);
        let mut reloaded = self.fresh_with_same_limits();
        match reloaded.load_ndjson_file(&attached.path) {
            Ok(_) => {
                reloaded.attached_file = Some(MarkerFileWatcher {
                    path: attached.path.clone(),
                    last_stamp: Some(next_stamp),
                });
                reloaded.attached_file_stale = false;
                reloaded.revision = next_rev;
                *self = reloaded;
                true
            }
            Err(MarkerError::InputTooLarge { .. }) => {
                // An oversized append could introduce unindexed private IDs; fail closed until reloaded cleanly.
                let changed = !self.attached_file_stale || !self.private_tokens_overflowed;
                self.attached_file_stale = true;
                self.private_tokens_overflowed = true;
                if changed {
                    self.revision = next_rev;
                }
                false
            }
            Err(_) => {
                if !self.attached_file_stale {
                    self.attached_file_stale = true;
                    self.revision = next_rev;
                }
                false
            }
        }
    }

    /// Clears all retained markers and flood counters.
    pub fn clear(&mut self) {
        self.markers.clear();
        self.producer_windows.clear();
        self.rejected_malformed_total = 0;
        self.dropped_flood_total = 0;
        self.evicted_total = 0;
        self.dropped_lower_priority_total = 0;
        self.seen_private_tokens.clear();
        self.seen_private_token_set.clear();
        self.private_tokens_overflowed = false;
        self.attached_file_stale = false;
        self.revision = self.revision.saturating_add(1);
    }

    #[must_use]
    fn fresh_with_same_limits(&self) -> Self {
        Self::with_limits(
            self.capacity,
            self.max_per_producer_window,
            self.flood_window_ms,
        )
    }
}

const fn marker_kind_rank(kind: MarkerKind) -> u8 {
    match kind {
        MarkerKind::Start => 0,
        MarkerKind::Finish => 1,
        MarkerKind::Fail => 2,
    }
}

/// Evicts the oldest lowest-priority marker (`Start` before `Finish` before `Fail`)
/// so bounded retention preserves failure evidence instead of dropping it silently.
fn select_eviction_index(
    markers: &VecDeque<TaskMarker>,
    producer_filter: Option<&MarkerProducer>,
) -> Option<usize> {
    markers
        .iter()
        .enumerate()
        .filter(|(_, m)| producer_filter.is_none_or(|p| &m.producer == p))
        .min_by_key(|(idx, m)| (marker_kind_rank(m.kind), *idx))
        .map(|(idx, _)| idx)
}

#[derive(Debug, Clone)]
struct MarkerFileWatcher {
    path: PathBuf,
    last_stamp: Option<(u64, SystemTime)>,
}

fn regular_file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    Some((meta.len(), mtime))
}

fn trim_ascii_line(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[derive(Default)]
struct RawFieldScan {
    scalars: Vec<String>,
    incomplete_or_complex: bool,
}

fn extract_all_raw_json_fields(line: &str, key: &str) -> RawFieldScan {
    let needle = format!("\"{key}\"");
    let mut scan = RawFieldScan::default();
    let mut search = line;
    while let Some(pos) = search.find(&needle) {
        let Some(after_needle) = search.get(pos + needle.len()..) else {
            scan.incomplete_or_complex = true;
            break;
        };
        let after_key = after_needle.trim_start();
        let Some(after_colon) = after_key.strip_prefix(':') else {
            search = after_needle;
            continue;
        };
        let after_ws = after_colon.trim_start();
        if after_ws.is_empty() {
            scan.incomplete_or_complex = true;
            break;
        }
        if after_ws.starts_with('"') {
            let mut escaped = false;
            let mut closed_at = None;
            for (idx, ch) in after_ws.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    closed_at = Some(idx);
                    break;
                }
            }
            if let Some(end_idx) = closed_at {
                match after_ws
                    .get(..=end_idx)
                    .and_then(|raw_quoted| serde_json::from_str::<String>(raw_quoted).ok())
                {
                    Some(val) => scan.scalars.push(val),
                    None => scan.incomplete_or_complex = true,
                }
                search = after_ws.get(end_idx + 1..).unwrap_or("");
            } else {
                scan.incomplete_or_complex = true;
                break;
            }
            continue;
        }
        if let Some(rest) = after_ws.strip_prefix("null")
            && (rest.is_empty() || rest.starts_with([',', '}', ' ', '\t', '\r', '\n']))
        {
            search = rest;
            continue;
        }
        let num_end = after_ws
            .find(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E'))
            .unwrap_or(after_ws.len());
        if num_end > 0
            && let Some(num_tok) = after_ws.get(..num_end)
            && let Some(delim) = after_ws.get(num_end..).and_then(|r| r.chars().next())
            && matches!(delim, ',' | '}' | ' ' | '\t' | '\r' | '\n')
        {
            scan.scalars.push(num_tok.to_owned());
            search = after_ws.get(num_end..).unwrap_or("");
            continue;
        }
        scan.incomplete_or_complex = true;
        search = after_ws.get(1..).unwrap_or("");
    }
    scan
}
