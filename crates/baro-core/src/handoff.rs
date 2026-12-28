//! Strict `baro://` URL-scheme handoff parsing, versioned `--debug-state` JSON introspection,
//! and clean shutdown guard contracts shared across CLI, TUI, and desktop GUI.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::history::HistoryStore;
use crate::hosts::PeerStatus;
use crate::pairing::{GapReason, StaleGapMarker, sanitize_untrusted_display_text};
use crate::profiles::LensBook;
use crate::report::IncidentReport;
use crate::types::Lens;
use crate::workloads::{StabilizedWorkload, WorkloadGroup};

/// Canonical schema identifier for `--debug-state` JSON snapshots.
pub const DEBUG_STATE_SCHEMA_ID: &str = "baro.debug_state.v1";
/// Supported `--debug-state` schema version.
pub const DEBUG_STATE_SCHEMA_VERSION: u32 = 1;
/// Registered URL scheme for Baro investigation handoff links.
pub const HANDOFF_URI_SCHEME: &str = "baro";
/// Hard byte ceiling for incoming `baro://` handoff URIs.
pub const MAX_HANDOFF_URI_BYTES: usize = 1024;
/// Maximum validated host alias length in a `baro://` URI.
pub const MAX_HOST_ALIAS_LEN: usize = 64;
/// Maximum validated lens name length in a `baro://` URI.
pub const MAX_LENS_NAME_LEN: usize = 64;
/// Maximum validated workload marker length in a `baro://` URI.
pub const MAX_WORKLOAD_MARKER_LEN: usize = 128;
/// Maximum allowed relative lookback window in seconds (24 hours).
pub const MAX_WINDOW_SECS: u64 = 86_400;
/// Maximum query parameters permitted in one `baro://` URI.
pub const MAX_QUERY_PARAMS: usize = 16;
/// Maximum stale-gap markers serialized into one `DebugStateSnapshot`.
pub const MAX_DEBUG_GAP_MARKERS: usize = 16;

static DEBUG_STATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Error parsing or validating a `baro://` handoff URI or `DebugStateSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffError {
    EmptyUri,
    UriTooLong { bytes: usize, max_bytes: usize },
    InvalidCharacters(&'static str),
    InvalidScheme,
    FragmentForbidden,
    UserinfoForbidden,
    PortForbidden,
    InvalidAuthority(String),
    PathTraversal,
    MissingHostAlias,
    UnexpectedPath,
    InvalidHostAlias(String),
    InvalidPercentEncoding,
    MalformedQuery(&'static str),
    TooManyParameters { count: usize, max: usize },
    DuplicateParameter(String),
    UnknownParameter(String),
    InvalidTimestamp { key: &'static str },
    InvalidRange { from_ms: u64, to_ms: u64 },
    ConflictingWindow,
    InvalidWindow { value: u64 },
    InvalidLens(String),
    InvalidWorkload(String),
    InvalidDebugState(String),
    Codec(String),
    Io(String),
}

impl fmt::Display for HandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyUri => f.write_str("handoff URI cannot be empty"),
            Self::UriTooLong { bytes, max_bytes } => {
                write!(
                    f,
                    "handoff URI length ({bytes} bytes) exceeds maximum ({max_bytes} bytes)"
                )
            }
            Self::InvalidCharacters(detail) => {
                write!(f, "handoff URI contains forbidden characters: {detail}")
            }
            Self::InvalidScheme => f.write_str("handoff URI must start with `baro://`"),
            Self::FragmentForbidden => f.write_str("handoff URI fragments (`#...`) are forbidden"),
            Self::UserinfoForbidden => f.write_str("handoff URI userinfo (`user@`) is forbidden"),
            Self::PortForbidden => f.write_str("handoff URI ports and raw endpoints are forbidden"),
            Self::InvalidAuthority(auth) => {
                write!(
                    f,
                    "unsupported handoff route `{auth}` (expected `baro://host/<alias>` or `baro://open?...`)"
                )
            }
            Self::PathTraversal => {
                f.write_str("handoff URI contains forbidden path traversal or extra slashes")
            }
            Self::MissingHostAlias => {
                f.write_str("`baro://host/<alias>` requires a host alias path segment")
            }
            Self::UnexpectedPath => f.write_str("`baro://open` does not accept path segments"),
            Self::InvalidHostAlias(detail) => write!(f, "invalid handoff host alias: {detail}"),
            Self::InvalidPercentEncoding => {
                f.write_str("handoff URI contains invalid or unsafe percent-encoding")
            }
            Self::MalformedQuery(detail) => write!(f, "malformed handoff query: {detail}"),
            Self::TooManyParameters { count, max } => {
                write!(
                    f,
                    "handoff URI has {count} query parameters (maximum {max})"
                )
            }
            Self::DuplicateParameter(key) => {
                write!(f, "duplicate handoff query parameter `{key}`")
            }
            Self::UnknownParameter(key) => {
                write!(
                    f,
                    "unsupported handoff query parameter `{key}` (allowed: host, from, to, window, lens, workload)"
                )
            }
            Self::InvalidTimestamp { key } => {
                write!(
                    f,
                    "handoff parameter `{key}` must be a positive Unix timestamp in milliseconds"
                )
            }
            Self::InvalidRange { from_ms, to_ms } => {
                write!(
                    f,
                    "invalid handoff time window: `from` ({from_ms}) must be strictly less than `to` ({to_ms})"
                )
            }
            Self::ConflictingWindow => f.write_str(
                "handoff parameter `window` cannot be combined with both `from` and `to`",
            ),
            Self::InvalidWindow { value } => {
                write!(
                    f,
                    "handoff parameter `window` ({value}s) must be between 1 and {MAX_WINDOW_SECS} seconds"
                )
            }
            Self::InvalidLens(detail) => write!(f, "invalid handoff lens: {detail}"),
            Self::InvalidWorkload(detail) => write!(f, "invalid handoff workload: {detail}"),
            Self::InvalidDebugState(detail) => write!(f, "invalid debug state snapshot: {detail}"),
            Self::Codec(detail) => write!(f, "debug state JSON codec error: {detail}"),
            Self::Io(detail) => write!(f, "debug state I/O error: {detail}"),
        }
    }
}

