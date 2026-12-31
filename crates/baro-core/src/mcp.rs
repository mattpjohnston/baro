//! Opt-in, read-only stdio MCP (Model Context Protocol) domain types, grant verification,
//! redaction helpers, and pure JSON-RPC 2.0 dispatcher (`#47`).
//!
//! Only four allowlisted, local-only, read-only tools are exposed:
//! `baro.diagnose`, `baro.history_summary`, `baro.hardware_sizing`, and `baro.cgroup_top`.
//! Nothing here executes commands, modifies settings or grants, opens network listeners,
//! or contacts remote hosts.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;

use crate::diagnostics::{
    DiagnosticsReport, MAX_DIAGNOSTIC_LOG_ENTRIES, redact_diagnostic_text, safe_target_label,
};
use crate::explain::{ExplainReport, sanitize_inline_text};
use crate::lens::evaluate;
use crate::report_redact::contains_private_or_cmdline_token;
use crate::sizing::{
    CgroupSizingSummary, CgroupSummaryBuilder, Percentiles, RollupEvent, RollupTier,
    SizingQueryInput, SizingReport, SizingWindow, TIER_1M_RETENTION_MS, TIER_5M_RETENTION_MS,
    TIER_10S_RETENTION_MS, cgroup_matches_filter, compute_percentiles, demo_sizing_dataset,
    evaluate_sizing_report,
};
use crate::types::{HealthState, Lens, SystemSnapshot};

/// Supported MCP protocol versions (newest preferred).
pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Default protocol version returned when the client omits or proposes an unsupported version.
pub const MCP_DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

pub const MCP_CAPABILITIES_SCHEMA: &str = "baro.mcp.capabilities.v1";
pub const MCP_DIAGNOSE_SCHEMA: &str = "baro.mcp.diagnose.v1";
pub const MCP_HISTORY_SUMMARY_SCHEMA: &str = "baro.mcp.history_summary.v1";
pub const MCP_HARDWARE_SIZING_SCHEMA: &str = "baro.mcp.hardware_sizing.v1";
pub const MCP_CGROUP_TOP_SCHEMA: &str = "baro.mcp.cgroup_top.v1";
pub const MCP_STATUS_SCHEMA: &str = "baro.mcp.status.v1";
pub const MCP_GRANTS_SCHEMA: &str = "baro.mcp.grants.v1";
pub const MCP_GRANT_CREATED_SCHEMA: &str = "baro.mcp.grant.created.v1";
pub const MCP_GRANT_REVOKED_SCHEMA: &str = "baro.mcp.grant.revoked.v1";

/// Schema version written to `mcp_grants.json`.
pub const MCP_GRANTS_SCHEMA_VERSION: u32 = 1;
/// Maximum number of grant records stored in `mcp_grants.json`.
pub const MAX_MCP_GRANTS: usize = 64;
/// Maximum allowed raw byte length for one NDJSON MCP request line on stdin.
pub const MAX_MCP_REQUEST_BYTES: usize = 64 * 1024;
/// Prefix carried by every generated MCP bearer token.
pub const MCP_TOKEN_PREFIX: &str = "bmcp_";
/// Maximum allowed grant label length in characters.
pub const MAX_MCP_LABEL_CHARS: usize = 48;
/// Minimum allowed grant TTL in seconds (1 minute).
pub const MIN_MCP_TTL_SECS: u64 = 60;
/// Maximum allowed grant TTL in seconds (1 year).
pub const MAX_MCP_TTL_SECS: u64 = 365 * 24 * 60 * 60;
/// Maximum characters accepted in a cgroup filter argument.
pub const MAX_MCP_CGROUP_FILTER_CHARS: usize = 256;
/// Default maximum event count in `baro.history_summary`.
pub const DEFAULT_MCP_MAX_EVENTS: usize = 20;
/// Maximum event count in `baro.history_summary`.
pub const MAX_MCP_EVENTS: usize = 50;
/// Default limit for `baro.cgroup_top`.
pub const DEFAULT_MCP_CGROUP_LIMIT: usize = 10;
/// Maximum limit for `baro.cgroup_top`.
pub const MAX_MCP_CGROUP_LIMIT: usize = 25;
/// Default log entries requested by `baro.diagnose`.
pub const DEFAULT_MCP_DIAGNOSE_LOGS: u16 = 16;
/// 15-minute window duration in milliseconds.
pub const MCP_15M_WINDOW_MS: u64 = 15 * 60 * 1_000;
/// Maximum custom query span in milliseconds (30 days).
pub const MAX_MCP_QUERY_SPAN_MS: u64 = TIER_5M_RETENTION_MS;

/// JSON-RPC 2.0 standard error codes and Baro MCP application codes.
pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32000;
pub const ERR_UNAUTHORIZED: i64 = -32001;
pub const ERR_SCOPE_DENIED: i64 = -32003;

const PROHIBITED_OPERATIONS: &[&str] = &[
    "shell_exec",
    "process_control",
    "settings_write",
    "grant_mutation",
    "remote_host_dial",
    "daemon_autostart",
    "network_listener",
];

// ---------------------------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 (zero external crypto crate needed)
// ---------------------------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Computes the FIPS 180-4 SHA-256 digest of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).saturating_mul(8);
    let mut padded = Vec::with_capacity(data.len().saturating_add(72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let (blocks, _) = padded.as_chunks::<64>();
    for block in blocks {
        let mut schedule = [0_u32; 64];
        let (words, _) = block.as_chunks::<4>();
        for (slot, chunk) in schedule.iter_mut().take(16).zip(words) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let w15 = schedule.get(i - 15).copied().unwrap_or(0);
            let w2 = schedule.get(i - 2).copied().unwrap_or(0);
            let w16 = schedule.get(i - 16).copied().unwrap_or(0);
            let w7 = schedule.get(i - 7).copied().unwrap_or(0);
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            if let Some(dst) = schedule.get_mut(i) {
                *dst = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
            }
        }

        let [
            mut ra,
            mut rb,
            mut rc,
            mut rd,
            mut re,
            mut rf,
            mut rg,
            mut rh,
        ] = state;
        for (ki, wi) in SHA256_K.iter().copied().zip(schedule.iter().copied()) {
            let s1 = re.rotate_right(6) ^ re.rotate_right(11) ^ re.rotate_right(25);
            let ch = (re & rf) ^ ((!re) & rg);
            let temp1 = rh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = ra.rotate_right(2) ^ ra.rotate_right(13) ^ ra.rotate_right(22);
            let maj = (ra & rb) ^ (ra & rc) ^ (rb & rc);
            let temp2 = s0.wrapping_add(maj);

            rh = rg;
            rg = rf;
            rf = re;
            re = rd.wrapping_add(temp1);
            rd = rc;
            rc = rb;
            rb = ra;
            ra = temp1.wrapping_add(temp2);
        }

        let [h0, h1, h2, h3, h4, h5, h6, h7] = state;
        state = [
            h0.wrapping_add(ra),
            h1.wrapping_add(rb),
            h2.wrapping_add(rc),
            h3.wrapping_add(rd),
            h4.wrapping_add(re),
            h5.wrapping_add(rf),
            h6.wrapping_add(rg),
            h7.wrapping_add(rh),
        ];
    }

    let mut out = [0_u8; 32];
    let (out_words, _) = out.as_chunks_mut::<4>();
    for (word, dst) in state.iter().zip(out_words) {
        *dst = word.to_be_bytes();
    }
    out
}

/// Encodes raw bytes as lowercase hexadecimal.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Decodes lowercase or uppercase ASCII hexadecimal into bytes.
#[must_use]
pub fn hex_decode(raw: &str) -> Option<Vec<u8>> {
    if !raw.len().is_multiple_of(2) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    let (pairs, _) = raw.as_bytes().as_chunks::<2>();
    for &[hi, lo] in pairs {
        let hi_val = hex_nibble(hi)?;
        let lo_val = hex_nibble(lo)?;
        out.push((hi_val << 4) | lo_val);
    }
    Some(out)
}

/// Converts a single ASCII hexadecimal digit byte into its `0..=15` nibble value.
#[must_use]
pub const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Computes the lowercase hex SHA-256 digest of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256(data))
}

/// Hashes `salt_bytes || token.as_bytes()` using SHA-256 and returns lowercase hex.
#[must_use]
pub fn hash_mcp_token(salt_bytes: &[u8], token: &str) -> String {
    let mut buf = Vec::with_capacity(salt_bytes.len().saturating_add(token.len()));
    buf.extend_from_slice(salt_bytes);
    buf.extend_from_slice(token.as_bytes());
    sha256_hex(&buf)
}

// ---------------------------------------------------------------------------------------------
// Allowlisted MCP tool catalog
// ---------------------------------------------------------------------------------------------

/// The four strictly read-only, local-only tools exposed by `baro mcp serve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum McpTool {
    #[serde(rename = "baro.diagnose")]
    Diagnose,
    #[serde(rename = "baro.history_summary")]
    HistorySummary,
    #[serde(rename = "baro.hardware_sizing")]
    HardwareSizing,
    #[serde(rename = "baro.cgroup_top")]
    CgroupTop,
}

impl McpTool {
    /// Complete ordered allowlist of read-only MCP tools.
    pub const ALL: [Self; 4] = [
        Self::Diagnose,
        Self::HistorySummary,
        Self::HardwareSizing,
        Self::CgroupTop,
    ];

