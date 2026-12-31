//! Shared multi-host fleet overview domain model (`baro.fleet.v1`), deterministic sorting,
//! filtering, verdict derivation, and selection-stable interactive view controller.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::hosts::{Endpoint, HostRegistry, PeerOrigin, PeerStatus};
use crate::lens::evaluate;
use crate::sim::{DEMO_HOSTS, SimCollector, SimScenario};
use crate::types::{HealthState, HostId, Lens, Percent, SystemSnapshot, Watts};
use crate::workloads::PressureDomain;

/// Versioned schema identifier for serialized fleet snapshots.
pub const FLEET_SNAPSHOT_SCHEMA: &str = "baro.fleet.v1";

/// Default per-host probe timeout in milliseconds for `baro fleet`.
pub const DEFAULT_FLEET_TIMEOUT_MS: u64 = 2_000;

/// Minimum allowed per-host probe timeout in milliseconds.
pub const MIN_FLEET_TIMEOUT_MS: u64 = 50;

/// Maximum allowed per-host probe timeout in milliseconds.
pub const MAX_FLEET_TIMEOUT_MS: u64 = 30_000;

/// Default sample freshness threshold in milliseconds (matching `baro_core::pairing`).
pub const DEFAULT_STALE_THRESHOLD_MS: u64 = 5_000;

/// Maximum filter query length accepted across CLI, TUI, and GUI.
pub const MAX_FLEET_FILTER_CHARS: usize = 128;

/// Utilization thresholds below which a healthy host is classified as `Idle`.
const IDLE_CPU_MAX_PCT: f32 = 5.0;
const IDLE_GPU_MAX_PCT: f32 = 10.0;
const IDLE_STORAGE_BUSY_MAX_PCT: f32 = 5.0;
const IDLE_IO_BYTES_PER_SEC: u64 = 1_048_576;
const IDLE_NET_BYTES_PER_SEC: u64 = 1_048_576;

/// Effective sample staleness threshold accounting for a peer's advertised `tick_ms`.
#[must_use]
pub const fn effective_stale_threshold_ms(tick_ms: Option<u64>) -> u64 {
    match tick_ms {
        Some(interval) => {
            let scaled = interval.saturating_mul(5);
            if scaled > DEFAULT_STALE_THRESHOLD_MS {
                scaled
            } else {
                DEFAULT_STALE_THRESHOLD_MS
            }
        }
        None => DEFAULT_STALE_THRESHOLD_MS,
    }
}

/// Distinct fleet-level health and reachability state for one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetState {
    Stalled,
    Pressured,
    Offline,
    Unavailable,
    Reconnecting,
    Stale,
    Notice,
    Inactive,
    Healthy,
    Idle,
}

impl FleetState {
    /// Deterministic urgency rank for `FleetSort::Attention` (lower surfaces first).
    #[must_use]
    pub const fn attention_rank(self) -> u8 {
        match self {
            Self::Stalled => 0,
            Self::Pressured => 1,
            Self::Offline => 2,
            Self::Unavailable => 3,
            Self::Reconnecting => 4,
            Self::Stale => 5,
            Self::Notice => 6,
            Self::Inactive => 7,
            Self::Healthy => 8,
            Self::Idle => 9,
        }
    }

    /// Sentence-case human-readable verdict label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stalled => "Stalled",
            Self::Pressured => "Pressured",
            Self::Offline => "Offline",
            Self::Unavailable => "Unavailable",
            Self::Reconnecting => "Reconnecting",
            Self::Stale => "Stale",
            Self::Notice => "Notice",
            Self::Inactive => "Inactive",
            Self::Healthy => "Healthy",
            Self::Idle => "Idle",
        }
    }

    /// Concise verdict label fitting narrow (`58`-column) terminal rows cleanly.
    #[must_use]
    pub const fn narrow_label(self) -> &'static str {
        match self {
            Self::Stalled => "Stalled",
            Self::Pressured => "Pressured",
            Self::Offline => "Offline",
            Self::Unavailable => "Unavail",
            Self::Reconnecting => "Reconn",
            Self::Stale => "Stale",
            Self::Notice => "Notice",
            Self::Inactive => "Inactive",
            Self::Healthy => "Healthy",
            Self::Idle => "Idle",
        }
    }

    /// Whether the host is reached and currently unconstrained (`Healthy` or `Idle`).
    #[must_use]
    pub const fn is_healthy_or_idle(self) -> bool {
        matches!(self, Self::Healthy | Self::Idle)
    }

    /// Whether this state requires operator attention or reflects degraded/unreachable monitoring.
    #[must_use]
    pub const fn needs_attention(self) -> bool {
        matches!(
            self,
            Self::Stalled
                | Self::Pressured
                | Self::Offline
                | Self::Unavailable
                | Self::Reconnecting
                | Self::Stale
                | Self::Notice
        )
    }

    /// Whether this host could not supply fresh telemetry (partial fleet result).
    #[must_use]
    pub const fn is_partial_failure(self) -> bool {
        matches!(
            self,
            Self::Offline | Self::Unavailable | Self::Reconnecting | Self::Stale
        )
    }

    /// Maps this fleet state onto Baro's calm semantic severity scale for status dots/accents.
    #[must_use]
    pub const fn semantic_health(self) -> HealthState {
        match self {
            Self::Stalled | Self::Offline | Self::Unavailable => HealthState::Stalled,
            Self::Pressured | Self::Reconnecting | Self::Stale => HealthState::Pressured,
            Self::Notice => HealthState::Notice,
            Self::Healthy | Self::Idle | Self::Inactive => HealthState::Healthy,
        }
    }

    /// Whether this state should render with muted neutral styling instead of active status color.
    #[must_use]
    pub const fn is_muted(self) -> bool {
        matches!(self, Self::Idle | Self::Inactive)
    }
}

/// Deterministic sort order for fleet overview rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetSort {
    #[default]
    Attention,
    Name,
    Cpu,
    Memory,
    Age,
}

impl FleetSort {
    /// All sort modes in cycle order.
    pub const ALL: [Self; 5] = [
        Self::Attention,
        Self::Name,
        Self::Cpu,
        Self::Memory,
        Self::Age,
    ];

    /// Sentence-case display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Attention => "Attention",
            Self::Name => "Name",
            Self::Cpu => "CPU",
            Self::Memory => "Memory",
            Self::Age => "Age",
        }
    }

    /// Stable CLI/JSON token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attention => "attention",
            Self::Name => "name",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Age => "age",
        }
    }

    /// Advances to the next sort order cyclically.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Attention => Self::Name,
            Self::Name => Self::Cpu,
            Self::Cpu => Self::Memory,
            Self::Memory => Self::Age,
            Self::Age => Self::Attention,
        }
    }

    /// Moves to the previous sort order cyclically.
    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Attention => Self::Age,
            Self::Name => Self::Attention,
            Self::Cpu => Self::Name,
            Self::Memory => Self::Cpu,
            Self::Age => Self::Memory,
        }
    }

    /// Parses a sort token case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "attention" => Some(Self::Attention),
            "name" => Some(Self::Name),
            "cpu" => Some(Self::Cpu),
            "memory" | "mem" => Some(Self::Memory),
            "age" => Some(Self::Age),
            _ => None,
        }
    }
}

/// Transport and reachability category for a host in the fleet overview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetConnectionKind {
    Local,
    LocalFallback,
    Connected,
    Connecting,
    Reconnecting,
    Offline,
    TimedOut,
    Inactive,
    Unavailable,
    Demo,
}

/// Connection state, transport, latency, and privacy-safe detail for a fleet host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetConnection {
    pub kind: FleetConnectionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl FleetConnection {
    /// Concise human-readable connection description suitable for table columns.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self.kind {
            FleetConnectionKind::Local => match self.rtt_ms {
                Some(rtt) => format!("local · {rtt}ms"),
                None => String::from("local"),
            },
            FleetConnectionKind::LocalFallback => String::from("local fallback"),
            FleetConnectionKind::Demo => match (self.transport.as_deref(), self.rtt_ms) {
                (Some(t), Some(rtt)) if t != "local" => format!("{t} · {rtt}ms"),
                (Some(t), None) => t.to_owned(),
                _ => String::from("demo"),
            },
            FleetConnectionKind::Connected => match (self.transport.as_deref(), self.rtt_ms) {
                (Some(t), Some(rtt)) => format!("{t} · {rtt}ms"),
                (Some(t), None) => t.to_owned(),
                (None, Some(rtt)) => format!("connected · {rtt}ms"),
                (None, None) => String::from("connected"),
            },
            FleetConnectionKind::Connecting => match self.transport.as_deref() {
                Some(t) => format!("connecting ({t})"),
                None => String::from("connecting"),
            },
            FleetConnectionKind::Reconnecting => match self.transport.as_deref() {
                Some(t) => format!("reconn ({t})"),
                None => String::from("reconnecting"),
            },
            FleetConnectionKind::Offline => match self.transport.as_deref() {
                Some(t) => format!("offline ({t})"),
                None => String::from("offline"),
            },
            FleetConnectionKind::TimedOut => match self.transport.as_deref() {
                Some(t) => format!("timeout ({t})"),
                None => String::from("timed out"),
            },
            FleetConnectionKind::Inactive => match self.transport.as_deref() {
                Some(t) => format!("inactive ({t})"),
                None => String::from("inactive"),
            },
            FleetConnectionKind::Unavailable => match self.transport.as_deref() {
                Some(t) => format!("unavail ({t})"),
                None => String::from("unavailable"),
            },
        }
    }
}

/// Subsystem domain associated with a host's dominant pressure signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetPressureDomain {
    None,
    Cpu,
    Memory,
    Gpu,
    Storage,
    Network,
    Frame,
}

/// Concise and full description of the strongest pressure or degradation signal on a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetPressureSummary {
    pub domain: FleetPressureDomain,
    pub title: String,
    pub detail: String,
    pub compact: String,
}

/// Input observation used to construct a single [`FleetHostRow`] identically across CLI, TUI, and GUI.
#[derive(Debug)]
pub struct FleetRowInput<'a> {
    pub origin_key: String,
    pub label: HostId,
    /// Privacy-safe SHA-256 fingerprint of configured remote endpoints (when remote), used to
    /// distinguish registry renames from label-reuse replacements without exposing raw addresses.
    pub endpoint_fingerprint: Option<String>,
    pub connection: FleetConnection,
    pub snapshot: Option<&'a SystemSnapshot>,
    pub sample_age_ms: Option<u64>,
    pub stale_after_ms: u64,
    pub history_frames: Option<usize>,
    pub openable: bool,
}

/// Computes a deterministic, privacy-safe endpoint fingerprint for remote peer identity tracking.
#[must_use]
pub fn endpoint_fingerprint_for(endpoints: &[Endpoint]) -> Option<String> {
    if endpoints.is_empty() {
        return None;
    }
    Some(
        PeerOrigin::CliAdHoc {
            endpoints: endpoints.to_vec(),
        }
        .preference_key(),
    )
}

/// Single host row inside a [`FleetSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetHostRow {
    /// Stable host origin key matching [`PeerOrigin::preference_key`].
    pub origin_key: String,
    /// Display label for the host.
    pub label: HostId,
    /// Reported host identifier from telemetry when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
    /// Privacy-safe endpoint fingerprint for rename vs replacement disambiguation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_fingerprint: Option<String>,
    /// Fleet health and reachability verdict.
    pub state: FleetState,
    /// Underlying telemetry health state when a snapshot is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthState>,
    /// Strongest pressure signal or quiet/error reason.
    pub pressure: FleetPressureSummary,
    /// Connection state, transport, RTT, and sanitized detail.
    pub connection: FleetConnection,
    /// Aggregate CPU utilization percentage when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<Percent>,
    /// Memory occupancy percentage when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used_pct: Option<Percent>,
    /// Memory pressure score percentage when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_pressure_pct: Option<Percent>,
    /// Measured total CPU+GPU power in watts when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_w: Option<Watts>,
    /// Timestamp of the latest telemetry snapshot in epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_timestamp_ms: Option<u64>,
    /// Age of the latest telemetry snapshot in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_age_ms: Option<u64>,
    /// Retained history frames when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_frames: Option<usize>,
    /// Whether opening this host's single-host view is supported.
    pub openable: bool,
}

impl FleetHostRow {
    /// Builds a normalized [`FleetHostRow`] using Baro's shared Default-lens health rules.
    #[must_use]
    pub fn from_observation(input: FleetRowInput<'_>) -> Self {
        let FleetRowInput {
            origin_key,
            label,
            endpoint_fingerprint,
            mut connection,
            snapshot,
            sample_age_ms,
            stale_after_ms,
            history_frames,
            openable,
        } = input;

        connection.detail = connection
            .detail
            .as_deref()
            .map(sanitize_status_detail)
            .filter(|s| !s.is_empty());

        let evaluated = snapshot.map(evaluate_snapshot_for_fleet);
        let (state, pressure) = resolve_state_and_pressure(
            &connection,
            evaluated.as_ref(),
            sample_age_ms,
            stale_after_ms,
        );

        Self {
            origin_key,
            label,
            host_id: snapshot.map(|s| s.host.id.clone()),
            endpoint_fingerprint,
            state,
            health: evaluated.as_ref().map(|ev| ev.health),
            pressure,
            connection,
            cpu_pct: snapshot.map(|s| s.cpu.total_pct),
            memory_used_pct: snapshot.map(|s| s.memory.used_pct),
            memory_pressure_pct: snapshot.map(|s| s.memory.pressure_pct),
            power_w: evaluated.and_then(|ev| ev.power_w),
            sample_timestamp_ms: snapshot.map(|s| s.timestamp_ms),
            sample_age_ms,
            history_frames,
            openable,
        }
    }

    /// Builds a visible, never-dialed row for a saved host imported inactive from a backup.
    #[must_use]
    pub fn inactive(
        origin: &PeerOrigin,
        label: HostId,
        primary_transport: Option<&'static str>,
    ) -> Self {
        Self::inactive_with_fingerprint(origin, label, primary_transport, None)
    }