impl std::error::Error for HandoffError {}

/// Supported `baro://` handoff route families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffRouteKind {
    /// `baro://host/<alias>[?...]`
    Host,
    /// `baro://open[?...]`
    Open,
}

/// Validated, strictly read-only investigation handoff request parsed from a `baro://` URI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRequest {
    pub route: HandoffRouteKind,
    pub host: Option<String>,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub window_secs: Option<u64>,
    pub lens: Option<String>,
    pub workload: Option<String>,
}

/// Returns `true` when `raw` begins with the `baro:` URI scheme prefix (ASCII case-insensitive).
#[must_use]
pub fn is_baro_uri_candidate(raw: &str) -> bool {
    raw.get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("baro:"))
}

/// Strictly parses and validates a read-only `baro://` handoff URI.
///
/// Supports:
/// - `baro://host/<alias>[?from=<ms>&to=<ms>&window=<secs>&lens=<name>&workload=<marker>]`
/// - `baro://open[?host=<alias>&from=<ms>&to=<ms>&window=<secs>&lens=<name>&workload=<marker>]`
///
/// Rejects control characters, CRLF, Unicode bidi overrides, userinfo (`user@`), ports,
/// raw endpoints, fragments, path traversal, unknown/duplicate query keys, `from >= to`,
/// conflicting `window` bounds, and oversized URIs.
///
/// # Errors
/// Returns [`HandoffError`] when any syntax, range, or security boundary rule is violated.
pub fn parse_handoff_uri(raw: &str) -> Result<HandoffRequest, HandoffError> {
    HandoffRequest::parse(raw)
}

/// Clap-compatible value validator for positional `baro://` handoff URI arguments across CLI and GUI.
///
/// # Errors
/// Returns a concise validation message if `raw` is not a valid `baro://` handoff URI.
pub fn parse_handoff_uri_arg(raw: &str) -> Result<String, String> {
    let _ = parse_handoff_uri(raw).map_err(|err| err.to_string())?;
    Ok(raw.to_owned())
}

impl HandoffRequest {
    /// Parses and validates a `baro://` URI into a [`HandoffRequest`].
    ///
    /// # Errors
    /// Returns [`HandoffError`] if the URI is malformed or violates security constraints.
    pub fn parse(raw: &str) -> Result<Self, HandoffError> {
        if raw.is_empty() {
            return Err(HandoffError::EmptyUri);
        }
        if raw.len() > MAX_HANDOFF_URI_BYTES {
            return Err(HandoffError::UriTooLong {
                bytes: raw.len(),
                max_bytes: MAX_HANDOFF_URI_BYTES,
            });
        }
        reject_unsafe_uri_chars(raw)?;

        let Some(prefix) = raw.get(..7) else {
            return Err(HandoffError::InvalidScheme);
        };
        if !prefix.eq_ignore_ascii_case("baro://") {
            return Err(HandoffError::InvalidScheme);
        }
        let rest = raw.get(7..).ok_or(HandoffError::InvalidScheme)?;
        if rest.contains('#') {
            return Err(HandoffError::FragmentForbidden);
        }
        if rest.contains('\\') {
            return Err(HandoffError::PathTraversal);
        }

        let (authority_and_path, query) = match rest.split_once('?') {
            Some((left, right)) => (left, Some(right)),
            None => (rest, None),
        };
        if authority_and_path.is_empty() {
            return Err(HandoffError::InvalidAuthority(String::new()));
        }

        let (authority, path) = match authority_and_path.split_once('/') {
            Some((auth, tail)) => (auth, Some(tail)),
            None => (authority_and_path, None),
        };
        if authority.contains('@') {
            return Err(HandoffError::UserinfoForbidden);
        }
        if authority.contains(':') {
            return Err(HandoffError::PortForbidden);
        }

        let (route, mut host) = parse_route_and_path(authority, path)?;
        let mut from_ms: Option<u64> = None;
        let mut to_ms: Option<u64> = None;
        let mut window_secs: Option<u64> = None;
        let mut lens: Option<String> = None;
        let mut workload: Option<String> = None;

        if let Some(raw_query) = query {
            parse_query_params(
                raw_query,
                route,
                &mut host,
                &mut from_ms,
                &mut to_ms,
                &mut window_secs,
                &mut lens,
                &mut workload,
            )?;
        }

        validate_time_bounds(from_ms, to_ms, window_secs)?;

        Ok(Self {
            route,
            host,
            from_ms,
            to_ms,
            window_secs,
            lens,
            workload,
        })
    }

    /// Formats a deterministic canonical `baro://` URI representing this validated request.
    #[must_use]
    pub fn canonical_uri(&self) -> String {
        let mut out = match (self.route, self.host.as_deref()) {
            (HandoffRouteKind::Host, Some(alias)) => format!("baro://host/{alias}"),
            (HandoffRouteKind::Host, None) | (HandoffRouteKind::Open, _) => {
                String::from("baro://open")
            }
        };
        let mut sep = '?';
        let mut push_param = |key: &str, val: &str| {
            out.push(sep);
            sep = '&';
            out.push_str(key);
            out.push('=');
            percent_encode_query_value(val, &mut out);
        };
        if self.route == HandoffRouteKind::Open
            && let Some(alias) = self.host.as_deref()
        {
            push_param("host", alias);
        }
        if let Some(from) = self.from_ms {
            let text = from.to_string();
            push_param("from", &text);
        }
        if let Some(to) = self.to_ms {
            let text = to.to_string();
            push_param("to", &text);
        }
        if let Some(window) = self.window_secs {
            let text = window.to_string();
            push_param("window", &text);
        }
        if let Some(lens) = self.lens.as_deref() {
            push_param("lens", lens);
        }
        if let Some(workload) = self.workload.as_deref() {
            push_param("workload", workload);
        }
        out
    }