    /// Canonical MCP tool name (`baro.*`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Diagnose => "baro.diagnose",
            Self::HistorySummary => "baro.history_summary",
            Self::HardwareSizing => "baro.hardware_sizing",
            Self::CgroupTop => "baro.cgroup_top",
        }
    }

    /// Short CLI key accepted by `baro mcp grant create --tools`.
    #[must_use]
    pub const fn short_key(self) -> &'static str {
        match self {
            Self::Diagnose => "diagnose",
            Self::HistorySummary => "history_summary",
            Self::HardwareSizing => "hardware_sizing",
            Self::CgroupTop => "cgroup_top",
        }
    }

    /// Human-readable short title for TUI and GUI scope toggles.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Diagnose => "Diagnose",
            Self::HistorySummary => "History summary",
            Self::HardwareSizing => "Hardware sizing",
            Self::CgroupTop => "Cgroup top",
        }
    }

    /// Parses either full (`baro.diagnose`) or short (`diagnose`) tool names.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        Self::ALL
            .into_iter()
            .find(|t| t.name() == trimmed || t.short_key() == trimmed)
    }

    /// Concise tool description advertised in `tools/list`.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Diagnose => {
                "Read-only local daemon/sensor diagnostics plus deterministic 1-line workload bottleneck verdict (redacted)."
            }
            Self::HistorySummary => {
                "Read-only bounded 15m/48h/7d/30d (or custom range) telemetry percentile summary and recent pressure events (redacted)."
            }
            Self::HardwareSizing => {
                "Read-only hardware headroom and upgrade sizing report backed by local SQLite rollups (redacted)."
            }
            Self::CgroupTop => {
                "Read-only top active leaf cgroups by CPU, memory, I/O, or OOM count capturing short-lived bursts (redacted)."
            }
        }
    }

    /// JSON Schema for tool arguments (`additionalProperties: false` strictly enforced).
    #[must_use]
    pub fn input_schema(self) -> Value {
        match self {
            Self::Diagnose => json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "max_logs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_DIAGNOSTIC_LOG_ENTRIES,
                        "default": DEFAULT_MCP_DIAGNOSE_LOGS,
                        "description": "Maximum recent redacted daemon log entries to return."
                    }
                }
            }),
            Self::HistorySummary => history_summary_schema(),
            Self::HardwareSizing => hardware_sizing_schema(),
            Self::CgroupTop => cgroup_top_schema(),
        }
    }

    /// MCP tool safety annotations declaring strictly local, read-only behavior.
    #[must_use]
    pub fn annotations(self) -> Value {
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        })
    }

    /// Full tool descriptor object for `tools/list`.
    #[must_use]
    pub fn descriptor(self) -> Value {
        json!({
            "name": self.name(),
            "description": self.description(),
            "inputSchema": self.input_schema(),
            "annotations": self.annotations(),
        })
    }
}

impl fmt::Display for McpTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Converts UI checkbox flags aligned with [`McpTool::ALL`] into the selected tool list.
#[must_use]
pub fn selected_tools_from_flags(flags: [bool; 4]) -> Vec<McpTool> {
    McpTool::ALL
        .into_iter()
        .zip(flags)
        .filter_map(|(tool, on)| on.then_some(tool))
        .collect()
}

/// Parses a comma-separated list of MCP tools, rejecting empty or unknown entries.
///
/// # Errors
/// Returns an error string describing the invalid or empty tool selection.
pub fn parse_tool_list(raw: &str) -> Result<Vec<McpTool>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tool = McpTool::parse(trimmed)
            .ok_or_else(|| format!("unknown MCP tool `{trimmed}` (expected diagnose, history_summary, hardware_sizing, or cgroup_top)"))?;
        if !out.contains(&tool) {
            out.push(tool);
        }
    }
    if out.is_empty() {
        return Err(String::from("at least one read-only MCP tool is required"));
    }
    out.sort_unstable();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Opt-in scoped grants (hashes only on disk)
// ---------------------------------------------------------------------------------------------

/// Lifecycle status of an MCP grant at evaluation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpGrantStatus {
    Active,
    Expired,
    Revoked,
}

impl McpGrantStatus {
    /// Concise sentence-case label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Expired => "Expired",
            Self::Revoked => "Revoked",
        }
    }
}

/// Persisted grant record stored inside `mcp_grants.json` (contains salt + SHA-256 hash only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpGrantRecord {
    pub id: String,
    pub label: String,
    pub tools: Vec<McpTool>,
    pub token_salt_hex: String,
    pub token_hash_hex: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<u64>,
}

impl McpGrantRecord {
    /// Evaluates grant status against `now_ms`.
    #[must_use]
    pub fn status(&self, now_ms: u64) -> McpGrantStatus {
        if self.revoked_at_ms.is_some() {
            McpGrantStatus::Revoked
        } else if self.expires_at_ms.is_some_and(|exp| now_ms >= exp) {
            McpGrantStatus::Expired
        } else {
            McpGrantStatus::Active
        }
    }

    /// Projects a safe summary omitting salt and token hash.
    #[must_use]
    pub fn summary(&self, now_ms: u64) -> McpGrantSummary {
        McpGrantSummary {
            id: self.id.clone(),
            label: self.label.clone(),
            tools: self.tools.clone(),
            status: self.status(now_ms),
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
            revoked_at_ms: self.revoked_at_ms,
        }
    }

    /// Validates record bounds, non-empty tool list, and hex salt/hash lengths.
    ///
    /// # Errors
    /// Returns a validation error message if any invariant is violated.
    pub fn validate(&self) -> Result<(), String> {
        if self.id.is_empty()
            || self.id.len() > 32
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(String::from("invalid MCP grant id"));
        }
        let _ = sanitize_grant_label(&self.label)?;
        if self.tools.is_empty() || self.tools.len() > McpTool::ALL.len() {
            return Err(String::from(
                "MCP grant must specify between 1 and 4 unique tools",
            ));
        }
        let mut seen = Vec::with_capacity(self.tools.len());
        for t in &self.tools {
            if seen.contains(t) {
                return Err(String::from("MCP grant contains duplicate tool entries"));
            }
            seen.push(*t);
        }
        if hex_decode(&self.token_salt_hex).is_none_or(|s| s.len() != 16) {
            return Err(String::from("MCP grant salt must be 16 hex-encoded bytes"));
        }
        if hex_decode(&self.token_hash_hex).is_none_or(|h| h.len() != 32) {
            return Err(String::from(
                "MCP grant token hash must be 32 hex-encoded bytes",
            ));
        }
        Ok(())
    }
}

/// Non-secret grant view returned by CLI, TUI, and GUI management APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpGrantSummary {
    pub id: String,
    pub label: String,
    pub tools: Vec<McpTool>,
    pub status: McpGrantStatus,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<u64>,
}

/// Validated identity and scope for an authorized MCP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedGrant {
    pub id: String,
    pub label: String,
    pub tools: Vec<McpTool>,
}

/// Why an MCP request was denied authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthError {
    MissingToken,
    InvalidToken,
    Revoked { grant_id: String },
    Expired { grant_id: String },
    StoreUnavailable(String),
}

impl McpAuthError {
    /// Short redacted reason string returned in JSON-RPC errors and `initialize`.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::MissingToken => {
                String::from("Missing MCP grant token (set BARO_MCP_TOKEN or pass --token-file).")
            }
            Self::InvalidToken => String::from("Invalid MCP grant token."),
            Self::Revoked { grant_id } => format!("MCP grant `{grant_id}` has been revoked."),
            Self::Expired { grant_id } => format!("MCP grant `{grant_id}` has expired."),
            Self::StoreUnavailable(msg) => {
                format!(
                    "MCP grants store unavailable: {}",
                    redact_diagnostic_text(msg)
                )
            }
        }
    }
}

impl fmt::Display for McpAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

/// Root document stored in `mcp_grants.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpGrantStore {
    pub schema_version: u32,
    pub grants: Vec<McpGrantRecord>,
}

impl Default for McpGrantStore {
    fn default() -> Self {
        Self {
            schema_version: MCP_GRANTS_SCHEMA_VERSION,
            grants: Vec::new(),
        }
    }
}