    /// Builds a visible, never-dialed row for a saved inactive host carrying an endpoint fingerprint.
    #[must_use]
    pub fn inactive_with_fingerprint(
        origin: &PeerOrigin,
        label: HostId,
        primary_transport: Option<&'static str>,
        endpoint_fingerprint: Option<String>,
    ) -> Self {
        Self::from_observation(FleetRowInput {
            origin_key: origin.preference_key(),
            label,
            endpoint_fingerprint,
            connection: FleetConnection {
                kind: FleetConnectionKind::Inactive,
                transport: primary_transport.map(str::to_owned),
                rtt_ms: None,
                detail: Some(String::from("Imported inactive; enable to connect")),
            },
            snapshot: None,
            sample_age_ms: None,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: None,
            openable: false,
        })
    }

    /// Returns whether this row matches all whitespace-separated terms in `query`.
    #[must_use]
    pub fn matches_filter(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return true;
        }
        let mut haystack = String::with_capacity(160);
        let _ = write!(
            haystack,
            "{} {} {} {} {} {} {}",
            self.label.as_str(),
            self.host_id.as_ref().map_or("", HostId::as_str),
            self.state.label(),
            self.pressure.title,
            self.pressure.detail,
            self.pressure.compact,
            self.connection.display_label(),
        );
        if let Some(transport) = &self.connection.transport {
            haystack.push(' ');
            haystack.push_str(transport);
        }
        if let Some(detail) = &self.connection.detail {
            haystack.push(' ');
            haystack.push_str(detail);
        }
        let lower = haystack.to_ascii_lowercase();
        trimmed
            .split_whitespace()
            .all(|term| lower.contains(&term.to_ascii_lowercase()))
    }

    /// Extracts a stable, typed diagnostics hook target ready for host diagnostics (`#33`).
    #[must_use]
    pub fn diagnostics_target(&self) -> FleetDiagnosticsTarget {
        FleetDiagnosticsTarget {
            origin_key: self.origin_key.clone(),
            label: self.label.clone(),
            host_id: self.host_id.clone(),
            state: self.state,
            connection: self.connection.clone(),
            pressure: self.pressure.clone(),
            sample_timestamp_ms: self.sample_timestamp_ms,
            sample_age_ms: self.sample_age_ms,
            history_frames: self.history_frames,
            openable: self.openable,
        }
    }
}

/// Typed host diagnostics target handed off from Fleet Overview (`d` / Diagnostics action) to `#33`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetDiagnosticsTarget {
    pub origin_key: String,
    pub label: HostId,
    pub host_id: Option<HostId>,
    pub state: FleetState,
    pub connection: FleetConnection,
    pub pressure: FleetPressureSummary,
    pub sample_timestamp_ms: Option<u64>,
    pub sample_age_ms: Option<u64>,
    pub history_frames: Option<usize>,
    pub openable: bool,
}

impl FleetDiagnosticsTarget {
    /// Single-line concise diagnostic summary for narrow terminal or status strips.
    #[must_use]
    pub fn headline(&self) -> String {
        format!(
            "Diagnostics · {} · {} · {}",
            self.label.as_str(),
            self.state.label(),
            self.connection.display_label()
        )
    }

    /// Multi-line structured diagnostic breakdown shown inline without requiring a shell command.
    #[must_use]
    pub fn detail_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(4);
        let reported = self
            .host_id
            .as_ref()
            .filter(|id| id.as_str() != self.label.as_str())
            .map_or_default(|id| format!(" ({})", id.as_str()));
        lines.push(format!(
            "Host: {}{reported}  ·  State: {}",
            self.label.as_str(),
            self.state.label()
        ));
        let mut conn_line = format!("Connection: {}", self.connection.display_label());
        if let Some(detail) = &self.connection.detail {
            let _ = write!(conn_line, "  ·  {detail}");
        }
        lines.push(conn_line);
        let frames = self
            .history_frames
            .map_or_else(|| String::from("--"), |n| format!("{n} frames"));
        let ts = self
            .sample_timestamp_ms
            .map_or_else(|| String::from("--"), format_utc_timestamp);
        lines.push(format!(
            "Freshness: age {}  ·  Sample: {ts}  ·  History: {frames}",
            format_age_ms(self.sample_age_ms)
        ));
        lines.push(format!(
            "Signal: {} — {}",
            self.pressure.title, self.pressure.detail
        ));
        lines
    }
}

/// Aggregate fleet counts and partial-result disclosure.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FleetSummary {
    pub total_hosts: usize,
    pub reached_hosts: usize,
    pub healthy_hosts: usize,
    pub idle_hosts: usize,
    pub attention_hosts: usize,
    pub stale_hosts: usize,
    pub offline_hosts: usize,
    pub unavailable_hosts: usize,
    pub reconnecting_hosts: usize,
    pub inactive_hosts: usize,
    pub partial: bool,
}

impl FleetSummary {
    /// Computes aggregate counts over `rows`.
    #[must_use]
    pub fn from_rows(rows: &[FleetHostRow]) -> Self {
        let mut summary = Self {
            total_hosts: rows.len(),
            ..Self::default()
        };
        for row in rows {
            if row.sample_timestamp_ms.is_some()
                && !matches!(
                    row.state,
                    FleetState::Offline | FleetState::Unavailable | FleetState::Inactive
                )
            {
                summary.reached_hosts += 1;
            }
            match row.state {
                FleetState::Healthy => summary.healthy_hosts += 1,
                FleetState::Idle => summary.idle_hosts += 1,
                FleetState::Inactive => summary.inactive_hosts += 1,
                FleetState::Stalled | FleetState::Pressured | FleetState::Notice => {
                    summary.attention_hosts += 1;
                }
                FleetState::Stale => {
                    summary.attention_hosts += 1;
                    summary.stale_hosts += 1;
                    summary.partial = true;
                }
                FleetState::Reconnecting => {
                    summary.attention_hosts += 1;
                    summary.reconnecting_hosts += 1;
                    summary.partial = true;
                }
                FleetState::Offline => {
                    summary.attention_hosts += 1;
                    summary.offline_hosts += 1;
                    summary.partial = true;
                }
                FleetState::Unavailable => {
                    summary.attention_hosts += 1;
                    summary.unavailable_hosts += 1;
                    summary.partial = true;
                }
            }
        }
        summary
    }

    /// Compact summary phrase for headers across CLI, TUI, and GUI.
    #[must_use]
    pub fn compact_label(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        parts.push(format!(
            "{} {}",
            self.total_hosts,
            if self.total_hosts == 1 {
                "host"
            } else {
                "hosts"
            }
        ));
        if self.attention_hosts > 0 {
            parts.push(format!("{} attention", self.attention_hosts));
        }
        if self.healthy_hosts > 0 {
            parts.push(format!("{} healthy", self.healthy_hosts));
        }
        if self.idle_hosts > 0 {
            parts.push(format!("{} idle", self.idle_hosts));
        }
        if self.offline_hosts > 0 {
            parts.push(format!("{} offline", self.offline_hosts));
        }
        if self.unavailable_hosts > 0 {
            parts.push(format!("{} unavailable", self.unavailable_hosts));
        }
        if self.stale_hosts > 0 {
            parts.push(format!("{} stale", self.stale_hosts));
        }
        if self.inactive_hosts > 0 {
            parts.push(format!("{} inactive", self.inactive_hosts));
        }
        parts.join(" · ")
    }

    /// Actionable reason string when CLI exit code `3` applies, or `None` when all reached hosts are healthy/idle.
    #[must_use]
    pub fn degraded_reason(&self) -> Option<String> {
        if self.attention_hosts == 0 && !self.partial {
            return None;
        }
        let mut parts = Vec::with_capacity(5);
        let active_pressure = self.attention_hosts.saturating_sub(
            self.offline_hosts
                + self.unavailable_hosts
                + self.reconnecting_hosts
                + self.stale_hosts,
        );
        if active_pressure > 0 {
            parts.push(format!("{active_pressure} pressured/stalled/notice"));
        }
        if self.stale_hosts > 0 {
            parts.push(format!("{} stale", self.stale_hosts));
        }
        if self.reconnecting_hosts > 0 {
            parts.push(format!("{} reconnecting", self.reconnecting_hosts));
        }
        if self.offline_hosts > 0 {
            parts.push(format!("{} offline", self.offline_hosts));
        }
        if self.unavailable_hosts > 0 {
            parts.push(format!("{} unavailable", self.unavailable_hosts));
        }
        if parts.is_empty() {
            Some(String::from("partial fleet result"))
        } else {
            Some(parts.join(", "))
        }
    }
}

/// Versioned `baro.fleet.v1` snapshot shared across CLI, TUI, and GUI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetSnapshot {
    pub schema: String,
    pub generated_at_ms: u64,
    pub sort: FleetSort,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub summary: FleetSummary,
    pub hosts: Vec<FleetHostRow>,
}

impl FleetSnapshot {
    /// Filters and sorts `rows` deterministically and packages them into a `baro.fleet.v1` snapshot.
    #[must_use]
    pub fn from_rows(
        generated_at_ms: u64,
        sort: FleetSort,
        filter: &str,
        timeout_ms: Option<u64>,
        rows: Vec<FleetHostRow>,
    ) -> Self {
        let trimmed_filter = filter.trim().to_owned();
        let mut hosts: Vec<FleetHostRow> = rows
            .into_iter()
            .filter(|row| row.matches_filter(&trimmed_filter))
            .collect();
        sort_fleet_rows(&mut hosts, sort);
        let summary = FleetSummary::from_rows(&hosts);
        Self {
            schema: String::from(FLEET_SNAPSHOT_SCHEMA),
            generated_at_ms,
            sort,
            filter: trimmed_filter,
            timeout_ms,
            summary,
            hosts,
        }
    }

    /// Documented CLI exit code: `0` when all reached hosts are healthy/idle and no partial/degraded
    /// hosts are present; `3` when pressured, stalled, notice, stale, reconnecting, partial, or
    /// unreachable peers are present.
    #[must_use]
    pub const fn recommended_exit_code(&self) -> u8 {
        if self.summary.attention_hosts > 0 || self.summary.partial {
            3
        } else {
            0
        }
    }

    /// Deterministic simulated multi-host fleet snapshot matching `--demo-multi-host` across TUI and GUI.
    #[must_use]
    pub fn demo_multi_host(sort: FleetSort, filter: &str, timeout_ms: Option<u64>) -> Self {
        let mut rows = Vec::with_capacity(DEMO_HOSTS.len());
        let mut max_ts = 0_u64;
        let mut snaps = Vec::with_capacity(DEMO_HOSTS.len());
        for (scenario, seed) in DEMO_HOSTS {
            let mut sim = SimCollector::with_scenario(seed, scenario);
            let history = sim.preseed_history(120);
            let count = history.len();
            if let Some(latest) = history.into_iter().last() {
                max_ts = max_ts.max(latest.timestamp_ms);
                snaps.push((scenario, latest, count));
            }
        }
        for (scenario, snap, frames) in snaps {
            let label = HostId::new(scenario.host_name()).unwrap_or_else(|_| HostId::localhost());
            let (origin, connection) = match scenario {
                SimScenario::AgentsMemory => (
                    PeerOrigin::Local,
                    FleetConnection {
                        kind: FleetConnectionKind::Local,
                        transport: Some(String::from("local")),
                        rtt_ms: None,
                        detail: Some(String::from("Simulated demo host")),
                    },
                ),
                SimScenario::MlDataloader => (
                    PeerOrigin::Registry { key: label.clone() },
                    FleetConnection {
                        kind: FleetConnectionKind::Connected,
                        transport: Some(String::from("ts")),
                        rtt_ms: Some(4),
                        detail: Some(String::from("Simulated demo host")),
                    },
                ),
                SimScenario::GamingStutter => (
                    PeerOrigin::Registry { key: label.clone() },
                    FleetConnection {
                        kind: FleetConnectionKind::Connected,
                        transport: Some(String::from("ssh")),
                        rtt_ms: Some(12),
                        detail: Some(String::from("Simulated demo host")),
                    },
                ),
            };
            rows.push(FleetHostRow::from_observation(FleetRowInput {
                origin_key: origin.preference_key(),
                label,
                endpoint_fingerprint: None,
                connection,
                snapshot: Some(&snap),
                sample_age_ms: Some(max_ts.saturating_sub(snap.timestamp_ms)),
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: Some(frames),
                openable: true,
            }));
        }
        Self::from_rows(max_ts, sort, filter, timeout_ms, rows)
    }

    /// Renders a calm, borderless, tabular plain-text fleet report for stdout.
    #[must_use]
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Fleet overview ({} · sort: {} · {})",
            self.summary.compact_label(),
            self.sort.as_str(),
            format_utc_timestamp(self.generated_at_ms),
        );
        if !self.filter.is_empty() {
            let _ = writeln!(out, "Filter: {}", self.filter);
        }
        if self.hosts.is_empty() {
            let _ = writeln!(out, "No hosts matched.");
            return out;
        }

        let host_w = self
            .hosts
            .iter()
            .map(|r| r.label.as_str().chars().count())
            .max()
            .unwrap_or(4)
            .clamp(4, 24);
        let state_w = 12;
        let conn_w = self
            .hosts
            .iter()
            .map(|r| r.connection.display_label().chars().count())
            .max()
            .unwrap_or(10)
            .clamp(10, 20);
        let press_w = self
            .hosts
            .iter()
            .map(|r| r.pressure.compact.chars().count())
            .max()
            .unwrap_or(8)
            .clamp(12, 30);

        let _ = writeln!(
            out,
            "{:<host_w$}  {:<state_w$}  {:>4}  {:>4}  {:<press_w$}  {:<conn_w$}  {:>6}  Sample",
            "Host", "State", "CPU", "Mem", "Pressure", "Connection", "Age"
        );
        for row in &self.hosts {
            let sample_ts = row
                .sample_timestamp_ms
                .map_or_else(|| String::from("--"), format_utc_timestamp);
            let _ = writeln!(
                out,
                "{:<host_w$}  {:<state_w$}  {:>4}  {:>4}  {:<press_w$}  {:<conn_w$}  {:>6}  {}",
                truncate_chars(row.label.as_str(), host_w),
                row.state.label(),
                format_pct(row.cpu_pct),
                format_pct(row.memory_used_pct),
                truncate_chars(&row.pressure.compact, press_w),
                truncate_chars(&row.connection.display_label(), conn_w),
                format_age_ms(row.sample_age_ms),
                sample_ts,
            );
        }
        if self.summary.partial {
            let budget = self
                .timeout_ms
                .map_or_else(String::new, |ms| format!(" within {ms}ms"));
            let _ = writeln!(
                out,
                "Partial result: {} host(s) degraded, stale, or unreachable{budget}; reached peers are still shown.",
                self.summary.offline_hosts
                    + self.summary.unavailable_hosts
                    + self.summary.reconnecting_hosts
                    + self.summary.stale_hosts
            );
        }
        if self.summary.inactive_hosts > 0 {
            let _ = writeln!(
                out,
                "Inactive hosts: {} restored host(s) were skipped and not dialed.",
                self.summary.inactive_hosts
            );
        }
        out
    }
}