    /// Resolves `from`/`to`/`window` query parameters against retained history timestamps.
    #[must_use]
    pub fn resolve_time_target(
        &self,
        earliest_ts_ms: Option<u64>,
        latest_ts_ms: Option<u64>,
    ) -> ResolvedTimeTarget {
        match (self.from_ms, self.to_ms, self.window_secs) {
            (Some(from), Some(to), None) => ResolvedTimeTarget::Pair {
                baseline_ms: from,
                target_ms: to,
            },
            (Some(from), None, Some(win)) => {
                let target_ms = from.saturating_add(win.saturating_mul(1_000));
                if target_ms > from {
                    ResolvedTimeTarget::Pair {
                        baseline_ms: from,
                        target_ms,
                    }
                } else {
                    ResolvedTimeTarget::Single { target_ms: from }
                }
            }
            (None, Some(to), Some(win)) => {
                let baseline_ms = to.saturating_sub(win.saturating_mul(1_000));
                if baseline_ms < to {
                    ResolvedTimeTarget::Pair {
                        baseline_ms,
                        target_ms: to,
                    }
                } else {
                    ResolvedTimeTarget::Single { target_ms: to }
                }
            }
            (None, None, Some(win)) => match latest_ts_ms {
                Some(latest) => {
                    let raw_start = latest.saturating_sub(win.saturating_mul(1_000));
                    let baseline_ms =
                        earliest_ts_ms.map_or(raw_start, |first| raw_start.max(first));
                    if baseline_ms < latest {
                        ResolvedTimeTarget::Pair {
                            baseline_ms,
                            target_ms: latest,
                        }
                    } else {
                        ResolvedTimeTarget::Single { target_ms: latest }
                    }
                }
                None => ResolvedTimeTarget::Live,
            },
            (Some(from), None, None) => ResolvedTimeTarget::Single { target_ms: from },
            (None, Some(to), None) => ResolvedTimeTarget::Single { target_ms: to },
            (None, None, None) | (Some(_), Some(_), Some(_)) => ResolvedTimeTarget::Live,
        }
    }
}

/// Abstract time selection resolved from a [`HandoffRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedTimeTarget {
    Live,
    Single { target_ms: u64 },
    Pair { baseline_ms: u64, target_ms: u64 },
}

/// Concrete frame indices resolved inside a [`HistoryStore`] for a [`ResolvedTimeTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryCursorTarget {
    Live,
    EmptyHistory,
    Single {
        index: usize,
        timestamp_ms: u64,
    },
    Pair {
        baseline_index: usize,
        baseline_ms: u64,
        target_index: usize,
        target_ms: u64,
    },
}

/// Maps a [`HandoffRequest`]'s time selection onto exact or nearest indices in `history`.
#[must_use]
pub fn resolve_history_cursor(
    history: &HistoryStore,
    request: &HandoffRequest,
) -> HistoryCursorTarget {
    let earliest_ts = history.get(0).map(|s| s.timestamp_ms);
    let latest_ts = history.latest().map(|s| s.timestamp_ms);
    let resolved = request.resolve_time_target(earliest_ts, latest_ts);
    if history.is_empty() {
        return match resolved {
            ResolvedTimeTarget::Live => HistoryCursorTarget::Live,
            ResolvedTimeTarget::Single { .. } | ResolvedTimeTarget::Pair { .. } => {
                HistoryCursorTarget::EmptyHistory
            }
        };
    }

    match resolved {
        ResolvedTimeTarget::Live => HistoryCursorTarget::Live,
        ResolvedTimeTarget::Single { target_ms } => {
            let Some((index, timestamp_ms)) = nearest_history_frame(history, target_ms) else {
                return HistoryCursorTarget::EmptyHistory;
            };
            HistoryCursorTarget::Single {
                index,
                timestamp_ms,
            }
        }
        ResolvedTimeTarget::Pair {
            baseline_ms,
            target_ms,
        } => {
            let Some((mut base_idx, mut base_ts)) = nearest_history_frame(history, baseline_ms)
            else {
                return HistoryCursorTarget::EmptyHistory;
            };
            let Some((mut target_idx, mut resolved_target_ts)) =
                nearest_history_frame(history, target_ms)
            else {
                return HistoryCursorTarget::EmptyHistory;
            };
            if base_idx >= target_idx {
                if target_idx > 0 {
                    base_idx = target_idx.saturating_sub(1);
                    if let Some(snap) = history.get(base_idx) {
                        base_ts = snap.timestamp_ms;
                    }
                } else if history.len() > 1 {
                    target_idx = 1;
                    if let Some(snap) = history.get(target_idx) {
                        resolved_target_ts = snap.timestamp_ms;
                    }
                } else {
                    return HistoryCursorTarget::Single {
                        index: target_idx,
                        timestamp_ms: resolved_target_ts,
                    };
                }
            }
            if base_ts < resolved_target_ts {
                HistoryCursorTarget::Pair {
                    baseline_index: base_idx,
                    baseline_ms: base_ts,
                    target_index: target_idx,
                    target_ms: resolved_target_ts,
                }
            } else {
                HistoryCursorTarget::Single {
                    index: target_idx,
                    timestamp_ms: resolved_target_ts,
                }
            }
        }
    }
}

fn nearest_history_frame(history: &HistoryStore, target_ms: u64) -> Option<(usize, u64)> {
    if let Some(exact) = history.exact_index(target_ms)
        && let Some(snap) = history.get(exact)
    {
        return Some((exact, snap.timestamp_ms));
    }
    let mut best: Option<(usize, u64, u64)> = None;
    for idx in 0..history.len() {
        let Some(snap) = history.get(idx) else {
            continue;
        };
        let dist = snap.timestamp_ms.abs_diff(target_ms);
        let better = best.is_none_or(|(_, _, best_dist)| dist < best_dist);
        if better {
            best = Some((idx, snap.timestamp_ms, dist));
        }
    }
    best.map(|(idx, ts, _)| (idx, ts))
}