impl McpGrantStore {
    /// Validates schema version, grant count cap, unique IDs, and every record.
    ///
    /// # Errors
    /// Returns a descriptive error string when the store cannot be trusted fail-closed.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != MCP_GRANTS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported mcp_grants schema_version {} (supported: {MCP_GRANTS_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.grants.len() > MAX_MCP_GRANTS {
            return Err(format!(
                "mcp_grants.json exceeds maximum of {MAX_MCP_GRANTS} records"
            ));
        }
        let mut ids = Vec::with_capacity(self.grants.len());
        for record in &self.grants {
            record.validate()?;
            if ids.contains(&record.id.as_str()) {
                return Err(format!("duplicate MCP grant id `{}`", record.id));
            }
            ids.push(record.id.as_str());
        }
        Ok(())
    }

    /// Creates a new grant from caller-supplied CSPRNG bytes, storing only salt + SHA-256 hash.
    /// Returns the public summary and the one-time bearer token string.
    ///
    /// # Errors
    /// Rejects full stores, invalid labels, empty tool lists, or out-of-range TTL values.
    // REASON(2026-12-31): Pure deterministic constructor takes explicit CSPRNG salt and token entropy without I/O.
    #[allow(clippy::too_many_arguments)]
    pub fn add_grant_from_entropy(
        &mut self,
        id: String,
        label: &str,
        mut tools: Vec<McpTool>,
        salt: [u8; 16],
        token_secret: [u8; 32],
        created_at_ms: u64,
        ttl_secs: Option<u64>,
    ) -> Result<(McpGrantSummary, String), String> {
        if self.grants.len() >= MAX_MCP_GRANTS {
            return Err(format!(
                "maximum of {MAX_MCP_GRANTS} MCP grants reached; prune inactive grants first"
            ));
        }
        let clean_label = sanitize_grant_label(label)?;
        tools.sort_unstable();
        tools.dedup();
        if tools.is_empty() {
            return Err(String::from("at least one read-only MCP tool is required"));
        }
        let expires_at_ms = match ttl_secs {
            Some(secs) if !(MIN_MCP_TTL_SECS..=MAX_MCP_TTL_SECS).contains(&secs) => {
                return Err(format!(
                    "TTL must be between {MIN_MCP_TTL_SECS} and {MAX_MCP_TTL_SECS} seconds"
                ));
            }
            Some(secs) => Some(created_at_ms.saturating_add(secs.saturating_mul(1_000))),
            None => None,
        };
        if self.grants.iter().any(|g| g.id == id) {
            return Err(format!("grant id `{id}` already exists"));
        }
        let bearer_token = format!("{MCP_TOKEN_PREFIX}{}", hex_encode(&token_secret));
        let record = McpGrantRecord {
            id,
            label: clean_label,
            tools,
            token_salt_hex: hex_encode(&salt),
            token_hash_hex: hash_mcp_token(&salt, &bearer_token),
            created_at_ms,
            expires_at_ms,
            revoked_at_ms: None,
        };
        record.validate()?;
        let summary = record.summary(created_at_ms);
        self.grants.push(record);
        Ok((summary, bearer_token))
    }

    /// Authorizes `token` against all stored grants using constant-time digest comparisons.
    ///
    /// # Errors
    /// Returns [`McpAuthError`] if missing, unknown, revoked, or expired.
    pub fn authorize(
        &self,
        token: Option<&str>,
        now_ms: u64,
    ) -> Result<AuthorizedGrant, McpAuthError> {
        let Some(raw) = token.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(McpAuthError::MissingToken);
        };
        let mut matched: Option<&McpGrantRecord> = None;
        for record in &self.grants {
            let Some(salt) = hex_decode(&record.token_salt_hex) else {
                continue;
            };
            let Some(expected_hash) = hex_decode(&record.token_hash_hex) else {
                continue;
            };
            if expected_hash.len() != 32 {
                continue;
            }
            let mut input = Vec::with_capacity(salt.len().saturating_add(raw.len()));
            input.extend_from_slice(&salt);
            input.extend_from_slice(raw.as_bytes());
            let actual_hash = sha256(&input);
            if bool::from(actual_hash.as_slice().ct_eq(&expected_hash)) {
                matched = Some(record);
            }
        }
        let Some(record) = matched else {
            return Err(McpAuthError::InvalidToken);
        };
        match record.status(now_ms) {
            McpGrantStatus::Active => Ok(AuthorizedGrant {
                id: record.id.clone(),
                label: record.label.clone(),
                tools: record.tools.clone(),
            }),
            McpGrantStatus::Revoked => Err(McpAuthError::Revoked {
                grant_id: record.id.clone(),
            }),
            McpGrantStatus::Expired => Err(McpAuthError::Expired {
                grant_id: record.id.clone(),
            }),
        }
    }

    /// Revokes one grant by ID, returning its updated summary.
    ///
    /// # Errors
    /// Returns an error if no grant matches `grant_id`.
    pub fn revoke(&mut self, grant_id: &str, now_ms: u64) -> Result<McpGrantSummary, String> {
        let trimmed = grant_id.trim();
        let record = self
            .grants
            .iter_mut()
            .find(|g| g.id == trimmed)
            .ok_or_else(|| format!("unknown MCP grant id `{trimmed}`"))?;
        if record.revoked_at_ms.is_none() {
            record.revoked_at_ms = Some(now_ms);
        }
        Ok(record.summary(now_ms))
    }

    /// Revokes every currently active grant, returning the count revoked.
    pub fn revoke_all(&mut self, now_ms: u64) -> usize {
        let mut count = 0_usize;
        for record in &mut self.grants {
            if record.status(now_ms) == McpGrantStatus::Active {
                record.revoked_at_ms = Some(now_ms);
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// Removes revoked and expired grant records, returning the count removed.
    pub fn prune_inactive(&mut self, now_ms: u64) -> usize {
        let before = self.grants.len();
        self.grants
            .retain(|g| g.status(now_ms) == McpGrantStatus::Active);
        before.saturating_sub(self.grants.len())
    }

    /// Returns safe summaries for all stored grants.
    #[must_use]
    pub fn summaries(&self, now_ms: u64) -> Vec<McpGrantSummary> {
        self.grants.iter().map(|g| g.summary(now_ms)).collect()
    }

    /// Number of currently active grants.
    #[must_use]
    pub fn active_count(&self, now_ms: u64) -> usize {
        self.grants
            .iter()
            .filter(|g| g.status(now_ms) == McpGrantStatus::Active)
            .count()
    }
}

/// Sanitizes and validates a user-supplied MCP grant label.
///
/// # Errors
/// Rejects empty or control/escape-only labels.
pub fn sanitize_grant_label(raw: &str) -> Result<String, String> {
    let cleaned = sanitize_inline_text(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Err(String::from("grant label must not be empty"));
    }
    let count = trimmed.chars().count();
    if count > MAX_MCP_LABEL_CHARS {
        return Err(format!(
            "grant label must be at most {MAX_MCP_LABEL_CHARS} characters"
        ));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------------------------
// Strict redaction helpers shared across all 4 MCP tools
// ---------------------------------------------------------------------------------------------

const SENSITIVE_SEG_KEYWORDS: &[&str] = &[
    "token",
    "secret",
    "pass",
    "key",
    "auth",
    "bearer",
    "cookie",
    "jwt",
    "session",
    "uid",
    "acct",
    "account",
    "api_key",
    "apikey",
    "credential",
    "cred",
];

const SECRET_SEG_PREFIXES: &[&str] =
    &["sk-", "ghp_", "gho_", "ghs_", "ghu_", "xox", "akia", "aws_"];

/// Redacts private identifiers, UIDs, session scopes, secrets, pod UIDs, and long hex hashes
/// from a cgroup v2 path while keeping structural systemd slice/service names legible.
#[must_use]
pub fn redact_cgroup_path(raw: &str) -> String {
    let clean = sanitize_inline_text(raw);
    if clean.is_empty() {
        return String::new();
    }
    let leading_slash = clean.starts_with('/');
    let mut parts = Vec::new();
    for seg in clean.split('/').filter(|s| !s.is_empty()) {
        parts.push(redact_cgroup_segment(seg));
    }
    let mut joined = if leading_slash {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    };
    if joined.chars().count() > 160 {
        joined = joined.chars().take(159).collect();
        joined.push('…');
    }
    joined
}

fn redact_cgroup_segment(seg: &str) -> String {
    let lower = seg.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("user-")
        && let Some(digits) = rest.strip_suffix(".slice")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return String::from("user-[uid].slice");
    }
    if lower.starts_with("session-")
        && std::path::Path::new(&lower)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("scope"))
    {
        return String::from("session-[id].scope");
    }
    if lower.starts_with("pod")
        && (lower.contains('_') || lower.contains('-'))
        && looks_like_uid(&lower)
    {
        return String::from("pod-[uid]");
    }
    if seg.contains('=') {
        return String::from("[redacted]");
    }
    if SECRET_SEG_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return String::from("[redacted]");
    }
    if SENSITIVE_SEG_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return String::from("[redacted]");
    }
    if looks_like_uuid(&lower)
        || looks_like_long_hex(&lower)
        || contains_private_or_cmdline_token(seg)
    {
        return String::from("[redacted]");
    }
    if let Some((prefix, _instance)) = seg.split_once('@') {
        let suffix = seg.rsplit_once('.').map_or("", |(_, ext)| match ext {
            "service" | "scope" | "slice" => ext,
            _ => "",
        });
        let safe_prefix = if SENSITIVE_SEG_KEYWORDS
            .iter()
            .any(|kw| prefix.to_ascii_lowercase().contains(kw))
        {
            "[redacted]"
        } else {
            prefix
        };
        if suffix.is_empty() {
            return format!("{safe_prefix}@[id]");
        }
        return format!("{safe_prefix}@[id].{suffix}");
    }
    seg.to_owned()
}

fn looks_like_uid(lower: &str) -> bool {
    let hex_count = lower.bytes().filter(u8::is_ascii_hexdigit).count();
    hex_count >= 12
}

fn looks_like_uuid(lower: &str) -> bool {
    let stripped = lower
        .trim_end_matches(".scope")
        .trim_end_matches(".service")
        .trim_end_matches(".slice");
    let parts: Vec<&str> = stripped.split('-').collect();
    parts.len() == 5
        && parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn looks_like_long_hex(lower: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok.len() >= 12 && tok.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Matches an MCP cgroup filter strictly against the redacted cgroup path so callers
/// cannot probe or recover redacted UIDs, session IDs, or secrets character by character.
#[must_use]
pub fn mcp_cgroup_matches_filter(raw_path: &str, filter: &str) -> bool {
    cgroup_matches_filter(&redact_cgroup_path(raw_path), filter)
}

fn is_mac_like_nic_core(core_lower: &str) -> bool {
    (core_lower.starts_with("enx") || core_lower.starts_with("wlx"))
        && core_lower.len() == 15
        && core_lower.bytes().skip(3).all(|b| b.is_ascii_hexdigit())
}

fn is_cgroup_unit_token(core_lower: &str) -> bool {
    std::path::Path::new(core_lower)
        .extension()
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("slice")
                || ext.eq_ignore_ascii_case("scope")
                || ext.eq_ignore_ascii_case("service")
        })
}

fn trim_outer_punct(word: &str) -> (&str, &str, &str) {
    let is_punct = |c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':' | '\'' | '"'
        )
    };
    let lead_len = word
        .char_indices()
        .find(|&(_, c)| !is_punct(c))
        .map_or(word.len(), |(i, _)| i);
    let after_lead = &word[lead_len..];
    let trail_start = after_lead
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_punct(c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    (
        &word[..lead_len],
        &after_lead[..trail_start],
        &after_lead[trail_start..],
    )
}