/// Tracks verified clock offset (`client_now_ms - peer_snapshot_ts_ms`) from live advancing
/// ticks without masking frozen or stale daemon buffers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClockSkewTracker {
    anchor_sample_ts: Option<u64>,
    anchor_recv: Option<u64>,
    last_sample_ts: Option<u64>,
    last_recv: Option<u64>,
    calibrated_at_recv: Option<u64>,
    burst_at_recv: Option<u64>,
    offset: Option<i64>,
}

impl ClockSkewTracker {
    const fn reset_anchor(&mut self, sample_ts_ms: u64, received_at_ms: u64) {
        self.anchor_sample_ts = Some(sample_ts_ms);
        self.anchor_recv = Some(received_at_ms);
        self.last_sample_ts = Some(sample_ts_ms);
        self.last_recv = Some(received_at_ms);
        self.calibrated_at_recv = None;
    }

    /// Seeds the baseline timestamp from a freshly received backfill without calibrating offset yet.
    pub fn seed_backfill(&mut self, latest_sample_ts_ms: u64, received_at_ms: u64) {
        if self
            .last_sample_ts
            .is_none_or(|prev| latest_sample_ts_ms < prev)
        {
            self.reset_anchor(latest_sample_ts_ms, received_at_ms);
            self.burst_at_recv = None;
            self.offset = None;
        }
    }

    /// Records a live `PeerUpdate::Tick` received at client wall-clock `received_at_ms`.
    ///
    /// Keeps the calibration anchor across fast sub-250ms ticks and 250ms UI poll batches until
    /// both elapsed sample and wall time reach 250ms, holds the anchor steady within a poll
    /// timestamp so multi-frame bursts invalidate tentative offsets, re-anchors on clock
    /// rollbacks, and ignores frozen buffers.
    pub fn observe_live_tick(&mut self, sample_ts_ms: u64, received_at_ms: u64) {
        let Some((prev_ts, prev_recv)) = self.last_sample_ts.zip(self.last_recv) else {
            self.reset_anchor(sample_ts_ms, received_at_ms);
            self.burst_at_recv = None;
            return;
        };
        if sample_ts_ms == prev_ts {
            return;
        }
        if sample_ts_ms < prev_ts || received_at_ms < prev_recv {
            self.reset_anchor(sample_ts_ms, received_at_ms);
            self.burst_at_recv = None;
            self.offset = None;
            return;
        }

        // Remaining frames drained within an already-detected burst poll only advance the anchor.
        if self.burst_at_recv == Some(received_at_ms) {
            self.reset_anchor(sample_ts_ms, received_at_ms);
            return;
        }
        self.burst_at_recv = None;

        // Once wall time advances past a poll that calibrated, promote the end of that poll to
        // become the next calibration anchor.
        if received_at_ms > prev_recv && self.calibrated_at_recv == Some(prev_recv) {
            self.anchor_sample_ts = Some(prev_ts);
            self.anchor_recv = Some(prev_recv);
            self.calibrated_at_recv = None;
        }

        let (anchor_ts, anchor_recv) = self
            .anchor_sample_ts
            .zip(self.anchor_recv)
            .unwrap_or((prev_ts, prev_recv));
        let delta_sample = sample_ts_ms.saturating_sub(anchor_ts);
        let delta_wall = received_at_ms.saturating_sub(anchor_recv);
        let max_jitter = (delta_sample / 4).clamp(249, 1_000);

        self.last_sample_ts = Some(sample_ts_ms);
        self.last_recv = Some(received_at_ms);

        // Samples advancing faster than wall time + jitter indicate a burst-drained queue: clear
        // any tentative offset and suppress calibration for the rest of this poll.
        if delta_sample > delta_wall.saturating_add(max_jitter) {
            self.reset_anchor(sample_ts_ms, received_at_ms);
            self.burst_at_recv = Some(received_at_ms);
            self.offset = None;
            return;
        }

        if delta_sample > 120_000
            || delta_wall > 120_000
            || delta_wall.abs_diff(delta_sample) > max_jitter
        {
            self.reset_anchor(sample_ts_ms, received_at_ms);
            return;
        }

        if delta_wall >= 250 && delta_sample >= 250 {
            self.offset = Some(
                received_at_ms
                    .cast_signed()
                    .saturating_sub(sample_ts_ms.cast_signed()),
            );
            self.calibrated_at_recv = Some(received_at_ms);
        }
    }

    /// Explicitly sets an observed clock offset (`client_ms - peer_ms`).
    pub const fn set_offset_ms(&mut self, offset_ms: Option<i64>) {
        self.offset = offset_ms;
    }

    /// Returns the verified clock offset (`client_ms - peer_ms`), if established.
    #[must_use]
    pub const fn offset_ms(self) -> Option<i64> {
        self.offset
    }
}

/// Canonical sample-age computation shared across CLI, TUI, and GUI.
///
/// When `clock_offset_ms` (`client_now_ms - remote_now_ms`) is known — from daemon `Pong` server
/// time in CLI probes or advancing live ticks in interactive clients — computes age in the peer's
/// own clock domain so legitimate host clock skew never causes false `Stale` verdicts across
/// interfaces while genuinely frozen collectors still age into `Stale`.
#[must_use]
pub fn compute_sample_age_ms(
    snapshot: &SystemSnapshot,
    reference_now_ms: u64,
    clock_offset_ms: Option<i64>,
) -> u64 {
    if is_simulated_snapshot(snapshot) {
        return reference_now_ms.saturating_sub(snapshot.timestamp_ms);
    }
    let effective_peer_now_ms = match clock_offset_ms {
        Some(offset) => reference_now_ms
            .cast_signed()
            .saturating_sub(offset)
            .max(0)
            .cast_unsigned(),
        None => reference_now_ms,
    };
    effective_peer_now_ms.saturating_sub(snapshot.timestamp_ms)
}

/// Borrowed per-peer live state passed from TUI/GUI into [`build_live_fleet_snapshot`].
#[derive(Debug)]
pub struct LivePeerFleetInput<'a> {
    pub origin: &'a PeerOrigin,
    pub label: &'a HostId,
    pub endpoints: &'a [Endpoint],
    pub status: &'a PeerStatus,
    pub primary_transport: Option<&'static str>,
    pub latest_snapshot: Option<&'a SystemSnapshot>,
    pub history_frames: usize,
    pub reported_tick_ms: Option<u64>,
    pub clock_offset_ms: Option<i64>,
}

/// Builds a [`FleetSnapshot`] from live client peer slots plus any inactive saved registry entries.
#[must_use]
pub fn build_live_fleet_snapshot(
    peers: &[LivePeerFleetInput<'_>],
    inactive_registry: Option<&HostRegistry>,
    now_ms: u64,
    sort: FleetSort,
    filter: &str,
) -> FleetSnapshot {
    let sim_ref_ms = peers
        .iter()
        .filter_map(|p| p.latest_snapshot)
        .filter(|s| is_simulated_snapshot(s))
        .map(|s| s.timestamp_ms)
        .max();

    let mut seen_origins: HashSet<String> = HashSet::with_capacity(peers.len() + 4);
    let mut rows = Vec::with_capacity(peers.len() + 4);

    for peer in peers {
        let origin_key = peer.origin.preference_key();
        seen_origins.insert(origin_key.clone());
        let connection = connection_from_peer_status(
            peer.status,
            peer.primary_transport,
            peer.latest_snapshot.is_some(),
        );
        let sample_age_ms = peer.latest_snapshot.map(|snap| {
            let ref_ms = if is_simulated_snapshot(snap) {
                sim_ref_ms.unwrap_or(snap.timestamp_ms)
            } else {
                now_ms
            };
            compute_sample_age_ms(snap, ref_ms, peer.clock_offset_ms)
        });
        rows.push(FleetHostRow::from_observation(FleetRowInput {
            origin_key,
            label: peer.label.clone(),
            endpoint_fingerprint: endpoint_fingerprint_for(peer.endpoints),
            connection,
            snapshot: peer.latest_snapshot,
            sample_age_ms,
            stale_after_ms: effective_stale_threshold_ms(peer.reported_tick_ms),
            history_frames: Some(peer.history_frames),
            openable: true,
        }));
    }

    if let Some(registry) = inactive_registry {
        for entry in registry.list() {
            if !registry.is_inactive(entry.label.as_str()) {
                continue;
            }
            let origin = PeerOrigin::Registry {
                key: entry.label.clone(),
            };
            if seen_origins.contains(&origin.preference_key()) {
                continue;
            }
            rows.push(FleetHostRow::inactive_with_fingerprint(
                &origin,
                entry.label.clone(),
                Endpoint::primary_transport(&entry.endpoints),
                endpoint_fingerprint_for(&entry.endpoints),
            ));
        }
    }

    let generated_at_ms = if now_ms == 0 {
        sim_ref_ms.unwrap_or(0)
    } else {
        now_ms
    };
    FleetSnapshot::from_rows(generated_at_ms, sort, filter, None, rows)
}

/// Outcome of attempting to drill into the selected host from Fleet Overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetOpenOutcome {
    /// Switch to the live peer matching `origin_key`.
    Open { origin_key: String, label: HostId },
    /// Previously selected host vanished or was replaced by a different machine; refuse silent retargeting.
    RemovedHost(String),
    /// Previously selected host dropped out of the active filter during a live update; refuse silent retargeting.
    FilteredOutHost(String),
    /// Selected host is an inactive restored registry entry and cannot be opened yet.
    InactiveHost(String),
    /// No host is visible under the current filter.
    NoVisibleHost,
}

/// Shared selection-stable controller for interactive TUI and GUI Fleet Overview surfaces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FleetViewState {
    pub sort: FleetSort,
    pub filter: String,
    pub filter_editing: bool,
    saved_filter_edit: Option<String>,
    /// Stable [`PeerOrigin::preference_key`] of the selected host.
    pub selected_origin: Option<String>,
    selected_label_hint: Option<String>,
    selected_host_id: Option<HostId>,
    selected_endpoint_fp: Option<String>,
    pre_filter_origin: Option<String>,
    pre_filter_host_id: Option<HostId>,
    pre_filter_endpoint_fp: Option<String>,
    /// Set when the previously selected host was removed or replaced, preventing silent retargeting.
    pub removed_selection_label: Option<String>,
    /// Set when a live telemetry update caused the selected host to drop out of the active filter.
    pub filtered_out_selection_label: Option<String>,
    pub scroll: usize,
    /// Whether the inline host diagnostics summary hook is open.
    pub diagnostics_open: bool,
    /// Most recent host selected for diagnostics (`#33` hook target).
    pub diagnostics_target: Option<FleetDiagnosticsTarget>,
    /// Transient notice shown inside the Fleet Overview surface.
    pub notice: Option<String>,
    /// Whether pressing `Esc` in single-host Normal view should return to Fleet Overview.
    pub return_on_escape: bool,
}