/// Resolves a handoff lens name (including preset aliases) to a visible index in `book`.
#[must_use]
pub fn resolve_handoff_lens_index(book: &LensBook, raw_lens: &str) -> Option<usize> {
    let trimmed = raw_lens.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if let Some(idx) = book
        .visible()
        .position(|label| label.to_lowercase() == lower)
    {
        return Some(idx);
    }
    let alias_label = match lower.as_str() {
        "general" | "default" => Some(Lens::General.label()),
        "auto" => Some(Lens::Auto.label()),
        "agents" | "development" => Some(Lens::Agents.label()),
        "ml" | "ml-compute" | "compute" => Some(Lens::MlCompute.label()),
        "gaming" => Some(Lens::Gaming.label()),
        "server" => Some(Lens::Server.label()),
        _ => None,
    }?;
    book.visible()
        .position(|label| label.eq_ignore_ascii_case(alias_label))
}

/// Finds the best matching workload ID for a `BARO_WORKLOAD` / handoff marker such as `oap:<run-id>`.
#[must_use]
pub fn find_matching_workload_id<'a, I>(workloads: I, marker: &str) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a StabilizedWorkload>,
{
    let needle = marker.trim();
    if needle.is_empty() {
        return None;
    }
    let rows: Vec<&'a StabilizedWorkload> = workloads.into_iter().collect();
    let prefixed = format!("baro:{needle}");
    let session_baro_id = format!("session:baro:{needle}");
    let session_id = format!("session:{needle}");

    if let Some(row) = rows.iter().find(|row| {
        row.group.session_tag.as_deref().is_some_and(|tag| {
            tag.eq_ignore_ascii_case(needle) || tag.eq_ignore_ascii_case(&prefixed)
        })
    }) {
        return Some(row.group.id.as_str());
    }
    if let Some(row) = rows.iter().find(|row| {
        row.group.id.eq_ignore_ascii_case(needle)
            || row.group.id.eq_ignore_ascii_case(&session_baro_id)
            || row.group.id.eq_ignore_ascii_case(&session_id)
    }) {
        return Some(row.group.id.as_str());
    }
    rows.iter()
        .find(|row| workload_matches_fallback(&row.group, needle))
        .map(|row| row.group.id.as_str())
}

fn workload_matches_fallback(group: &WorkloadGroup, needle: &str) -> bool {
    group.label.eq_ignore_ascii_case(needle) || group.matches_query(needle)
}

fn reject_unsafe_uri_chars(raw: &str) -> Result<(), HandoffError> {
    for ch in raw.chars() {
        if ch.is_control() {
            return Err(HandoffError::InvalidCharacters(
                "control characters and newlines are forbidden",
            ));
        }
        if is_bidi_control(ch) {
            return Err(HandoffError::InvalidCharacters(
                "Unicode bidirectional override characters are forbidden",
            ));
        }
        if ch.is_whitespace() {
            return Err(HandoffError::InvalidCharacters(
                "unencoded whitespace is forbidden",
            ));
        }
    }
    Ok(())
}

const fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn parse_route_and_path(
    authority: &str,
    path: Option<&str>,
) -> Result<(HandoffRouteKind, Option<String>), HandoffError> {
    if authority.eq_ignore_ascii_case("host") {
        let Some(raw_path) = path else {
            return Err(HandoffError::MissingHostAlias);
        };
        if raw_path.is_empty() {
            return Err(HandoffError::MissingHostAlias);
        }
        if raw_path.contains('/') {
            return Err(HandoffError::PathTraversal);
        }
        let decoded = percent_decode_strict(raw_path)?;
        if decoded == "."
            || decoded == ".."
            || decoded.contains("..")
            || decoded.contains('/')
            || decoded.contains('\\')
        {
            return Err(HandoffError::PathTraversal);
        }
        let alias = validate_host_alias(&decoded)?;
        Ok((HandoffRouteKind::Host, Some(alias)))
    } else if authority.eq_ignore_ascii_case("open") {
        if let Some(raw_path) = path {
            if raw_path.is_empty() || raw_path.contains("..") || raw_path.contains('/') {
                return Err(HandoffError::PathTraversal);
            }
            return Err(HandoffError::UnexpectedPath);
        }
        Ok((HandoffRouteKind::Open, None))
    } else {
        Err(HandoffError::InvalidAuthority(
            sanitize_untrusted_display_text(authority, 32),
        ))
    }
}