fn redact_detail_word(word: &str) -> String {
    let (lead, core, trail) = trim_outer_punct(word);
    if core.is_empty() {
        return word.to_owned();
    }
    let lower = core.to_ascii_lowercase();
    let replaced = if core.starts_with('/') {
        redact_cgroup_path(core)
    } else if is_mac_like_nic_core(&lower) {
        String::from("[nic]")
    } else if is_cgroup_unit_token(&lower)
        || lower.starts_with("user-")
        || lower.starts_with("session-")
        || lower.starts_with("pod")
        || core.contains('@')
        || core.contains('=')
        || SECRET_SEG_PREFIXES.iter().any(|p| lower.starts_with(p))
        || SENSITIVE_SEG_KEYWORDS.iter().any(|kw| lower.contains(kw))
        || looks_like_uuid(&lower)
        || looks_like_long_hex(&lower)
        || contains_private_or_cmdline_token(core)
    {
        redact_cgroup_segment(core)
    } else {
        core.to_owned()
    };
    format!("{lead}{replaced}{trail}")
}

fn redact_mcp_rule(rule: &str) -> String {
    let clean = sanitize_inline_text(rule);
    let lower = clean.to_ascii_lowercase();
    let safe_chars = clean.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'.' | b'[' | b']' | b'%' | b'=' | b',' | b'<' | b'>' | b':' | b'+' | b'-'
            )
    });
    let has_sensitive = SECRET_SEG_PREFIXES.iter().any(|p| lower.contains(p))
        || SENSITIVE_SEG_KEYWORDS.iter().any(|kw| lower.contains(kw))
        || looks_like_long_hex(&lower);
    if safe_chars && !has_sensitive {
        clean
    } else {
        redact_mcp_detail(&clean)
    }
}

fn redact_mcp_detail(raw: &str) -> String {
    let clean = sanitize_inline_text(raw);
    let mut parts = Vec::new();
    for seg in clean.split(" · ") {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rebuilt = if trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace) {
            redact_cgroup_path(trimmed)
        } else {
            trimmed
                .split_whitespace()
                .map(redact_detail_word)
                .collect::<Vec<_>>()
                .join(" ")
        };
        if contains_private_or_cmdline_token(&rebuilt) {
            parts.push(redact_diagnostic_text(&rebuilt));
        } else {
            parts.push(rebuilt);
        }
    }
    parts.join(" · ")
}

/// Applies strict MCP redaction to an [`ExplainReport`].
#[must_use]
pub fn redact_explain_report_for_mcp(mut report: ExplainReport) -> ExplainReport {
    report.host_id = safe_target_label(&report.host_id);
    report.os_name = sanitize_inline_text(&report.os_name);
    report.verdict.headline = sanitize_inline_text(&report.verdict.headline);
    report.verdict.detail = redact_mcp_detail(&report.verdict.detail);
    report.verdict.one_line = if report.verdict.detail.is_empty() {
        report.verdict.headline.clone()
    } else {
        format!("{} · {}", report.verdict.headline, report.verdict.detail)
    };
    if let Some(culprit) = &mut report.verdict.culprit {
        if let Some(path) = &culprit.cgroup_path {
            let safe_path = redact_cgroup_path(path);
            safe_path
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or("[redacted]")
                .clone_into(&mut culprit.name);
            culprit.cgroup_path = Some(safe_path);
        } else {
            culprit.name = redact_mcp_detail(&culprit.name);
        }
        culprit.summary = redact_mcp_detail(&culprit.summary);
    }
    if let Some(anomaly) = &mut report.lens_anomaly {
        anomaly.title = sanitize_inline_text(&anomaly.title);
        anomaly.detail = redact_mcp_detail(&anomaly.detail);
    }
    for rule in &mut report.verdict.matched_rules {
        *rule = redact_mcp_rule(rule);
    }
    for u in &mut report.verdict.unknowns {
        *u = redact_mcp_detail(u);
    }
    let one_line_head = report.one_line.split_once(" · ").map_or_else(
        || sanitize_inline_text(&report.one_line),
        |(h, _)| sanitize_inline_text(h),
    );
    let stale_suffix = if report.fresh { "" } else { " (stale)" };
    let clean_head = one_line_head
        .strip_suffix(" (stale)")
        .unwrap_or(&one_line_head);
    let detail_part = if let Some(anomaly) = &report.lens_anomaly
        && anomaly.title == clean_head
    {
        anomaly.detail.as_str()
    } else {
        report.verdict.detail.as_str()
    };
    report.one_line = if detail_part.is_empty() {
        format!("{clean_head}{stale_suffix}")
    } else {
        format!("{clean_head} · {detail_part}{stale_suffix}")
    };
    report
}

/// Builds a demo [`SizingReport`] whose cgroup and event paths are redacted prior to filtering.
#[must_use]
pub fn demo_mcp_sizing_report(
    scenario: crate::sim::SimScenario,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
) -> SizingReport {
    let (host, buckets, mut cgroups, mut events, from_ms, to_ms, tier) =
        demo_sizing_dataset(scenario, window);
    for cg in &mut cgroups {
        cg.path = std::sync::Arc::from(redact_cgroup_path(&cg.path));
    }
    for ev in &mut events {
        ev.cgroup_path = ev.cgroup_path.as_deref().map(redact_cgroup_path);
        ev.detail = redact_mcp_detail(&ev.detail);
    }
    let safe_filter = cgroup_filter.map(str::trim).filter(|s| !s.is_empty());
    let filtered_events: Vec<RollupEvent> = events
        .into_iter()
        .filter(|ev| {
            safe_filter.is_none_or(|pat| {
                ev.cgroup_path
                    .as_deref()
                    .is_some_and(|p| cgroup_matches_filter(p, pat))
            })
        })
        .collect();
    evaluate_sizing_report(SizingQueryInput {
        host: Some(&host),
        window,
        from_ms,
        to_ms,
        tier: Some(tier),
        cgroup_filter: safe_filter,
        buckets: &buckets,
        cgroups: &cgroups,
        precomputed_cgroups: None,
        events: &filtered_events,
        total_event_count: Some(filtered_events.len()),
    })
}

/// Aggregates uncapped demo cgroup summaries filtered strictly against redacted paths.
#[must_use]
pub fn demo_mcp_rollup_cgroups(
    scenario: crate::sim::SimScenario,
    window: SizingWindow,
    cgroup_filter: Option<&str>,
) -> Vec<CgroupSizingSummary> {
    let (_, _, cgroups, _, _, _, _) = demo_sizing_dataset(scenario, window);
    let safe_filter = cgroup_filter.map(str::trim).filter(|s| !s.is_empty());
    let mut map: BTreeMap<String, CgroupSummaryBuilder> = BTreeMap::new();
    for s in cgroups {
        let redacted_path = redact_cgroup_path(&s.path);
        if let Some(pat) = safe_filter
            && !cgroup_matches_filter(&redacted_path, pat)
        {
            continue;
        }
        let acc = map
            .entry(redacted_path.clone())
            .or_insert_with(|| CgroupSummaryBuilder::new(redacted_path));
        acc.observe(
            s.cpu_pct_avg,
            s.mem_current_bytes_max,
            s.mem_peak_bytes_max,
            s.mem_psi_some_avg,
            s.io_read_bps_avg,
            s.io_write_bps_avg,
            s.oom_kills_sum,
        );
    }
    map.into_values()
        .filter_map(CgroupSummaryBuilder::finish)
        .collect()
}

/// Applies strict MCP redaction to a [`SizingReport`].
#[must_use]
pub fn redact_sizing_report_for_mcp(mut report: SizingReport) -> SizingReport {
    if let Some(host) = &mut report.host {
        host.host_id = safe_target_label(&host.host_id);
        host.os_name = sanitize_inline_text(&host.os_name);
        host.cpu_model = sanitize_inline_text(&host.cpu_model);
        host.gpu_name = host.gpu_name.as_deref().map(sanitize_inline_text);
    }
    report.cgroup_filter = report.cgroup_filter.as_deref().map(redact_cgroup_path);
    for cg in &mut report.top_cgroups {
        cg.path = redact_cgroup_path(&cg.path);
    }
    for ev in &mut report.events {
        ev.cgroup_path = ev.cgroup_path.as_deref().map(redact_cgroup_path);
        ev.detail = redact_mcp_detail(&ev.detail);
    }
    report
}

// ---------------------------------------------------------------------------------------------
// Tool parameter & payload schemas
// ---------------------------------------------------------------------------------------------

/// Arguments accepted by `baro.diagnose`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpDiagnoseParams {
    pub max_logs: Option<u16>,
}

impl McpDiagnoseParams {
    /// Validates bounds (`1..=64`) and resolves default log cap.
    ///
    /// # Errors
    /// Rejects zero or above-ceiling `max_logs`.
    pub fn resolved_max_logs(&self) -> Result<u16, String> {
        let value = self.max_logs.unwrap_or(DEFAULT_MCP_DIAGNOSE_LOGS);
        if value == 0 || value > MAX_DIAGNOSTIC_LOG_ENTRIES {
            return Err(format!(
                "max_logs must be between 1 and {MAX_DIAGNOSTIC_LOG_ENTRIES}"
            ));
        }
        Ok(value)
    }
}

/// Response payload returned by `baro.diagnose`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpDiagnosePayload {
    pub schema: String,
    pub read_only: bool,
    pub redacted: bool,
    pub diagnostics: DiagnosticsReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<ExplainReport>,
    pub unknowns: Vec<String>,
}

/// Preset time window accepted by `baro.history_summary`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpHistoryWindow {
    #[serde(rename = "15m")]
    Min15,
    #[serde(rename = "48h")]
    Hours48,
    #[serde(rename = "7d")]
    Days7,
    #[serde(rename = "30d")]
    Days30,
}

impl McpHistoryWindow {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Min15 => "15m",
            Self::Hours48 => "48h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
        }
    }

    #[must_use]
    pub const fn duration_ms(self) -> u64 {
        match self {
            Self::Min15 => MCP_15M_WINDOW_MS,
            Self::Hours48 => TIER_10S_RETENTION_MS,
            Self::Days7 => TIER_1M_RETENTION_MS,
            Self::Days30 => TIER_5M_RETENTION_MS,
        }
    }
}