impl FleetViewState {
    /// Projects `all_rows` through the current filter and sort deterministically.
    #[must_use]
    pub fn project<'a>(&self, all_rows: &'a [FleetHostRow]) -> Vec<&'a FleetHostRow> {
        let mut visible: Vec<&FleetHostRow> = all_rows
            .iter()
            .filter(|row| row.matches_filter(&self.filter))
            .collect();
        sort_fleet_row_refs(&mut visible, self.sort);
        visible
    }

    /// Reconciles stable selection identity across live telemetry updates, sorting, registry
    /// renames, label-reuse replacements, removals, and reconnects without ever silently
    /// retargeting selection to another machine.
    pub fn reconcile(
        &mut self,
        all_rows: &[FleetHostRow],
        visible_rows: &[&FleetHostRow],
        viewport_rows: usize,
    ) {
        self.reconcile_inner(all_rows, visible_rows, viewport_rows, false);
    }

    /// Reconciles selection immediately after an explicit user filter edit (typing, backspacing,
    /// committing, cancelling, clearing, or pasting a filter query).
    ///
    /// Unlike background telemetry [`reconcile`](Self::reconcile), when a user explicitly edits
    /// the filter so their previous selection is hidden, this focuses the first matching visible
    /// row (remembering the pre-filter host so clearing the filter restores it).
    pub fn reconcile_after_filter_edit(
        &mut self,
        all_rows: &[FleetHostRow],
        visible_rows: &[&FleetHostRow],
        viewport_rows: usize,
    ) {
        self.reconcile_inner(all_rows, visible_rows, viewport_rows, true);
    }

    fn reconcile_inner(
        &mut self,
        all_rows: &[FleetHostRow],
        visible_rows: &[&FleetHostRow],
        viewport_rows: usize,
        allow_filter_retarget: bool,
    ) {
        if self.filter.is_empty()
            && let Some(saved_key) = self.pre_filter_origin.take()
        {
            let saved_hid = self.pre_filter_host_id.take();
            let saved_fp = self.pre_filter_endpoint_fp.take();
            if let Some(found) = resolve_anchored_row(
                all_rows,
                &saved_key,
                saved_hid.as_ref(),
                saved_fp.as_deref(),
            ) {
                self.bind_new_selection(found);
                if self.selected_host_id.is_none() {
                    self.selected_host_id = saved_hid;
                }
                if self.selected_endpoint_fp.is_none() {
                    self.selected_endpoint_fp = saved_fp;
                }
                self.removed_selection_label = None;
                self.filtered_out_selection_label = None;
            }
        }

        if let Some(sel_key) = self.selected_origin.clone() {
            if let Some(found_all) = resolve_anchored_row(
                all_rows,
                &sel_key,
                self.selected_host_id.as_ref(),
                self.selected_endpoint_fp.as_deref(),
            ) {
                self.reconcile_present_row(found_all, visible_rows, allow_filter_retarget);
            } else {
                self.mark_selection_removed();
            }
        } else if let Some(first) = visible_rows.first() {
            self.bind_new_selection(first);
            self.removed_selection_label = None;
            self.filtered_out_selection_label = None;
        }

        self.reconcile_diagnostics(visible_rows);
        self.clamp_scroll(visible_rows, viewport_rows);
    }

    fn bind_new_selection(&mut self, row: &FleetHostRow) {
        self.selected_origin = Some(row.origin_key.clone());
        self.selected_label_hint = Some(row.label.as_str().to_owned());
        self.selected_host_id.clone_from(&row.host_id);
        self.selected_endpoint_fp
            .clone_from(&row.endpoint_fingerprint);
    }

    fn refresh_bound_row(&mut self, row: &FleetHostRow) {
        self.selected_origin = Some(row.origin_key.clone());
        self.selected_label_hint = Some(row.label.as_str().to_owned());
        if let Some(hid) = &row.host_id {
            self.selected_host_id = Some(hid.clone());
        }
        if let Some(fp) = &row.endpoint_fingerprint {
            self.selected_endpoint_fp = Some(fp.clone());
        }
    }

    fn reconcile_present_row(
        &mut self,
        found_all: &FleetHostRow,
        visible_rows: &[&FleetHostRow],
        allow_filter_retarget: bool,
    ) {
        let prev_key = self.selected_origin.clone();
        self.refresh_bound_row(found_all);
        if self.removed_selection_label.take().is_some()
            && self
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("was removed") || n.contains("was replaced"))
        {
            self.notice = None;
        }

        let current_key = found_all.origin_key.as_str();
        let visible_match = visible_rows.iter().any(|r| r.origin_key == current_key);
        if visible_match {
            if self.filtered_out_selection_label.take().is_some()
                && self
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("no longer matches filter"))
            {
                self.notice = None;
            }
            return;
        }

        if self.filter.is_empty() {
            return;
        }

        if allow_filter_retarget {
            if let Some(first_vis) = visible_rows.first() {
                if self.pre_filter_origin.is_none() {
                    self.pre_filter_origin =
                        prev_key.or_else(|| Some(found_all.origin_key.clone()));
                    self.pre_filter_host_id = self.selected_host_id.clone();
                    self.pre_filter_endpoint_fp = self.selected_endpoint_fp.clone();
                }
                self.bind_new_selection(first_vis);
                self.filtered_out_selection_label = None;
            } else {
                self.filtered_out_selection_label = Some(found_all.label.as_str().to_owned());
            }
        } else {
            // Live update caused the selected host to stop matching the active filter:
            // never silently retarget to another visible machine.
            let label = found_all.label.as_str().to_owned();
            if self.filtered_out_selection_label.as_deref() != Some(label.as_str()) {
                self.notice = Some(format!(
                    "Selected host '{label}' no longer matches filter '{}'; select another host or clear filter",
                    self.filter
                ));
                self.filtered_out_selection_label = Some(label);
            }
        }
    }

    fn mark_selection_removed(&mut self) {
        self.filtered_out_selection_label = None;
        if self.removed_selection_label.is_none() {
            let missing = self
                .selected_label_hint
                .clone()
                .unwrap_or_else(|| String::from("selected host"));
            self.notice = Some(format!(
                "Selected host '{missing}' was removed or replaced; select another host"
            ));
            self.removed_selection_label = Some(missing);
        }
    }

    fn reconcile_diagnostics(&mut self, visible_rows: &[&FleetHostRow]) {
        if !self.diagnostics_open {
            return;
        }
        if self.removed_selection_label.is_some() || self.filtered_out_selection_label.is_some() {
            self.diagnostics_open = false;
            self.diagnostics_target = None;
            return;
        }
        if let Some(row) = self.selected_row(visible_rows) {
            self.diagnostics_target = Some(row.diagnostics_target());
        } else {
            self.diagnostics_open = false;
            self.diagnostics_target = None;
        }
    }

    /// Visible index of `selected_origin`, if currently present in `visible_rows`.
    #[must_use]
    pub fn selected_index(&self, visible_rows: &[&FleetHostRow]) -> Option<usize> {
        if self.removed_selection_label.is_some() || self.filtered_out_selection_label.is_some() {
            return None;
        }
        let target = self.selected_origin.as_deref()?;
        visible_rows.iter().position(|row| row.origin_key == target)
    }

    /// Borrowed currently selected visible row, if any.
    #[must_use]
    pub fn selected_row<'a>(&self, visible_rows: &[&'a FleetHostRow]) -> Option<&'a FleetHostRow> {
        let idx = self.selected_index(visible_rows)?;
        visible_rows.get(idx).copied()
    }

    /// Computes the scroll offset that keeps the currently selected visible row inside
    /// `scroll .. scroll + viewport_rows`.
    #[must_use]
    pub fn effective_scroll(&self, visible_rows: &[&FleetHostRow], viewport_rows: usize) -> usize {
        let len = visible_rows.len();
        if len == 0 || viewport_rows == 0 {
            return 0;
        }
        let max_scroll = len.saturating_sub(viewport_rows);
        let mut scroll = self.scroll.min(max_scroll);
        if let Some(sel) = self.selected_index(visible_rows) {
            if sel < scroll {
                scroll = sel;
            } else if sel >= scroll + viewport_rows {
                scroll = sel.saturating_add(1).saturating_sub(viewport_rows);
            }
        }
        scroll
    }

    /// Explicitly selects a host by `origin_key` (clearing any removed or filtered-out block).
    pub fn select_origin(
        &mut self,
        origin_key: &str,
        label: &str,
        visible_rows: &[&FleetHostRow],
        viewport_rows: usize,
    ) {
        self.selected_origin = Some(origin_key.to_owned());
        self.selected_label_hint = Some(label.to_owned());
        self.pre_filter_origin = None;
        self.pre_filter_host_id = None;
        self.pre_filter_endpoint_fp = None;
        self.removed_selection_label = None;
        self.filtered_out_selection_label = None;
        self.notice = None;
        if let Some(row) = visible_rows.iter().find(|r| r.origin_key == origin_key) {
            self.selected_host_id.clone_from(&row.host_id);
            self.selected_endpoint_fp
                .clone_from(&row.endpoint_fingerprint);
            if self.diagnostics_open {
                self.diagnostics_target = Some(row.diagnostics_target());
            }
        } else {
            self.selected_host_id = None;
            self.selected_endpoint_fp = None;
            if self.diagnostics_open {
                self.diagnostics_open = false;
                self.diagnostics_target = None;
            }
        }
        self.clamp_scroll(visible_rows, viewport_rows);
    }

    /// Moves keyboard selection up/down across `visible_rows` and updates scroll cleanly.
    pub fn move_selection(
        &mut self,
        delta: isize,
        visible_rows: &[&FleetHostRow],
        viewport_rows: usize,
    ) {
        if visible_rows.is_empty() {
            return;
        }
        let next_idx = match self.selected_index(visible_rows) {
            Some(cur) => cur
                .saturating_add_signed(delta)
                .min(visible_rows.len().saturating_sub(1)),
            None if delta < 0 => visible_rows.len().saturating_sub(1),
            None => 0,
        };
        if let Some(row) = visible_rows.get(next_idx) {
            self.select_origin(
                &row.origin_key,
                row.label.as_str(),
                visible_rows,
                viewport_rows,
            );
        }
    }

    /// Cycles sort mode while keeping `selected_origin` attached to the same machine.
    pub fn cycle_sort(&mut self) {
        self.sort = self.sort.next();
    }

    /// Sets an explicit sort mode while keeping `selected_origin` attached to the same machine.
    pub fn set_sort(&mut self, sort: FleetSort) {
        self.sort = sort;
    }

    /// Begins editing the inline filter text, remembering the previous committed filter for `Esc`.
    pub fn begin_filter_edit(&mut self) {
        if !self.filter_editing {
            self.saved_filter_edit = Some(self.filter.clone());
            self.filter_editing = true;
            self.notice = None;
        }
    }

    /// Commits the current filter text and exits filter-edit mode, returning whether the filter changed.
    pub fn commit_filter_edit(&mut self) -> bool {
        let changed = self
            .saved_filter_edit
            .take()
            .is_some_and(|prev| prev != self.filter);
        self.filter_editing = false;
        changed
    }

    /// Cancels filter editing and restores the previously committed filter text, returning whether
    /// the filter actually changed back from an edited draft.
    pub fn cancel_filter_edit(&mut self) -> bool {
        let mut changed = false;
        if let Some(prev) = self.saved_filter_edit.take() {
            changed = prev != self.filter;
            self.filter = prev;
        }
        self.filter_editing = false;
        changed
    }

    /// Appends one printable character to the filter query up to [`MAX_FLEET_FILTER_CHARS`].
    pub fn push_filter_char(&mut self, ch: char) {
        if !ch.is_control() && self.filter.chars().count() < MAX_FLEET_FILTER_CHARS {
            self.filter.push(ch);
            self.scroll = 0;
        }
    }

    /// Removes the last character from the filter query.
    pub fn pop_filter_char(&mut self) {
        let _ = self.filter.pop();
        self.scroll = 0;
    }

    /// Clears the active filter text (keeping `selected_origin` intact so hidden selection returns).
    pub fn clear_filter(&mut self) {
        self.filter.clear();
        self.scroll = 0;
    }

    /// Replaces the filter query (clamped to printable characters and [`MAX_FLEET_FILTER_CHARS`]).
    pub fn set_filter(&mut self, query: &str) {
        self.filter = query
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_FLEET_FILTER_CHARS)
            .collect();
        self.scroll = 0;
    }

    /// Resolves opening the selected host, guarding against removed, filtered-out, or inactive hosts.
    pub fn resolve_open_host(&mut self, visible_rows: &[&FleetHostRow]) -> FleetOpenOutcome {
        if let Some(removed) = &self.removed_selection_label {
            self.notice = Some(format!(
                "Selected host '{removed}' was removed or replaced; select another host first"
            ));
            return FleetOpenOutcome::RemovedHost(removed.clone());
        }
        if let Some(hidden) = &self.filtered_out_selection_label {
            self.notice = Some(format!(
                "Selected host '{hidden}' no longer matches filter '{}'; select another host or clear filter",
                self.filter
            ));
            return FleetOpenOutcome::FilteredOutHost(hidden.clone());
        }
        let Some(row) = self.selected_row(visible_rows) else {
            self.notice = Some(String::from(
                "No visible host selected; adjust filter or choose a host",
            ));
            return FleetOpenOutcome::NoVisibleHost;
        };
        if !row.openable {
            let label = row.label.as_str().to_owned();
            self.notice = Some(format!(
                "Host '{label}' is inactive; enable it in Manage hosts to connect"
            ));
            return FleetOpenOutcome::InactiveHost(label);
        }
        self.notice = None;
        self.pre_filter_origin = None;
        self.pre_filter_host_id = None;
        self.pre_filter_endpoint_fp = None;
        self.return_on_escape = true;
        FleetOpenOutcome::Open {
            origin_key: row.origin_key.clone(),
            label: row.label.clone(),
        }
    }

    /// Toggles or updates the host diagnostics hook for the currently selected host.
    pub fn trigger_diagnostics(
        &mut self,
        visible_rows: &[&FleetHostRow],
    ) -> Option<FleetDiagnosticsTarget> {
        if let Some(removed) = &self.removed_selection_label {
            self.notice = Some(format!(
                "Selected host '{removed}' was removed or replaced; select another host first"
            ));
            return None;
        }
        if let Some(hidden) = &self.filtered_out_selection_label {
            self.notice = Some(format!(
                "Selected host '{hidden}' no longer matches filter '{}'; select another host or clear filter",
                self.filter
            ));
            return None;
        }
        let Some(row) = self.selected_row(visible_rows) else {
            self.notice = Some(String::from("Select a visible host to inspect diagnostics"));
            return None;
        };
        if self.diagnostics_open
            && self
                .diagnostics_target
                .as_ref()
                .is_some_and(|cur| cur.origin_key == row.origin_key)
        {
            self.close_diagnostics();
            return None;
        }
        let target = row.diagnostics_target();
        self.diagnostics_target = Some(target.clone());
        self.diagnostics_open = true;
        self.notice = None;
        Some(target)
    }

    /// Closes the inline diagnostics view and clears any cached target without losing fleet
    /// selection, sort, filter, or scroll.
    pub fn close_diagnostics(&mut self) {
        self.diagnostics_open = false;
        self.diagnostics_target = None;
    }

    fn clamp_scroll(&mut self, visible_rows: &[&FleetHostRow], viewport_rows: usize) {
        self.scroll = self.effective_scroll(visible_rows, viewport_rows);
    }
}

