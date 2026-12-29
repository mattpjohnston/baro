//! Versioned automation contract shared by the CLI, TUI and GUI: capability discovery
//! (`baro.capabilities.v1`), bounded read-only queries (`baro.query.v1`), honest session
//! attribution and scoped NDJSON event streams (`baro.events.v1`).
//!
//! Everything here is pure: callers fetch samples (demo, local daemon or remote daemon) and
//! hand them in. Nothing in this module widens a scope it cannot resolve.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use crate::comparison::partial_processes;
use crate::lens::evaluate;
use crate::pairing::GapReason;
use crate::types::{HealthState, Lens, ProcessSample, SystemSnapshot};
use crate::workloads::{WorkloadGroup, group_workloads, is_shell};

pub const CAPABILITIES_SCHEMA: &str = "baro.capabilities.v1";
pub const QUERY_SCHEMA: &str = "baro.query.v1";
pub const EVENTS_SCHEMA: &str = "baro.events.v1";
pub const ERROR_SCHEMA: &str = "baro.error.v1";

/// Longest relative window `baro query --window` accepts.
pub const MAX_QUERY_WINDOW_SECS: u64 = 7 * 24 * 3_600;
/// Default bounded slow-reader queue length for `baro events`.
pub const DEFAULT_EVENT_BUFFER: usize = 256;
/// Upper bound for `--max-buffer` so a typo cannot reserve unbounded memory.
pub const MAX_EVENT_BUFFER: usize = 65_536;
/// Workloads listed per `snapshot` event; the rest are counted in `omitted_workloads`.
pub const MAX_EVENT_WORKLOADS: usize = 20;
/// Idle interval after which `baro events` writes a `heartbeat`.
pub const DEFAULT_HEARTBEAT_MS: u64 = 5_000;
/// Distinct pids listed for a resolved session lifetime.
const MAX_LIFETIME_PIDS: usize = 64;
/// Candidate session tags listed when a filter cannot be resolved.
const MAX_CANDIDATES: usize = 20;

pub const EXIT_OK: u8 = 0;
pub const EXIT_RUNTIME: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_NO_MATCH: u8 = 3;
pub const EXIT_UNAVAILABLE: u8 = 4;

macro_rules! schema_tag {
    ($name:ident, $value:literal) => {
        /// Fixed schema identifier serialized as a string literal.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
        pub enum $name {
            #[default]
            #[serde(rename = $value)]
            V1,
        }
    };
}

schema_tag!(CapabilitiesSchema, "baro.capabilities.v1");
schema_tag!(QuerySchema, "baro.query.v1");
schema_tag!(EventsSchema, "baro.events.v1");
schema_tag!(ErrorSchema, "baro.error.v1");

// ---------------------------------------------------------------------------------------------
// Errors and exit codes
// ---------------------------------------------------------------------------------------------

/// Stable machine-readable error code reported in `baro.error.v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArguments,
    InvalidTimeRange,
    InvalidCursor,
    CursorHostMismatch,
    HostMismatch,
    UnknownHost,
    HostInactive,
    PermissionDenied,
    TransportUnavailable,
    NoRetainedHistory,
    InconsistentHistory,
    Io,
}

impl ErrorCode {
    pub const ALL: [Self; 12] = [
        Self::InvalidArguments,
        Self::InvalidTimeRange,
        Self::InvalidCursor,
        Self::CursorHostMismatch,
        Self::HostMismatch,
        Self::UnknownHost,
        Self::HostInactive,
        Self::PermissionDenied,
        Self::TransportUnavailable,
        Self::NoRetainedHistory,
        Self::InconsistentHistory,
        Self::Io,
    ];

    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::InvalidArguments
            | Self::InvalidTimeRange
            | Self::InvalidCursor
            | Self::CursorHostMismatch
            | Self::UnknownHost => EXIT_USAGE,
            Self::HostInactive | Self::PermissionDenied => EXIT_UNAVAILABLE,
            Self::NoRetainedHistory => EXIT_NO_MATCH,
            Self::HostMismatch
            | Self::TransportUnavailable
            | Self::InconsistentHistory
            | Self::Io => EXIT_RUNTIME,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::InvalidTimeRange => "invalid_time_range",
            Self::InvalidCursor => "invalid_cursor",
            Self::CursorHostMismatch => "cursor_host_mismatch",
            Self::HostMismatch => "host_mismatch",
            Self::UnknownHost => "unknown_host",
            Self::HostInactive => "host_inactive",
            Self::PermissionDenied => "permission_denied",
            Self::TransportUnavailable => "transport_unavailable",
            Self::NoRetainedHistory => "no_retained_history",
            Self::InconsistentHistory => "inconsistent_history",
            Self::Io => "io",
        }
    }

    #[must_use]
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::InvalidArguments => "Flags were syntactically valid but semantically invalid.",
            Self::InvalidTimeRange => {
                "--from must precede --to, and --window must be 1 second to 7 days."
            }
            Self::InvalidCursor => "The --cursor value is not a baro.events.v1 cursor.",
            Self::CursorHostMismatch => "The --cursor was issued for a different host.",
            Self::HostMismatch => {
                "A live stream received telemetry from a different host than the one it opened on."
            }
            Self::UnknownHost => "The --host label is not saved and is not an endpoint URI.",
            Self::HostInactive => {
                "The saved host is inactive (imported from a backup); enable it before querying."
            }
            Self::PermissionDenied => "The daemon or pairing grant refused the read-only request.",
            Self::TransportUnavailable => "The daemon could not be reached or stopped responding.",
            Self::NoRetainedHistory => "The selected daemon has not retained any samples yet.",
            Self::InconsistentHistory => {
                "Retained samples mix hosts or go backwards in time, so no answer is safe."
            }
            Self::Io => "Reading local configuration or writing output failed.",
        }
    }
}

/// Error raised by automation commands with a stable code and actionable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationError {
    pub code: ErrorCode,
    pub message: String,
}

impl AutomationError {
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.code.exit_code()
    }

    /// Structured `baro.error.v1` document for `--json` and NDJSON consumers.
    #[must_use]
    pub fn report<'a>(&'a self, command: &'a str) -> ErrorReport<'a> {
        ErrorReport {
            schema: ErrorSchema::V1,
            command,
            code: self.code,
            message: &self.message,
            exit_code: self.exit_code(),
        }
    }
}

impl fmt::Display for AutomationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AutomationError {}

/// Serialized `baro.error.v1` document.
#[derive(Debug, Serialize)]
pub struct ErrorReport<'a> {
    pub schema: ErrorSchema,
    pub command: &'a str,
    pub code: ErrorCode,
    pub message: &'a str,
    pub exit_code: u8,
}

// ---------------------------------------------------------------------------------------------
// Session attribution
// ---------------------------------------------------------------------------------------------

/// How a workload's session identity was established. Attribution never implies intent or
/// authorization: a tag only says which environment variable a process tree carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionKind {
    /// A process in the group carries the tag itself (`BARO_WORKLOAD` or an unprefixed tag).
    Declared,
    /// The processes doing the work do not carry the tag; a wrapper shell or ancestor did.
    Inherited,
    /// The tag is a terminal or multiplexer pane identity (`TMUX_PANE`, Zellij, `REX_BLOCK`).
    Inferred,
    /// Every member's environment was readable and none carries a session variable.
    ConfirmedAbsent,
    /// At least one member's environment was unreadable (permission denied or redacted).
    Unknown,
}

impl AttributionKind {
    pub const ALL: [Self; 5] = [
        Self::Declared,
        Self::Inherited,
        Self::Inferred,
        Self::ConfirmedAbsent,
        Self::Unknown,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Inherited => "inherited",
            Self::Inferred => "inferred",
            Self::ConfirmedAbsent => "confirmed_absent",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Declared => "Declared",
            Self::Inherited => "Inherited",
            Self::Inferred => "Inferred",
            Self::ConfirmedAbsent => "Standalone",
            Self::Unknown => "Unknown",
        }
    }

    #[must_use]
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::Declared => {
                "A member process carries BARO_WORKLOAD (or an unprefixed tag) itself."
            }
            Self::Inherited => {
                "Working processes lack the tag (unreadable or cleared environment); a wrapper shell or ancestor carries it."
            }
            Self::Inferred => {
                "Tag is a terminal pane identity (TMUX_PANE, ZELLIJ_*, REX_BLOCK); panes are reused."
            }
            Self::ConfirmedAbsent => {
                "Standalone: process environments were confirmed readable and carry no session variable."
            }
            Self::Unknown => {
                "Process environment readability was not confirmed or was unreadable, so absence of a session tag is not proven."
            }
        }
    }
}

/// Whether the collector explicitly confirmed that member process environments were readable.
/// Wire `ProcessSample` frames do not carry per-process environment readability confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnvReadability {
    #[default]
    Unverified,
    ConfirmedReadable,
}

/// Evidence behind an attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionSource {
    BaroWorkload,
    TmuxPane,
    Zellij,
    RexBlock,
    UnprefixedTag,
    ProcessTree,
    EnvironmentUnverified,
    UnreadableEnvironment,
}

impl AttributionSource {
    /// Classifies a collector session tag by its prefix (`baro:`, `tmux:`, `zellij:`, `rex:`).
    #[must_use]
    pub fn from_tag(tag: &str) -> Self {
        match tag.split_once(':').map(|(prefix, _)| prefix) {
            Some("baro") => Self::BaroWorkload,
            Some("tmux") => Self::TmuxPane,
            Some("zellij") => Self::Zellij,
            Some("rex") => Self::RexBlock,
            _ => Self::UnprefixedTag,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BaroWorkload => "BARO_WORKLOAD",
            Self::TmuxPane => "TMUX_PANE",
            Self::Zellij => "ZELLIJ_SESSION_NAME",
            Self::RexBlock => "REX_BLOCK",
            Self::UnprefixedTag => "unprefixed tag",
            Self::ProcessTree => "process tree",
            Self::EnvironmentUnverified => "environment unverified",
            Self::UnreadableEnvironment => "unreadable environment",
        }
    }

    const fn direct_kind(self) -> AttributionKind {
        match self {
            Self::BaroWorkload | Self::UnprefixedTag => AttributionKind::Declared,
            Self::TmuxPane | Self::Zellij | Self::RexBlock => AttributionKind::Inferred,
            Self::ProcessTree => AttributionKind::ConfirmedAbsent,
            Self::EnvironmentUnverified | Self::UnreadableEnvironment => AttributionKind::Unknown,
        }
    }

    const fn direct_confidence(self) -> Confidence {
        match self {
            Self::BaroWorkload => Confidence::High,
            Self::TmuxPane | Self::Zellij | Self::RexBlock | Self::ProcessTree => {
                Confidence::Medium
            }
            Self::UnprefixedTag | Self::EnvironmentUnverified | Self::UnreadableEnvironment => {
                Confidence::Low
            }
        }
    }
}