/// Arguments accepted by `baro.history_summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpHistorySummaryParams {
    pub window: Option<McpHistoryWindow>,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub cgroup: Option<String>,
    pub max_events: Option<usize>,
}

impl McpHistorySummaryParams {
    /// Validates mutual exclusion, span ceiling, cgroup filter, and event cap.
    ///
    /// # Errors
    /// Returns a validation error message when any constraint is violated.
    pub fn validate(&self) -> Result<(), String> {
        validate_cgroup_filter(self.cgroup.as_deref())?;
        if let Some(n) = self.max_events
            && (n == 0 || n > MAX_MCP_EVENTS)
        {
            return Err(format!("max_events must be between 1 and {MAX_MCP_EVENTS}"));
        }
        match (self.window, self.from_ms, self.to_ms) {
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                Err(String::from("window cannot be combined with from_ms/to_ms"))
            }
            (None, Some(from), Some(to)) => validate_custom_range(from, to),
            (None, Some(_), None) | (None, None, Some(_)) => {
                Err(String::from("from_ms and to_ms must be provided together"))
            }
            _ => Ok(()),
        }
    }

    /// Effective event cap (`1..=50`).
    #[must_use]
    pub fn resolved_max_events(&self) -> usize {
        self.max_events
            .unwrap_or(DEFAULT_MCP_MAX_EVENTS)
            .clamp(1, MAX_MCP_EVENTS)
    }

    /// Resolves `(window_label, from_ms, to_ms)` against `now_ms`.
    ///
    /// # Errors
    /// Fails if parameters are invalid.
    pub fn resolve_bounds(&self, now_ms: u64) -> Result<(String, u64, u64), String> {
        self.validate()?;
        if let (Some(from), Some(to)) = (self.from_ms, self.to_ms) {
            return Ok((format!("{from}..{to} ms"), from, to));
        }
        let preset = self.window.unwrap_or(McpHistoryWindow::Min15);
        let from = now_ms.saturating_sub(preset.duration_ms());
        Ok((String::from(preset.as_str()), from, now_ms))
    }
}

/// Metrics block returned by `baro.history_summary`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpHistoryMetrics {
    pub cpu_pct: Option<Percentiles>,
    pub cpu_psi_some_pct: Option<Percentiles>,
    pub memory_used_pct: Option<Percentiles>,
    pub memory_psi_full_pct: Option<Percentiles>,
    pub storage_busy_pct: Option<Percentiles>,
    pub storage_await_ms: Option<Percentiles>,
    pub io_psi_full_pct: Option<Percentiles>,
    pub gpu_util_pct: Option<Percentiles>,
    pub gpu_vram_used_pct: Option<Percentiles>,
    pub oom_kills_total: u64,
    pub gpu_throttled_samples: u64,
}

/// Response payload returned by `baro.history_summary`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpHistorySummaryPayload {
    pub schema: String,
    pub read_only: bool,
    pub redacted: bool,
    pub source: String,
    pub window_label: String,
    pub from_ms: u64,
    pub to_ms: u64,
    pub tier: Option<RollupTier>,
    pub sample_count: usize,
    pub observed_at_ms: u64,
    pub metrics: McpHistoryMetrics,
    pub events: Vec<RollupEvent>,
    pub event_count: usize,
    pub unknowns: Vec<String>,
}

#[derive(Default)]
struct LiveHistoryAccum {
    cpu: Vec<f32>,
    cpu_psi: Vec<f32>,
    mem: Vec<f32>,
    mem_psi: Vec<f32>,
    busy: Vec<f32>,
    await_ms: Vec<f32>,
    io_psi: Vec<f32>,
    gpu_util: Vec<f32>,
    gpu_vram: Vec<f32>,
    oom_kills_total: u64,
    gpu_throttled_samples: u64,
    was_stalled: bool,
    was_throttled: bool,
    events: Vec<RollupEvent>,
}

impl LiveHistoryAccum {
    fn observe(&mut self, snap: &SystemSnapshot, cgroup_filter: Option<&str>) {
        self.cpu.push(snap.cpu.total_pct.value());
        if let Some(p) = snap.cpu.psi {
            self.cpu_psi.push(p.primary_some().value());
        }
        self.mem.push(snap.memory.used_pct.value());
        if let Some(p) = snap.memory.psi {
            self.mem_psi.push(p.full_avg10.value());
        }
        self.busy.push(snap.storage.busy_pct.value());
        self.await_ms.push(snap.storage.await_ms.value());
        if let Some(p) = snap.storage.psi {
            self.io_psi.push(p.full_avg10.value());
        }
        if let Some(max_u) = snap
            .gpus
            .iter()
            .map(|g| g.busy_pct.value())
            .reduce(f32::max)
        {
            self.gpu_util.push(max_u);
        }
        if let Some(max_v) = crate::explain::max_gpu_vram_pct(snap) {
            self.gpu_vram.push(max_v);
        }
        let host_oom = snap.memory.oom_kills_delta.unwrap_or(0);
        let cg_oom: u64 = snap
            .cgroups
            .iter()
            .filter(|cg| {
                cg.is_leaf
                    && cgroup_filter.is_none_or(|pat| mcp_cgroup_matches_filter(&cg.path, pat))
            })
            .map(|cg| cg.oom_kills_delta)
            .sum();
        self.oom_kills_total = self.oom_kills_total.saturating_add(host_oom.max(cg_oom));
        let throttled = snap.gpus.iter().any(|g| g.throttled);
        if throttled {
            self.gpu_throttled_samples = self.gpu_throttled_samples.saturating_add(1);
        }
        self.record_events(snap, host_oom, cg_oom, throttled, cgroup_filter);
    }

    fn record_events(
        &mut self,
        snap: &SystemSnapshot,
        host_oom: u64,
        cg_oom: u64,
        throttled: bool,
        cgroup_filter: Option<&str>,
    ) {
        if host_oom > 0 || cg_oom > 0 {
            let raw_cg_path = snap
                .cgroups
                .iter()
                .find(|cg| {
                    cg.oom_kills_delta > 0
                        && cgroup_filter.is_none_or(|pat| mcp_cgroup_matches_filter(&cg.path, pat))
                })
                .map(|cg| cg.path.as_ref());
            if cgroup_filter.is_none() || raw_cg_path.is_some() {
                self.events.push(RollupEvent {
                    ts_ms: snap.timestamp_ms,
                    kind: String::from("oom_kill"),
                    severity: String::from("stalled"),
                    cgroup_path: raw_cg_path.map(redact_cgroup_path),
                    detail: format!("{} OOM kill(s)", host_oom.max(cg_oom)),
                });
            }
        }
        let eval = evaluate(snap, Lens::General);
        let is_stalled = eval.health == HealthState::Stalled;
        if is_stalled && !self.was_stalled && host_oom == 0 && cg_oom == 0 {
            let banner = crate::explain::banner_verdict(&eval);
            let raw_cg_path = (banner.from_verdict
                && eval.verdict.scope == crate::explain::VerdictScope::Cgroup)
                .then(|| {
                    eval.verdict
                        .culprit
                        .as_ref()
                        .and_then(|c| c.cgroup_path.as_deref())
                })
                .flatten();
            if cgroup_filter.is_none()
                || raw_cg_path.is_some_and(|p| {
                    cgroup_filter.is_none_or(|pat| mcp_cgroup_matches_filter(p, pat))
                })
            {
                self.events.push(RollupEvent {
                    ts_ms: snap.timestamp_ms,
                    kind: String::from("stalled"),
                    severity: String::from("stalled"),
                    cgroup_path: raw_cg_path.map(redact_cgroup_path),
                    detail: redact_mcp_detail(banner.detail),
                });
            }
        }
        self.was_stalled = is_stalled;
        if throttled && !self.was_throttled && cgroup_filter.is_none() {
            self.events.push(RollupEvent {
                ts_ms: snap.timestamp_ms,
                kind: String::from("gpu_throttle"),
                severity: String::from("stalled"),
                cgroup_path: None,
                detail: String::from("GPU thermal or power throttling"),
            });
        }
        self.was_throttled = throttled;
    }
}

/// Builds a redacted 15m summary directly from retained live snapshots.
#[must_use]
pub fn build_live_history_summary(
    snapshots: &[SystemSnapshot],
    from_ms: u64,
    to_ms: u64,
    observed_at_ms: u64,
    cgroup_filter: Option<&str>,
    max_events: usize,
    demo: bool,
) -> McpHistorySummaryPayload {
    let mut accum = LiveHistoryAccum::default();
    let mut sample_count = 0_usize;
    for snap in snapshots
        .iter()
        .filter(|s| s.timestamp_ms >= from_ms && s.timestamp_ms <= to_ms)
    {
        sample_count = sample_count.saturating_add(1);
        accum.observe(snap, cgroup_filter);
    }

    accum.events.reverse();
    let event_count = accum.events.len();
    accum.events.truncate(max_events.clamp(1, MAX_MCP_EVENTS));

    let mut unknowns = Vec::new();
    if sample_count == 0 {
        unknowns.push(String::from("no retained live samples in requested window"));
    }
    if accum.cpu_psi.is_empty() {
        unknowns.push(String::from("CPU PSI unavailable"));
    }
    if accum.gpu_util.is_empty() {
        unknowns.push(String::from("no GPU telemetry"));
    }

    McpHistorySummaryPayload {
        schema: String::from(MCP_HISTORY_SUMMARY_SCHEMA),
        read_only: true,
        redacted: true,
        source: String::from(if demo {
            "demo_simulation"
        } else {
            "live_daemon_ring"
        }),
        window_label: String::from("15m"),
        from_ms,
        to_ms,
        tier: None,
        sample_count,
        observed_at_ms,
        metrics: McpHistoryMetrics {
            cpu_pct: compute_percentiles(&accum.cpu),
            cpu_psi_some_pct: compute_percentiles(&accum.cpu_psi),
            memory_used_pct: compute_percentiles(&accum.mem),
            memory_psi_full_pct: compute_percentiles(&accum.mem_psi),
            storage_busy_pct: compute_percentiles(&accum.busy),
            storage_await_ms: compute_percentiles(&accum.await_ms),
            io_psi_full_pct: compute_percentiles(&accum.io_psi),
            gpu_util_pct: compute_percentiles(&accum.gpu_util),
            gpu_vram_used_pct: compute_percentiles(&accum.gpu_vram),
            oom_kills_total: accum.oom_kills_total,
            gpu_throttled_samples: accum.gpu_throttled_samples,
        },
        events: accum.events,
        event_count,
        unknowns,
    }
}