fn has_identity_conflict(
    row: &FleetHostRow,
    anchored_host_id: Option<&HostId>,
    anchored_endpoint_fp: Option<&str>,
) -> bool {
    if let (Some(expected_hid), Some(actual_hid)) = (anchored_host_id, row.host_id.as_ref())
        && expected_hid != actual_hid
    {
        return true;
    }
    if let (Some(expected_fp), Some(actual_fp)) =
        (anchored_endpoint_fp, row.endpoint_fingerprint.as_deref())
        && expected_fp != actual_fp
    {
        return true;
    }
    false
}

fn resolve_anchored_row<'a>(
    all_rows: &'a [FleetHostRow],
    origin_key: &str,
    anchored_host_id: Option<&HostId>,
    anchored_endpoint_fp: Option<&str>,
) -> Option<&'a FleetHostRow> {
    if let Some(direct) = all_rows.iter().find(|r| r.origin_key == origin_key)
        && !has_identity_conflict(direct, anchored_host_id, anchored_endpoint_fp)
    {
        return Some(direct);
    }

    // Never cross-match Local origin onto a remote registry row or vice versa.
    if origin_key == "local" {
        return None;
    }

    // Follow a registry rename only when the configured endpoint fingerprint uniquely matches
    // the renamed entry without any reported host_id conflict.
    if let Some(fp) = anchored_endpoint_fp {
        let matches: Vec<&FleetHostRow> = all_rows
            .iter()
            .filter(|r| {
                r.origin_key != "local"
                    && r.endpoint_fingerprint.as_deref() == Some(fp)
                    && !has_identity_conflict(r, anchored_host_id, Some(fp))
            })
            .collect();
        if matches.len() == 1 {
            return matches.first().copied();
        }
    }

    None
}

/// Deterministic comparator shared across CLI, TUI, and GUI (`Attention` never jitters on metric noise).
#[must_use]
pub fn compare_fleet_rows(a: &FleetHostRow, b: &FleetHostRow, sort: FleetSort) -> Ordering {
    let tie = || {
        a.label
            .as_str()
            .to_ascii_lowercase()
            .cmp(&b.label.as_str().to_ascii_lowercase())
            .then_with(|| a.label.as_str().cmp(b.label.as_str()))
            .then_with(|| a.origin_key.cmp(&b.origin_key))
    };

    match sort {
        FleetSort::Attention => a
            .state
            .attention_rank()
            .cmp(&b.state.attention_rank())
            .then_with(tie),
        FleetSort::Name => tie(),
        FleetSort::Cpu => cmp_opt_percent_desc(a.cpu_pct, b.cpu_pct).then_with(tie),
        FleetSort::Memory => cmp_opt_percent_desc(a.memory_used_pct, b.memory_used_pct)
            .then_with(|| cmp_opt_percent_desc(a.memory_pressure_pct, b.memory_pressure_pct))
            .then_with(tie),
        FleetSort::Age => cmp_opt_u64_desc(a.sample_age_ms, b.sample_age_ms).then_with(tie),
    }
}

/// Sorts owned fleet rows in place using [`compare_fleet_rows`].
pub fn sort_fleet_rows(rows: &mut [FleetHostRow], sort: FleetSort) {
    rows.sort_by(|a, b| compare_fleet_rows(a, b, sort));
}

/// Sorts borrowed fleet row references in place using [`compare_fleet_rows`].
pub fn sort_fleet_row_refs(rows: &mut [&FleetHostRow], sort: FleetSort) {
    rows.sort_by(|a, b| compare_fleet_rows(a, b, sort));
}

/// Formats sample age in milliseconds into a calm, compact, non-jittering string (`0s`, `14s`, `2m05s`, `1h03m`, `--`).
#[must_use]
pub fn format_age_ms(age_ms: Option<u64>) -> String {
    let Some(ms) = age_ms else {
        return String::from("--");
    };
    let secs = ms / 1_000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    } else {
        format!("{}d{:02}h", secs / 86_400, (secs % 86_400) / 3_600)
    }
}

/// Formats an optional percentage right-ready (`86%` or `--`).
#[must_use]
pub fn format_pct(pct: Option<Percent>) -> String {
    pct.map_or_else(|| String::from("--"), |p| format!("{:.0}%", p.value()))
}

/// Current wall-clock UTC timestamp in epoch milliseconds.
#[must_use]
pub fn epoch_ms_now() -> u64 {
    crate::diagnostics::now_unix_ms()
}

/// Formats epoch milliseconds as `YYYY-MM-DD HH:MM:SS UTC` without external date crates.
#[must_use]
pub fn format_utc_timestamp(epoch_ms: u64) -> String {
    let total_secs = epoch_ms / 1_000;
    let secs_of_day = total_secs % 86_400;
    let days = (total_secs / 86_400).cast_signed();
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

/// Returns whether a snapshot came from Baro's deterministic simulator (`SimCollector`).
#[must_use]
pub fn is_simulated_snapshot(snapshot: &SystemSnapshot) -> bool {
    snapshot.host.hardware_summary.ends_with("(simulated)")
}

/// Maps known diagnostic/error strings to allowlisted privacy-safe phrases and redacts any
/// embedded credentials, tokens, or URI userinfo before storing in fleet rows or diagnostics.
#[must_use]
pub fn sanitize_status_detail(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let lower = cleaned.to_ascii_lowercase();

    if let Some(allowlisted) = classify_safe_status_phrase(&cleaned, &lower) {
        return allowlisted;
    }

    let mut out_tokens = Vec::new();
    let mut redact_next = false;
    for token in cleaned.split_whitespace() {
        let t_lower = token.to_ascii_lowercase();
        let stripped =
            t_lower.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
        if matches!(
            stripped,
            "bearer"
                | "basic"
                | "digest"
                | "token"
                | "authorization"
                | "proxy-authorization"
                | "password"
                | "passwd"
                | "secret"
                | "apikey"
                | "api-key"
                | "api_key"
        ) {
            out_tokens.push(String::from("[redacted]"));
            redact_next = true;
            continue;
        }
        if redact_next {
            out_tokens.push(String::from("[redacted]"));
            redact_next = false;
            continue;
        }
        if contains_credential_or_uri_secret(token, &t_lower) {
            out_tokens.push(String::from("[redacted]"));
        } else {
            out_tokens.push(token.to_owned());
        }
    }
    truncate_chars(&out_tokens.join(" "), 96)
}

fn classify_safe_status_phrase(cleaned: &str, lower: &str) -> Option<String> {
    if lower.contains("permission denied")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("remote_pairing_enabled")
        || lower.contains("pairing disabled")
        || lower.contains("policy")
        || lower.contains("revoked")
        || lower.contains("auth failed")
    {
        return Some(String::from("Permission denied"));
    }
    if lower.contains("timed out") || lower.contains("timeout") || lower.contains("deadline") {
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed == "Local daemon timed out; direct reading" {
            return Some(collapsed);
        }
        if let Some(rest) = collapsed.strip_prefix("Timed out after ")
            && let Some(digits) = rest.strip_suffix("ms")
            && !digits.is_empty()
            && digits.len() <= 7
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("Timed out after {digits}ms"));
        }
        return Some(String::from("Timed out"));
    }
    if lower.contains("connection refused") {
        return Some(String::from("Connection refused"));
    }
    if lower.contains("socket not found") || lower.contains("no such file") {
        return Some(String::from("Socket not found"));
    }
    if lower.contains("unreachable") {
        return Some(String::from("Host unreachable"));
    }
    if lower.contains("version mismatch") || lower.contains("unsupported protocol") {
        return Some(String::from("Protocol version mismatch"));
    }
    if lower.contains("incomplete telemetry backfill") {
        return Some(String::from("Incomplete telemetry backfill"));
    }
    if lower.contains("connection reset")
        || lower.contains("connection closed")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
    {
        return Some(String::from("Connection closed"));
    }
    None
}

fn contains_credential_or_uri_secret(token: &str, lower: &str) -> bool {
    const SECRET_PREFIXES: &[&str] = &[
        "ssh:",
        "tcp:",
        "pair:",
        "unix:",
        "http:",
        "https:",
        "token=",
        "secret=",
        "password=",
        "passwd=",
        "key=",
        "api_key=",
        "apikey=",
        "auth=",
        "bearer=",
        "cookie=",
        "session=",
    ];
    if token.contains("://") || token.contains('@') {
        return true;
    }
    SECRET_PREFIXES.iter().any(|p| lower.starts_with(p))
        || (token.contains('=')
            && [
                "token", "secret", "pass", "key", "auth", "cookie", "session",
            ]
            .iter()
            .any(|k| lower.contains(k)))
}

/// Canonical classification of a failed connection error without a cached snapshot, shared across
/// CLI, TUI, and GUI so timeout-without-snapshot is always `TimedOut` (`Unavailable`), auth/policy/
/// protocol failures are `Unavailable`, and reachability failures are `Offline`.
#[must_use]
pub fn classify_connection_error_kind(raw_error: &str) -> FleetConnectionKind {
    let lower = raw_error.to_ascii_lowercase();
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("deadline")
        || lower.contains("would block")
    {
        FleetConnectionKind::TimedOut
    } else if lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("policy")
        || lower.contains("revoked")
        || lower.contains("unsupported")
        || lower.contains("version mismatch")
        || lower.contains("protocol")
        || lower.contains("framing")
        || lower.contains("unavailable")
    {
        FleetConnectionKind::Unavailable
    } else {
        FleetConnectionKind::Offline
    }
}