/// Confidence in an attribution or session resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    const fn lower(self) -> Self {
        match self {
            Self::High => Self::Medium,
            Self::Medium | Self::Low => Self::Low,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Session attribution of one workload group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAttribution {
    pub kind: AttributionKind,
    pub source: AttributionSource,
    pub confidence: Confidence,
    pub session_tag: Option<String>,
    /// Sampled members carrying the tag themselves.
    pub direct_members: usize,
    /// Sampled members grouped under the tag without carrying it.
    pub inherited_members: usize,
    /// Members whose working directory was unavailable or redacted.
    pub unreadable_members: usize,
}

impl SessionAttribution {
    /// Short human label shared by the TUI and GUI inspectors.
    #[must_use]
    pub fn summary(&self) -> String {
        match (self.kind, self.session_tag.as_deref()) {
            (AttributionKind::Unknown, None)
                if self.source == AttributionSource::EnvironmentUnverified =>
            {
                String::from("No session tag · env unverified")
            }
            (AttributionKind::Unknown, None) => {
                String::from("Unknown · session environment unreadable")
            }
            (_, None) => String::from("Standalone · no session"),
            (kind, Some(tag)) => format!("{} · {tag} · {}", kind.label(), self.source.label()),
        }
    }

    #[must_use]
    pub const fn is_standalone(&self) -> bool {
        matches!(self.kind, AttributionKind::ConfirmedAbsent)
    }
}

/// Attributes a workload group using wire/collector process samples where per-process environment
/// readability is not confirmed. Untagged groups report [`AttributionKind::Unknown`] with
/// [`AttributionSource::EnvironmentUnverified`] (or [`AttributionSource::UnreadableEnvironment`])
/// rather than falsely claiming [`AttributionKind::ConfirmedAbsent`].
#[must_use]
pub fn attribute_workload(
    group: &WorkloadGroup,
    processes: &[ProcessSample],
) -> SessionAttribution {
    attribute_workload_with_env(group, processes, EnvReadability::Unverified)
}

/// Attributes a workload group with explicit environment readability evidence.
#[must_use]
pub fn attribute_workload_with_env(
    group: &WorkloadGroup,
    processes: &[ProcessSample],
    env_readability: EnvReadability,
) -> SessionAttribution {
    let unreadable = group
        .members
        .iter()
        .filter(|m| m.cwd.as_deref().is_none_or(str::is_empty))
        .count();
    let Some(tag) = group.session_tag.as_deref() else {
        let source = if env_readability == EnvReadability::ConfirmedReadable {
            AttributionSource::ProcessTree
        } else if unreadable > 0 {
            AttributionSource::UnreadableEnvironment
        } else {
            AttributionSource::EnvironmentUnverified
        };
        return SessionAttribution {
            kind: source.direct_kind(),
            source,
            confidence: source.direct_confidence(),
            session_tag: None,
            direct_members: 0,
            inherited_members: 0,
            unreadable_members: unreadable,
        };
    };
    let source = AttributionSource::from_tag(tag);
    let by_pid: HashMap<u32, &ProcessSample> = processes.iter().map(|p| (p.pid.get(), p)).collect();
    let (mut direct, mut inherited) = (0_usize, 0_usize);
    let (mut work_observed, mut work_direct) = (0_usize, 0_usize);
    for member in &group.members {
        if let Some(sample) = by_pid.get(&member.pid.get()) {
            let carries = sample.session_tag.as_deref() == Some(tag);
            if carries {
                direct += 1;
            } else {
                inherited += 1;
            }
            if !is_shell(&member.name) {
                work_observed += 1;
                work_direct += usize::from(carries);
            }
        }
    }
    // The workload inherited its identity when only wrapper shells (or nothing sampled) carry
    // the tag and the processes doing the work do not. Without matching samples (compacted
    // history) inheritance cannot be told apart, so the tag's own source stands.
    let inherited_identity = if work_observed > 0 {
        work_direct == 0
    } else {
        direct == 0 && inherited > 0
    };
    let (kind, confidence) = if inherited_identity {
        (
            AttributionKind::Inherited,
            source.direct_confidence().lower(),
        )
    } else {
        (source.direct_kind(), source.direct_confidence())
    };
    SessionAttribution {
        kind,
        source,
        confidence,
        session_tag: Some(tag.to_owned()),
        direct_members: direct,
        inherited_members: inherited,
        unreadable_members: unreadable,
    }
}

/// Derives a session tag from environment variables with the collector's precedence:
/// `BARO_WORKLOAD`, then `TMUX_PANE`, then `ZELLIJ_SESSION_NAME`/`ZELLIJ_PANE_ID`, then `REX_BLOCK`.
#[must_use]
pub fn session_tag_from_env(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let get = |key: &str| {
        lookup(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    if let Some(v) = get("BARO_WORKLOAD") {
        return Some(format!("baro:{v}"));
    }
    if let Some(v) = get("TMUX_PANE") {
        return Some(format!("tmux:{v}"));
    }
    match (get("ZELLIJ_SESSION_NAME"), get("ZELLIJ_PANE_ID")) {
        (Some(sess), Some(pane)) => return Some(format!("zellij:{sess}:{pane}")),
        (Some(sess), None) => return Some(format!("zellij:{sess}")),
        (None, Some(pane)) => return Some(format!("zellij:pane:{pane}")),
        (None, None) => {}
    }
    get("REX_BLOCK").map(|v| format!("rex:{v}"))
}

/// Identity of the process running `baro query`/`baro events`, used for `--session self`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerContext {
    pub pid: u32,
    /// Parent PID of the calling process, used to verify lineage when the short-lived CLI process
    /// itself has not yet appeared in the daemon's latest sample.
    pub ppid: Option<u32>,
    pub session_tag: Option<String>,
    /// Whether the telemetry source is this machine's own daemon (never true for demo or remote).
    pub telemetry_is_local: bool,
}

// ---------------------------------------------------------------------------------------------
// Session filters
// ---------------------------------------------------------------------------------------------

/// Parsed `--session` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionFilter {
    Tag(String),
    Caller,
}

impl SessionFilter {
    /// Parses `--session <tag|session:<tag>|self>`.
    ///
    /// # Errors
    /// Rejects empty values so a blank flag can never mean "everything".
    pub fn parse(raw: &str) -> Result<Self, AutomationError> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("self") {
            return Ok(Self::Caller);
        }
        let tag = trimmed.strip_prefix("session:").unwrap_or(trimmed).trim();
        if tag.is_empty() || tag.chars().any(char::is_control) {
            return Err(AutomationError::new(
                ErrorCode::InvalidArguments,
                "--session needs a session tag (for example baro:ml-run) or `self`",
            ));
        }
        Ok(Self::Tag(tag.to_owned()))
    }

    #[must_use]
    pub fn requested(&self) -> String {
        match self {
            Self::Tag(tag) => tag.clone(),
            Self::Caller => String::from("self"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionStatus {
    Resolved,
    Unresolved,
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedReason {
    /// `--session self` against demo or remote telemetry, which cannot contain the caller.
    CallerNotOnHost,
    /// The caller has no session environment variable: it is standalone.
    CallerHasNoSession,
    /// The caller declares a tag that no sampled workload carries in range.
    CallerSessionNotObserved,
    /// The caller's tag appeared in history, but neither the caller PID nor its parent lineage
    /// was observed in an active run at the newest sample.
    CallerLifetimeUnverified,
    /// No sampled workload in range carries the requested tag.
    NoMatchingSession,
    /// The requested tag matches several sampled tags by suffix.
    AmbiguousSuffix,
    /// No samples fall inside the requested range.
    NoSamplesInRange,
}

impl UnresolvedReason {
    pub const ALL: [Self; 7] = [
        Self::CallerNotOnHost,
        Self::CallerHasNoSession,
        Self::CallerSessionNotObserved,
        Self::CallerLifetimeUnverified,
        Self::NoMatchingSession,
        Self::AmbiguousSuffix,
        Self::NoSamplesInRange,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CallerNotOnHost => "caller_not_on_host",
            Self::CallerHasNoSession => "caller_has_no_session",
            Self::CallerSessionNotObserved => "caller_session_not_observed",
            Self::CallerLifetimeUnverified => "caller_lifetime_unverified",
            Self::NoMatchingSession => "no_matching_session",
            Self::AmbiguousSuffix => "ambiguous_suffix",
            Self::NoSamplesInRange => "no_samples_in_range",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchRule {
    Exact,
    Suffix,
    CallerEnvironment,
}

/// Observed lifetime of a resolved session within the selected samples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLifetime {
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
    pub sample_count: usize,
    /// Contiguous runs of samples carrying the tag; more than one suggests a reused pane id.
    pub runs: usize,
    /// Whether matching was limited to the most recent run (always for `self`).
    pub scoped_to_latest_run: bool,
    pub pids: Vec<u32>,
}

/// What the caller looked like when resolving `--session self`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerObservation {
    pub pid: u32,
    pub session_tag: Option<String>,
    pub source: Option<AttributionSource>,
    pub observed_in_latest_sample: bool,
}

/// Internal uncapped PID/parent continuity seed carried from `resolve_session` into
/// `SessionScope::from_resolution` so long-lived verified runs with >64 historical PIDs never
/// lose active continuity when `SessionLifetime::pids` is capped for JSON compactness.
#[derive(Debug, Clone, Default)]
struct VerifiedRunSeed {
    verified_pids: BTreeSet<u32>,
    latest_pids: BTreeSet<u32>,
    latest_parents: HashMap<u32, u32>,
}

impl PartialEq for VerifiedRunSeed {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for VerifiedRunSeed {}

/// Structured outcome of resolving a `--session` filter. Unresolved filters never widen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResolution {
    pub requested: String,
    pub status: ResolutionStatus,
    pub reason: Option<UnresolvedReason>,
    pub explanation: String,
    pub session_tag: Option<String>,
    pub kind: Option<AttributionKind>,
    pub source: Option<AttributionSource>,
    pub confidence: Option<Confidence>,
    pub matched_by: Option<MatchRule>,
    pub lifetime: Option<SessionLifetime>,
    pub candidates: Vec<String>,
    pub caller: Option<CallerObservation>,
    #[serde(skip)]
    verified_run: Option<Box<VerifiedRunSeed>>,
}

impl SessionResolution {
    #[must_use]
    pub const fn is_resolved(&self) -> bool {
        matches!(self.status, ResolutionStatus::Resolved)
    }

    fn unresolved(
        requested: String,
        status: ResolutionStatus,
        reason: UnresolvedReason,
        explanation: String,
    ) -> Self {
        Self {
            requested,
            status,
            reason: Some(reason),
            explanation,
            session_tag: None,
            kind: None,
            source: None,
            confidence: None,
            matched_by: None,
            lifetime: None,
            candidates: Vec::new(),
            caller: None,
            verified_run: None,
        }
    }
}

/// One sample with its workload groups, computed once per resolution or query.
#[derive(Debug, Clone)]
pub struct GroupedSample<'a> {
    pub sample: &'a SystemSnapshot,
    pub groups: Vec<WorkloadGroup>,
}

/// Groups each sample's processes into workloads.
#[must_use]
pub fn group_samples(samples: &[SystemSnapshot]) -> Vec<GroupedSample<'_>> {
    samples
        .iter()
        .map(|sample| GroupedSample {
            sample,
            groups: group_workloads(&sample.processes),
        })
        .collect()
}

fn has_tag(groups: &[WorkloadGroup], tag: &str) -> bool {
    groups.iter().any(|g| g.session_tag.as_deref() == Some(tag))
}

/// Indices of the samples a resolved tag is scoped to.
fn tag_scope(
    grouped: &[GroupedSample<'_>],
    tag: &str,
    latest_run_only: bool,
) -> (Vec<usize>, usize) {
    let present: Vec<usize> = grouped
        .iter()
        .enumerate()
        .filter(|(_, g)| has_tag(&g.groups, tag))
        .map(|(i, _)| i)
        .collect();
    let runs = present
        .iter()
        .zip(present.iter().skip(1))
        .filter(|(a, b)| **b != **a + 1)
        .count()
        + usize::from(!present.is_empty());
    if !latest_run_only {
        return (present, runs);
    }
    let mut latest: Vec<usize> = Vec::new();
    for idx in present.iter().rev() {
        if latest.last().is_some_and(|prev| *prev != idx + 1) {
            break;
        }
        latest.push(*idx);
    }
    latest.reverse();
    (latest, runs)
}

fn lifetime_for(
    grouped: &[GroupedSample<'_>],
    tag: &str,
    scope: &[usize],
    runs: usize,
    latest_run_only: bool,
) -> Option<SessionLifetime> {
    let first = grouped.get(*scope.first()?)?;
    let last = grouped.get(*scope.last()?)?;
    // Prioritize newest-sample members first when capping the serialized PID list to 64 so
    // active PIDs stay visible even in long-lived sessions with high process churn.
    let mut pids = BTreeSet::new();
    'outer: for group in scope
        .iter()
        .rev()
        .filter_map(|i| grouped.get(*i))
        .flat_map(|g| g.groups.iter())
        .filter(|g| g.session_tag.as_deref() == Some(tag))
    {
        for member in &group.members {
            if pids.len() >= MAX_LIFETIME_PIDS && !pids.contains(&member.pid.get()) {
                break 'outer;
            }
            pids.insert(member.pid.get());
        }
    }
    Some(SessionLifetime {
        first_seen_ms: first.sample.timestamp_ms,
        last_seen_ms: last.sample.timestamp_ms,
        sample_count: scope.len(),
        runs,
        scoped_to_latest_run: latest_run_only,
        pids: pids.into_iter().collect(),
    })
}

fn verified_run_seed(grouped: &[GroupedSample<'_>], tag: &str, scope: &[usize]) -> VerifiedRunSeed {
    let mut verified_pids = BTreeSet::new();
    for g in scope.iter().filter_map(|i| grouped.get(*i)) {
        verified_pids.extend(tag_member_pids(g, tag));
    }
    let (latest_pids, latest_parents) = scope
        .last()
        .and_then(|i| grouped.get(*i))
        .map_or_default(|g| (tag_member_pids(g, tag), parent_map(g.sample)));
    VerifiedRunSeed {
        verified_pids,
        latest_pids,
        latest_parents,
    }
}

fn observed_tags(grouped: &[GroupedSample<'_>]) -> BTreeSet<String> {
    grouped
        .iter()
        .flat_map(|g| g.groups.iter())
        .filter_map(|g| g.session_tag.clone())
        .collect()
}

fn tag_member_pids(sample: &GroupedSample<'_>, tag: &str) -> BTreeSet<u32> {
    sample
        .groups
        .iter()
        .filter(|g| g.session_tag.as_deref() == Some(tag))
        .flat_map(|g| g.members.iter().map(|m| m.pid.get()))
        .collect()
}

fn parent_map(sample: &SystemSnapshot) -> HashMap<u32, u32> {
    sample
        .processes
        .iter()
        .map(|p| (p.pid.get(), p.ppid))
        .collect()
}

/// True when two adjacent samples' process sets share at least one live PID or direct parent-child
/// PID link (preventing an unrelated process reusing the same tag from merging into one run).
fn pids_continuous(
    prev_pids: &BTreeSet<u32>,
    prev_parents: &HashMap<u32, u32>,
    next_pids: &BTreeSet<u32>,
    next_parents: &HashMap<u32, u32>,
) -> bool {
    if prev_pids.iter().any(|pid| next_pids.contains(pid)) {
        return true;
    }
    if next_pids.iter().any(|pid| {
        next_parents
            .get(pid)
            .is_some_and(|pp| prev_pids.contains(pp))
    }) {
        return true;
    }
    prev_pids.iter().any(|pid| {
        prev_parents
            .get(pid)
            .is_some_and(|pp| next_pids.contains(pp))
    })
}

/// Counts distinct PID-continuous runs of `tag` across `grouped`.
fn count_pid_continuous_runs(grouped: &[GroupedSample<'_>], tag: &str) -> usize {
    let mut runs = 0_usize;
    let mut prev: Option<(usize, BTreeSet<u32>, HashMap<u32, u32>)> = None;
    for (idx, g) in grouped.iter().enumerate() {
        let pids = tag_member_pids(g, tag);
        if pids.is_empty() {
            continue;
        }
        let parents = parent_map(g.sample);
        let continuous = prev.as_ref().is_some_and(|(p_idx, p_pids, p_parents)| {
            *p_idx + 1 == idx && pids_continuous(p_pids, p_parents, &pids, &parents)
        });
        if !continuous {
            runs += 1;
        }
        prev = Some((idx, pids, parents));
    }
    runs
}

/// Walks backward from the newest sample to anchor `--session self` strictly to the single
/// active, PID-continuous run containing `caller`'s verified lineage at the newest sample.
fn verified_caller_run(
    grouped: &[GroupedSample<'_>],
    tag: &str,
    caller: &CallerContext,
) -> Option<(Vec<usize>, usize)> {
    let last_idx = grouped.len().checked_sub(1)?;
    let last_g = grouped.get(last_idx)?;
    let lineage = caller_lineage_pids(caller);
    let active_in_latest = last_g
        .groups
        .iter()
        .filter(|w| w.session_tag.as_deref() == Some(tag))
        .any(|w| group_contains_caller_lineage(last_g.sample, w, &lineage));
    if !active_in_latest {
        return None;
    }
    let mut scope = vec![last_idx];
    let mut next_pids = tag_member_pids(last_g, tag);
    let mut next_parents = parent_map(last_g.sample);
    for idx in (0..last_idx).rev() {
        let Some(g) = grouped.get(idx) else {
            break;
        };
        let pids = tag_member_pids(g, tag);
        if pids.is_empty() {
            break;
        }
        let parents = parent_map(g.sample);
        if !pids_continuous(&pids, &parents, &next_pids, &next_parents) {
            break;
        }
        scope.push(idx);
        next_pids = pids;
        next_parents = parents;
    }
    scope.reverse();
    let runs = count_pid_continuous_runs(grouped, tag).max(1);
    Some((scope, runs))
}

#[derive(Clone, Copy)]
struct ScopeBounds<'a> {
    indices: &'a [usize],
    runs: usize,
    latest_run_only: bool,
}

fn resolved_with_scope(
    grouped: &[GroupedSample<'_>],
    requested: String,
    tag: &str,
    matched_by: MatchRule,
    bounds: ScopeBounds<'_>,
    explanation: String,
) -> SessionResolution {
    let attribution = bounds
        .indices
        .last()
        .and_then(|i| grouped.get(*i))
        .and_then(|g| {
            g.groups
                .iter()
                .find(|w| w.session_tag.as_deref() == Some(tag))
                .map(|w| attribute_workload(w, &g.sample.processes))
        });
    SessionResolution {
        requested,
        status: ResolutionStatus::Resolved,
        reason: None,
        explanation,
        session_tag: Some(tag.to_owned()),
        kind: attribution.as_ref().map(|a| a.kind),
        source: attribution.as_ref().map(|a| a.source),
        confidence: attribution.as_ref().map(|a| a.confidence),
        matched_by: Some(matched_by),
        lifetime: lifetime_for(
            grouped,
            tag,
            bounds.indices,
            bounds.runs,
            bounds.latest_run_only,
        ),
        candidates: Vec::new(),
        caller: None,
        verified_run: (matched_by == MatchRule::CallerEnvironment)
            .then(|| Box::new(verified_run_seed(grouped, tag, bounds.indices))),
    }
}

fn resolved(
    grouped: &[GroupedSample<'_>],
    requested: String,
    tag: &str,
    matched_by: MatchRule,
    latest_run_only: bool,
    explanation: String,
) -> SessionResolution {
    let (scope, runs) = tag_scope(grouped, tag, latest_run_only);
    resolved_with_scope(
        grouped,
        requested,
        tag,
        matched_by,
        ScopeBounds {
            indices: &scope,
            runs,
            latest_run_only,
        },
        explanation,
    )
}

/// Resolves a `--session` filter against grouped samples without ever broadening it.
#[must_use]
pub fn resolve_session(
    filter: &SessionFilter,
    grouped: &[GroupedSample<'_>],
    caller: &CallerContext,
) -> SessionResolution {
    let requested = filter.requested();
    if grouped.is_empty() {
        return SessionResolution::unresolved(
            requested,
            ResolutionStatus::Unresolved,
            UnresolvedReason::NoSamplesInRange,
            String::from(
                "No samples fall inside the requested range, so no session can be resolved. Widen --from/--to or --window.",
            ),
        );
    }
    match filter {
        SessionFilter::Caller => resolve_caller(grouped, caller, requested),
        SessionFilter::Tag(tag) => resolve_tag(grouped, tag, requested),
    }
}

fn caller_lineage_pids(caller: &CallerContext) -> BTreeSet<u32> {
    let mut pids = BTreeSet::new();
    pids.insert(caller.pid);
    if let Some(ppid) = caller.ppid.filter(|p| *p > 1) {
        pids.insert(ppid);
    }
    pids
}

/// Checks whether a group in `sample` contains the caller PID, its parent PID, or an ancestor
/// reachable through `sample.processes`'s `ppid` links.
fn group_contains_caller_lineage(
    sample: &SystemSnapshot,
    group: &WorkloadGroup,
    lineage: &BTreeSet<u32>,
) -> bool {
    let member_pids: BTreeSet<u32> = group.members.iter().map(|m| m.pid.get()).collect();
    if member_pids.iter().any(|pid| lineage.contains(pid)) {
        return true;
    }
    let by_pid: HashMap<u32, u32> = sample
        .processes
        .iter()
        .map(|p| (p.pid.get(), p.ppid))
        .collect();
    for &start in lineage {
        let mut cur = start;
        let mut visited = BTreeSet::new();
        while visited.insert(cur) {
            let Some(&parent) = by_pid.get(&cur) else {
                break;
            };
            if parent <= 1 {
                break;
            }
            if member_pids.contains(&parent) {
                return true;
            }
            cur = parent;
        }
    }
    false
}

fn resolve_caller(
    grouped: &[GroupedSample<'_>],
    caller: &CallerContext,
    requested: String,
) -> SessionResolution {
    let observation = |observed: bool| CallerObservation {
        pid: caller.pid,
        session_tag: caller.session_tag.clone(),
        source: caller
            .session_tag
            .as_deref()
            .map(AttributionSource::from_tag),
        observed_in_latest_sample: observed,
    };
    if !caller.telemetry_is_local {
        let mut out = SessionResolution::unresolved(
            requested,
            ResolutionStatus::Unresolved,
            UnresolvedReason::CallerNotOnHost,
            String::from(
                "`--session self` names the calling process, which only exists on this machine; demo and remote telemetry cannot contain it. Pass an explicit --session <tag>.",
            ),
        );
        out.caller = Some(observation(false));
        return out;
    }
    let observed_direct = grouped
        .last()
        .is_some_and(|g| g.sample.processes.iter().any(|p| p.pid.get() == caller.pid));
    let Some(tag) = caller.session_tag.as_deref() else {
        let mut out = SessionResolution::unresolved(
            requested,
            ResolutionStatus::Unresolved,
            UnresolvedReason::CallerHasNoSession,
            String::from(
                "The calling process has no BARO_WORKLOAD, TMUX_PANE, ZELLIJ_SESSION_NAME/ZELLIJ_PANE_ID or REX_BLOCK, so it is standalone. Nothing was widened to other workloads.",
            ),
        );
        out.caller = Some(observation(observed_direct));
        return out;
    };
    if !grouped.iter().any(|g| has_tag(&g.groups, tag)) {
        let mut out = SessionResolution::unresolved(
            requested,
            ResolutionStatus::Unresolved,
            UnresolvedReason::CallerSessionNotObserved,
            format!(
                "The calling process carries {tag} via {}, but no sampled workload in range carries it. The daemon may be unable to read that environment, or the session started after the newest sample.",
                AttributionSource::from_tag(tag).label()
            ),
        );
        out.caller = Some(observation(observed_direct));
        return out;
    }
    let Some((scope, runs)) = verified_caller_run(grouped, tag, caller) else {
        let active_at_latest = grouped.last().is_some_and(|g| has_tag(&g.groups, tag));
        let detail = if active_at_latest {
            format!(
                "Workloads carrying {tag} exist, but neither caller PID {} nor its parent lineage was observed in that active run at the newest sample. Refusing a tag-only match to avoid claiming another run; pass --session {tag} explicitly.",
                caller.pid
            )
        } else {
            format!(
                "The last run carrying {tag} ended before the newest sample, so `--session self` cannot claim that historical run. Pass --session {tag} explicitly to inspect past runs."
            )
        };
        let mut out = SessionResolution::unresolved(
            requested,
            ResolutionStatus::Unresolved,
            UnresolvedReason::CallerLifetimeUnverified,
            detail,
        );
        out.caller = Some(observation(observed_direct));
        return out;
    };
    let mut out = resolved_with_scope(
        grouped,
        requested,
        tag,
        MatchRule::CallerEnvironment,
        ScopeBounds {
            indices: &scope,
            runs,
            latest_run_only: true,
        },
        format!(
            "Resolved from the caller's verified process lineage and environment ({}); matching is limited to this active PID-continuous run of {tag} on this host.",
            AttributionSource::from_tag(tag).label()
        ),
    );
    if !observed_direct {
        out.confidence = out.confidence.map(Confidence::lower);
    }
    out.caller = Some(observation(observed_direct));
    out
}

fn resolve_tag(grouped: &[GroupedSample<'_>], tag: &str, requested: String) -> SessionResolution {
    let tags = observed_tags(grouped);
    if tags.contains(tag) {
        return resolved(
            grouped,
            requested,
            tag,
            MatchRule::Exact,
            false,
            format!("Matched session tag {tag} exactly."),
        );
    }
    let suffix: Vec<&String> = tags
        .iter()
        .filter(|candidate| {
            candidate.split_once(':').is_some_and(|(prefix, rest)| {
                matches!(prefix, "baro" | "tmux" | "zellij" | "rex") && rest == tag
            })
        })
        .collect();
    match suffix.as_slice() {
        [only] => resolved(
            grouped,
            requested,
            only,
            MatchRule::Suffix,
            false,
            format!("Matched {only} by its value after the source prefix."),
        ),
        [] => {
            let mut out = SessionResolution::unresolved(
                requested,
                ResolutionStatus::Unresolved,
                UnresolvedReason::NoMatchingSession,
                format!(
                    "No sampled workload in range carries session {tag}. {} other session tag(s) were seen and are listed as candidates; standalone workloads have no tag. Nothing was widened.",
                    tags.len()
                ),
            );
            out.candidates = tags.into_iter().take(MAX_CANDIDATES).collect();
            out
        }
        many => {
            let mut out = SessionResolution::unresolved(
                requested,
                ResolutionStatus::Ambiguous,
                UnresolvedReason::AmbiguousSuffix,
                format!(
                    "{tag} matches {} session tags from different sources. Pass the full prefixed tag.",
                    many.len()
                ),
            );
            out.candidates = many.iter().map(|s| (*s).clone()).collect();
            out
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------------------------

/// Bounded time selection for `baro query`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSelection {
    /// Every retained sample.
    Retained,
    /// Inclusive `[from_ms, to_ms]` in Unix milliseconds.
    Between { from_ms: u64, to_ms: u64 },
    /// The last `secs` seconds ending at the newest retained sample.
    Window { secs: u64 },
}

impl TimeSelection {
    /// Validates `--from`/`--to`/`--window`.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidTimeRange`] for reversed, half-open, mixed or oversized ranges.
    pub fn from_args(
        from_ms: Option<u64>,
        to_ms: Option<u64>,
        window_secs: Option<u64>,
    ) -> Result<Self, AutomationError> {
        let range_err = |msg: &str| AutomationError::new(ErrorCode::InvalidTimeRange, msg);
        match (from_ms, to_ms, window_secs) {
            (None, None, None) => Ok(Self::Retained),
            (Some(from_ms), Some(to_ms), None) if from_ms < to_ms => {
                Ok(Self::Between { from_ms, to_ms })
            }
            (Some(_), Some(_), None) => Err(range_err("--from must be earlier than --to")),
            (None, None, Some(secs)) if (1..=MAX_QUERY_WINDOW_SECS).contains(&secs) => {
                Ok(Self::Window { secs })
            }
            (None, None, Some(_)) => Err(range_err("--window must be between 1 second and 7 days")),
            (Some(_), None, None) | (None, Some(_), None) => {
                Err(range_err("--from and --to must be passed together"))
            }
            _ => Err(range_err("use either --from/--to or --window, not both")),
        }
    }

    fn bounds(self, newest_ms: u64) -> (u64, u64) {
        match self {
            Self::Retained => (0, u64::MAX),
            Self::Between { from_ms, to_ms } => (from_ms, to_ms),
            Self::Window { secs } => (
                newest_ms.saturating_sub(secs.saturating_mul(1_000)),
                newest_ms,
            ),
        }
    }
}

/// Telemetry origin reported in query and event documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Demo,
    LocalDaemon,
    RemoteDaemon,
}

/// Parsed `baro query` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRequest {
    pub time: TimeSelection,
    pub session: Option<SessionFilter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryStatus {
    Ok,
    Empty,
    Unresolved,
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyReason {
    RangePrecedesRetention,
    RangeFollowsLatest,
    NoSamplesInRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestedRange {
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub window_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeReport {
    pub requested: RequestedRange,
    pub retained_first_ms: u64,
    pub retained_last_ms: u64,
    /// First and last samples inside the range; `null` when the range is empty.
    pub first_ms: Option<u64>,
    pub last_ms: Option<u64>,
    pub sample_count: usize,
    /// Samples whose process list was compacted or missing.
    pub partial_samples: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuerySample {
    pub timestamp_ms: u64,
    pub health: HealthState,
    pub cpu_total_pct: f32,
    pub memory_used_pct: f32,
    pub partial: bool,
    /// With a resolved session filter: whether the session was present in this sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_present: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryWorkload {
    pub id: String,
    pub display_name: String,
    pub directory: String,
    pub session_tag: Option<String>,
    pub attribution: SessionAttribution,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
    pub samples_present: usize,
    pub peak_cpu_pct: f32,
    pub mean_cpu_pct: f32,
    pub peak_rss_bytes: u64,
    pub latest_proc_count: usize,
}

/// `baro.query.v1` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryReport {
    pub schema: QuerySchema,
    pub status: QueryStatus,
    pub host: String,
    pub source: SourceKind,
    pub range: RangeReport,
    pub session: Option<SessionResolution>,
    pub empty_reason: Option<EmptyReason>,
    pub samples: Vec<QuerySample>,
    pub workloads: Vec<QueryWorkload>,
}

impl QueryReport {
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self.status {
            QueryStatus::Ok => EXIT_OK,
            QueryStatus::Empty | QueryStatus::Unresolved | QueryStatus::Ambiguous => EXIT_NO_MATCH,
        }
    }
}

/// Validates that samples come from one host in strictly increasing time order.
///
/// # Errors
/// Returns [`ErrorCode::NoRetainedHistory`] or [`ErrorCode::InconsistentHistory`].
pub fn validate_samples(samples: &[SystemSnapshot]) -> Result<(), AutomationError> {
    let first = samples.first().ok_or_else(|| {
        AutomationError::new(
            ErrorCode::NoRetainedHistory,
            "No samples retained by the selected daemon yet. Wait for a tick and retry.",
        )
    })?;
    for (prev, next) in samples.iter().zip(samples.iter().skip(1)) {
        if next.host.id != first.host.id {
            return Err(AutomationError::new(
                ErrorCode::InconsistentHistory,
                "Retained samples come from different hosts",
            ));
        }
        if next.timestamp_ms <= prev.timestamp_ms {
            return Err(AutomationError::new(
                ErrorCode::InconsistentHistory,
                "Retained sample timestamps are duplicated or out of order",
            ));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct WorkloadAgg {
    group: WorkloadGroup,
    attribution: SessionAttribution,
    first_seen_ms: u64,
    last_seen_ms: u64,
    samples_present: usize,
    peak_cpu: f32,
    sum_cpu: f64,
    peak_rss: u64,
}

fn round_tenth(value: f64) -> f32 {
    ((value * 10.0).round() / 10.0) as f32
}

/// Runs a bounded query over validated samples. The default (no `--session`) includes every
/// workload, standalone ones too, without requiring session, terminal or agent metadata.
///
/// # Errors
/// Returns an error when samples are empty or inconsistent.
pub fn run_query(
    samples: &[SystemSnapshot],
    source: SourceKind,
    request: &QueryRequest,
    caller: &CallerContext,
) -> Result<QueryReport, AutomationError> {
    validate_samples(samples)?;
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return Err(AutomationError::new(
            ErrorCode::NoRetainedHistory,
            "No samples retained by the selected daemon yet.",
        ));
    };
    run_query_with_retention(
        first.host.id.as_str(),
        (first.timestamp_ms, last.timestamp_ms),
        samples,
        source,
        request,
        caller,
    )
}

const fn requested_range(time: TimeSelection, lo: u64, hi: u64) -> RequestedRange {
    match time {
        TimeSelection::Retained => RequestedRange {
            from_ms: None,
            to_ms: None,
            window_secs: None,
        },
        TimeSelection::Between { from_ms, to_ms } => RequestedRange {
            from_ms: Some(from_ms),
            to_ms: Some(to_ms),
            window_secs: None,
        },
        TimeSelection::Window { secs } => RequestedRange {
            from_ms: Some(lo),
            to_ms: Some(hi),
            window_secs: Some(secs),
        },
    }
}

/// Runs a bounded query over a pre-bounded slice of samples together with the daemon's
/// authoritative retention range `(retained_first_ms, retained_last_ms)`.
///
/// # Errors
/// Returns an error when non-empty samples violate single-host or strictly increasing timestamps.
pub fn run_query_with_retention(
    host: &str,
    retained: (u64, u64),
    samples: &[SystemSnapshot],
    source: SourceKind,
    request: &QueryRequest,
    caller: &CallerContext,
) -> Result<QueryReport, AutomationError> {
    if !samples.is_empty() {
        validate_samples(samples)?;
        if let Some(first) = samples.first()
            && first.host.id.as_str() != host
        {
            return Err(AutomationError::new(
                ErrorCode::InconsistentHistory,
                "Retained samples come from different hosts",
            ));
        }
    }
    let retained_first_ms = samples
        .first()
        .map_or(retained.0, |s| retained.0.min(s.timestamp_ms));
    let retained_last_ms = samples
        .last()
        .map_or(retained.1, |s| retained.1.max(s.timestamp_ms));
    let (lo, hi) = request.time.bounds(retained_last_ms);
    let in_range: Vec<SystemSnapshot> = samples
        .iter()
        .filter(|s| (lo..=hi).contains(&s.timestamp_ms))
        .cloned()
        .collect();
    let grouped = group_samples(&in_range);
    let range = RangeReport {
        requested: requested_range(request.time, lo, hi),
        retained_first_ms,
        retained_last_ms,
        first_ms: in_range.first().map(|s| s.timestamp_ms),
        last_ms: in_range.last().map(|s| s.timestamp_ms),
        sample_count: in_range.len(),
        partial_samples: in_range.iter().filter(|s| partial_processes(s)).count(),
    };
    let mut report = QueryReport {
        schema: QuerySchema::V1,
        status: QueryStatus::Ok,
        host: host.to_owned(),
        source,
        range,
        session: None,
        empty_reason: None,
        samples: Vec::new(),
        workloads: Vec::new(),
    };
    let session = request
        .session
        .as_ref()
        .map(|filter| resolve_session(filter, &grouped, caller));
    if in_range.is_empty() {
        report.status = QueryStatus::Empty;
        report.empty_reason = Some(if hi < retained_first_ms {
            EmptyReason::RangePrecedesRetention
        } else if lo > retained_last_ms {
            EmptyReason::RangeFollowsLatest
        } else {
            EmptyReason::NoSamplesInRange
        });
        report.session = session;
        return Ok(report);
    }
    if let Some(resolution) = &session
        && !resolution.is_resolved()
    {
        report.status = match resolution.status {
            ResolutionStatus::Ambiguous => QueryStatus::Ambiguous,
            _ => QueryStatus::Unresolved,
        };
        report.session = session;
        return Ok(report);
    }
    let scope = resolved_query_scope(&grouped, session.as_ref());
    report.samples = grouped
        .iter()
        .enumerate()
        .map(|(idx, g)| QuerySample {
            timestamp_ms: g.sample.timestamp_ms,
            health: evaluate(g.sample, Lens::General).health,
            cpu_total_pct: g.sample.cpu.total_pct.value(),
            memory_used_pct: g.sample.memory.used_pct.value(),
            partial: partial_processes(g.sample),
            session_present: scope.as_ref().map(|(_, idxs)| idxs.contains(&idx)),
        })
        .collect();
    report.workloads = aggregate_workloads(&grouped, scope.as_ref());
    report.session = session;
    Ok(report)
}

fn resolved_query_scope(
    grouped: &[GroupedSample<'_>],
    session: Option<&SessionResolution>,
) -> Option<(String, Vec<usize>)> {
    let r = session?;
    let tag = r.session_tag.clone()?;
    let indices = if r.matched_by == Some(MatchRule::CallerEnvironment)
        && let Some(life) = &r.lifetime
    {
        grouped
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                (life.first_seen_ms..=life.last_seen_ms).contains(&g.sample.timestamp_ms)
                    && has_tag(&g.groups, &tag)
            })
            .map(|(i, _)| i)
            .collect()
    } else {
        let latest_only = r.lifetime.as_ref().is_some_and(|l| l.scoped_to_latest_run);
        tag_scope(grouped, &tag, latest_only).0
    };
    Some((tag, indices))
}

fn aggregate_workloads(
    grouped: &[GroupedSample<'_>],
    scope: Option<&(String, Vec<usize>)>,
) -> Vec<QueryWorkload> {
    let mut aggs: BTreeMap<String, WorkloadAgg> = BTreeMap::new();
    for (idx, g) in grouped.iter().enumerate() {
        if let Some((_, idxs)) = scope
            && !idxs.contains(&idx)
        {
            continue;
        }
        let ts = g.sample.timestamp_ms;
        for group in &g.groups {
            if let Some((tag, _)) = scope
                && group.session_tag.as_deref() != Some(tag.as_str())
            {
                continue;
            }
            let cpu = group.cpu_pct.value();
            let attribution = attribute_workload(group, &g.sample.processes);
            let entry = aggs.entry(group.id.clone()).or_insert_with(|| WorkloadAgg {
                group: group.clone(),
                attribution: attribution.clone(),
                first_seen_ms: ts,
                last_seen_ms: ts,
                samples_present: 0,
                peak_cpu: 0.0,
                sum_cpu: 0.0,
                peak_rss: 0,
            });
            entry.group = group.clone();
            entry.attribution = attribution;
            entry.last_seen_ms = ts;
            entry.samples_present += 1;
            entry.peak_cpu = entry.peak_cpu.max(cpu);
            entry.sum_cpu += f64::from(cpu);
            entry.peak_rss = entry.peak_rss.max(group.rss.as_u64());
        }
    }
    let mut out: Vec<QueryWorkload> = aggs
        .into_values()
        .map(|agg| QueryWorkload {
            display_name: agg.group.display_name(),
            id: agg.group.id,
            directory: agg.group.directory,
            session_tag: agg.group.session_tag,
            attribution: agg.attribution,
            first_seen_ms: agg.first_seen_ms,
            last_seen_ms: agg.last_seen_ms,
            samples_present: agg.samples_present,
            peak_cpu_pct: round_tenth(f64::from(agg.peak_cpu)),
            mean_cpu_pct: round_tenth(agg.sum_cpu / agg.samples_present.max(1) as f64),
            peak_rss_bytes: agg.peak_rss,
            latest_proc_count: agg.group.proc_count,
        })
        .collect();
    out.sort_by(|a, b| {
        b.peak_cpu_pct
            .total_cmp(&a.peak_cpu_pct)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

/// Resume position in a `baro.events.v1` stream: the newest delivered event on one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCursor {
    pub host: String,
    pub sample_ms: u64,
    /// 0-based sub-event index within `sample_ms` (`None` for legacy `v1:<sample_ms>:<host>`
    /// cursors, which mean "after all events of `sample_ms`").
    pub event_idx: Option<u32>,
}

impl EventCursor {
    #[must_use]
    pub fn encode(&self) -> String {
        match self.event_idx {
            Some(idx) => format!("v1:{}.{idx}:{}", self.sample_ms, self.host),
            None => format!("v1:{}:{}", self.sample_ms, self.host),
        }
    }

    /// Parses `v1:<sample_ms>.<event_idx>:<host>` or legacy `v1:<sample_ms>:<host>`.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidCursor`] for anything else.
    pub fn parse(raw: &str) -> Result<Self, AutomationError> {
        let invalid = || {
            AutomationError::new(
                ErrorCode::InvalidCursor,
                "--cursor must be a cursor printed by `baro events` (v1:<sample_ms>[.<event_idx>]:<host>)",
            )
        };
        let mut parts = raw.trim().splitn(3, ':');
        if parts.next() != Some("v1") {
            return Err(invalid());
        }
        let ts_part = parts.next().ok_or_else(invalid)?;
        let (sample_ms, event_idx) = if let Some((ms_raw, idx_raw)) = ts_part.split_once('.') {
            let ms = ms_raw.parse::<u64>().map_err(|_| invalid())?;
            let idx = idx_raw.parse::<u32>().map_err(|_| invalid())?;
            (ms, Some(idx))
        } else {
            let ms = ts_part.parse::<u64>().map_err(|_| invalid())?;
            (ms, None)
        };
        let host = parts
            .next()
            .filter(|h| !h.is_empty() && !h.chars().any(char::is_control))
            .ok_or_else(invalid)?;
        Ok(Self {
            host: host.to_owned(),
            sample_ms,
            event_idx,
        })
    }

    /// Rejects a cursor issued for another host so a resume can never silently switch machines.
    ///
    /// # Errors
    /// Returns [`ErrorCode::CursorHostMismatch`].
    pub fn ensure_host(&self, host: &str) -> Result<(), AutomationError> {
        if self.host == host {
            Ok(())
        } else {
            Err(AutomationError::new(
                ErrorCode::CursorHostMismatch,
                format!(
                    "--cursor was issued for host {}, but this stream reads {host}",
                    self.host
                ),
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapCause {
    Disconnect,
    SystemSuspendWake,
    RouteSwitch,
    BackfillExpired,
    CursorExpired,
}

impl From<GapReason> for GapCause {
    fn from(value: GapReason) -> Self {
        match value {
            GapReason::Disconnect => Self::Disconnect,
            GapReason::SystemSuspendWake => Self::SystemSuspendWake,
            GapReason::RouteSwitch => Self::RouteSwitch,
            GapReason::BackfillExpired => Self::BackfillExpired,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Simulated,
    Connecting,
    Connected,
    Reconnecting,
}

/// Compact workload row inside `snapshot` and `workload_change` events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadBrief {
    pub id: String,
    pub display_name: String,
    pub session_tag: Option<String>,
    pub attribution: AttributionKind,
    pub cpu_pct: f32,
    pub rss_bytes: u64,
    pub proc_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloData {
    pub source: SourceKind,
    pub session: Option<SessionResolution>,
    pub replay_cursor: Option<String>,
    pub max_buffer: usize,
    pub heartbeat_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotData {
    pub health: HealthState,
    pub cpu_total_pct: f32,
    pub memory_used_pct: f32,
    pub memory_pressure_pct: f32,
    pub partial: bool,
    pub workload_count: usize,
    pub omitted_workloads: usize,
    pub workloads: Vec<WorkloadBrief>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureScope {
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressureChangeData {
    pub scope: PressureScope,
    pub from: HealthState,
    pub to: HealthState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadChangeData {
    pub appeared: Vec<WorkloadBrief>,
    pub departed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapData {
    pub from_ms: u64,
    pub to_ms: u64,
    pub duration_ms: u64,
    pub cause: GapCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    SlowReader,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedData {
    pub count: u64,
    pub first_seq: u64,
    pub last_seq: u64,
    pub reason: DropReason,
    /// Cursor of the last delivered event; resume from it to replay what was dropped.
    pub replay_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatData {
    pub connection: ConnectionState,
    pub last_sample_ms: Option<u64>,
}

/// Event payload, serialized as `"kind": ..., "data": {...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Event {
    Hello(HelloData),
    Snapshot(SnapshotData),
    PressureChange(PressureChangeData),
    WorkloadChange(WorkloadChangeData),
    Gap(GapData),
    Dropped(DroppedData),
    Heartbeat(HeartbeatData),
}

impl Event {
    pub const KINDS: [(&'static str, &'static str); 7] = [
        (
            "hello",
            "First line: source, resolved session scope, replay cursor and buffer size.",
        ),
        (
            "snapshot",
            "One new sample: host health and scoped workloads.",
        ),
        (
            "pressure_change",
            "Host health changed between consecutive samples.",
        ),
        (
            "workload_change",
            "Scoped workloads appeared or departed between consecutive samples.",
        ),
        (
            "gap",
            "Samples are missing (disconnect, suspend, expired backfill or expired cursor).",
        ),
        (
            "dropped",
            "A slow reader lost events; the oldest were dropped. Resume from replay_cursor.",
        ),
        ("heartbeat", "Idle keepalive or connection state change."),
    ];
}

/// One NDJSON line of `baro.events.v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub schema: EventsSchema,
    pub seq: u64,
    /// Resume position after this event; `null` until a sample has been delivered.
    pub cursor: Option<String>,
    pub timestamp_ms: u64,
    pub host: String,
    #[serde(flatten)]
    pub event: Event,
}

fn brief(group: &WorkloadGroup, processes: &[ProcessSample]) -> WorkloadBrief {
    WorkloadBrief {
        id: group.id.clone(),
        display_name: group.display_name(),
        session_tag: group.session_tag.clone(),
        attribution: attribute_workload(group, processes).kind,
        cpu_pct: group.cpu_pct.value(),
        rss_bytes: group.rss.as_u64(),
        proc_count: group.proc_count,
    }
}

/// Workload scope enforced by [`EventStream`] across replay and live ingestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionScope {
    /// Include every workload, standalone ones too.
    All,
    /// Include workloads carrying `tag`.
    Tag(String),
    /// Include only one verified active run (used for `--session self`). Once the run ends or
    /// PID-lineage continuity breaks across consecutive samples, the scope closes permanently so
    /// another run reusing the same tag never leaks in.
    ActiveRun {
        tag: String,
        first_seen_ms: u64,
        last_verified_ms: u64,
        verified_pids: BTreeSet<u32>,
        active_pids: BTreeSet<u32>,
        active_ppids: HashMap<u32, u32>,
        seeded: bool,
        ended: bool,
    },
}

impl SessionScope {
    fn invalidate_on_gap(&mut self, to_ms: u64) {
        if let Self::ActiveRun {
            first_seen_ms,
            ended,
            ..
        } = self
            && to_ms > *first_seen_ms
        {
            *ended = true;
        }
    }

    /// Derives the stream scope from a resolved [`SessionResolution`].
    #[must_use]
    pub fn from_resolution(
        resolution: Option<&SessionResolution>,
        _caller: &CallerContext,
    ) -> Self {
        let Some(res) = resolution else {
            return Self::All;
        };
        let Some(tag) = res.session_tag.clone() else {
            return Self::All;
        };
        if res.matched_by == Some(MatchRule::CallerEnvironment)
            && let Some(life) = &res.lifetime
        {
            let (verified_pids, active_pids, active_parents) = match res.verified_run.as_deref() {
                Some(seed) if !seed.verified_pids.is_empty() => (
                    seed.verified_pids.clone(),
                    seed.latest_pids.clone(),
                    seed.latest_parents.clone(),
                ),
                _ => {
                    let fallback: BTreeSet<u32> = life.pids.iter().copied().collect();
                    (fallback.clone(), fallback, HashMap::new())
                }
            };
            return Self::ActiveRun {
                tag,
                first_seen_ms: life.first_seen_ms,
                last_verified_ms: life.last_seen_ms,
                verified_pids,
                active_pids,
                active_ppids: active_parents,
                seeded: false,
                ended: false,
            };
        }
        Self::Tag(tag)
    }

    fn filter_groups<'a>(
        &mut self,
        sample: &SystemSnapshot,
        groups: &'a [WorkloadGroup],
    ) -> Vec<&'a WorkloadGroup> {
        match self {
            Self::All => groups.iter().collect(),
            Self::Tag(tag) => groups
                .iter()
                .filter(|g| g.session_tag.as_deref() == Some(tag.as_str()))
                .collect(),
            Self::ActiveRun {
                tag,
                first_seen_ms,
                last_verified_ms,
                verified_pids,
                active_pids,
                active_ppids,
                seeded,
                ended,
            } => {
                if sample.timestamp_ms < *first_seen_ms || *ended {
                    return Vec::new();
                }
                let matching: Vec<&WorkloadGroup> = groups
                    .iter()
                    .filter(|g| g.session_tag.as_deref() == Some(tag.as_str()))
                    .collect();
                if matching.is_empty() {
                    *ended = true;
                    return Vec::new();
                }
                let current_pids: BTreeSet<u32> = matching
                    .iter()
                    .flat_map(|g| g.members.iter().map(|m| m.pid.get()))
                    .collect();
                let current_parents = parent_map(sample);
                // Inside the already-verified interval [first_seen_ms..=last_verified_ms], seed
                // from the uncapped verified PID set (never the 64-PID display summary); after
                // `last_verified_ms` or on subsequent ticks, enforce step-to-step PID/ppid
                // continuity seeded from the newest verified sample's live processes.
                let continuous = if !*seeded && sample.timestamp_ms <= *last_verified_ms {
                    *seeded = true;
                    current_pids.iter().any(|pid| verified_pids.contains(pid))
                } else {
                    *seeded = true;
                    pids_continuous(active_pids, active_ppids, &current_pids, &current_parents)
                };
                if !continuous {
                    *ended = true;
                    return Vec::new();
                }
                *active_pids = current_pids;
                *active_ppids = current_parents;
                matching
            }
        }
    }
}

/// Initial state returned by [`EventStream::begin_replay`] for incremental streaming.
#[derive(Debug)]
pub struct ReplayPlan {
    /// Immediate events to deliver before streaming `samples[next_index..]` (an optional
    /// `cursor_expired` gap and/or remaining sub-events of the exact cursor sample).
    pub initial_events: Vec<EventEnvelope>,
    /// Index in `samples` of the first sample to ingest incrementally.
    pub next_index: usize,
}

/// Stateful translator from samples and gaps into sequenced, scoped events.
#[derive(Debug)]
pub struct EventStream {
    host: String,
    next_seq: u64,
    last_sample_ms: Option<u64>,
    last_event_idx: Option<u32>,
    last_health: Option<HealthState>,
    last_ids: Option<BTreeSet<String>>,
    scope: SessionScope,
}

impl EventStream {
    /// Starts a stream on `host`, optionally scoped to a resolved session tag.
    #[must_use]
    pub fn new(host: impl Into<String>, session_tag: Option<String>) -> Self {
        let scope = session_tag.map_or(SessionScope::All, SessionScope::Tag);
        Self::with_scope(host, scope)
    }

    /// Starts a stream on `host` enforcing `scope` across replay and live ticks.
    #[must_use]
    pub fn with_scope(host: impl Into<String>, scope: SessionScope) -> Self {
        Self {
            host: host.into(),
            next_seq: 1,
            last_sample_ms: None,
            last_event_idx: None,
            last_health: None,
            last_ids: None,
            scope,
        }
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    #[must_use]
    pub const fn last_sample_ms(&self) -> Option<u64> {
        self.last_sample_ms
    }

    #[must_use]
    pub fn cursor(&self) -> Option<String> {
        self.last_sample_ms.map(|sample_ms| {
            EventCursor {
                host: self.host.clone(),
                sample_ms,
                event_idx: self.last_event_idx,
            }
            .encode()
        })
    }

    fn envelope(&mut self, timestamp_ms: u64, event: Event) -> EventEnvelope {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        EventEnvelope {
            schema: EventsSchema::V1,
            seq,
            cursor: self.cursor(),
            timestamp_ms,
            host: self.host.clone(),
            event,
        }
    }

    pub fn hello(&mut self, data: HelloData, now_ms: u64) -> EventEnvelope {
        self.envelope(now_ms, Event::Hello(data))
    }

    pub fn heartbeat(&mut self, connection: ConnectionState, now_ms: u64) -> EventEnvelope {
        let last_sample_ms = self.last_sample_ms;
        self.envelope(
            now_ms,
            Event::Heartbeat(HeartbeatData {
                connection,
                last_sample_ms,
            }),
        )
    }

    pub fn gap(&mut self, from_ms: u64, to_ms: u64, cause: GapCause) -> EventEnvelope {
        self.scope.invalidate_on_gap(to_ms);
        self.envelope(
            to_ms,
            Event::Gap(GapData {
                from_ms,
                to_ms,
                duration_ms: to_ms.saturating_sub(from_ms),
                cause,
            }),
        )
    }

    fn verify_host(&self, sample: &SystemSnapshot) -> Result<(), AutomationError> {
        if sample.host.id.as_str() == self.host {
            Ok(())
        } else {
            Err(AutomationError::new(
                ErrorCode::HostMismatch,
                format!(
                    "Stream opened for host {}, but received sample from {}. Refusing to mix machines.",
                    self.host,
                    sample.host.id.as_str()
                ),
            ))
        }
    }

    /// Evaluates one sample, advancing baseline state (`last_health`, `last_ids`, `scope`) and
    /// returning the raw per-sample events in deterministic sub-index order `(0, 1, 2)`.
    fn build_sample_events(&mut self, sample: &SystemSnapshot) -> Vec<(u32, Event)> {
        let groups = group_workloads(&sample.processes);
        let scoped = self.scope.filter_groups(sample, &groups);
        let health = evaluate(sample, Lens::General).health;
        let mut raw = Vec::with_capacity(3);
        let snapshot = SnapshotData {
            health,
            cpu_total_pct: sample.cpu.total_pct.value(),
            memory_used_pct: sample.memory.used_pct.value(),
            memory_pressure_pct: sample.memory.pressure_pct.value(),
            partial: partial_processes(sample),
            workload_count: scoped.len(),
            omitted_workloads: scoped.len().saturating_sub(MAX_EVENT_WORKLOADS),
            workloads: scoped
                .iter()
                .take(MAX_EVENT_WORKLOADS)
                .map(|g| brief(g, &sample.processes))
                .collect(),
        };
        raw.push((0, Event::Snapshot(snapshot)));
        let mut next_idx = 1_u32;
        if let Some(prev) = self.last_health
            && prev != health
        {
            raw.push((
                next_idx,
                Event::PressureChange(PressureChangeData {
                    scope: PressureScope::Host,
                    from: prev,
                    to: health,
                }),
            ));
            next_idx += 1;
        }
        self.last_health = Some(health);
        let ids: BTreeSet<String> = scoped.iter().map(|g| g.id.clone()).collect();
        if let Some(prev) = self.last_ids.take() {
            let appeared: Vec<WorkloadBrief> = scoped
                .iter()
                .filter(|g| !prev.contains(&g.id))
                .map(|g| brief(g, &sample.processes))
                .collect();
            let departed: Vec<String> = prev.difference(&ids).cloned().collect();
            if !appeared.is_empty() || !departed.is_empty() {
                raw.push((
                    next_idx,
                    Event::WorkloadChange(WorkloadChangeData { appeared, departed }),
                ));
            }
        }
        self.last_ids = Some(ids);
        raw
    }

    /// Seeds transition baselines (`last_health`, `last_ids`, `scope`) from `sample` without
    /// emitting events or advancing `next_seq`.
    fn absorb_baseline(&mut self, sample: &SystemSnapshot) {
        let _ = self.build_sample_events(sample);
    }

    /// Converts one sample into sequenced events, validating host identity on every sample.
    /// Samples at or before the last delivered one are skipped so reconnect backfill never
    /// repeats events.
    ///
    /// # Errors
    /// Returns [`ErrorCode::HostMismatch`] if `sample.host.id` differs from the stream's host.
    pub fn ingest(
        &mut self,
        sample: &SystemSnapshot,
    ) -> Result<Vec<EventEnvelope>, AutomationError> {
        self.verify_host(sample)?;
        if self
            .last_sample_ms
            .is_some_and(|last| sample.timestamp_ms <= last)
        {
            return Ok(Vec::new());
        }
        let ts = sample.timestamp_ms;
        let raw = self.build_sample_events(sample);
        self.last_sample_ms = Some(ts);
        let mut out = Vec::with_capacity(raw.len());
        for (idx, event) in raw {
            self.last_event_idx = Some(idx);
            out.push(self.envelope(ts, event));
        }
        Ok(out)
    }

    /// Restores pre-cursor transition baselines and returns an incremental [`ReplayPlan`]
    /// without materializing the remaining replayed samples.
    ///
    /// # Errors
    /// Returns [`ErrorCode::HostMismatch`] if any sample belongs to a different host.
    pub fn begin_replay(
        &mut self,
        samples: &[SystemSnapshot],
        cursor: Option<&EventCursor>,
        interval_ms: u64,
    ) -> Result<ReplayPlan, AutomationError> {
        self.begin_replay_with_eviction(samples, cursor, interval_ms, None)
    }

    /// Like [`Self::begin_replay`], additionally using the daemon's atomic `last_evicted_ts_ms`
    /// watermark so cursor eviction is always detected even when ring retention advances by a
    /// single sample.
    ///
    /// # Errors
    /// Returns [`ErrorCode::HostMismatch`] if any sample belongs to a different host.
    pub fn begin_replay_with_eviction(
        &mut self,
        samples: &[SystemSnapshot],
        cursor: Option<&EventCursor>,
        interval_ms: u64,
        last_evicted_ts_ms: Option<u64>,
    ) -> Result<ReplayPlan, AutomationError> {
        for sample in samples {
            self.verify_host(sample)?;
        }
        let Some(cursor) = cursor else {
            return Ok(ReplayPlan {
                initial_events: Vec::new(),
                next_index: samples.len().saturating_sub(1),
            });
        };
        let mut initial_events = Vec::new();
        if let Some(first) = samples.first() {
            let tolerance = interval_ms.saturating_add(interval_ms / 2).max(1);
            let evicted_past_cursor = last_evicted_ts_ms.is_some_and(|ev| ev >= cursor.sample_ms);
            if first.timestamp_ms > cursor.sample_ms
                && (evicted_past_cursor || first.timestamp_ms - cursor.sample_ms > tolerance)
            {
                self.last_sample_ms = Some(cursor.sample_ms);
                self.last_event_idx = cursor.event_idx;
                initial_events.push(self.gap(
                    cursor.sample_ms,
                    first.timestamp_ms,
                    GapCause::CursorExpired,
                ));
                return Ok(ReplayPlan {
                    initial_events,
                    next_index: 0,
                });
            }
        }
        let pos = samples.partition_point(|s| s.timestamp_ms <= cursor.sample_ms);
        if pos > 0
            && let Some(anchor) = samples.get(pos - 1)
        {
            if anchor.timestamp_ms == cursor.sample_ms
                && let Some(resume_idx) = cursor.event_idx
            {
                if pos >= 2
                    && let Some(prev) = samples.get(pos - 2)
                {
                    self.absorb_baseline(prev);
                    let raw = self.build_sample_events(anchor);
                    self.last_sample_ms = Some(anchor.timestamp_ms);
                    let mut highest_idx = resume_idx;
                    for (idx, event) in raw {
                        if idx > resume_idx {
                            self.last_event_idx = Some(idx);
                            highest_idx = idx;
                            initial_events.push(self.envelope(anchor.timestamp_ms, event));
                        }
                    }
                    self.last_event_idx = Some(highest_idx);
                } else if let Some(evicted) =
                    last_evicted_ts_ms.filter(|ev| *ev < anchor.timestamp_ms)
                {
                    // The cursor's own sample survived, but its predecessor was evicted so
                    // baseline transitions on `anchor` cannot be reconstructed honestly.
                    // Clear `last_event_idx` (`v1:<ts>:<host>`) so the gap cursor advances past
                    // `anchor` and a consumer resuming on it moves cleanly to `samples[1..]`.
                    self.last_sample_ms = Some(anchor.timestamp_ms);
                    self.last_event_idx = None;
                    initial_events.push(self.gap(
                        evicted,
                        anchor.timestamp_ms,
                        GapCause::CursorExpired,
                    ));
                    self.absorb_baseline(anchor);
                } else {
                    let raw = self.build_sample_events(anchor);
                    self.last_sample_ms = Some(anchor.timestamp_ms);
                    let mut highest_idx = resume_idx;
                    for (idx, event) in raw {
                        if idx > resume_idx {
                            self.last_event_idx = Some(idx);
                            highest_idx = idx;
                            initial_events.push(self.envelope(anchor.timestamp_ms, event));
                        }
                    }
                    self.last_event_idx = Some(highest_idx);
                }
            } else {
                self.absorb_baseline(anchor);
                self.last_sample_ms = Some(cursor.sample_ms);
                self.last_event_idx = cursor.event_idx;
            }
        } else {
            self.last_sample_ms = Some(cursor.sample_ms);
            self.last_event_idx = cursor.event_idx;
        }
        Ok(ReplayPlan {
            initial_events,
            next_index: pos,
        })
    }

    /// Replays retained samples after `cursor` (or only the newest sample without a cursor),
    /// restoring pre-cursor transition baselines so pressure and workload transitions are never
    /// dropped on resume.
    ///
    /// # Errors
    /// Returns [`ErrorCode::HostMismatch`] if any sample belongs to a different host.
    pub fn replay(
        &mut self,
        samples: &[SystemSnapshot],
        cursor: Option<&EventCursor>,
        interval_ms: u64,
    ) -> Result<Vec<EventEnvelope>, AutomationError> {
        let plan = self.begin_replay(samples, cursor, interval_ms)?;
        let mut out = plan.initial_events;
        if let Some(tail) = samples.get(plan.next_index..) {
            for sample in tail {
                out.extend(self.ingest(sample)?);
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone)]
struct DropRun {
    count: u64,
    first_seq: u64,
    last_seq: u64,
}

/// Bounded slow-reader queue: when full, the oldest event is dropped and the reader later sees a
/// single `dropped` notice (carrying the last dropped seq) before the next surviving event.
#[derive(Debug)]
pub struct EventQueue {
    capacity: NonZeroUsize,
    buf: VecDeque<EventEnvelope>,
    pending_drop: Option<DropRun>,
    last_popped_cursor: Option<String>,
    total_dropped: u64,
}

impl EventQueue {
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self::with_initial_cursor(capacity, None)
    }

    /// Creates a bounded queue seeded with an initial resume cursor (from `--cursor`) so even
    /// drops during replay carry an actionable `replay_cursor`.
    #[must_use]
    pub fn with_initial_cursor(capacity: NonZeroUsize, initial_cursor: Option<String>) -> Self {
        Self {
            capacity,
            buf: VecDeque::with_capacity(capacity.get().min(1_024)),
            pending_drop: None,
            last_popped_cursor: initial_cursor,
            total_dropped: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[must_use]
    pub fn is_full(&self) -> bool {
        self.buf.len() >= self.capacity.get()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.pending_drop.is_none()
    }

    #[must_use]
    pub const fn total_dropped(&self) -> u64 {
        self.total_dropped
    }

    pub fn push(&mut self, event: EventEnvelope) {
        if self.buf.len() >= self.capacity.get()
            && let Some(oldest) = self.buf.pop_front()
        {
            self.total_dropped = self.total_dropped.saturating_add(1);
            let run = self.pending_drop.get_or_insert(DropRun {
                count: 0,
                first_seq: oldest.seq,
                last_seq: oldest.seq,
            });
            run.count = run.count.saturating_add(1);
            run.last_seq = oldest.seq;
        }
        self.buf.push_back(event);
    }

    /// Next event for the reader, emitting a pending `dropped` notice first.
    pub fn pop(&mut self) -> Option<EventEnvelope> {
        if let Some(run) = self.pending_drop.take() {
            let host = self
                .buf
                .front()
                .map_or_else(String::new, |e| e.host.clone());
            let timestamp_ms = self.buf.front().map_or(0, |e| e.timestamp_ms);
            return Some(EventEnvelope {
                schema: EventsSchema::V1,
                // The last dropped seq is unique and sorts before the next surviving event.
                seq: run.last_seq,
                cursor: self.last_popped_cursor.clone(),
                timestamp_ms,
                host,
                event: Event::Dropped(DroppedData {
                    count: run.count,
                    first_seq: run.first_seq,
                    last_seq: run.last_seq,
                    reason: DropReason::SlowReader,
                    replay_cursor: self.last_popped_cursor.clone(),
                }),
            });
        }
        let event = self.buf.pop_front()?;
        if event.cursor.is_some() {
            self.last_popped_cursor.clone_from(&event.cursor);
        }
        Some(event)
    }
}

// ---------------------------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct SchemaInfo {
    pub name: &'static str,
    pub produced_by: &'static str,
    pub stability: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitInfo {
    pub field: &'static str,
    pub unit: &'static str,
    pub meaning: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct NamedRule {
    pub name: &'static str,
    pub rule: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct CodeInfo {
    pub code: &'static str,
    pub exit_code: u8,
    pub meaning: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExitCodeInfo {
    pub exit_code: u8,
    pub meaning: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Limits {
    pub max_window_secs: u64,
    pub default_event_buffer: usize,
    pub max_event_buffer: usize,
    pub max_event_workloads: usize,
    pub heartbeat_ms: u64,
}

/// `baro.capabilities.v1` document.
#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub schema: CapabilitiesSchema,
    pub baro_version: &'static str,
    pub schemas: Vec<SchemaInfo>,
    pub units: Vec<UnitInfo>,
    pub freshness: Vec<NamedRule>,
    pub host_scope: Vec<NamedRule>,
    pub permissions: Vec<NamedRule>,
    pub null_and_partial: Vec<NamedRule>,
    pub attribution: Vec<NamedRule>,
    pub session_filters: Vec<NamedRule>,
    pub event_kinds: Vec<NamedRule>,
    pub error_codes: Vec<CodeInfo>,
    pub exit_codes: Vec<ExitCodeInfo>,
    pub limits: Limits,
}

/// Builds the capability document for this build.
#[must_use]
pub fn capabilities() -> Capabilities {
    Capabilities {
        schema: CapabilitiesSchema::V1,
        baro_version: env!("CARGO_PKG_VERSION"),
        schemas: schema_list(),
        units: unit_list(),
        freshness: vec![
            NamedRule { name: "sample_clock", rule: "timestamp_ms is the collecting host's Unix time in milliseconds when the sample was taken." },
            NamedRule { name: "window_anchor", rule: "--window ends at the newest retained sample, not the caller's clock, so remote clock skew cannot empty a query." },
            NamedRule { name: "retention", rule: "Queries only see samples the daemon still retains; range.retained_first_ms and retained_last_ms bound every answer." },
            NamedRule { name: "live_events", rule: "events deliver each new sample once; reconnect backfill is deduplicated by sample time and missing spans become gap events." },
            NamedRule { name: "event_clock", rule: "snapshot, pressure_change, workload_change and gap events carry sample time; hello and heartbeat carry the reader's clock." },
        ],
        host_scope: vec![
            NamedRule { name: "default", rule: "Without --host, commands read the local barod daemon; they never fall back to another source when it is unreachable." },
            NamedRule { name: "single_host", rule: "Each invocation reads exactly one host: a saved label from hosts.json or a unix://, tcp://, ssh:// or pair:// URI." },
            NamedRule { name: "inactive_hosts", rule: "Saved hosts marked inactive (imported from a backup) are refused with host_inactive and are never contacted." },
            NamedRule { name: "demo", rule: "--demo reads deterministic simulated telemetry (--demo-scenario ml|agents|gaming) and never contacts a daemon." },
        ],
        permissions: vec![
            NamedRule { name: "read_only", rule: "capabilities, query and events only issue telemetry and history reads; they never change daemon settings, workloads or grants." },
            NamedRule { name: "remote_grants", rule: "Remote and paired hosts need only the default read-only monitoring grant; remote-config scope is never requested." },
            NamedRule { name: "local_identity", rule: "--session self reads the caller's own environment locally; it is never sent to a remote host." },
        ],
        null_and_partial: vec![
            NamedRule { name: "null", rule: "null means not measured or not applicable; 0 is a measured zero." },
            NamedRule { name: "partial", rule: "partial=true marks samples whose process list was compacted with age or missing; workload totals for them are lower bounds." },
            NamedRule { name: "empty", rule: "A range without samples returns status=empty with empty_reason and exit code 3, never samples from outside the range." },
        ],
        attribution: AttributionKind::ALL
            .iter()
            .map(|kind| NamedRule { name: kind.as_str(), rule: kind.meaning() })
            .chain(std::iter::once(NamedRule {
                name: "no_intent",
                rule: "Attribution records which variable a process tree carried and how confident that is; it never implies intent, ownership or authorization.",
            }))
            .collect(),
        session_filters: vec![
            NamedRule { name: "default", rule: "Without --session every workload is included, standalone ones too; no session, terminal, agent or task metadata is required." },
            NamedRule { name: "tag", rule: "--session <tag> matches a session tag exactly, or a single tag by its value after the baro:/tmux:/zellij:/rex: prefix." },
            NamedRule { name: "self", rule: "--session self resolves the caller's verified process lineage and environment on the local host and stays bound to that active run." },
            NamedRule { name: "never_broaden", rule: "An unresolved or ambiguous filter returns status=unresolved|ambiguous with a reason and exit code 3; it never widens to all workloads." },
        ],
        event_kinds: Event::KINDS
            .iter()
            .map(|(name, rule)| NamedRule { name, rule })
            .collect(),
        error_codes: ErrorCode::ALL
            .iter()
            .map(|code| CodeInfo { code: code.as_str(), exit_code: code.exit_code(), meaning: code.meaning() })
            .chain(UnresolvedReason::ALL.iter().map(|reason| CodeInfo {
                code: reason.as_str(),
                exit_code: EXIT_NO_MATCH,
                meaning: "Session filter outcome reported in session.reason (not an error document).",
            }))
            .collect(),
        exit_codes: vec![
            ExitCodeInfo { exit_code: EXIT_OK, meaning: "Success." },
            ExitCodeInfo { exit_code: EXIT_RUNTIME, meaning: "Runtime failure: daemon unreachable, inconsistent history or output error." },
            ExitCodeInfo { exit_code: EXIT_USAGE, meaning: "Invalid arguments, time range, cursor or unknown host." },
            ExitCodeInfo { exit_code: EXIT_NO_MATCH, meaning: "Explicit empty outcome: no samples in range, no retained history, or an unresolved/ambiguous session filter." },
            ExitCodeInfo { exit_code: EXIT_UNAVAILABLE, meaning: "Host refused by policy: inactive saved host or permission denied." },
        ],
        limits: Limits {
            max_window_secs: MAX_QUERY_WINDOW_SECS,
            default_event_buffer: DEFAULT_EVENT_BUFFER,
            max_event_buffer: MAX_EVENT_BUFFER,
            max_event_workloads: MAX_EVENT_WORKLOADS,
            heartbeat_ms: DEFAULT_HEARTBEAT_MS,
        },
    }
}

fn schema_list() -> Vec<SchemaInfo> {
    vec![
        SchemaInfo {
            name: CAPABILITIES_SCHEMA,
            produced_by: "baro capabilities --json",
            stability: "versioned; fields are only added within v1",
        },
        SchemaInfo {
            name: QUERY_SCHEMA,
            produced_by: "baro query --json",
            stability: "versioned; fields are only added within v1",
        },
        SchemaInfo {
            name: EVENTS_SCHEMA,
            produced_by: "baro events (NDJSON)",
            stability: "versioned; fields and event kinds are only added within v1",
        },
        SchemaInfo {
            name: ERROR_SCHEMA,
            produced_by: "baro capabilities|query|events on error",
            stability: "versioned; codes are only added within v1",
        },
        SchemaInfo {
            name: "snapshot (unversioned)",
            produced_by: "baro --once --json",
            stability: "unchanged by this contract; existing fields keep their names and units",
        },
        SchemaInfo {
            name: "history (unversioned)",
            produced_by: "baro history --json",
            stability: "unchanged by this contract; existing fields keep their names and units",
        },
    ]
}

fn unit_list() -> Vec<UnitInfo> {
    vec![
        UnitInfo {
            field: "timestamp_ms, from_ms, to_ms, retained_first_ms, retained_last_ms, first_ms, last_ms, first_seen_ms, last_seen_ms, last_sample_ms",
            unit: "unix_ms",
            meaning: "Unix epoch timestamp in milliseconds on the collecting host (reader clock for hello and heartbeat).",
        },
        UnitInfo {
            field: "duration_ms, heartbeat_ms, timeout_ms",
            unit: "milliseconds",
            meaning: "Elapsed duration or interval in milliseconds (not a Unix epoch timestamp).",
        },
        UnitInfo {
            field: "window_secs, max_window_secs",
            unit: "seconds",
            meaning: "Duration in seconds.",
        },
        UnitInfo {
            field: "cpu_total_pct",
            unit: "percent_of_all_cores",
            meaning: "0-100 across every logical core.",
        },
        UnitInfo {
            field: "cpu_pct, peak_cpu_pct, mean_cpu_pct",
            unit: "percent_of_one_core",
            meaning: "100 = one logical core; sums across processes and can exceed 100.",
        },
        UnitInfo {
            field: "memory_used_pct",
            unit: "percent_of_physical_memory",
            meaning: "0-100 share of physical RAM currently in use.",
        },
        UnitInfo {
            field: "memory_pressure_pct",
            unit: "pressure_score_0_100",
            meaning: "0-100 collector-derived memory pressure score (not physical RAM occupancy).",
        },
        UnitInfo {
            field: "rss_bytes, peak_rss_bytes",
            unit: "bytes",
            meaning: "Resident set size in bytes.",
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_cover_every_error_code() {
        for code in ErrorCode::ALL {
            assert!(matches!(
                code.exit_code(),
                EXIT_RUNTIME | EXIT_USAGE | EXIT_NO_MATCH | EXIT_UNAVAILABLE
            ));
        }
    }

    #[test]
    fn cursor_roundtrips_hosts_with_colons() {
        let legacy = EventCursor {
            host: String::from("lab:west"),
            sample_ms: 42,
            event_idx: None,
        };
        assert_eq!(EventCursor::parse(&legacy.encode()), Ok(legacy));
        let indexed = EventCursor {
            host: String::from("lab:west"),
            sample_ms: 42,
            event_idx: Some(1),
        };
        assert_eq!(indexed.encode(), "v1:42.1:lab:west");
        assert_eq!(EventCursor::parse(&indexed.encode()), Ok(indexed));
        assert!(EventCursor::parse("v2:1:x").is_err());
        assert!(EventCursor::parse("v1:abc:x").is_err());
        assert!(EventCursor::parse("v1:1.:x").is_err());
        assert!(EventCursor::parse("v1:1.abc:x").is_err());
        assert!(EventCursor::parse("v1:1:").is_err());
    }
}