/// Projects a [`SizingReport`] from SQLite rollups (or demo) into a redacted `baro.mcp.history_summary.v1`.
#[must_use]
pub fn build_rollup_history_summary(
    report: SizingReport,
    observed_at_ms: u64,
    max_events: usize,
    demo: bool,
) -> McpHistorySummaryPayload {
    let redacted = redact_sizing_report_for_mcp(report);
    let mut events = redacted.events;
    let event_count = redacted.event_count;
    events.truncate(max_events.clamp(1, MAX_MCP_EVENTS));
    let mut unknowns = Vec::new();
    if redacted.bucket_count == 0 {
        unknowns.push(String::from(
            "insufficient rollup buckets in requested window",
        ));
    }
    if redacted.gpu.name.is_none() && redacted.gpu.utilization_pct.is_none() {
        unknowns.push(String::from("no GPU telemetry"));
    }
    McpHistorySummaryPayload {
        schema: String::from(MCP_HISTORY_SUMMARY_SCHEMA),
        read_only: true,
        redacted: true,
        source: String::from(if demo {
            "demo_simulation"
        } else {
            "sqlite_rollups"
        }),
        window_label: redacted.window_label,
        from_ms: redacted.from_ms,
        to_ms: redacted.to_ms,
        tier: redacted.tier,
        sample_count: redacted.bucket_count,
        observed_at_ms,
        metrics: McpHistoryMetrics {
            cpu_pct: redacted.cpu.utilization_pct,
            cpu_psi_some_pct: redacted.cpu.psi_some_pct,
            memory_used_pct: redacted.memory.used_pct,
            memory_psi_full_pct: redacted.memory.psi_full_pct,
            storage_busy_pct: redacted.storage.busy_pct,
            storage_await_ms: redacted.storage.await_ms,
            io_psi_full_pct: redacted.storage.io_psi_full_pct,
            gpu_util_pct: redacted.gpu.utilization_pct,
            gpu_vram_used_pct: redacted.gpu.vram_used_pct,
            oom_kills_total: redacted.memory.oom_kills_total,
            gpu_throttled_samples: redacted.gpu.throttled_samples,
        },
        events,
        event_count,
        unknowns,
    }
}

/// Preset rollup windows accepted by `baro.hardware_sizing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpSizingWindow {
    #[serde(rename = "48h")]
    Hours48,
    #[serde(rename = "7d")]
    Days7,
    #[serde(rename = "30d")]
    Days30,
}

impl From<McpSizingWindow> for SizingWindow {
    fn from(value: McpSizingWindow) -> Self {
        match value {
            McpSizingWindow::Hours48 => Self::Hours48,
            McpSizingWindow::Days7 => Self::Days7,
            McpSizingWindow::Days30 => Self::Days30,
        }
    }
}

/// Arguments accepted by `baro.hardware_sizing`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpHardwareSizingParams {
    pub window: Option<McpSizingWindow>,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub cgroup: Option<String>,
}

impl McpHardwareSizingParams {
    /// Resolves a validated [`SizingWindow`].
    ///
    /// # Errors
    /// Rejects conflicting window/range options, inverted bounds, or spans over 30 days.
    pub fn resolve_window(&self) -> Result<SizingWindow, String> {
        validate_cgroup_filter(self.cgroup.as_deref())?;
        match (self.window, self.from_ms, self.to_ms) {
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                Err(String::from("window cannot be combined with from_ms/to_ms"))
            }
            (None, Some(from_ms), Some(to_ms)) => {
                validate_custom_range(from_ms, to_ms)?;
                Ok(SizingWindow::Custom { from_ms, to_ms })
            }
            (None, Some(_), None) | (None, None, Some(_)) => {
                Err(String::from("from_ms and to_ms must be provided together"))
            }
            (Some(preset), None, None) => Ok(preset.into()),
            (None, None, None) => Ok(SizingWindow::Days7),
        }
    }
}

/// Response payload returned by `baro.hardware_sizing`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpHardwareSizingPayload {
    pub schema: String,
    pub read_only: bool,
    pub redacted: bool,
    pub source: String,
    pub observed_at_ms: u64,
    pub sizing: SizingReport,
}

/// Ranking metric accepted by `baro.cgroup_top`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCgroupSort {
    #[default]
    Cpu,
    Memory,
    Io,
    Oom,
}

/// Source window accepted by `baro.cgroup_top`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum McpCgroupWindow {
    #[default]
    #[serde(rename = "live")]
    Live,
    #[serde(rename = "15m")]
    Min15,
    #[serde(rename = "48h")]
    Hours48,
    #[serde(rename = "7d")]
    Days7,
    #[serde(rename = "30d")]
    Days30,
}

impl McpCgroupWindow {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Min15 => "15m",
            Self::Hours48 => "48h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
        }
    }
}

/// Arguments accepted by `baro.cgroup_top`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpCgroupTopParams {
    pub sort: Option<McpCgroupSort>,
    pub limit: Option<usize>,
    pub window: Option<McpCgroupWindow>,
    pub cgroup: Option<String>,
}

impl McpCgroupTopParams {
    /// Validates filter and limit (`1..=25`).
    ///
    /// # Errors
    /// Returns a validation error message on invalid limit or cgroup filter.
    pub fn validate(&self) -> Result<(), String> {
        validate_cgroup_filter(self.cgroup.as_deref())?;
        if let Some(limit) = self.limit
            && (limit == 0 || limit > MAX_MCP_CGROUP_LIMIT)
        {
            return Err(format!(
                "limit must be between 1 and {MAX_MCP_CGROUP_LIMIT}"
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn resolved_limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_MCP_CGROUP_LIMIT)
            .clamp(1, MAX_MCP_CGROUP_LIMIT)
    }
}

/// Single redacted cgroup row returned by `baro.cgroup_top`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCgroupTopEntry {
    pub path: String,
    pub cpu_pct: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_throttled_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_current_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_psi_some_pct: Option<f32>,
    pub io_read_bytes_per_sec: u64,
    pub io_write_bytes_per_sec: u64,
    pub oom_kills: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buckets_seen: Option<u32>,
}

/// Response payload returned by `baro.cgroup_top`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCgroupTopPayload {
    pub schema: String,
    pub read_only: bool,
    pub redacted: bool,
    pub available: bool,
    pub source: String,
    pub window_label: String,
    pub sort: McpCgroupSort,
    pub observed_at_ms: u64,
    pub cgroups: Vec<McpCgroupTopEntry>,
    pub total_matching: usize,
    pub unknowns: Vec<String>,
}

/// Builds a redacted live `baro.cgroup_top.v1` payload from a snapshot.
#[must_use]
pub fn build_live_cgroup_top(
    snapshot: Option<&SystemSnapshot>,
    observed_at_ms: u64,
    sort: McpCgroupSort,
    limit: usize,
    cgroup_filter: Option<&str>,
    demo: bool,
) -> McpCgroupTopPayload {
    let Some(snap) = snapshot else {
        return McpCgroupTopPayload {
            schema: String::from(MCP_CGROUP_TOP_SCHEMA),
            read_only: true,
            redacted: true,
            available: false,
            source: String::from(if demo {
                "demo_simulation"
            } else {
                "unavailable"
            }),
            window_label: String::from("live"),
            sort,
            observed_at_ms,
            cgroups: Vec::new(),
            total_matching: 0,
            unknowns: vec![String::from(
                "local snapshot unavailable (daemon not running)",
            )],
        };
    };

    let mut entries: Vec<McpCgroupTopEntry> = snap
        .cgroups
        .iter()
        .filter(|cg| cg.is_leaf)
        .filter(|cg| cgroup_filter.is_none_or(|pat| mcp_cgroup_matches_filter(&cg.path, pat)))
        .map(|cg| McpCgroupTopEntry {
            path: redact_cgroup_path(&cg.path),
            cpu_pct: cg.cpu_pct.value(),
            cpu_throttled_pct: cg.cpu_throttled_pct.map(crate::types::NonNegF32::value),
            memory_current_bytes: Some(cg.memory_current.as_u64()),
            memory_peak_bytes: cg.memory_peak.map(crate::types::Bytes::as_u64),
            memory_psi_some_pct: cg.memory_psi.map(|p| p.primary_some().value()),
            io_read_bytes_per_sec: cg.io_read_bytes_per_sec,
            io_write_bytes_per_sec: cg.io_write_bytes_per_sec,
            oom_kills: cg.oom_kills_delta,
            buckets_seen: None,
        })
        .collect();

    let available = !snap.cgroups.is_empty();
    let mut unknowns = Vec::new();
    if !available {
        unknowns.push(String::from("cgroup v2 telemetry unavailable on this host"));
    }
    sort_cgroup_entries(&mut entries, sort);
    let total_matching = entries.len();
    entries.truncate(limit.clamp(1, MAX_MCP_CGROUP_LIMIT));
    McpCgroupTopPayload {
        schema: String::from(MCP_CGROUP_TOP_SCHEMA),
        read_only: true,
        redacted: true,
        available,
        source: String::from(if demo {
            "demo_simulation"
        } else {
            "live_snapshot"
        }),
        window_label: String::from("live"),
        sort,
        observed_at_ms,
        cgroups: entries,
        total_matching,
        unknowns,
    }
}