fn cmp_opt_percent_desc(a: Option<Percent>, b: Option<Percent>) -> Ordering {
    match (a, b) {
        (Some(lhs), Some(rhs)) => rhs.value().total_cmp(&lhs.value()),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_opt_u64_desc(a: Option<u64>, b: Option<u64>) -> Ordering {
    match (a, b) {
        (Some(lhs), Some(rhs)) => rhs.cmp(&lhs),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 1 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn connection_from_peer_status(
    status: &PeerStatus,
    primary_transport: Option<&'static str>,
    has_cached_snapshot: bool,
) -> FleetConnection {
    match status {
        PeerStatus::Local => FleetConnection {
            kind: FleetConnectionKind::Local,
            transport: Some(String::from("local")),
            rtt_ms: None,
            detail: None,
        },
        PeerStatus::LocalFallback { reason } => FleetConnection {
            kind: FleetConnectionKind::LocalFallback,
            transport: Some(String::from("local")),
            rtt_ms: None,
            detail: Some(sanitize_status_detail(reason)),
        },
        PeerStatus::Connected { rtt_ms, transport } => FleetConnection {
            kind: FleetConnectionKind::Connected,
            transport: Some(transport.clone()),
            rtt_ms: *rtt_ms,
            detail: None,
        },
        PeerStatus::Connecting => FleetConnection {
            kind: FleetConnectionKind::Connecting,
            transport: primary_transport.map(str::to_owned),
            rtt_ms: None,
            detail: Some(String::from("Waiting for initial reading")),
        },
        PeerStatus::Reconnecting { last_error } => {
            let kind = if !has_cached_snapshot && let Some(err) = last_error.as_deref() {
                classify_connection_error_kind(err)
            } else {
                FleetConnectionKind::Reconnecting
            };
            FleetConnection {
                kind,
                transport: primary_transport.map(str::to_owned),
                rtt_ms: None,
                detail: last_error.as_deref().map(sanitize_status_detail),
            }
        }
    }
}

struct SnapshotFleetEval {
    health: HealthState,
    state: FleetState,
    pressure: FleetPressureSummary,
    power_w: Option<Watts>,
}

fn evaluate_snapshot_for_fleet(snapshot: &SystemSnapshot) -> SnapshotFleetEval {
    let ev = evaluate(snapshot, Lens::General);
    if ev.health != HealthState::Healthy {
        let banner = crate::explain::banner_verdict(&ev);
        let title = banner.title.to_owned();
        let detail = banner.detail.to_owned();
        let (domain, compact) = if banner.from_verdict {
            let domain = match ev.verdict.kind {
                crate::explain::BottleneckKind::OomKill
                | crate::explain::BottleneckKind::MemoryPressure => FleetPressureDomain::Memory,
                crate::explain::BottleneckKind::StorageSaturation => FleetPressureDomain::Storage,
                crate::explain::BottleneckKind::CpuSaturation => FleetPressureDomain::Cpu,
                crate::explain::BottleneckKind::GpuBottleneck => FleetPressureDomain::Gpu,
                crate::explain::BottleneckKind::HealthyHeadroom => FleetPressureDomain::None,
            };
            (domain, compact_verdict_summary(snapshot, &ev.verdict))
        } else {
            let domain = if banner.title == "Frame pacing spike" {
                FleetPressureDomain::Frame
            } else if banner.title.starts_with("Network") {
                FleetPressureDomain::Network
            } else {
                match ev.pressure_context.domain {
                    PressureDomain::Cpu => FleetPressureDomain::Cpu,
                    PressureDomain::Memory => FleetPressureDomain::Memory,
                    PressureDomain::Gpu => FleetPressureDomain::Gpu,
                    PressureDomain::Io => FleetPressureDomain::Storage,
                    PressureDomain::None => {
                        if ev.subsystems.network != HealthState::Healthy {
                            FleetPressureDomain::Network
                        } else if ev.subsystems.gpu != HealthState::Healthy {
                            FleetPressureDomain::Gpu
                        } else if ev.subsystems.memory != HealthState::Healthy {
                            FleetPressureDomain::Memory
                        } else if ev.subsystems.storage != HealthState::Healthy {
                            FleetPressureDomain::Storage
                        } else if ev.subsystems.cpu != HealthState::Healthy {
                            FleetPressureDomain::Cpu
                        } else {
                            FleetPressureDomain::None
                        }
                    }
                }
            };
            (domain, compact_pressure_summary(snapshot, domain, &title))
        };
        let state = match ev.health {
            HealthState::Stalled => FleetState::Stalled,
            HealthState::Pressured => FleetState::Pressured,
            HealthState::Notice => FleetState::Notice,
            HealthState::Healthy => FleetState::Healthy,
        };
        return SnapshotFleetEval {
            health: ev.health,
            state,
            pressure: FleetPressureSummary {
                domain,
                title,
                detail,
                compact,
            },
            power_w: ev.total_power_w,
        };
    }

    if is_idle_snapshot(snapshot) {
        SnapshotFleetEval {
            health: HealthState::Healthy,
            state: FleetState::Idle,
            pressure: FleetPressureSummary {
                domain: FleetPressureDomain::None,
                title: String::from("Quiet"),
                detail: String::from("Low utilization and no active pressure"),
                compact: String::from("Quiet"),
            },
            power_w: ev.total_power_w,
        }
    } else {
        SnapshotFleetEval {
            health: HealthState::Healthy,
            state: FleetState::Healthy,
            pressure: FleetPressureSummary {
                domain: FleetPressureDomain::None,
                title: String::from("No pressure"),
                detail: String::from("No active saturation or stalls"),
                compact: String::from("No pressure"),
            },
            power_w: ev.total_power_w,
        }
    }
}

fn is_idle_snapshot(snapshot: &SystemSnapshot) -> bool {
    let cpu_idle = snapshot.cpu.total_pct.value() < IDLE_CPU_MAX_PCT;
    let gpu_idle = snapshot
        .gpus
        .iter()
        .all(|g| g.busy_pct.value() < IDLE_GPU_MAX_PCT);
    let io_total = snapshot
        .storage
        .read_bytes_per_sec
        .saturating_add(snapshot.storage.write_bytes_per_sec);
    let storage_idle = snapshot.storage.busy_pct.value() < IDLE_STORAGE_BUSY_MAX_PCT
        && io_total < IDLE_IO_BYTES_PER_SEC;
    let net_total = snapshot
        .network
        .recv_bytes_per_sec
        .saturating_add(snapshot.network.send_bytes_per_sec);
    let net_idle = net_total < IDLE_NET_BYTES_PER_SEC;
    cpu_idle && gpu_idle && storage_idle && net_idle && snapshot.frame.is_none()
}

fn compact_verdict_summary(
    snapshot: &SystemSnapshot,
    verdict: &crate::explain::BottleneckVerdict,
) -> String {
    use crate::explain::{BottleneckKind, VerdictScope};

    if verdict.scope == VerdictScope::Cgroup || verdict.kind == BottleneckKind::OomKill {
        return truncate_chars(verdict.headline.as_str(), 22);
    }
    match verdict.kind {
        BottleneckKind::MemoryPressure => {
            if let Some(psi) = snapshot.memory.psi
                && psi.full_avg10.value() >= 5.0
            {
                format!("Mem PSI {:.0}% full", psi.full_avg10.value())
            } else if snapshot.memory.swap_total.as_u64() > 0
                && u128::from(snapshot.memory.swap_used.as_u64()) * 100
                    >= u128::from(snapshot.memory.swap_total.as_u64()) * 90
                && snapshot
                    .memory
                    .swap_out_pages_per_sec
                    .is_some_and(|n| n > 0)
            {
                let pct = crate::explain::ratio_pct(
                    snapshot.memory.swap_used.as_u64(),
                    snapshot.memory.swap_total.as_u64(),
                )
                .unwrap_or(0.0);
                format!("Swap thrash {pct:.0}%")
            } else {
                format!("Mem press {:.0}%", snapshot.memory.pressure_pct.value())
            }
        }
        BottleneckKind::StorageSaturation => {
            if let Some(psi) = snapshot.storage.psi
                && psi.full_avg10.value() >= 5.0
            {
                format!("I/O PSI {:.0}% full", psi.full_avg10.value())
            } else if snapshot.storage.busy_pct.value() >= 90.0
                && let Some(qd) = snapshot.storage.queue_depth
                && qd.value() >= 8.0
            {
                format!(
                    "I/O busy {:.0}% q{:.0}",
                    snapshot.storage.busy_pct.value(),
                    qd.value()
                )
            } else {
                format!("I/O await {:.0}ms", snapshot.storage.await_ms.value())
            }
        }
        BottleneckKind::CpuSaturation => {
            if let Some(psi) = snapshot.cpu.psi {
                if psi.full_avg10.value() >= 5.0 {
                    format!("CPU PSI {:.0}% full", psi.full_avg10.value())
                } else if psi.primary_some().value() >= f32::from(crate::lens::CPU_PSI_WARNING) {
                    format!("CPU PSI {:.0}% some", psi.primary_some().value())
                } else {
                    format!("CPU queue {}", snapshot.cpu.run_queue_len)
                }
            } else {
                format!("CPU queue {}", snapshot.cpu.run_queue_len)
            }
        }
        BottleneckKind::GpuBottleneck => {
            if snapshot.gpus.iter().any(|g| g.throttled) {
                String::from("GPU throttled")
            } else if let Some(pct) = crate::explain::max_gpu_vram_pct(snapshot) {
                format!("GPU VRAM {pct:.0}%")
            } else {
                truncate_chars(verdict.headline.as_str(), 22)
            }
        }
        BottleneckKind::OomKill | BottleneckKind::HealthyHeadroom => {
            truncate_chars(verdict.headline.as_str(), 22)
        }
    }
}

fn compact_pressure_summary(
    snapshot: &SystemSnapshot,
    domain: FleetPressureDomain,
    fallback_title: &str,
) -> String {
    match domain {
        FleetPressureDomain::Frame => snapshot.frame.as_ref().map_or_else(
            || String::from("Frame stutter"),
            |f| format!("Frame {:.1}ms", f.frametime_ms.value()),
        ),
        FleetPressureDomain::Storage => {
            if let Some(psi) = snapshot.storage.psi {
                if psi.full_avg10.value() >= 5.0 {
                    format!("I/O PSI {:.0}% full", psi.full_avg10.value())
                } else if psi.primary_some().value() >= 25.0 {
                    format!("I/O PSI {:.0}% some", psi.primary_some().value())
                } else if snapshot.storage.busy_pct.value() >= 90.0
                    && let Some(qd) = snapshot.storage.queue_depth
                    && qd.value() >= 8.0
                {
                    format!(
                        "I/O busy {:.0}% q{:.0}",
                        snapshot.storage.busy_pct.value(),
                        qd.value()
                    )
                } else {
                    format!("I/O PSI {:.0}% some", psi.primary_some().value())
                }
            } else {
                format!("I/O await {:.0}ms", snapshot.storage.await_ms.value())
            }
        }
        FleetPressureDomain::Memory => {
            if let Some(psi) = snapshot.memory.psi {
                if psi.full_avg10.value() >= 5.0 {
                    format!("Mem PSI {:.0}% full", psi.full_avg10.value())
                } else if psi.primary_some().value() >= 20.0 {
                    format!("Mem PSI {:.0}% some", psi.primary_some().value())
                } else {
                    format!("Mem press {:.0}%", snapshot.memory.pressure_pct.value())
                }
            } else {
                format!("Mem press {:.0}%", snapshot.memory.pressure_pct.value())
            }
        }
        FleetPressureDomain::Cpu => {
            if let Some(irq) = snapshot.cpu.irq_psi
                && irq.full_avg10.value() >= 3.0
            {
                format!("IRQ PSI {:.0}% full", irq.full_avg10.value())
            } else if let Some(psi) = snapshot.cpu.psi {
                if psi.full_avg10.value() >= 5.0 {
                    format!("CPU PSI {:.0}% full", psi.full_avg10.value())
                } else {
                    format!("CPU PSI {:.0}% some", psi.primary_some().value())
                }
            } else {
                format!("CPU queue {}", snapshot.cpu.run_queue_len)
            }
        }
        FleetPressureDomain::Gpu => {
            if snapshot.gpus.iter().any(|g| g.throttled) {
                String::from("GPU throttled")
            } else {
                String::from("GPU I/O wait")
            }
        }
        FleetPressureDomain::Network => {
            if snapshot.network.drops_per_sec > 0 || snapshot.network.errs_per_sec > 0 {
                format!(
                    "Net {} drop/err",
                    snapshot
                        .network
                        .drops_per_sec
                        .saturating_add(snapshot.network.errs_per_sec)
                )
            } else {
                String::from("Network pressure")
            }
        }
        FleetPressureDomain::None => truncate_chars(fallback_title, 22),
    }
}

fn resolve_state_and_pressure(
    connection: &FleetConnection,
    evaluated: Option<&SnapshotFleetEval>,
    sample_age_ms: Option<u64>,
    stale_after_ms: u64,
) -> (FleetState, FleetPressureSummary) {
    match connection.kind {
        FleetConnectionKind::Inactive => (
            FleetState::Inactive,
            FleetPressureSummary {
                domain: FleetPressureDomain::None,
                title: String::from("Skipped (inactive)"),
                detail: connection.detail.clone().unwrap_or_else(|| {
                    String::from("Saved host was restored inactive and was not dialed")
                }),
                compact: String::from("Skipped (inactive)"),
            },
        ),
        FleetConnectionKind::Offline => resolve_offline_pressure(connection, evaluated),
        FleetConnectionKind::TimedOut => (
            FleetState::Unavailable,
            FleetPressureSummary {
                domain: FleetPressureDomain::None,
                title: String::from("Probe timed out"),
                detail: connection
                    .detail
                    .clone()
                    .unwrap_or_else(|| String::from("Host did not respond before deadline")),
                compact: String::from("Timed out"),
            },
        ),
        FleetConnectionKind::Unavailable => (
            FleetState::Unavailable,
            FleetPressureSummary {
                domain: FleetPressureDomain::None,
                title: String::from("Telemetry unavailable"),
                detail: connection
                    .detail
                    .clone()
                    .unwrap_or_else(|| String::from("Collector or daemon unavailable")),
                compact: String::from("Unavailable"),
            },
        ),
        FleetConnectionKind::Connecting | FleetConnectionKind::Reconnecting => {
            resolve_reconnecting_pressure(connection, evaluated, sample_age_ms)
        }
        FleetConnectionKind::Local
        | FleetConnectionKind::LocalFallback
        | FleetConnectionKind::Connected
        | FleetConnectionKind::Demo => {
            resolve_connected_pressure(evaluated, sample_age_ms, stale_after_ms)
        }
    }
}

fn resolve_offline_pressure(
    connection: &FleetConnection,
    evaluated: Option<&SnapshotFleetEval>,
) -> (FleetState, FleetPressureSummary) {
    let detail = connection
        .detail
        .clone()
        .unwrap_or_else(|| String::from("Host could not be reached"));
    let compact = evaluated.map_or_else(
        || String::from("Host unreachable"),
        |ev| format!("Offline · {}", ev.pressure.compact),
    );
    (
        FleetState::Offline,
        FleetPressureSummary {
            domain: evaluated.map_or(FleetPressureDomain::None, |ev| ev.pressure.domain),
            title: String::from("Host offline"),
            detail,
            compact,
        },
    )
}

fn resolve_reconnecting_pressure(
    connection: &FleetConnection,
    evaluated: Option<&SnapshotFleetEval>,
    sample_age_ms: Option<u64>,
) -> (FleetState, FleetPressureSummary) {
    let title = if connection.kind == FleetConnectionKind::Connecting {
        String::from("Connecting")
    } else {
        String::from("Reconnecting")
    };
    let compact = evaluated.map_or_else(
        || title.clone(),
        |ev| format!("Cached · {}", ev.pressure.compact),
    );
    let detail = match (&connection.detail, sample_age_ms) {
        (Some(err), Some(age)) => format!("{err} (last sample {} ago)", format_age_ms(Some(age))),
        (Some(err), None) => err.clone(),
        (None, Some(age)) => format!(
            "Waiting for fresh telemetry (last sample {} ago)",
            format_age_ms(Some(age))
        ),
        (None, None) => String::from("Waiting for initial telemetry frame"),
    };
    (
        FleetState::Reconnecting,
        FleetPressureSummary {
            domain: evaluated.map_or(FleetPressureDomain::None, |ev| ev.pressure.domain),
            title,
            detail,
            compact,
        },
    )
}

fn resolve_connected_pressure(
    evaluated: Option<&SnapshotFleetEval>,
    sample_age_ms: Option<u64>,
    stale_after_ms: u64,
) -> (FleetState, FleetPressureSummary) {
    let Some(ev) = evaluated else {
        return (
            FleetState::Unavailable,
            FleetPressureSummary {
                domain: FleetPressureDomain::None,
                title: String::from("No samples"),
                detail: String::from("Connected host reported zero buffered snapshots"),
                compact: String::from("No samples"),
            },
        );
    };
    if let Some(age) = sample_age_ms
        && age > stale_after_ms
    {
        let age_label = format_age_ms(Some(age));
        let compact = if ev.pressure.domain == FleetPressureDomain::None {
            format!("Stale ({age_label})")
        } else {
            format!("Stale · {}", ev.pressure.compact)
        };
        return (
            FleetState::Stale,
            FleetPressureSummary {
                domain: ev.pressure.domain,
                title: String::from("Stale reading"),
                detail: format!(
                    "Latest sample is {age_label} old (last signal: {})",
                    ev.pressure.title
                ),
                compact,
            },
        );
    }
    (ev.state, ev.pressure.clone())
}

/// Howard Hinnant's civil-from-days algorithm converting days since 1970-01-01 to `(year, month, day)`.
const fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::HostEntry;
    use crate::sim::SimCollector;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn sample_at_tick(
        scenario: SimScenario,
        seed: u64,
        tick: usize,
    ) -> Result<SystemSnapshot, String> {
        let mut sim = SimCollector::with_scenario(seed, scenario);
        sim.preseed_history(tick + 1)
            .into_iter()
            .last()
            .ok_or_else(|| String::from("empty preseed"))
    }

    fn make_idle_snapshot(
        host: &str,
        ts_ms: u64,
    ) -> Result<SystemSnapshot, Box<dyn std::error::Error>> {
        let mut snap = sample_at_tick(SimScenario::MlDataloader, 7, 10)?;
        snap.host.id = HostId::new(host)?;
        snap.host.hardware_summary = String::from("AMD EPYC");
        snap.timestamp_ms = ts_ms;
        snap.cpu.total_pct = Percent::new(1.5);
        snap.cpu.psi = Some(crate::types::PsiMetric::new(Percent::ZERO, Percent::ZERO));
        snap.memory.pressure_pct = Percent::new(4.0);
        snap.memory.psi = Some(crate::types::PsiMetric::new(Percent::ZERO, Percent::ZERO));
        snap.gpus.clear();
        snap.storage.busy_pct = Percent::new(0.5);
        snap.storage.read_bytes_per_sec = 0;
        snap.storage.write_bytes_per_sec = 0;
        snap.storage.psi = Some(crate::types::PsiMetric::new(Percent::ZERO, Percent::ZERO));
        snap.network.recv_bytes_per_sec = 10_000;
        snap.network.send_bytes_per_sec = 4_000;
        snap.frame = None;
        Ok(snap)
    }

    fn reg_origin(name: &str) -> Result<PeerOrigin, Box<dyn std::error::Error>> {
        Ok(PeerOrigin::Registry {
            key: HostId::new(name)?,
        })
    }

    fn row_for(
        origin: &PeerOrigin,
        label: &str,
        kind: FleetConnectionKind,
        snap: Option<&SystemSnapshot>,
        age_ms: Option<u64>,
    ) -> Result<FleetHostRow, Box<dyn std::error::Error>> {
        Ok(FleetHostRow::from_observation(FleetRowInput {
            origin_key: origin.preference_key(),
            label: HostId::new(label)?,
            endpoint_fingerprint: None,
            connection: FleetConnection {
                kind,
                transport: Some(String::from("tcp")),
                rtt_ms: matches!(kind, FleetConnectionKind::Connected).then_some(5),
                detail: None,
            },
            snapshot: snap,
            sample_age_ms: age_ms,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: snap.map(|_| 120),
            openable: kind != FleetConnectionKind::Inactive,
        }))
    }

    #[test]
    fn fleet_states_distinguish_all_ten_variants_in_attention_order() -> TestResult {
        let now_ms = 1_780_000_000_000;
        let stalled_snap = sample_at_tick(SimScenario::MlDataloader, 7, 80)?;
        let pressured_snap = sample_at_tick(SimScenario::AgentsMemory, 11, 80)?;
        let healthy_snap = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        let mut notice_snap = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        notice_snap.network.drops_per_sec = 12;
        let idle_snap = make_idle_snapshot("quiet-box", now_ms)?;

        let rows = vec![
            row_for(
                &reg_origin("quiet-box")?,
                "quiet-box",
                FleetConnectionKind::Connected,
                Some(&idle_snap),
                Some(200),
            )?,
            row_for(
                &PeerOrigin::Local,
                "local",
                FleetConnectionKind::Local,
                Some(&healthy_snap),
                Some(100),
            )?,
            FleetHostRow::inactive(
                &reg_origin("restored")?,
                HostId::new("restored")?,
                Some("tcp"),
            ),
            row_for(
                &reg_origin("net-notice")?,
                "net-notice",
                FleetConnectionKind::Connected,
                Some(&notice_snap),
                Some(300),
            )?,
            row_for(
                &reg_origin("stale-box")?,
                "stale-box",
                FleetConnectionKind::Connected,
                Some(&healthy_snap),
                Some(25_000),
            )?,
            row_for(
                &reg_origin("reconn-box")?,
                "reconn-box",
                FleetConnectionKind::Reconnecting,
                Some(&healthy_snap),
                Some(8_000),
            )?,
            row_for(
                &reg_origin("timeout-box")?,
                "timeout-box",
                FleetConnectionKind::TimedOut,
                None,
                None,
            )?,
            row_for(
                &reg_origin("offline-box")?,
                "offline-box",
                FleetConnectionKind::Offline,
                None,
                None,
            )?,
            row_for(
                &reg_origin("pressured-box")?,
                "pressured-box",
                FleetConnectionKind::Connected,
                Some(&pressured_snap),
                Some(400),
            )?,
            row_for(
                &reg_origin("stalled-box")?,
                "stalled-box",
                FleetConnectionKind::Connected,
                Some(&stalled_snap),
                Some(400),
            )?,
        ];

        let snap = FleetSnapshot::from_rows(now_ms, FleetSort::Attention, "", Some(2_000), rows);
        assert_eq!(snap.schema, FLEET_SNAPSHOT_SCHEMA);
        assert_eq!(snap.recommended_exit_code(), 3);
        assert!(snap.summary.partial);
        assert_eq!(snap.summary.inactive_hosts, 1);

        let states: Vec<FleetState> = snap.hosts.iter().map(|h| h.state).collect();
        assert_eq!(
            states,
            vec![
                FleetState::Stalled,
                FleetState::Pressured,
                FleetState::Offline,
                FleetState::Unavailable,
                FleetState::Reconnecting,
                FleetState::Stale,
                FleetState::Notice,
                FleetState::Inactive,
                FleetState::Healthy,
                FleetState::Idle,
            ]
        );
        Ok(())
    }

    #[test]
    fn attention_sort_does_not_jitter_on_healthy_cpu_noise() -> TestResult {
        let now_ms = 1_780_000_000_000;
        let mut h1 = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        let mut h2 = h1.clone();
        h1.cpu.total_pct = Percent::new(20.0);
        h2.cpu.total_pct = Percent::new(75.0);
        let first = FleetSnapshot::from_rows(
            now_ms,
            FleetSort::Attention,
            "",
            None,
            vec![
                row_for(
                    &reg_origin("beta")?,
                    "beta",
                    FleetConnectionKind::Connected,
                    Some(&h2),
                    Some(0),
                )?,
                row_for(
                    &reg_origin("alpha")?,
                    "alpha",
                    FleetConnectionKind::Connected,
                    Some(&h1),
                    Some(0),
                )?,
            ],
        );
        h1.cpu.total_pct = Percent::new(82.0);
        h2.cpu.total_pct = Percent::new(15.0);
        let second = FleetSnapshot::from_rows(
            now_ms,
            FleetSort::Attention,
            "",
            None,
            vec![
                row_for(
                    &reg_origin("beta")?,
                    "beta",
                    FleetConnectionKind::Connected,
                    Some(&h2),
                    Some(0),
                )?,
                row_for(
                    &reg_origin("alpha")?,
                    "alpha",
                    FleetConnectionKind::Connected,
                    Some(&h1),
                    Some(0),
                )?,
            ],
        );
        let names = |f: &FleetSnapshot| {
            f.hosts
                .iter()
                .map(|r| r.label.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&first), vec!["alpha", "beta"]);
        assert_eq!(names(&second), vec!["alpha", "beta"]);
        Ok(())
    }

    fn sample_three_rows(
        healthy: &SystemSnapshot,
        alpha_kind: Option<FleetConnectionKind>,
        alpha_age_ms: Option<u64>,
        beta_snap: &SystemSnapshot,
    ) -> Result<Vec<FleetHostRow>, Box<dyn std::error::Error>> {
        let mut rows = vec![row_for(
            &PeerOrigin::Local,
            "local",
            FleetConnectionKind::Local,
            Some(healthy),
            Some(0),
        )?];
        if let Some(kind) = alpha_kind {
            rows.push(row_for(
                &reg_origin("alpha")?,
                "alpha",
                kind,
                Some(healthy),
                alpha_age_ms,
            )?);
        }
        rows.push(row_for(
            &reg_origin("beta")?,
            "beta",
            FleetConnectionKind::Connected,
            Some(beta_snap),
            Some(100),
        )?);
        Ok(rows)
    }

    #[test]
    fn selection_preserves_origin_across_sort_reorder_removal_and_reconnect() -> TestResult {
        let healthy = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        let stalled = sample_at_tick(SimScenario::MlDataloader, 7, 80)?;
        let alpha_key = reg_origin("alpha")?.preference_key();

        let mut view = FleetViewState::default();
        let rows1 = sample_three_rows(
            &healthy,
            Some(FleetConnectionKind::Connected),
            Some(100),
            &healthy,
        )?;
        let vis1 = view.project(&rows1);
        view.reconcile(&rows1, &vis1, 10);
        view.select_origin(&alpha_key, "alpha", &vis1, 10);
        assert_eq!(
            view.selected_row(&vis1).map(|r| r.label.as_str()),
            Some("alpha")
        );

        let rows2 = sample_three_rows(
            &healthy,
            Some(FleetConnectionKind::Connected),
            Some(100),
            &stalled,
        )?;
        let vis2 = view.project(&rows2);
        assert_eq!(vis2.first().map(|r| r.label.as_str()), Some("beta"));
        view.reconcile(&rows2, &vis2, 10);
        assert_eq!(
            view.selected_row(&vis2).map(|r| r.label.as_str()),
            Some("alpha")
        );

        for sort in FleetSort::ALL {
            view.set_sort(sort);
            let vis = view.project(&rows2);
            view.reconcile(&rows2, &vis, 10);
            assert_eq!(
                view.selected_row(&vis).map(|r| r.label.as_str()),
                Some("alpha")
            );
        }

        let rows_reconn = sample_three_rows(
            &healthy,
            Some(FleetConnectionKind::Reconnecting),
            Some(9_000),
            &stalled,
        )?;
        let vis_reconn = view.project(&rows_reconn);
        view.reconcile(&rows_reconn, &vis_reconn, 10);
        assert_eq!(
            view.selected_row(&vis_reconn).map(|r| r.label.as_str()),
            Some("alpha")
        );

        let rows_removed = sample_three_rows(&healthy, None, None, &stalled)?;
        let vis_removed = view.project(&rows_removed);
        view.reconcile(&rows_removed, &vis_removed, 10);
        assert_eq!(view.removed_selection_label.as_deref(), Some("alpha"));
        assert!(matches!(
            view.resolve_open_host(&vis_removed),
            FleetOpenOutcome::RemovedHost(ref name) if name == "alpha"
        ));

        let vis_back = view.project(&rows2);
        view.reconcile(&rows2, &vis_back, 10);
        assert_eq!(view.removed_selection_label, None);
        assert_eq!(
            view.selected_row(&vis_back).map(|r| r.label.as_str()),
            Some("alpha")
        );
        Ok(())
    }

    #[test]
    fn inactive_registry_hosts_appear_distinct_and_healthy_plus_inactive_exits_zero() -> TestResult
    {
        let healthy = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        let mut reg = HostRegistry::default();
        reg.upsert(HostEntry {
            label: HostId::new("restored-box")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.5:47621")?],
            icon: None,
        });
        reg.mark_inactive("restored-box");

        let local_id = HostId::new("local")?;
        let peers = [LivePeerFleetInput {
            origin: &PeerOrigin::Local,
            label: &local_id,
            endpoints: &[],
            status: &PeerStatus::Local,
            primary_transport: Some("local"),
            latest_snapshot: Some(&healthy),
            history_frames: 120,
            reported_tick_ms: Some(1_000),
            clock_offset_ms: None,
        }];
        let snap = build_live_fleet_snapshot(&peers, Some(&reg), 0, FleetSort::Attention, "");
        assert_eq!(snap.hosts.len(), 2);
        assert_eq!(
            snap.hosts.first().map(|h| h.state),
            Some(FleetState::Inactive)
        );
        assert_eq!(snap.hosts.first().map(|h| h.openable), Some(false));
        assert_eq!(
            snap.hosts.get(1).map(|h| h.state),
            Some(FleetState::Healthy)
        );
        assert_eq!(snap.summary.inactive_hosts, 1);
        assert_eq!(snap.recommended_exit_code(), 0);
        Ok(())
    }

    #[test]
    fn live_filter_drop_refuses_silent_retarget_while_explicit_edit_focuses_match() -> TestResult {
        let healthy = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        let mut pressured = sample_at_tick(SimScenario::AgentsMemory, 11, 80)?;
        pressured.host.id = healthy.host.id.clone();
        let ml_origin = reg_origin("linux-ml")?;
        let mbp_origin = reg_origin("mbp-m4")?;

        let rows_before = vec![
            row_for(
                &ml_origin,
                "linux-ml",
                FleetConnectionKind::Connected,
                Some(&healthy),
                Some(0),
            )?,
            row_for(
                &mbp_origin,
                "mbp-m4",
                FleetConnectionKind::Connected,
                Some(&healthy),
                Some(0),
            )?,
        ];
        let mut view = FleetViewState::default();
        view.set_filter("healthy");
        let vis_before = view.project(&rows_before);
        view.reconcile_after_filter_edit(&rows_before, &vis_before, 10);
        view.select_origin(&ml_origin.preference_key(), "linux-ml", &vis_before, 10);
        let _ = view.trigger_diagnostics(&vis_before);
        assert!(view.diagnostics_open);

        // Background telemetry update pushes linux-ml to Pressured (no longer matches "healthy").
        let rows_after = vec![
            row_for(
                &ml_origin,
                "linux-ml",
                FleetConnectionKind::Connected,
                Some(&pressured),
                Some(0),
            )?,
            row_for(
                &mbp_origin,
                "mbp-m4",
                FleetConnectionKind::Connected,
                Some(&healthy),
                Some(0),
            )?,
        ];
        let vis_after = view.project(&rows_after);
        assert_eq!(vis_after.len(), 1);
        assert_eq!(vis_after.first().map(|r| r.label.as_str()), Some("mbp-m4"));

        view.reconcile(&rows_after, &vis_after, 10);
        assert_eq!(
            view.filtered_out_selection_label.as_deref(),
            Some("linux-ml")
        );
        assert_eq!(view.selected_row(&vis_after), None);
        assert!(!view.diagnostics_open);
        assert_eq!(view.diagnostics_target, None);
        assert_eq!(
            view.resolve_open_host(&vis_after),
            FleetOpenOutcome::FilteredOutHost(String::from("linux-ml"))
        );

        // Explicit filter edit to "mbp" focuses mbp-m4 cleanly.
        view.set_filter("mbp");
        let vis_mbp = view.project(&rows_after);
        view.reconcile_after_filter_edit(&rows_after, &vis_mbp, 10);
        assert_eq!(view.filtered_out_selection_label, None);
        assert_eq!(
            view.selected_row(&vis_mbp).map(|r| r.label.as_str()),
            Some("mbp-m4")
        );
        Ok(())
    }

    #[test]
    fn selection_tracks_registry_rename_and_rejects_label_reuse_replacement() -> TestResult {
        let mut snap_a = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        snap_a.host.id = HostId::new("node-a")?;
        let mut snap_b = snap_a.clone();
        snap_b.host.id = HostId::new("node-b")?;

        let ep_a = vec![Endpoint::parse("tcp://10.0.0.10:47621")?];
        let ep_b = vec![Endpoint::parse("tcp://10.0.0.99:47621")?];

        let make_row = |label: &str,
                        eps: &[Endpoint],
                        snap: Option<&SystemSnapshot>|
         -> Result<FleetHostRow, Box<dyn std::error::Error>> {
            Ok(FleetHostRow::from_observation(FleetRowInput {
                origin_key: reg_origin(label)?.preference_key(),
                label: HostId::new(label)?,
                endpoint_fingerprint: endpoint_fingerprint_for(eps),
                connection: FleetConnection {
                    kind: FleetConnectionKind::Connected,
                    transport: Some(String::from("tcp")),
                    rtt_ms: Some(4),
                    detail: None,
                },
                snapshot: snap,
                sample_age_ms: snap.map(|_| 0),
                stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
                history_frames: Some(12),
                openable: true,
            }))
        };

        let mut view = FleetViewState::default();
        let initial = vec![make_row("gpu-old", &ep_a, Some(&snap_a))?];
        let vis0 = view.project(&initial);
        view.reconcile(&initial, &vis0, 10);
        view.select_origin("registry:gpu-old", "gpu-old", &vis0, 10);

        // Rename gpu-old -> gpu-new (same machine & endpoint): selection follows seamlessly.
        let renamed = vec![make_row("gpu-new", &ep_a, Some(&snap_a))?];
        let renamed_vis = view.project(&renamed);
        view.reconcile(&renamed, &renamed_vis, 10);
        assert_eq!(view.removed_selection_label, None);
        assert_eq!(view.selected_origin.as_deref(), Some("registry:gpu-new"));
        assert_eq!(
            view.selected_row(&renamed_vis).map(|r| r.label.as_str()),
            Some("gpu-new")
        );

        // Replace gpu-new with a different machine reusing the same label: must NOT silently bind.
        let replaced = vec![make_row("gpu-new", &ep_b, Some(&snap_b))?];
        let replaced_vis = view.project(&replaced);
        view.reconcile(&replaced, &replaced_vis, 10);
        assert_eq!(view.removed_selection_label.as_deref(), Some("gpu-new"));
        assert!(matches!(
            view.resolve_open_host(&replaced_vis),
            FleetOpenOutcome::RemovedHost(ref name) if name == "gpu-new"
        ));
        Ok(())
    }

    #[test]
    fn sanitize_redacts_credentials_idle_summary_and_text_timestamps() -> TestResult {
        let now_ms = 1_780_000_000_000;
        let idle_a = make_idle_snapshot("quiet-a", now_ms)?;
        let idle_b = make_idle_snapshot("quiet-b", now_ms)?;
        let idle_fleet = FleetSnapshot::from_rows(
            now_ms,
            FleetSort::Attention,
            "",
            None,
            vec![
                row_for(
                    &reg_origin("quiet-a")?,
                    "quiet-a",
                    FleetConnectionKind::Connected,
                    Some(&idle_a),
                    Some(0),
                )?,
                row_for(
                    &reg_origin("quiet-b")?,
                    "quiet-b",
                    FleetConnectionKind::Connected,
                    Some(&idle_b),
                    Some(0),
                )?,
            ],
        );
        assert_eq!(idle_fleet.summary.compact_label(), "2 hosts · 2 idle");
        assert_eq!(idle_fleet.recommended_exit_code(), 0);
        let text = idle_fleet.format_text();
        assert!(text.contains("Sample"));
        assert!(text.contains(&format_utc_timestamp(now_ms)));

        // Credential redaction across row, diagnostics, JSON, and text (incl. Authorization: Bearer).
        let secret_err = "custom error Authorization: Bearer DEMO_VALUE Bearer sk-secret-999 ssh://alice:hunter2@10.0.0.5 token=tok_xyz";
        let host_id = HostId::new("bad-peer")?;
        let peers = [LivePeerFleetInput {
            origin: &reg_origin("bad-peer")?,
            label: &host_id,
            endpoints: &[],
            status: &PeerStatus::Reconnecting {
                last_error: Some(String::from(secret_err)),
            },
            primary_transport: Some("ssh"),
            latest_snapshot: None,
            history_frames: 0,
            reported_tick_ms: None,
            clock_offset_ms: None,
        }];
        let snap = build_live_fleet_snapshot(&peers, None, now_ms, FleetSort::Attention, "");
        let serialized = serde_json::to_string(&snap)?;
        let rendered = snap.format_text();
        let diag = snap
            .hosts
            .first()
            .ok_or("missing bad-peer")?
            .diagnostics_target()
            .detail_lines()
            .join("\n");
        for needle in ["DEMO_VALUE", "sk-secret-999", "hunter2", "alice", "tok_xyz"] {
            assert!(!serialized.contains(needle), "leaked {needle} in JSON");
            assert!(!rendered.contains(needle), "leaked {needle} in text");
            assert!(!diag.contains(needle), "leaked {needle} in diagnostics");
        }
        assert_eq!(
            sanitize_status_detail("Timed out after 500ms Bearer DEMO_VALUE"),
            "Timed out"
        );
        assert_eq!(
            sanitize_status_detail("Timed out after 500ms"),
            "Timed out after 500ms"
        );

        // Timeout without snapshot agrees across CLI & interactive (Unavailable, not Offline).
        assert_eq!(
            classify_connection_error_kind("Timed out after 800ms"),
            FleetConnectionKind::TimedOut
        );
        let mut tracker = ClockSkewTracker::default();
        // Burst-drained 30s-old queued samples (0ms and 20ms apart) must NOT calibrate skew.
        tracker.observe_live_tick(now_ms - 31_000, now_ms);
        tracker.observe_live_tick(now_ms - 30_000, now_ms + 20);
        assert_eq!(tracker.offset_ms(), None);

        // Fast 100ms live ticks at 30s clock skew accumulate across >=250ms and calibrate cleanly.
        let mut fast_tracker = ClockSkewTracker::default();
        for step in 0_u64..=3 {
            fast_tracker.observe_live_tick(now_ms - 30_000 + step * 100, now_ms + step * 100);
        }
        assert_eq!(fast_tracker.offset_ms(), Some(30_000));

        // Real-time paced 1s live ticks calibrate skew cleanly.
        let mut live_tracker = ClockSkewTracker::default();
        live_tracker.observe_live_tick(now_ms - 30_000, now_ms);
        live_tracker.observe_live_tick(now_ms - 29_000, now_ms + 1_000);
        assert_eq!(live_tracker.offset_ms(), Some(30_000));
        let mut skewed = idle_a;
        skewed.timestamp_ms = now_ms - 29_000;
        assert_eq!(
            compute_sample_age_ms(&skewed, now_ms + 1_200, live_tracker.offset_ms()),
            200
        );
        assert_eq!(
            compute_sample_age_ms(&skewed, now_ms + 11_000, live_tracker.offset_ms()),
            10_000
        );
        Ok(())
    }

    #[test]
    fn clock_skew_tracker_calibrates_batched_fast_ticks_and_recovers_from_rollback() {
        // 100ms live ticks drained in 250ms GUI batches must calibrate clock skew cleanly.
        let mut batched = ClockSkewTracker::default();
        for i in 0_u64..=600 {
            let sample = 70_000 + i * 100;
            let recv = 100_000 + (i * 100).div_ceil(250) * 250;
            batched.observe_live_tick(sample, recv);
        }
        let batched_offset = batched.offset_ms();
        assert!(
            batched_offset.is_some_and(|off| (29_750..=30_250).contains(&off)),
            "expected calibrated ~30_000ms offset on 250ms batched 100ms ticks, got {batched_offset:?}"
        );

        // Peer clock stepping backward by 30s must re-anchor and recalibrate cleanly.
        let mut rollback = ClockSkewTracker::default();
        rollback.observe_live_tick(100_000, 100_000);
        rollback.observe_live_tick(101_000, 101_000);
        assert_eq!(rollback.offset_ms(), Some(0));
        for i in 1_u64..=10 {
            rollback.observe_live_tick(71_000 + i * 1_000, 101_000 + i * 1_000);
        }
        assert_eq!(rollback.offset_ms(), Some(30_000));

        // Burst-drained 100ms frames arriving in 0ms wall time must still refuse to calibrate.
        let mut burst = ClockSkewTracker::default();
        for i in 0_u64..=20 {
            burst.observe_live_tick(70_000 + i * 100, 100_000);
        }
        assert_eq!(burst.offset_ms(), None);

        // Two-poll burst drain (10 queued 100ms frames all drained at wall 100_250) must clear
        // any tentative calibration and end uncalibrated, then recover on real-time ticks.
        let mut two_poll_burst = ClockSkewTracker::default();
        two_poll_burst.observe_live_tick(70_000, 100_000);
        for i in 1_u64..=10 {
            two_poll_burst.observe_live_tick(70_000 + i * 100, 100_250);
        }
        assert_eq!(two_poll_burst.offset_ms(), None);
        two_poll_burst.observe_live_tick(72_000, 101_250);
        assert_eq!(two_poll_burst.offset_ms(), Some(29_250));

        // Backfill rollback re-anchors cleanly so following live ticks calibrate the new clock.
        let mut bf = ClockSkewTracker::default();
        bf.seed_backfill(101_000, 101_000);
        bf.seed_backfill(71_000, 101_500);
        bf.observe_live_tick(72_000, 102_500);
        assert_eq!(bf.offset_ms(), Some(30_500));
    }

    #[test]
    fn filter_clear_preserves_offline_identity_and_closing_diagnostics_clears_target() -> TestResult
    {
        let mut snap_a = sample_at_tick(SimScenario::MlDataloader, 7, 119)?;
        snap_a.host.id = HostId::new("host-a")?;
        let mut snap_b = snap_a.clone();
        snap_b.host.id = HostId::new("host-b")?;

        let ep_a = endpoint_fingerprint_for(&[Endpoint::parse("tcp://10.0.0.10:47621")?]);
        let ep_b = endpoint_fingerprint_for(&[Endpoint::parse("tcp://10.0.0.11:47621")?]);

        let offline_a = FleetHostRow::from_observation(FleetRowInput {
            origin_key: reg_origin("alpha")?.preference_key(),
            label: HostId::new("alpha")?,
            endpoint_fingerprint: ep_a.clone(),
            connection: FleetConnection {
                kind: FleetConnectionKind::Offline,
                transport: Some(String::from("tcp")),
                rtt_ms: None,
                detail: Some(String::from("Connection refused")),
            },
            snapshot: None,
            sample_age_ms: None,
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: Some(0),
            openable: true,
        });
        let online_b = FleetHostRow::from_observation(FleetRowInput {
            origin_key: reg_origin("beta")?.preference_key(),
            label: HostId::new("beta")?,
            endpoint_fingerprint: ep_b.clone(),
            connection: FleetConnection {
                kind: FleetConnectionKind::Connected,
                transport: Some(String::from("tcp")),
                rtt_ms: Some(3),
                detail: None,
            },
            snapshot: Some(&snap_b),
            sample_age_ms: Some(0),
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: Some(12),
            openable: true,
        });

        let rows1 = vec![offline_a, online_b.clone()];
        let mut view = FleetViewState::default();
        let vis1 = view.project(&rows1);
        view.reconcile(&rows1, &vis1, 10);
        view.select_origin("registry:alpha", "alpha", &vis1, 10);

        // Filter to beta (connected with host-b), then clear filter back to offline alpha.
        view.set_filter("beta");
        let vis_beta = view.project(&rows1);
        view.reconcile_after_filter_edit(&rows1, &vis_beta, 10);
        assert_eq!(view.selected_origin.as_deref(), Some("registry:beta"));

        view.clear_filter();
        let vis_cleared = view.project(&rows1);
        view.reconcile_after_filter_edit(&rows1, &vis_cleared, 10);
        assert_eq!(view.selected_origin.as_deref(), Some("registry:alpha"));

        // Alpha later comes online with host-a; must NOT falsely conflict with beta's host-b!
        let online_a = FleetHostRow::from_observation(FleetRowInput {
            origin_key: reg_origin("alpha")?.preference_key(),
            label: HostId::new("alpha")?,
            endpoint_fingerprint: ep_a,
            connection: FleetConnection {
                kind: FleetConnectionKind::Connected,
                transport: Some(String::from("tcp")),
                rtt_ms: Some(2),
                detail: None,
            },
            snapshot: Some(&snap_a),
            sample_age_ms: Some(0),
            stale_after_ms: DEFAULT_STALE_THRESHOLD_MS,
            history_frames: Some(1),
            openable: true,
        });
        let rows2 = vec![online_a, online_b];
        let vis2 = view.project(&rows2);
        view.reconcile(&rows2, &vis2, 10);
        assert_eq!(view.removed_selection_label, None);
        assert_eq!(view.selected_origin.as_deref(), Some("registry:alpha"));

        // Opening then closing diagnostics clears cached diagnostics_target completely.
        let _ = view.trigger_diagnostics(&vis2);
        assert!(view.diagnostics_target.is_some());
        view.close_diagnostics();
        assert!(!view.diagnostics_open);
        assert_eq!(view.diagnostics_target, None);

        let _ = view.trigger_diagnostics(&vis2);
        assert!(view.diagnostics_target.is_some());
        let _ = view.trigger_diagnostics(&vis2);
        assert!(!view.diagnostics_open);
        assert_eq!(view.diagnostics_target, None);
        Ok(())
    }
}