// REASON(2026-12-28): Parsing six distinct allowlisted query keys into typed slots keeps validation flat and readable.
#[allow(clippy::too_many_arguments)]
fn parse_query_params(
    raw_query: &str,
    route: HandoffRouteKind,
    host: &mut Option<String>,
    from_ms: &mut Option<u64>,
    to_ms: &mut Option<u64>,
    window_secs: &mut Option<u64>,
    lens: &mut Option<String>,
    workload: &mut Option<String>,
) -> Result<(), HandoffError> {
    if raw_query.is_empty() {
        return Err(HandoffError::MalformedQuery("trailing empty `?`"));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut count = 0_usize;

    for pair in raw_query.split('&') {
        count = count.saturating_add(1);
        if count > MAX_QUERY_PARAMS {
            return Err(HandoffError::TooManyParameters {
                count,
                max: MAX_QUERY_PARAMS,
            });
        }
        if pair.is_empty() {
            return Err(HandoffError::MalformedQuery(
                "empty query parameter segment",
            ));
        }
        let Some((raw_key, raw_val)) = pair.split_once('=') else {
            return Err(HandoffError::MalformedQuery(
                "query parameter must have `key=value` format",
            ));
        };
        if raw_key.is_empty() || raw_val.is_empty() {
            return Err(HandoffError::MalformedQuery(
                "query key and value must be non-empty",
            ));
        }
        if !raw_key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(HandoffError::UnknownParameter(
                sanitize_untrusted_display_text(raw_key, 32),
            ));
        }
        if !seen.insert(raw_key) {
            return Err(HandoffError::DuplicateParameter(raw_key.to_owned()));
        }

        let decoded_val = percent_decode_strict(raw_val)?;
        match raw_key {
            "host" => {
                if route == HandoffRouteKind::Host || host.is_some() {
                    return Err(HandoffError::DuplicateParameter(String::from("host")));
                }
                if decoded_val == "." || decoded_val == ".." || decoded_val.contains("..") {
                    return Err(HandoffError::PathTraversal);
                }
                *host = Some(validate_host_alias(&decoded_val)?);
            }
            "from" => {
                *from_ms = Some(parse_positive_u64(&decoded_val, "from")?);
            }
            "to" => {
                *to_ms = Some(parse_positive_u64(&decoded_val, "to")?);
            }
            "window" => {
                let secs = parse_positive_u64(&decoded_val, "window")
                    .map_err(|_| HandoffError::InvalidWindow { value: 0 })?;
                if secs > MAX_WINDOW_SECS {
                    return Err(HandoffError::InvalidWindow { value: secs });
                }
                *window_secs = Some(secs);
            }
            "lens" => {
                *lens = Some(validate_lens_name(&decoded_val)?);
            }
            "workload" => {
                *workload = Some(validate_workload_marker(&decoded_val)?);
            }
            other => {
                return Err(HandoffError::UnknownParameter(other.to_owned()));
            }
        }
    }
    Ok(())
}

fn validate_time_bounds(
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    window_secs: Option<u64>,
) -> Result<(), HandoffError> {
    if let (Some(from), Some(to)) = (from_ms, to_ms) {
        if from >= to {
            return Err(HandoffError::InvalidRange {
                from_ms: from,
                to_ms: to,
            });
        }
        if window_secs.is_some() {
            return Err(HandoffError::ConflictingWindow);
        }
    }
    Ok(())
}

fn parse_positive_u64(raw: &str, key: &'static str) -> Result<u64, HandoffError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HandoffError::InvalidTimestamp { key });
    }
    let val = raw
        .parse::<u64>()
        .map_err(|_| HandoffError::InvalidTimestamp { key })?;
    if val == 0 {
        return Err(HandoffError::InvalidTimestamp { key });
    }
    Ok(val)
}

fn validate_host_alias(raw: &str) -> Result<String, HandoffError> {
    if raw.is_empty() || raw.len() > MAX_HOST_ALIAS_LEN {
        return Err(HandoffError::InvalidHostAlias(String::from(
            "must be 1..=64 ASCII characters",
        )));
    }
    if raw.contains("..") || raw.contains('/') || raw.contains('\\') {
        return Err(HandoffError::PathTraversal);
    }
    if raw.contains('@') {
        return Err(HandoffError::UserinfoForbidden);
    }
    if raw.contains(':') {
        return Err(HandoffError::PortForbidden);
    }
    let Some(first) = raw.bytes().next() else {
        return Err(HandoffError::MissingHostAlias);
    };
    if !first.is_ascii_alphanumeric() {
        return Err(HandoffError::InvalidHostAlias(String::from(
            "must start with an ASCII letter or digit",
        )));
    }
    if raw.ends_with('.') {
        return Err(HandoffError::InvalidHostAlias(String::from(
            "must not end with `.`",
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(HandoffError::InvalidHostAlias(String::from(
            "only ASCII letters, digits, `-`, `_`, and `.` are allowed",
        )));
    }
    if raw.parse::<IpAddr>().is_ok() {
        return Err(HandoffError::InvalidHostAlias(String::from(
            "raw IP addresses are forbidden; use a configured host alias",
        )));
    }
    Ok(raw.to_owned())
}

fn validate_lens_name(raw: &str) -> Result<String, HandoffError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LENS_NAME_LEN || trimmed != raw {
        return Err(HandoffError::InvalidLens(String::from(
            "must be 1..=64 characters without leading or trailing spaces",
        )));
    }
    if raw.contains("..") || raw.contains('/') || raw.contains('\\') {
        return Err(HandoffError::PathTraversal);
    }
    if raw.contains("://") || raw.contains('@') {
        return Err(HandoffError::InvalidLens(String::from(
            "URI syntax is forbidden in lens names",
        )));
    }
    if raw.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err(HandoffError::InvalidLens(String::from(
            "control characters are forbidden",
        )));
    }
    Ok(raw.to_owned())
}

fn validate_workload_marker(raw: &str) -> Result<String, HandoffError> {
    if raw.is_empty() || raw.len() > MAX_WORKLOAD_MARKER_LEN {
        return Err(HandoffError::InvalidWorkload(String::from(
            "must be 1..=128 characters",
        )));
    }
    if raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("//")
        || raw.contains("..")
        || raw.contains('\\')
    {
        return Err(HandoffError::PathTraversal);
    }
    if raw.contains("://") || raw.contains('@') {
        return Err(HandoffError::InvalidWorkload(String::from(
            "raw URIs and credentials are forbidden in workload markers",
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
    {
        return Err(HandoffError::InvalidWorkload(String::from(
            "only ASCII letters, digits, `-`, `_`, `.`, `:`, and `/` are allowed",
        )));
    }
    Ok(raw.to_owned())
}

fn percent_decode_strict(raw: &str) -> Result<String, HandoffError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0_usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let Some(&hi) = bytes.get(i + 1) else {
                return Err(HandoffError::InvalidPercentEncoding);
            };
            let Some(&lo) = bytes.get(i + 2) else {
                return Err(HandoffError::InvalidPercentEncoding);
            };
            let decoded = (hex_nibble(hi)? << 4) | hex_nibble(lo)?;
            if decoded < 0x20 || decoded == 0x7F {
                return Err(HandoffError::InvalidCharacters(
                    "percent-encoded control characters are forbidden",
                ));
            }
            if matches!(decoded, b'\\') {
                return Err(HandoffError::PathTraversal);
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    let text = String::from_utf8(out).map_err(|_| HandoffError::InvalidPercentEncoding)?;
    if text.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err(HandoffError::InvalidCharacters(
            "decoded control or bidi characters are forbidden",
        ));
    }
    Ok(text)
}

const fn hex_nibble(b: u8) -> Result<u8, HandoffError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(HandoffError::InvalidPercentEncoding),
    }
}

fn percent_encode_query_value(raw: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/') {
            out.push(char::from(b));
        } else {
            out.push('%');
            let hi = usize::from(b >> 4);
            let lo = usize::from(b & 0x0F);
            if let (Some(&h), Some(&l)) = (HEX.get(hi), HEX.get(lo)) {
                out.push(char::from(h));
                out.push(char::from(l));
            }
        }
    }
}