/// Projects uncapped rollup cgroup summaries into a redacted `baro.cgroup_top.v1` payload.
#[must_use]
pub fn build_rollup_cgroup_top(
    cgroups: Vec<CgroupSizingSummary>,
    window_label: &str,
    source: &str,
    observed_at_ms: u64,
    sort: McpCgroupSort,
    limit: usize,
) -> McpCgroupTopPayload {
    let mut entries: Vec<McpCgroupTopEntry> = cgroups
        .into_iter()
        .map(|cg| {
            let mem_peak_bytes = (cg.memory_peak_gib.max(0.0) * 1_073_741_824.0).round() as u64;
            McpCgroupTopEntry {
                path: redact_cgroup_path(&cg.path),
                cpu_pct: cg.cpu_pct.map_or(0.0, |p| p.p95),
                cpu_throttled_pct: None,
                memory_current_bytes: None,
                memory_peak_bytes: Some(mem_peak_bytes),
                memory_psi_some_pct: cg.mem_psi_some_pct.map(|p| p.p95),
                io_read_bytes_per_sec: cg.io_read_bps_avg,
                io_write_bytes_per_sec: cg.io_write_bps_avg,
                oom_kills: cg.oom_kills_total,
                buckets_seen: Some(cg.buckets_seen),
            }
        })
        .collect();
    sort_cgroup_entries(&mut entries, sort);
    let available = !entries.is_empty();
    let total_matching = entries.len();
    entries.truncate(limit.clamp(1, MAX_MCP_CGROUP_LIMIT));
    let mut unknowns = Vec::new();
    if !available {
        unknowns.push(String::from(
            "no cgroup v2 rollups matched the requested window",
        ));
    }
    McpCgroupTopPayload {
        schema: String::from(MCP_CGROUP_TOP_SCHEMA),
        read_only: true,
        redacted: true,
        available,
        source: String::from(source),
        window_label: String::from(window_label),
        sort,
        observed_at_ms,
        cgroups: entries,
        total_matching,
        unknowns,
    }
}

fn sort_cgroup_entries(entries: &mut [McpCgroupTopEntry], sort: McpCgroupSort) {
    entries.sort_by(|a, b| match sort {
        McpCgroupSort::Cpu => b
            .cpu_pct
            .total_cmp(&a.cpu_pct)
            .then_with(|| a.path.cmp(&b.path)),
        McpCgroupSort::Memory => {
            let b_mem = b
                .memory_peak_bytes
                .unwrap_or(0)
                .max(b.memory_current_bytes.unwrap_or(0));
            let a_mem = a
                .memory_peak_bytes
                .unwrap_or(0)
                .max(a.memory_current_bytes.unwrap_or(0));
            b_mem.cmp(&a_mem).then_with(|| a.path.cmp(&b.path))
        }
        McpCgroupSort::Io => b
            .io_read_bytes_per_sec
            .saturating_add(b.io_write_bytes_per_sec)
            .cmp(
                &a.io_read_bytes_per_sec
                    .saturating_add(a.io_write_bytes_per_sec),
            )
            .then_with(|| a.path.cmp(&b.path)),
        McpCgroupSort::Oom => b
            .oom_kills
            .cmp(&a.oom_kills)
            .then_with(|| b.cpu_pct.total_cmp(&a.cpu_pct))
            .then_with(|| a.path.cmp(&b.path)),
    });
}

fn validate_cgroup_filter(filter: Option<&str>) -> Result<(), String> {
    if let Some(pat) = filter {
        if pat.chars().count() > MAX_MCP_CGROUP_FILTER_CHARS {
            return Err(format!(
                "cgroup filter exceeds {MAX_MCP_CGROUP_FILTER_CHARS} characters"
            ));
        }
        if pat.chars().any(char::is_control) {
            return Err(String::from(
                "cgroup filter must not contain control characters",
            ));
        }
    }
    Ok(())
}

fn validate_custom_range(from_ms: u64, to_ms: u64) -> Result<(), String> {
    if from_ms >= to_ms {
        return Err(String::from("from_ms must be earlier than to_ms"));
    }
    if to_ms.saturating_sub(from_ms) > MAX_MCP_QUERY_SPAN_MS {
        return Err(String::from("custom query range must not exceed 30 days"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Pure JSON-RPC 2.0 MCP server dispatcher & bounded NDJSON stdio loop
// ---------------------------------------------------------------------------------------------

/// Actual local backend capabilities advertised inside `initialize`.
// REASON(2026-12-31): Wire JSON capability descriptor exposes four independent boolean sensor flags.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct McpHostCapabilities {
    pub demo_mode: bool,
    pub daemon_reachable: bool,
    pub rollup_db_available: bool,
    pub cgroup_v2_available: bool,
}

/// Abstract backend called by the pure MCP JSON-RPC dispatcher.
pub trait McpBackend {
    fn now_ms(&self) -> u64;
    /// Re-verifies authorization on every request so revocations and expiry apply immediately.
    ///
    /// # Errors
    /// Returns [`McpAuthError`] when unauthorized, revoked, expired, or store unreadable.
    fn authorize(&self) -> Result<AuthorizedGrant, McpAuthError>;
    fn host_capabilities(&self) -> McpHostCapabilities;
    /// # Errors
    /// Returns a human-readable error message.
    fn diagnose(&self, params: &McpDiagnoseParams) -> Result<McpDiagnosePayload, String>;
    /// # Errors
    /// Returns a human-readable error message.
    fn history_summary(
        &self,
        params: &McpHistorySummaryParams,
    ) -> Result<McpHistorySummaryPayload, String>;
    /// # Errors
    /// Returns a human-readable error message.
    fn hardware_sizing(
        &self,
        params: &McpHardwareSizingParams,
    ) -> Result<McpHardwareSizingPayload, String>;
    /// # Errors
    /// Returns a human-readable error message.
    fn cgroup_top(&self, params: &McpCgroupTopParams) -> Result<McpCgroupTopPayload, String>;
}

/// Dispatches one JSON-RPC 2.0 NDJSON line against `backend`.
/// Returns `None` for notifications (requests omitting `"id"`).
#[must_use]
pub fn handle_mcp_line(line: &str, backend: &dyn McpBackend) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Some(jsonrpc_error_line(&Value::Null, ERR_PARSE, "Invalid JSON")),
    };
    let Some(obj) = parsed.as_object() else {
        return Some(jsonrpc_error_line(
            &Value::Null,
            ERR_INVALID_REQUEST,
            "Batch and non-object JSON-RPC requests are not supported",
        ));
    };
    let id = obj.get("id").cloned();
    let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
    let method = obj.get("method").and_then(Value::as_str);
    if jsonrpc != Some("2.0") || method.is_none() {
        let err_id = id.unwrap_or(Value::Null);
        return Some(jsonrpc_error_line(
            &err_id,
            ERR_INVALID_REQUEST,
            "Request must contain jsonrpc=\"2.0\" and string method",
        ));
    }
    let Some(req_id) = id else {
        // Notifications never produce a response.
        return None;
    };
    let Some(method_name) = method else {
        return Some(jsonrpc_error_line(
            &req_id,
            ERR_INVALID_REQUEST,
            "Missing method",
        ));
    };
    let params = obj.get("params");
    Some(dispatch_request(&req_id, method_name, params, backend))
}

fn dispatch_request(
    id: &Value,
    method: &str,
    params: Option<&Value>,
    backend: &dyn McpBackend,
) -> String {
    match method {
        "ping" => jsonrpc_result_line(id, &json!({})),
        "initialize" => handle_initialize(id, params, backend),
        "tools/list" => handle_tools_list(id, backend),
        "tools/call" => handle_tools_call(id, params, backend),
        _ => jsonrpc_error_line(id, ERR_METHOD_NOT_FOUND, "Unsupported MCP method"),
    }
}

fn handle_initialize(id: &Value, params: Option<&Value>, backend: &dyn McpBackend) -> String {
    let requested = params
        .and_then(Value::as_object)
        .and_then(|m| m.get("protocolVersion"))
        .and_then(Value::as_str);
    let protocol_version = requested
        .filter(|v| MCP_PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(MCP_DEFAULT_PROTOCOL_VERSION);
    let mut capabilities = BTreeMap::<String, Value>::new();
    let baro_ext = match backend.authorize() {
        Ok(grant) => {
            let host_caps = backend.host_capabilities();
            let _ = capabilities.insert(String::from("tools"), json!({ "listChanged": false }));
            let permitted: Vec<&str> = grant.tools.iter().copied().map(McpTool::name).collect();
            json!({
                "schema": MCP_CAPABILITIES_SCHEMA,
                "authorized": true,
                "grantId": grant.id,
                "permittedTools": permitted,
                "readOnly": true,
                "redacted": true,
                "localOnly": true,
                "networkListener": false,
                "prohibitedOperations": PROHIBITED_OPERATIONS,
                "host": host_caps,
            })
        }
        Err(err) => json!({
            "schema": MCP_CAPABILITIES_SCHEMA,
            "authorized": false,
            "denialReason": err.message(),
            "permittedTools": [],
            "readOnly": true,
            "redacted": true,
            "localOnly": true,
            "networkListener": false,
            "prohibitedOperations": PROHIBITED_OPERATIONS,
        }),
    };
    let _ = capabilities.insert(String::from("experimental"), json!({ "baro": baro_ext }));
    jsonrpc_result_line(
        id,
        &json!({
            "protocolVersion": protocol_version,
            "capabilities": capabilities,
            "serverInfo": {
                "name": "baro-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }),
    )
}

fn handle_tools_list(id: &Value, backend: &dyn McpBackend) -> String {
    let grant = match backend.authorize() {
        Ok(g) => g,
        Err(err) => {
            return jsonrpc_error_line(id, ERR_UNAUTHORIZED, &err.message());
        }
    };
    let tools: Vec<Value> = grant
        .tools
        .iter()
        .copied()
        .map(McpTool::descriptor)
        .collect();
    jsonrpc_result_line(id, &json!({ "tools": tools }))
}

fn handle_tools_call(id: &Value, params: Option<&Value>, backend: &dyn McpBackend) -> String {
    let grant = match backend.authorize() {
        Ok(g) => g,
        Err(err) => {
            return jsonrpc_error_line(id, ERR_UNAUTHORIZED, &err.message());
        }
    };
    let Some(obj) = params.and_then(Value::as_object) else {
        return jsonrpc_error_line(
            id,
            ERR_INVALID_PARAMS,
            "tools/call requires an object params",
        );
    };
    let Some(raw_name) = obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error_line(id, ERR_INVALID_PARAMS, "tools/call requires string name");
    };
    let Some(tool) = McpTool::parse(raw_name) else {
        return jsonrpc_error_line(id, ERR_METHOD_NOT_FOUND, "Unknown tool");
    };
    if !grant.tools.contains(&tool) {
        return jsonrpc_error_line(
            id,
            ERR_SCOPE_DENIED,
            "Tool is not permitted by this MCP grant",
        );
    }
    let arguments = obj.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !arguments.is_object() {
        return jsonrpc_error_line(
            id,
            ERR_INVALID_PARAMS,
            "Tool arguments must be a JSON object",
        );
    }

    let payload_res: Result<Value, (i64, String)> = match tool {
        McpTool::Diagnose => parse_and_run_diagnose(arguments, backend),
        McpTool::HistorySummary => parse_and_run_history_summary(arguments, backend),
        McpTool::HardwareSizing => parse_and_run_hardware_sizing(arguments, backend),
        McpTool::CgroupTop => parse_and_run_cgroup_top(arguments, backend),
    };
    match payload_res {
        Ok(structured) => {
            let text =
                serde_json::to_string_pretty(&structured).unwrap_or_else(|_| String::from("{}"));
            jsonrpc_result_line(
                id,
                &json!({
                    "content": [{
                        "type": "text",
                        "text": text,
                    }],
                    "structuredContent": structured,
                    "isError": false,
                }),
            )
        }
        Err((code, msg)) => {
            let safe = if code == ERR_INTERNAL {
                redact_diagnostic_text(&msg)
            } else {
                msg
            };
            jsonrpc_error_line(id, code, &safe)
        }
    }
}

fn parse_and_run_diagnose(
    arguments: Value,
    backend: &dyn McpBackend,
) -> Result<Value, (i64, String)> {
    let params: McpDiagnoseParams = serde_json::from_value(arguments).map_err(|_| {
        (
            ERR_INVALID_PARAMS,
            String::from("Invalid arguments for baro.diagnose"),
        )
    })?;
    let _ = params
        .resolved_max_logs()
        .map_err(|e| (ERR_INVALID_PARAMS, e))?;
    let payload = backend.diagnose(&params).map_err(|e| (ERR_INTERNAL, e))?;
    serde_json::to_value(payload)
        .map_err(|_| (ERR_INTERNAL, String::from("Failed to serialize response")))
}

fn parse_and_run_history_summary(
    arguments: Value,
    backend: &dyn McpBackend,
) -> Result<Value, (i64, String)> {
    let params: McpHistorySummaryParams = serde_json::from_value(arguments).map_err(|_| {
        (
            ERR_INVALID_PARAMS,
            String::from("Invalid arguments for baro.history_summary"),
        )
    })?;
    params.validate().map_err(|e| (ERR_INVALID_PARAMS, e))?;
    let payload = backend
        .history_summary(&params)
        .map_err(|e| (ERR_INTERNAL, e))?;
    serde_json::to_value(payload)
        .map_err(|_| (ERR_INTERNAL, String::from("Failed to serialize response")))
}

fn parse_and_run_hardware_sizing(
    arguments: Value,
    backend: &dyn McpBackend,
) -> Result<Value, (i64, String)> {
    let params: McpHardwareSizingParams = serde_json::from_value(arguments).map_err(|_| {
        (
            ERR_INVALID_PARAMS,
            String::from("Invalid arguments for baro.hardware_sizing"),
        )
    })?;
    let _ = params
        .resolve_window()
        .map_err(|e| (ERR_INVALID_PARAMS, e))?;
    let payload = backend
        .hardware_sizing(&params)
        .map_err(|e| (ERR_INTERNAL, e))?;
    serde_json::to_value(payload)
        .map_err(|_| (ERR_INTERNAL, String::from("Failed to serialize response")))
}

fn parse_and_run_cgroup_top(
    arguments: Value,
    backend: &dyn McpBackend,
) -> Result<Value, (i64, String)> {
    let params: McpCgroupTopParams = serde_json::from_value(arguments).map_err(|_| {
        (
            ERR_INVALID_PARAMS,
            String::from("Invalid arguments for baro.cgroup_top"),
        )
    })?;
    params.validate().map_err(|e| (ERR_INVALID_PARAMS, e))?;
    let payload = backend.cgroup_top(&params).map_err(|e| (ERR_INTERNAL, e))?;
    serde_json::to_value(payload)
        .map_err(|_| (ERR_INTERNAL, String::from("Failed to serialize response")))
}

fn jsonrpc_result_line(id: &Value, result: &Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
    .unwrap_or_else(|_| String::from("{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32000,\"message\":\"encode error\"}}"))
}

fn jsonrpc_error_line(id: &Value, code: i64, message: &str) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    }))
    .unwrap_or_else(|_| String::from("{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32000,\"message\":\"encode error\"}}"))
}

/// Outcome of reading one length-bounded NDJSON line from stdin.
enum BoundedLine {
    Eof,
    Line(String),
    TooLarge,
    InvalidUtf8,
}

fn read_bounded_line<R: BufRead + ?Sized>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut overflow = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() && !overflow {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if !overflow {
                if buf.len().saturating_add(pos) > max_bytes {
                    overflow = true;
                } else if let Some(slice) = chunk.get(..pos) {
                    buf.extend_from_slice(slice);
                }
            }
            reader.consume(pos.saturating_add(1));
            break;
        }
        let len = chunk.len();
        if !overflow {
            if buf.len().saturating_add(len) > max_bytes {
                overflow = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(len);
    }
    if overflow {
        return Ok(BoundedLine::TooLarge);
    }
    if buf.ends_with(b"\r") {
        let _ = buf.pop();
    }
    String::from_utf8(buf).map_or(Ok(BoundedLine::InvalidUtf8), |s| Ok(BoundedLine::Line(s)))
}

fn history_summary_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "window": {
                "type": "string",
                "enum": ["15m", "48h", "7d", "30d"],
                "description": "Preset window (mutually exclusive with from_ms/to_ms)."
            },
            "from_ms": {
                "type": "integer",
                "minimum": 0,
                "description": "Custom inclusive range start in Unix milliseconds (requires to_ms)."
            },
            "to_ms": {
                "type": "integer",
                "minimum": 1,
                "description": "Custom inclusive range end in Unix milliseconds (requires from_ms)."
            },
            "cgroup": {
                "type": "string",
                "maxLength": MAX_MCP_CGROUP_FILTER_CHARS,
                "description": "Optional cgroup v2 path filter (substring or * glob)."
            },
            "max_events": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MCP_EVENTS,
                "default": DEFAULT_MCP_MAX_EVENTS,
                "description": "Maximum discrete pressure/OOM/throttle events returned."
            }
        }
    })
}

fn hardware_sizing_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "window": {
                "type": "string",
                "enum": ["48h", "7d", "30d"],
                "description": "Preset rollup window (mutually exclusive with from_ms/to_ms)."
            },
            "from_ms": {
                "type": "integer",
                "minimum": 0,
                "description": "Custom range start in Unix milliseconds (requires to_ms)."
            },
            "to_ms": {
                "type": "integer",
                "minimum": 1,
                "description": "Custom range end in Unix milliseconds (requires from_ms)."
            },
            "cgroup": {
                "type": "string",
                "maxLength": MAX_MCP_CGROUP_FILTER_CHARS,
                "description": "Optional cgroup v2 path filter (substring or * glob)."
            }
        }
    })
}

fn cgroup_top_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "sort": {
                "type": "string",
                "enum": ["cpu", "memory", "io", "oom"],
                "default": "cpu",
                "description": "Ranking metric for returned cgroups."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MCP_CGROUP_LIMIT,
                "default": DEFAULT_MCP_CGROUP_LIMIT,
                "description": "Maximum number of cgroups returned."
            },
            "window": {
                "type": "string",
                "enum": ["live", "15m", "48h", "7d", "30d"],
                "default": "live",
                "description": "Source window for cgroup metrics."
            },
            "cgroup": {
                "type": "string",
                "maxLength": MAX_MCP_CGROUP_FILTER_CHARS,
                "description": "Optional cgroup v2 path filter (substring or * glob)."
            }
        }
    })
}

/// Runs the bounded NDJSON JSON-RPC 2.0 MCP stdio loop until EOF.
///
/// # Errors
/// Returns any underlying stdin/stdout I/O error.
pub fn serve_mcp_stdio<R: BufRead + ?Sized, W: Write + ?Sized>(
    reader: &mut R,
    writer: &mut W,
    backend: &dyn McpBackend,
) -> io::Result<()> {
    loop {
        let response = match read_bounded_line(reader, MAX_MCP_REQUEST_BYTES)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLarge => Some(jsonrpc_error_line(
                &Value::Null,
                ERR_INVALID_REQUEST,
                "Request exceeds 64 KiB line limit",
            )),
            BoundedLine::InvalidUtf8 => Some(jsonrpc_error_line(
                &Value::Null,
                ERR_PARSE,
                "Request is not valid UTF-8",
            )),
            BoundedLine::Line(line) => handle_mcp_line(&line, backend),
        };
        if let Some(resp) = response {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}