/// Interface emitting a [`DebugStateSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugInterface {
    Cli,
    Tui,
    Gui,
}

/// Live window or terminal viewport geometry captured in a [`DebugStateSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DebugWindowState {
    pub width: f32,
    pub height: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale_factor: Option<f32>,
    pub focused: bool,
    pub visible: bool,
    pub rail_collapsed: bool,
}

/// Sanitized host entry included in [`DebugStateSnapshot::hosts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugHostEntry {
    pub index: usize,
    pub label: String,
    pub active: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub health: String,
    pub frame_count: usize,
}

/// Sanitized workload selection and filter state in a [`DebugStateSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugSelectionState {
    pub workload_id: Option<String>,
    pub workload_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_marker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter_text: Option<String>,
    pub inspector_open: bool,
}

/// Timeline playback mode in [`DebugCursorState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugCursorMode {
    #[default]
    Live,
    Scrubbed,
}

/// Active pinned comparison pair in [`DebugCursorState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugPinnedPair {
    pub baseline_ms: u64,
    pub target_ms: Option<u64>,
    pub comparison_ready: bool,
}

/// Timeline cursor and comparison state in a [`DebugStateSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugCursorState {
    pub mode: DebugCursorMode,
    pub active_timestamp_ms: Option<u64>,
    pub active_index: Option<usize>,
    pub history_len: usize,
    pub pinned_pair: Option<DebugPinnedPair>,
}

/// Single recorded unbridged telemetry gap in [`DebugGapState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugGapEntry {
    pub from_ts_ms: u64,
    pub to_ts_ms: u64,
    pub duration_ms: u64,
    pub reason: GapReason,
}

impl From<&StaleGapMarker> for DebugGapEntry {
    fn from(marker: &StaleGapMarker) -> Self {
        Self {
            from_ts_ms: marker.from_ts_ms,
            to_ts_ms: marker.to_ts_ms,
            duration_ms: marker.duration_ms(),
            reason: marker.reason,
        }
    }
}

/// Bounded summary of explicit stale/reconnect telemetry gaps on the active host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugGapState {
    pub count: usize,
    pub latest: Option<DebugGapEntry>,
    pub markers: Vec<DebugGapEntry>,
}

impl DebugGapState {
    /// Builds a bounded gap summary from recorded [`StaleGapMarker`] values.
    #[must_use]
    pub fn from_markers(markers: &[StaleGapMarker]) -> Self {
        let count = markers.len();
        let start = count.saturating_sub(MAX_DEBUG_GAP_MARKERS);
        let entries: Vec<DebugGapEntry> = markers
            .get(start..)
            .unwrap_or(&[])
            .iter()
            .map(DebugGapEntry::from)
            .collect();
        let latest = entries.last().cloned();
        Self {
            count,
            latest,
            markers: entries,
        }
    }
}

/// Aggregate stream count/status summary without leaking secrets, endpoints, or paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugStreamSummary {
    pub total: usize,
    pub local: usize,
    pub remote: usize,
    pub demo: usize,
    pub connected: usize,
    pub reconnecting: usize,
    pub connecting: usize,
    pub detached: bool,
}

/// Outcome of routing a `baro://` handoff request inside CLI, TUI, or GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugHandoffState {
    pub route: HandoffRouteKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_lens: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_workload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    pub applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

impl DebugHandoffState {
    /// Initializes handoff state metadata from a validated [`HandoffRequest`].
    #[must_use]
    pub fn from_request(req: &HandoffRequest, applied: bool, notice: Option<String>) -> Self {
        Self {
            route: req.route,
            requested_host: req.host.clone(),
            requested_lens: req.lens.clone(),
            requested_workload: req.workload.clone(),
            from_ms: req.from_ms,
            to_ms: req.to_ms,
            window_secs: req.window_secs,
            applied,
            notice: notice.map(|n| sanitize_debug_text(&n, 160)),
        }
    }
}

/// Lifecycle phase of the clean shutdown guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownPhase {
    #[default]
    Running,
    KeptAliveInTray,
    Detached,
}

/// Event that triggered the clean shutdown guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    WindowClose,
    ExplicitQuit,
    OfflineQuit,
    AppQuit,
    TuiQuit,
    SignalOrDrop,
}

/// Structured state transition emitted when detaching or preserving sessions on close/quit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownReport {
    pub phase: ShutdownPhase,
    pub reason: ShutdownReason,
    pub active_streams_before: usize,
    pub active_remote_streams_before: usize,
    pub remaining_streams: usize,
    pub kept_alive_in_tray: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Evaluates whether a window close or quit should preserve tray keep-alive or detach streams.
#[must_use]
pub fn evaluate_window_close_shutdown(
    keep_alive_in_tray: bool,
    streams: &DebugStreamSummary,
    reason: ShutdownReason,
) -> ShutdownReport {
    if keep_alive_in_tray && matches!(reason, ShutdownReason::WindowClose) {
        return ShutdownReport {
            phase: ShutdownPhase::KeptAliveInTray,
            reason,
            active_streams_before: streams.total,
            active_remote_streams_before: streams.remote,
            remaining_streams: streams.total,
            kept_alive_in_tray: true,
            notice: None,
        };
    }

    let notice = if streams.remote > 0 {
        Some(format!(
            "Detached {} active remote stream session(s) cleanly before exit",
            streams.remote
        ))
    } else if streams.local > 0 {
        Some(String::from(
            "Detached local telemetry stream cleanly before exit (barod recording continues in background)",
        ))
    } else {
        None
    };

    ShutdownReport {
        phase: ShutdownPhase::Detached,
        reason,
        active_streams_before: streams.total,
        active_remote_streams_before: streams.remote,
        remaining_streams: 0,
        kept_alive_in_tray: false,
        notice,
    }
}

/// Versioned (`baro.debug_state.v1`) JSON introspection snapshot shared by CLI, TUI, and GUI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DebugStateSnapshot {
    pub schema: String,
    pub schema_version: u32,
    pub interface: DebugInterface,
    pub window: Option<DebugWindowState>,
    pub active_host: Option<String>,
    pub hosts: Vec<DebugHostEntry>,
    pub active_lens: String,
    pub requested_lens: String,
    pub selection: DebugSelectionState,
    pub cursor: DebugCursorState,
    pub gaps: DebugGapState,
    pub offline_mode: bool,
    pub modal: Option<String>,
    pub active_streams: DebugStreamSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<DebugHandoffState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutdown: Option<ShutdownReport>,
}

impl DebugStateSnapshot {
    /// Validates schema invariants and verifies no secret, endpoint URI, or host path leaked.
    ///
    /// # Errors
    /// Returns [`HandoffError::InvalidDebugState`] if schema fields or leak checks fail.
    pub fn validate(&self) -> Result<(), HandoffError> {
        if self.schema != DEBUG_STATE_SCHEMA_ID {
            return Err(HandoffError::InvalidDebugState(format!(
                "expected schema `{DEBUG_STATE_SCHEMA_ID}`, got `{}`",
                self.schema
            )));
        }
        if self.schema_version != DEBUG_STATE_SCHEMA_VERSION {
            return Err(HandoffError::InvalidDebugState(format!(
                "expected schema_version {DEBUG_STATE_SCHEMA_VERSION}, got {}",
                self.schema_version
            )));
        }
        if let Some(host) = self.active_host.as_deref() {
            reject_debug_leak("active_host", host)?;
        }
        for entry in &self.hosts {
            reject_debug_leak("hosts[].label", &entry.label)?;
            if let Some(transport) = entry.transport.as_deref() {
                reject_debug_leak("hosts[].transport", transport)?;
            }
        }
        reject_debug_leak("active_lens", &self.active_lens)?;
        reject_debug_leak("requested_lens", &self.requested_lens)?;
        if let Some(id) = self.selection.workload_id.as_deref() {
            reject_debug_leak("selection.workload_id", id)?;
        }
        if let Some(label) = self.selection.workload_label.as_deref() {
            reject_debug_leak("selection.workload_label", label)?;
        }
        if let Some(marker) = self.selection.workload_marker.as_deref() {
            reject_debug_leak("selection.workload_marker", marker)?;
        }
        if let Some(filter) = self.selection.filter_text.as_deref() {
            reject_debug_leak("selection.filter_text", filter)?;
        }
        if let Some(handoff) = &self.handoff
            && let Some(notice) = handoff.notice.as_deref()
        {
            reject_debug_leak("handoff.notice", notice)?;
        }
        if let Some(shutdown) = &self.shutdown
            && let Some(notice) = shutdown.notice.as_deref()
        {
            reject_debug_leak("shutdown.notice", notice)?;
        }
        Ok(())
    }

    /// Validates and serializes this snapshot as pretty-printed JSON.
    ///
    /// # Errors
    /// Returns [`HandoffError`] if validation or JSON encoding fails.
    pub fn to_json_pretty(&self) -> Result<String, HandoffError> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(|err| HandoffError::Codec(err.to_string()))
    }

    /// Parses and validates a [`DebugStateSnapshot`] from JSON text.
    ///
    /// # Errors
    /// Returns [`HandoffError`] if JSON decoding or schema/leak validation fails.
    pub fn from_json_str(raw: &str) -> Result<Self, HandoffError> {
        let parsed: Self =
            serde_json::from_str(raw).map_err(|err| HandoffError::Codec(err.to_string()))?;
        parsed.validate()?;
        Ok(parsed)
    }
}

/// Atomically writes a validated [`DebugStateSnapshot`] JSON file while refusing symlinks.
///
/// # Errors
/// Returns [`HandoffError`] if validation, symlink checks, or atomic file I/O fail.
pub fn write_debug_state_file(
    path: &Path,
    snapshot: &DebugStateSnapshot,
) -> Result<usize, HandoffError> {
    let payload = snapshot.to_json_pretty()?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(HandoffError::Io(String::from(
                "refusing to write debug state through a symlink",
            )));
        }
        if !meta.file_type().is_file() {
            return Err(HandoffError::Io(String::from(
                "debug state destination must be a regular file",
            )));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| HandoffError::Io(err.to_string()))?;

    let tmp_path = write_private_temp_debug_state(parent, &payload)?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(HandoffError::Io(err.to_string()));
    }
    Ok(payload.len().saturating_add(1))
}

fn write_private_temp_debug_state(parent: &Path, payload: &str) -> Result<PathBuf, HandoffError> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0_u128, |d| d.as_nanos());
    for _ in 0..32 {
        let seq = DEBUG_STATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".baro-debug-state-{stamp}-{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(mut file) => {
                if let Err(err) = file
                    .write_all(payload.as_bytes())
                    .and_then(|()| file.write_all(b"\n"))
                    .and_then(|()| file.flush())
                {
                    let _ = fs::remove_file(&candidate);
                    return Err(HandoffError::Io(err.to_string()));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(HandoffError::Io(err.to_string())),
        }
    }
    Err(HandoffError::Io(String::from(
        "could not allocate temporary debug state file",
    )))
}

/// Maps a [`PeerStatus`] to a stable, non-leaking status tag for [`DebugHostEntry`].
#[must_use]
pub const fn peer_status_tag(status: &PeerStatus) -> &'static str {
    match status {
        PeerStatus::Local => "local",
        PeerStatus::LocalFallback { .. } => "local_fallback",
        PeerStatus::Connecting => "connecting",
        PeerStatus::Connected { .. } => "connected",
        PeerStatus::Reconnecting { .. } => "reconnecting",
    }
}

/// Maps a [`PeerStatus`] or configured transport label to a safe transport class token.
#[must_use]
pub fn debug_transport_tag(
    status: &PeerStatus,
    primary_transport: Option<&str>,
    is_demo: bool,
) -> Option<String> {
    if is_demo {
        return Some(String::from("demo"));
    }
    let raw = match status {
        PeerStatus::Connected { transport, .. } => Some(transport.as_str()),
        PeerStatus::Local | PeerStatus::LocalFallback { .. } => primary_transport.or(Some("local")),
        PeerStatus::Connecting | PeerStatus::Reconnecting { .. } => primary_transport,
    }?;
    let clean = sanitize_debug_transport(raw);
    (!clean.is_empty()).then_some(clean)
}

fn sanitize_debug_transport(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "unix" | "tcp" | "pair" | "pair-relay" | "ssh" | "ts" | "local" | "demo" => lower,
        _ => String::from("remote"),
    }
}

/// Sanitizes a host display label for `--debug-state` so raw URIs, credentials, or paths never leak.
#[must_use]
pub fn sanitize_debug_host_label(raw: &str) -> String {
    let clean = sanitize_untrusted_display_text(raw, MAX_HOST_ALIAS_LEN);
    if clean.is_empty()
        || contains_debug_leak_token(&clean)
        || clean.contains(['/', '\\', '@', ':'])
        || clean.parse::<IpAddr>().is_ok()
    {
        String::from("endpoint")
    } else {
        clean
    }
}

/// Sanitizes an arbitrary display/selection string for `--debug-state`, redacting sensitive tokens.
#[must_use]
pub fn sanitize_debug_text(raw: &str, max_chars: usize) -> String {
    let clean = sanitize_untrusted_display_text(raw, max_chars);
    if contains_debug_leak_token(&clean) {
        String::from("[redacted]")
    } else {
        clean
    }
}

/// Builds sanitized `(active_host, hosts)` metadata for an offline reopened incident report.
#[must_use]
pub fn offline_report_debug_host(
    report: Option<&IncidentReport>,
) -> (Option<String>, Vec<DebugHostEntry>) {
    let Some(doc) = report else {
        return (None, Vec::new());
    };
    let label = sanitize_debug_host_label(doc.host_alias.as_str());
    let health = doc
        .target_measurements
        .as_ref()
        .map_or("Healthy", |m| m.health.label())
        .to_owned();
    let entry = DebugHostEntry {
        index: 0,
        label: label.clone(),
        active: true,
        status: String::from("offline"),
        transport: None,
        health,
        frame_count: doc.timeline.len(),
    };
    (Some(label), vec![entry])
}

/// Builds a [`DebugStreamSummary`] from host statuses without retaining endpoints or secrets.
#[must_use]
pub fn summarize_debug_streams<'a>(
    statuses: impl IntoIterator<Item = &'a PeerStatus>,
    is_demo: bool,
    is_offline: bool,
    detached: bool,
) -> DebugStreamSummary {
    if is_offline || detached {
        return DebugStreamSummary {
            detached,
            ..DebugStreamSummary::default()
        };
    }
    let mut summary = DebugStreamSummary::default();
    for status in statuses {
        summary.total = summary.total.saturating_add(1);
        if is_demo {
            summary.demo = summary.demo.saturating_add(1);
        }
        match status {
            PeerStatus::Local | PeerStatus::LocalFallback { .. } => {
                if !is_demo {
                    summary.local = summary.local.saturating_add(1);
                }
                summary.connected = summary.connected.saturating_add(1);
            }
            PeerStatus::Connected { .. } => {
                if !is_demo {
                    summary.remote = summary.remote.saturating_add(1);
                }
                summary.connected = summary.connected.saturating_add(1);
            }
            PeerStatus::Connecting => {
                if !is_demo {
                    summary.remote = summary.remote.saturating_add(1);
                }
                summary.connecting = summary.connecting.saturating_add(1);
            }
            PeerStatus::Reconnecting { .. } => {
                if !is_demo {
                    summary.remote = summary.remote.saturating_add(1);
                }
                summary.reconnecting = summary.reconnecting.saturating_add(1);
            }
        }
    }
    summary
}

const FORBIDDEN_DEBUG_LEAK_SUBSTRINGS: &[&str] = &[
    "tcp://",
    "unix://",
    "ssh://",
    "pair://",
    "pair-invite/",
    "tcp-auth:",
    "auth_token",
    "/home/",
    "/users/",
    "/tmp/",
    "/var/",
    "/run/",
    "/etc/",
    "c:\\",
];

fn contains_debug_leak_token(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    FORBIDDEN_DEBUG_LEAK_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

fn reject_debug_leak(field: &'static str, value: &str) -> Result<(), HandoffError> {
    if contains_debug_leak_token(value) {
        return Err(HandoffError::InvalidDebugState(format!(
            "field `{field}` contains forbidden endpoint, secret, or path token"
        )));
    }
    Ok(())
}
