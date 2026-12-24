//! Pure validated domain contracts for post-quantum pairing, access grants, fail-closed
//! `device-policy.jsonc` parsing, and the single connection supervisor (`#30`, `#24`).

use std::fmt;
use std::hint::black_box;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::hosts::Endpoint;
use crate::types::{DomainError, HostId};

const MAX_RELAY_URL_BYTES: usize = 512;
const MAX_RETAINED_GAP_MARKERS: usize = 64;

/// Strips ANSI terminal escape sequences, control characters, and Unicode bidirectional
/// override/isolate controls from untrusted remote labels or error strings so they cannot
/// spoof SAS verification codes or inject terminal commands.
#[must_use]
pub fn sanitize_untrusted_display_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut chars = raw.chars().peekable();
    let mut count = 0_usize;
    let mut prev_space = true;

    while let Some(ch) = chars.next() {
        if count >= max_chars {
            break;
        }
        if ch == '\x1b' {
            skip_ansi_escape(&mut chars);
            continue;
        }
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') && !prev_space {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        out.push(ch);
        count += 1;
        prev_space = false;
    }

    while out.ends_with(' ') {
        let _ = out.pop();
    }
    out
}

fn skip_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            let _ = chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            let _ = chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    let _ = chars.next();
                    break;
                }
            }
        }
        Some(_) => {
            let _ = chars.next();
        }
        None => {}
    }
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

/// Validated 64-character lowercase hex Ed25519 endpoint identifier (`pair-net-helper` `EndpointId`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointIdHex(String);

impl EndpointIdHex {
    /// Validates and canonicalizes a 64-character hexadecimal endpoint ID.
    ///
    /// # Errors
    /// Returns [`DomainError`] if `raw` is not exactly 64 ASCII hex digits.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyIdentifier {
                field: "endpoint_id",
            });
        }
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(DomainError::InvalidIdentifier {
                field: "endpoint_id",
                detail: "must be 64 hexadecimal characters",
            });
        }
        Ok(Self(trimmed.to_ascii_lowercase()))
    }

    /// Full canonical 64-character lowercase hexadecimal ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Short 10-character display prefix suitable for narrow TUI splits and tables.
    #[must_use]
    pub fn short_id(&self) -> &str {
        self.0.get(..10).unwrap_or(&self.0)
    }
}

impl fmt::Debug for EndpointIdHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("EndpointIdHex").field(&self.0).finish()
    }
}

impl fmt::Display for EndpointIdHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for EndpointIdHex {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for EndpointIdHex {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for EndpointIdHex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validated 6-digit Short Authentication String (SAS) derived from the PQ TLS 1.3 EKM.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SasCode([u8; 6]);

impl SasCode {
    /// Parses a 6-digit numeric SAS code (allowing optional whitespace separators like `"123 456"`).
    ///
    /// # Errors
    /// Returns [`DomainError`] if the normalized code is not exactly 6 ASCII decimal digits.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let digits: Vec<u8> = raw
            .bytes()
            .filter(|b| !b.is_ascii_whitespace() && *b != b'-')
            .collect();
        let arr: [u8; 6] = digits
            .try_into()
            .map_err(|_| DomainError::InvalidIdentifier {
                field: "sas_code",
                detail: "must contain exactly 6 decimal digits",
            })?;
        if !arr.iter().all(u8::is_ascii_digit) {
            return Err(DomainError::InvalidIdentifier {
                field: "sas_code",
                detail: "must contain only decimal digits 0-9",
            });
        }
        Ok(Self(arr))
    }

    /// Canonical 6-digit string without spacing (e.g. `"482913"`).
    #[must_use]
    pub fn digits(&self) -> String {
        String::from_utf8(self.0.to_vec()).unwrap_or_default()
    }

    /// Readable grouped display form (e.g. `"482 913"`).
    #[must_use]
    pub fn formatted(&self) -> String {
        let raw = self.digits();
        match (raw.get(..3), raw.get(3..)) {
            (Some(a), Some(b)) => format!("{a} {b}"),
            _ => raw,
        }
    }

    /// Constant-time comparison against a user-supplied SAS string.
    #[must_use]
    pub fn matches(&self, candidate: &str) -> bool {
        let Ok(other) = Self::parse(candidate) else {
            return false;
        };
        let mut diff = 0_u8;
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            diff |= black_box(*a ^ *b);
        }
        black_box(diff) == 0
    }
}

impl fmt::Debug for SasCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SasCode").field(&self.digits()).finish()
    }
}

impl fmt::Display for SasCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.digits())
    }
}

impl Serialize for SasCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.digits())
    }
}

impl<'de> Deserialize<'de> for SasCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Access scope granted to a paired Baro peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessScope {
    /// Default `BaroReadOnly` scope: permits live snapshots and `RequestBackfill`;
    /// forbids `Shutdown`, remote daemon configuration, and local pairing administration.
    #[default]
    #[serde(alias = "baro_read_only")]
    MonitoringReadOnly,
    /// Explicitly granted remote daemon configuration access (never grants local pairing admin).
    #[serde(alias = "baro_remote_config")]
    RemoteConfig,
}

impl AccessScope {
    /// Human-readable sentence-case label shared across GUI, TUI, and CLI.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MonitoringReadOnly => "Monitoring (read-only)",
            Self::RemoteConfig => "Remote config",
        }
    }

    /// Compact label for narrow 58-column TUI tables.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::MonitoringReadOnly => "read-only",
            Self::RemoteConfig => "remote-cfg",
        }
    }

    /// Canonical CLI flag spelling (`monitoring-read-only` | `remote-config`).
    #[must_use]
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::MonitoringReadOnly => "monitoring-read-only",
            Self::RemoteConfig => "remote-config",
        }
    }

    /// Wire scope string expected by `pair-net-helper` (`baro_read_only` | `baro_remote_config`).
    #[must_use]
    pub const fn to_helper_wire_scope(self) -> &'static str {
        match self {
            Self::MonitoringReadOnly => "baro_read_only",
            Self::RemoteConfig => "baro_remote_config",
        }
    }

    /// Parses a wire scope string returned by `pair-net-helper` or persisted Baro grant metadata.
    #[must_use]
    pub fn from_wire_scope(raw: &str) -> Option<Self> {
        match raw.trim() {
            "baro_read_only" | "monitoring_read_only" | "monitoring-read-only" => {
                Some(Self::MonitoringReadOnly)
            }
            "remote_config" | "baro_remote_config" | "remote-config" => Some(Self::RemoteConfig),
            _ => None,
        }
    }

    /// Checks whether this scope permits `capability`.
    ///
    /// Notice: `PeerCapability::LocalPairingAdmin` is NEVER granted to any remote peer, and
    /// `PeerCapability::Shutdown` is always rejected under `MonitoringReadOnly`.
    #[must_use]
    pub const fn permits(self, capability: PeerCapability) -> bool {
        match (self, capability) {
            (
                Self::MonitoringReadOnly,
                PeerCapability::ReadTelemetry | PeerCapability::RequestBackfill,
            )
            | (
                Self::RemoteConfig,
                PeerCapability::ReadTelemetry
                | PeerCapability::RequestBackfill
                | PeerCapability::RemoteConfig,
            ) => true,
            (
                Self::MonitoringReadOnly,
                PeerCapability::RemoteConfig
                | PeerCapability::Shutdown
                | PeerCapability::LocalPairingAdmin,
            )
            | (Self::RemoteConfig, PeerCapability::Shutdown | PeerCapability::LocalPairingAdmin) => {
                false
            }
        }
    }
}

/// Specific capability checked at the `barod` stream and pairing helper boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerCapability {
    /// Receive live telemetry snapshots.
    ReadTelemetry,
    /// Request buffered history backfill.
    RequestBackfill,
    /// Inspect or modify remote daemon recording configuration (`#31`).
    RemoteConfig,
    /// Shut down `barod` (local Unix socket only unless explicitly authorized).
    Shutdown,
    /// Open, confirm, reject, or revoke pairing grants (strictly local UDS/pipe only).
    LocalPairingAdmin,
}

/// Authorized paired peer grant persisted locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerGrant {
    /// Authenticated peer `EndpointId` (64 lowercase hex chars).
    pub peer_id: EndpointIdHex,
    /// Optional human-readable peer device label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Granted access scope (`MonitoringReadOnly` by default).
    #[serde(default)]
    pub scope: AccessScope,
    /// Creation timestamp (Unix seconds).
    pub created_at_unix: u64,
    /// Optional expiration timestamp (Unix seconds). `None` means active until revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<u64>,
    /// Verified remote `HostId` observed from the daemon handshake or pairing invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_host_id: Option<HostId>,
    /// Whether this grant has been explicitly revoked.
    #[serde(default)]
    pub revoked: bool,
}

impl PeerGrant {
    /// Returns `true` when the grant is neither revoked nor expired at `now_unix`.
    #[must_use]
    pub const fn is_active(&self, now_unix: u64) -> bool {
        if self.revoked {
            return false;
        }
        match self.expires_at_unix {
            Some(exp) => now_unix < exp,
            None => true,
        }
    }

    /// Returns `true` when the grant is active at `now_unix` and authorizes `capability`.
    #[must_use]
    pub const fn authorizes(&self, capability: PeerCapability, now_unix: u64) -> bool {
        self.is_active(now_unix) && self.scope.permits(capability)
    }
}

/// Active or pending pairing window shown across GUI, TUI, and CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingSession {
    /// Unique invite identifier assigned by `baro-net-pair`.
    pub invite_id: String,
    /// Out-of-band `pair-invite/1:...` string (only populated on initial `open`; omitted in status listings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_token: Option<String>,
    /// Access scope that will be granted upon local confirmation.
    #[serde(default)]
    pub scope: AccessScope,
    /// Authenticated peer `EndpointId` once a remote joiner has reserved this invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<EndpointIdHex>,
    /// Self-reported label from the joining peer, if provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_label: Option<String>,
    /// 6-digit TLS EKM SAS code once a remote joiner has connected over PQ QUIC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sas_code: Option<SasCode>,
    /// Expiry timestamp (Unix seconds).
    pub expires_at_unix: u64,
    /// Relay URL advertised in this invite, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Optional ANSI QR code when terminal dimensions are sufficient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_text: Option<String>,
    /// Optional diagnostic explaining why QR rendering was skipped (e.g. narrow terminal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_error: Option<String>,
}

impl PairingSession {
    /// Returns `true` when `now_unix >= expires_at_unix`.
    #[must_use]
    pub const fn is_expired(&self, now_unix: u64) -> bool {
        now_unix >= self.expires_at_unix
    }

    /// Returns a copy stripped of out-of-band secret invite/QR material for safe logs or diagnostics.
    #[must_use]
    pub fn redacted(&self) -> Self {
        Self {
            invite_token: None,
            qr_text: None,
            ..self.clone()
        }
    }
}

/// Allowed scope token inside OS-managed `device-policy.jsonc` (shared across Baro & companion tools).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyScope {
    #[serde(alias = "monitoring_read_only")]
    BaroReadOnly,
    #[serde(alias = "baro_remote_config")]
    RemoteConfig,
    OapViewer,
    OapOperator,
    OapWorker,
}

impl PolicyScope {
    /// Maps a [`AccessScope`] to its corresponding [`PolicyScope`].
    #[must_use]
    pub const fn from_access_scope(scope: AccessScope) -> Self {
        match scope {
            AccessScope::MonitoringReadOnly => Self::BaroReadOnly,
            AccessScope::RemoteConfig => Self::RemoteConfig,
        }
    }
}

/// Failure parsing or validating `device-policy.jsonc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyParseError {
    UnterminatedComment,
    InvalidSchema(String),
    InvalidRelayUrl(String),
}

impl fmt::Display for PolicyParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnterminatedComment => {
                f.write_str("unterminated /* ... */ comment in device-policy.jsonc")
            }
            Self::InvalidSchema(msg) => {
                write!(f, "invalid device-policy.jsonc schema or type: {msg}")
            }
            Self::InvalidRelayUrl(msg) => {
                write!(f, "invalid relay url in device-policy.jsonc: {msg}")
            }
        }
    }
}

impl std::error::Error for PolicyParseError {}

/// Fail-closed device pairing policy parsed from OS-protected `device-policy.jsonc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePolicy {
    /// Master switch for remote pairing. Defaults to `false` on any load/parse error.
    pub remote_pairing_enabled: bool,
    /// Allowed grant scopes on this machine.
    #[serde(default = "default_policy_scopes")]
    pub allowed_scopes: Vec<PolicyScope>,
    /// Explicitly opt in to classical TLS on an enterprise outer relay proxy hop only.
    /// Inner E2EE QUIC always enforces strict `X25519MLKEM768`.
    #[serde(default)]
    pub allow_classical_relay_proxy: bool,
    /// Opt-in LAN mDNS discovery during active pairing/LAN sessions.
    #[serde(default)]
    pub allow_lan_mdns: bool,
    /// Optional allowlisted relay URLs (empty permits helper/configured default).
    #[serde(default)]
    pub relay_urls: Vec<String>,
    /// Optional maximum grant TTL enforced on newly issued peer grants.
    #[serde(default)]
    pub max_grant_ttl_secs: Option<u64>,
}

fn default_policy_scopes() -> Vec<PolicyScope> {
    vec![
        PolicyScope::BaroReadOnly,
        PolicyScope::RemoteConfig,
        PolicyScope::OapViewer,
        PolicyScope::OapOperator,
        PolicyScope::OapWorker,
    ]
}

impl DevicePolicy {
    /// Fail-closed disabled policy enforced whenever `device-policy.jsonc` is invalid or tampered.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            remote_pairing_enabled: false,
            allowed_scopes: Vec::new(),
            allow_classical_relay_proxy: false,
            allow_lan_mdns: false,
            relay_urls: Vec::new(),
            max_grant_ttl_secs: None,
        }
    }

    /// Default workstation policy used when no OS-managed `device-policy.jsonc` file is present.
    #[must_use]
    pub fn default_workstation() -> Self {
        Self {
            remote_pairing_enabled: true,
            allowed_scopes: default_policy_scopes(),
            allow_classical_relay_proxy: false,
            allow_lan_mdns: false,
            relay_urls: Vec::new(),
            max_grant_ttl_secs: None,
        }
    }

    /// Parses a JSONC string with strict schema validation (`deny_unknown_fields`).
    ///
    /// # Errors
    /// Returns [`PolicyParseError`] on unterminated comments, malformed JSON, unknown fields,
    /// wrong field types, or invalid relay URLs.
    pub fn parse_jsonc(raw: &str) -> Result<Self, PolicyParseError> {
        let stripped = strip_jsonc_comments(raw)?;
        let policy: Self = serde_json::from_str(&stripped)
            .map_err(|err| PolicyParseError::InvalidSchema(err.to_string()))?;
        for url in &policy.relay_urls {
            validate_relay_url_syntax(url).map_err(PolicyParseError::InvalidRelayUrl)?;
        }
        Ok(policy)
    }

    /// Returns `true` when remote pairing is enabled and `scope` is permitted.
    #[must_use]
    pub fn allows_scope(&self, scope: AccessScope) -> bool {
        self.remote_pairing_enabled
            && self
                .allowed_scopes
                .contains(&PolicyScope::from_access_scope(scope))
    }

    /// Returns `true` when `relay_url` is permitted by `self.relay_urls` (or no allowlist is set).
    #[must_use]
    pub fn allows_relay_url(&self, candidate: &str) -> bool {
        if !self.remote_pairing_enabled {
            return false;
        }
        if self.relay_urls.is_empty() {
            return validate_relay_url_syntax(candidate).is_ok();
        }
        let Ok(norm_cand) = normalize_relay_origin(candidate) else {
            return false;
        };
        self.relay_urls
            .iter()
            .any(|allowed| normalize_relay_origin(allowed).is_ok_and(|norm| norm == norm_cand))
    }

    /// Clamps a requested grant TTL against `max_grant_ttl_secs`, if configured.
    #[must_use]
    pub fn effective_grant_ttl(&self, requested: Option<u64>) -> Option<u64> {
        match (requested, self.max_grant_ttl_secs) {
            (Some(req), Some(max)) => Some(req.min(max)),
            (None, Some(max)) => Some(max),
            (req, None) => req,
        }
    }
}

/// Validates a relay URL (`http://` or `https://` with non-empty host and no query/fragment/control chars).
///
/// # Errors
/// Returns a concise diagnostic string if the URL violates syntax or safety constraints.
pub fn validate_relay_url_syntax(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(String::from("relay url cannot be empty"));
    }
    if trimmed.len() > MAX_RELAY_URL_BYTES {
        return Err(format!(
            "relay url exceeds {MAX_RELAY_URL_BYTES} byte limit"
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '&' | '#'))
    {
        return Err(String::from("relay url contains forbidden characters"));
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| String::from("relay url must use https:// or http:// scheme"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(String::from("relay url must specify a valid host"));
    }
    let (host, port_opt) = split_authority_host_port(authority)?;
    if host.is_empty() {
        return Err(String::from("relay url host cannot be empty"));
    }
    if let Some(port) = port_opt
        && port == 0
    {
        return Err(String::from("relay url port cannot be 0"));
    }
    Ok(())
}

fn split_authority_host_port(authority: &str) -> Result<(&str, Option<u16>), String> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inside, after_close)) = after_open.split_once(']') else {
            return Err(String::from("unclosed IPv6 bracket in relay url"));
        };
        if inside.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(String::from("invalid IPv6 host in relay url"));
        }
        if after_close.is_empty() {
            return Ok((inside, None));
        }
        let Some(port_raw) = after_close.strip_prefix(':') else {
            return Err(String::from("invalid characters after relay url IPv6 host"));
        };
        let port = port_raw
            .parse::<u16>()
            .map_err(|_| String::from("invalid port in relay url"))?;
        return Ok((inside, Some(port)));
    }
    if let Some((host, port_raw)) = authority.rsplit_once(':') {
        let port = port_raw
            .parse::<u16>()
            .map_err(|_| String::from("invalid port in relay url"))?;
        return Ok((host, Some(port)));
    }
    Ok((authority, None))
}

fn normalize_relay_origin(raw: &str) -> Result<String, String> {
    validate_relay_url_syntax(raw)?;
    let trimmed = raw.trim();
    let (scheme, default_port, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https", 443_u16, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", 80_u16, rest)
    } else {
        return Err(String::from("unsupported relay scheme"));
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port_opt) = split_authority_host_port(authority)?;
    let port = port_opt.unwrap_or(default_port);
    Ok(format!("{scheme}://{}:{port}", host.to_ascii_lowercase()))
}

/// Strips `//` line comments and `/* ... */` block comments outside JSON string literals.
///
/// # Errors
/// Returns [`PolicyParseError::UnterminatedComment`] if a `/*` block comment is not closed.
pub fn strip_jsonc_comments(input: &str) -> Result<String, PolicyParseError> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0_usize;
    let mut in_string = false;
    let mut escaped = false;

    while let Some(&b) = bytes.get(idx) {
        if in_string {
            let Some(ch) = input.get(idx..).and_then(|s| s.chars().next()) else {
                return Err(PolicyParseError::UnterminatedComment);
            };
            out.push(ch);
            idx += ch.len_utf8();
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            idx += 1;
            continue;
        }

        if b == b'/' && bytes.get(idx + 1) == Some(&b'/') {
            idx += 2;
            while let Some(&cur) = bytes.get(idx) {
                if cur == b'\n' {
                    break;
                }
                idx += 1;
            }
            continue;
        }

        if b == b'/' && bytes.get(idx + 1) == Some(&b'*') {
            idx += 2;
            let mut closed = false;
            while let Some(&cur) = bytes.get(idx) {
                if cur == b'*' && bytes.get(idx + 1) == Some(&b'/') {
                    idx += 2;
                    closed = true;
                    break;
                }
                if cur == b'\n' {
                    out.push('\n');
                }
                idx += 1;
            }
            if !closed {
                return Err(PolicyParseError::UnterminatedComment);
            }
            continue;
        }

        let Some(ch) = input.get(idx..).and_then(|s| s.chars().next()) else {
            return Err(PolicyParseError::UnterminatedComment);
        };
        out.push(ch);
        idx += ch.len_utf8();
    }

    Ok(out)
}

/// Transport route classes ordered by native preference (`unix://` -> `tailnet/LAN` -> `pair://` -> `ssh://`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    /// Local Unix domain socket on the same host.
    UnixSocket,
    /// Direct Tailscale / LAN TCP path (`$0` relay egress).
    TailnetLan,
    /// Direct hole-punched or LAN PQ QUIC path via `baro-net-pair`.
    PairDirect,
    /// Relayed PQ QUIC path via `baro-net-pair` + `iroh-relay` v3.
    PairRelay,
    /// Non-LAN TCP endpoint.
    TcpOther,
    /// SSH stdio tunnel (`barod --stdio`).
    Ssh,
}

impl RouteKind {
    /// Classifies an [`Endpoint`] into its canonical [`RouteKind`].
    #[must_use]
    pub fn from_endpoint(endpoint: &Endpoint) -> Self {
        match endpoint {
            Endpoint::Unix(_) => Self::UnixSocket,
            Endpoint::Tcp { host, .. } => {
                if Endpoint::is_tailnet_or_lan_host(host) {
                    Self::TailnetLan
                } else {
                    Self::TcpOther
                }
            }
            Endpoint::Pair { relay_url, .. } => {
                if relay_url.is_some() {
                    Self::PairRelay
                } else {
                    Self::PairDirect
                }
            }
            Endpoint::Ssh { .. } => Self::Ssh,
        }
    }

    /// Returns `true` when `self` is strictly preferable to `other` for make-before-break upgrades.
    #[must_use]
    pub const fn is_better_than(self, other: Self) -> bool {
        (self as u8) < (other as u8)
    }

    /// Concise transport label for status views.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::UnixSocket => "unix",
            Self::TailnetLan => "tcp-lan",
            Self::PairDirect => "pair-direct",
            Self::PairRelay => "pair-relay",
            Self::TcpOther => "tcp",
            Self::Ssh => "ssh",
        }
    }
}

/// Transport connectivity state tracked separately from telemetry data freshness (`#24`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportHealth {
    /// Zero outbound connections (idle / sleeping laptop when `always_on == false`).
    Idle,
    /// Host OS suspended; suppresses reconnect storms until wake.
    Suspended,
    /// Probing ordered candidate routes before opening or resuming a stream.
    Probing,
    /// Active stream connected on `active_route`, optionally upgrading to `standby_route`.
    Connected {
        active_route: RouteKind,
        standby_route: Option<RouteKind>,
    },
    /// Connectivity lost; awaiting probe-before-reconnect.
    Reconnecting {
        attempt: u32,
        last_error: Option<String>,
    },
}

/// Telemetry data freshness computed independently of transport connectivity (`#24`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataFreshness {
    /// No sample has been observed yet for this peer.
    NoData,
    /// Latest sample arrived within the configured staleness threshold.
    Fresh { age_ms: u64 },
    /// Latest sample is older than `threshold_ms`, even if the socket appears open.
    Stale { age_ms: u64, threshold_ms: u64 },
}

/// Cause of an explicit unbridged telemetry gap across disconnect, wake, or route switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    Disconnect,
    SystemSuspendWake,
    RouteSwitch,
    BackfillExpired,
}

/// Explicit stale/coverage gap recorded on reconnect or wake so charts never interpolate over silence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleGapMarker {
    pub from_ts_ms: u64,
    pub to_ts_ms: u64,
    pub reason: GapReason,
}

impl StaleGapMarker {
    /// Default recency window (60s) during which a completed gap is surfaced inline in live UI headers.
    pub const RECENT_DISPLAY_WINDOW_MS: u64 = 60_000;

    /// Duration of this unbridged telemetry gap in milliseconds.
    #[must_use]
    pub const fn duration_ms(&self) -> u64 {
        self.to_ts_ms.saturating_sub(self.from_ts_ms)
    }

    /// Returns `true` when this gap ended within `window_ms` of `latest_sample_ts_ms`.
    #[must_use]
    pub const fn is_recent(&self, latest_sample_ts_ms: u64, window_ms: u64) -> bool {
        latest_sample_ts_ms >= self.to_ts_ms
            && latest_sample_ts_ms.saturating_sub(self.to_ts_ms) <= window_ms
    }
}

/// Configuration for [`ConnectionSupervisorState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Laptop-aware default is `false`: stay quiet while suspended or when no viewer is attached.
    pub always_on: bool,
    /// Candidate route classes available for this peer.
    pub candidate_routes: Vec<RouteKind>,
    /// Minimum milliseconds between periodic make-before-break upgrade probes.
    pub upgrade_probe_interval_ms: u64,
    /// Sample age threshold above which telemetry is considered [`DataFreshness::Stale`].
    pub stale_threshold_ms: u64,
    /// Minimum sample timestamp delta across disconnect/wake that records a [`StaleGapMarker`].
    pub gap_threshold_ms: u64,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            always_on: false,
            candidate_routes: vec![
                RouteKind::TailnetLan,
                RouteKind::PairDirect,
                RouteKind::PairRelay,
                RouteKind::Ssh,
            ],
            upgrade_probe_interval_ms: 15_000,
            stale_threshold_ms: 5_000,
            gap_threshold_ms: 3_000,
        }
    }
}

/// Input events driving [`ConnectionSupervisorState::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    /// A viewer or background monitor attached to this peer.
    ConsumerAttached,
    /// All local viewers detached; returns to `Idle` when `always_on == false`.
    ConsumerDetached,
    /// OS entered sleep/suspend; disconnects cleanly without reconnect storms.
    SystemSuspend { now_ms: u64 },
    /// OS woke from sleep/suspend; triggers probe-before-reconnect when wanted.
    SystemWake { now_ms: u64 },
    /// OS network interface or routing table changed.
    NetworkChanged { now_ms: u64 },
    /// Result of probing one candidate route.
    ProbeResult { route: RouteKind, reachable: bool },
    /// Primary transport stream connected on `route`.
    Connected { route: RouteKind, now_ms: u64 },
    /// Primary transport dropped unexpectedly.
    ConnectionLost { now_ms: u64, reason: String },
    /// Make-before-break standby stream succeeded and is ready for cutover.
    StandbyReady { route: RouteKind },
    /// Make-before-break standby stream failed; keep active route intact.
    StandbyFailed { route: RouteKind },
    /// Periodic clock tick for background route-upgrade probing.
    Tick { now_ms: u64 },
    /// Telemetry frame received (either via reconnect backfill or live tick).
    SampleReceived {
        sample_ts_ms: u64,
        now_ms: u64,
        from_backfill: bool,
    },
}

/// Side-effect actions returned by [`ConnectionSupervisorState::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorAction {
    /// Probe candidate routes in exact priority order (last-working-route first).
    ProbeRoutes(Vec<RouteKind>),
    /// Connect primary stream on `route`, requesting backfill since `since_ts_ms`.
    Connect {
        route: RouteKind,
        since_ts_ms: Option<u64>,
    },
    /// Establish parallel standby stream on a strictly better route without dropping the active stream.
    EstablishStandby {
        route: RouteKind,
        since_ts_ms: Option<u64>,
    },
    /// Promote standby route to primary and tear down old route (make-before-break complete).
    PromoteStandby { from: RouteKind, to: RouteKind },
    /// Close active and standby streams cleanly.
    Disconnect,
    /// Record an explicit unbridged stale-gap marker for UI/history rendering.
    RecordGap(StaleGapMarker),
}

/// Pure deterministic single connection supervisor state machine (`#24`).
///
/// Tracks transport health independently from data freshness, probes last-working-route first
/// on reconnect/wake, performs make-before-break upgrades to higher-priority routes, stays quiet
/// on sleeping laptops when `always_on == false`, and emits explicit [`StaleGapMarker`] entries.
#[derive(Debug, Clone)]
pub struct ConnectionSupervisorState {
    config: SupervisorConfig,
    sample_interval_ms: Option<u64>,
    transport_health: TransportHealth,
    consumer_active: bool,
    last_working_route: Option<RouteKind>,
    last_sample_ts_ms: Option<u64>,
    last_sample_observed_ms: Option<u64>,
    pending_gap_reason: Option<GapReason>,
    last_upgrade_probe_ms: Option<u64>,
    reconnect_attempts: u32,
    stale_gaps: Vec<StaleGapMarker>,
}

impl ConnectionSupervisorState {
    /// Creates a new supervisor initialized in [`TransportHealth::Idle`].
    #[must_use]
    pub const fn new(config: SupervisorConfig) -> Self {
        Self {
            config,
            sample_interval_ms: None,
            transport_health: TransportHealth::Idle,
            consumer_active: false,
            last_working_route: None,
            last_sample_ts_ms: None,
            last_sample_observed_ms: None,
            pending_gap_reason: None,
            last_upgrade_probe_ms: None,
            reconnect_attempts: 0,
            stale_gaps: Vec::new(),
        }
    }

    /// Updates the peer's active sampling cadence (from `ServerMessage::Hello { tick_ms, .. }`)
    /// so slower polling intervals never emit false disconnect gaps or false staleness warnings.
    pub const fn set_sample_interval_ms(&mut self, tick_ms: u64) {
        self.sample_interval_ms = Some(tick_ms);
    }

    /// Effective gap detection threshold accounting for the peer's advertised `tick_ms`.
    #[must_use]
    pub const fn effective_gap_threshold_ms(&self) -> u64 {
        let base = self.config.gap_threshold_ms;
        match self.sample_interval_ms {
            Some(tick_ms) => {
                let scaled = tick_ms.saturating_mul(3);
                if scaled > base { scaled } else { base }
            }
            None => base,
        }
    }

    /// Effective sample staleness threshold accounting for the peer's advertised `tick_ms`.
    #[must_use]
    pub const fn effective_stale_threshold_ms(&self) -> u64 {
        let base = self.config.stale_threshold_ms;
        match self.sample_interval_ms {
            Some(tick_ms) => {
                let scaled = tick_ms.saturating_mul(5);
                if scaled > base { scaled } else { base }
            }
            None => base,
        }
    }

    /// Current transport health state (independent of sample freshness).
    #[must_use]
    pub const fn transport_health(&self) -> &TransportHealth {
        &self.transport_health
    }

    /// Whether this supervisor keeps connections alive without an active local consumer.
    #[must_use]
    pub const fn always_on(&self) -> bool {
        self.config.always_on
    }

    /// Last route that successfully carried a live session.
    #[must_use]
    pub const fn last_working_route(&self) -> Option<RouteKind> {
        self.last_working_route
    }

    /// Timestamp of the newest received telemetry snapshot.
    #[must_use]
    pub const fn last_sample_ts_ms(&self) -> Option<u64> {
        self.last_sample_ts_ms
    }

    /// Recorded stale/coverage gap markers (bounded).
    #[must_use]
    pub fn stale_gaps(&self) -> &[StaleGapMarker] {
        &self.stale_gaps
    }

    /// Evaluates data freshness at `now_ms`, strictly independent from [`Self::transport_health`].
    #[must_use]
    pub const fn data_freshness(&self, now_ms: u64) -> DataFreshness {
        let Some(observed_ms) = self.last_sample_observed_ms else {
            return DataFreshness::NoData;
        };
        let threshold_ms = self.effective_stale_threshold_ms();
        let age_ms = now_ms.saturating_sub(observed_ms);
        if age_ms > threshold_ms {
            DataFreshness::Stale {
                age_ms,
                threshold_ms,
            }
        } else {
            DataFreshness::Fresh { age_ms }
        }
    }

    /// Orders candidate routes putting `last_working_route` first, followed by remaining routes
    /// in native preference order (`unix://` -> `tailnet/LAN` -> `pair://` -> `ssh://`).
    #[must_use]
    pub fn ordered_probe_routes(&self) -> Vec<RouteKind> {
        let mut ordered = Vec::with_capacity(self.config.candidate_routes.len());
        if let Some(last) = self.last_working_route
            && self.config.candidate_routes.contains(&last)
        {
            ordered.push(last);
        }
        let mut rest: Vec<RouteKind> = self
            .config
            .candidate_routes
            .iter()
            .copied()
            .filter(|r| !ordered.contains(r))
            .collect();
        rest.sort();
        rest.dedup();
        ordered.extend(rest);
        ordered
    }

    fn better_routes_than(&self, active: RouteKind) -> Vec<RouteKind> {
        let mut better: Vec<RouteKind> = self
            .config
            .candidate_routes
            .iter()
            .copied()
            .filter(|r| r.is_better_than(active))
            .collect();
        better.sort();
        better.dedup();
        better
    }

    const fn wants_connection(&self) -> bool {
        self.consumer_active || self.config.always_on
    }

    /// Advances the supervisor state machine by one [`SupervisorEvent`].
    pub fn step(&mut self, event: SupervisorEvent) -> Vec<SupervisorAction> {
        match event {
            SupervisorEvent::ConsumerAttached => self.handle_attach(),
            SupervisorEvent::ConsumerDetached => self.handle_detach(),
            SupervisorEvent::SystemSuspend { .. } => self.handle_suspend(),
            SupervisorEvent::SystemWake { now_ms } => self.handle_wake(now_ms),
            SupervisorEvent::NetworkChanged { now_ms } => self.handle_network_changed(now_ms),
            SupervisorEvent::ProbeResult { route, reachable } => {
                self.handle_probe_result(route, reachable)
            }
            SupervisorEvent::Connected { route, now_ms } => self.handle_connected(route, now_ms),
            SupervisorEvent::ConnectionLost { now_ms, reason } => {
                self.handle_connection_lost(now_ms, reason)
            }
            SupervisorEvent::StandbyReady { route } => self.handle_standby_ready(route),
            SupervisorEvent::StandbyFailed { route } => self.handle_standby_failed(route),
            SupervisorEvent::Tick { now_ms } => self.handle_tick(now_ms),
            SupervisorEvent::SampleReceived {
                sample_ts_ms,
                now_ms,
                from_backfill,
            } => self.handle_sample_received(sample_ts_ms, now_ms, from_backfill),
        }
    }

    fn handle_attach(&mut self) -> Vec<SupervisorAction> {
        self.consumer_active = true;
        if self.transport_health != TransportHealth::Idle {
            return Vec::new();
        }
        let routes = self.ordered_probe_routes();
        if routes.is_empty() {
            return Vec::new();
        }
        self.transport_health = TransportHealth::Probing;
        vec![SupervisorAction::ProbeRoutes(routes)]
    }

    fn handle_detach(&mut self) -> Vec<SupervisorAction> {
        self.consumer_active = false;
        if self.config.always_on || self.transport_health == TransportHealth::Idle {
            return Vec::new();
        }
        self.transport_health = TransportHealth::Idle;
        vec![SupervisorAction::Disconnect]
    }

    fn handle_suspend(&mut self) -> Vec<SupervisorAction> {
        let was_active = !matches!(
            self.transport_health,
            TransportHealth::Idle | TransportHealth::Suspended
        );
        if self.last_sample_ts_ms.is_some() {
            self.pending_gap_reason = Some(GapReason::SystemSuspendWake);
        }
        self.transport_health = TransportHealth::Suspended;
        if was_active {
            vec![SupervisorAction::Disconnect]
        } else {
            Vec::new()
        }
    }

    fn handle_wake(&mut self, now_ms: u64) -> Vec<SupervisorAction> {
        if self.transport_health != TransportHealth::Suspended {
            return Vec::new();
        }
        if !self.wants_connection() {
            self.transport_health = TransportHealth::Idle;
            return Vec::new();
        }
        self.last_upgrade_probe_ms = Some(now_ms);
        let routes = self.ordered_probe_routes();
        if routes.is_empty() {
            self.transport_health = TransportHealth::Idle;
            return Vec::new();
        }
        self.transport_health = TransportHealth::Probing;
        vec![SupervisorAction::ProbeRoutes(routes)]
    }

    fn handle_network_changed(&mut self, now_ms: u64) -> Vec<SupervisorAction> {
        match self.transport_health {
            TransportHealth::Idle | TransportHealth::Suspended => Vec::new(),
            TransportHealth::Connected { active_route, .. } => {
                self.last_upgrade_probe_ms = Some(now_ms);
                let mut routes = self.better_routes_than(active_route);
                if !routes.contains(&active_route) {
                    routes.push(active_route);
                }
                vec![SupervisorAction::ProbeRoutes(routes)]
            }
            TransportHealth::Probing | TransportHealth::Reconnecting { .. } => {
                let routes = self.ordered_probe_routes();
                if routes.is_empty() {
                    Vec::new()
                } else {
                    self.transport_health = TransportHealth::Probing;
                    vec![SupervisorAction::ProbeRoutes(routes)]
                }
            }
        }
    }

    fn handle_probe_result(&mut self, route: RouteKind, reachable: bool) -> Vec<SupervisorAction> {
        if !reachable {
            return Vec::new();
        }
        match self.transport_health {
            TransportHealth::Probing | TransportHealth::Reconnecting { .. } => {
                vec![SupervisorAction::Connect {
                    route,
                    since_ts_ms: self.last_sample_ts_ms,
                }]
            }
            TransportHealth::Connected {
                active_route,
                standby_route: None,
            } if route.is_better_than(active_route) => {
                self.transport_health = TransportHealth::Connected {
                    active_route,
                    standby_route: Some(route),
                };
                vec![SupervisorAction::EstablishStandby {
                    route,
                    since_ts_ms: self.last_sample_ts_ms,
                }]
            }
            TransportHealth::Idle
            | TransportHealth::Suspended
            | TransportHealth::Connected { .. } => Vec::new(),
        }
    }

    fn handle_connected(&mut self, route: RouteKind, now_ms: u64) -> Vec<SupervisorAction> {
        if self.transport_health == TransportHealth::Suspended || !self.wants_connection() {
            return vec![SupervisorAction::Disconnect];
        }
        self.last_working_route = Some(route);
        self.last_upgrade_probe_ms = Some(now_ms);
        self.reconnect_attempts = 0;
        self.transport_health = TransportHealth::Connected {
            active_route: route,
            standby_route: None,
        };
        Vec::new()
    }

    fn handle_connection_lost(&mut self, _now_ms: u64, reason: String) -> Vec<SupervisorAction> {
        if self.transport_health == TransportHealth::Suspended {
            return Vec::new();
        }
        if !self.wants_connection() {
            self.transport_health = TransportHealth::Idle;
            return Vec::new();
        }
        if self.last_sample_ts_ms.is_some() && self.pending_gap_reason.is_none() {
            self.pending_gap_reason = Some(GapReason::Disconnect);
        }
        self.reconnect_attempts = self.reconnect_attempts.saturating_add(1);
        self.transport_health = TransportHealth::Reconnecting {
            attempt: self.reconnect_attempts,
            last_error: Some(reason),
        };
        let routes = self.ordered_probe_routes();
        if routes.is_empty() {
            Vec::new()
        } else {
            vec![SupervisorAction::ProbeRoutes(routes)]
        }
    }

    fn handle_standby_ready(&mut self, route: RouteKind) -> Vec<SupervisorAction> {
        if let TransportHealth::Connected {
            active_route,
            standby_route: Some(standby),
        } = self.transport_health
            && standby == route
        {
            self.last_working_route = Some(route);
            self.transport_health = TransportHealth::Connected {
                active_route: route,
                standby_route: None,
            };
            return vec![SupervisorAction::PromoteStandby {
                from: active_route,
                to: route,
            }];
        }
        Vec::new()
    }

    fn handle_standby_failed(&mut self, route: RouteKind) -> Vec<SupervisorAction> {
        if let TransportHealth::Connected {
            active_route,
            standby_route: Some(standby),
        } = self.transport_health
            && standby == route
        {
            self.transport_health = TransportHealth::Connected {
                active_route,
                standby_route: None,
            };
        }
        Vec::new()
    }

    fn handle_tick(&mut self, now_ms: u64) -> Vec<SupervisorAction> {
        if let TransportHealth::Connected {
            active_route,
            standby_route: None,
        } = self.transport_health
        {
            let better = self.better_routes_than(active_route);
            if better.is_empty() {
                return Vec::new();
            }
            let due = self.last_upgrade_probe_ms.is_none_or(|prev| {
                now_ms.saturating_sub(prev) >= self.config.upgrade_probe_interval_ms
            });
            if due {
                self.last_upgrade_probe_ms = Some(now_ms);
                return vec![SupervisorAction::ProbeRoutes(better)];
            }
        }
        Vec::new()
    }

    fn handle_sample_received(
        &mut self,
        sample_ts_ms: u64,
        now_ms: u64,
        from_backfill: bool,
    ) -> Vec<SupervisorAction> {
        self.last_sample_observed_ms = Some(now_ms);
        let mut actions = Vec::new();
        if let Some(prev_ts) = self.last_sample_ts_ms
            && sample_ts_ms > prev_ts
        {
            let delta = sample_ts_ms.saturating_sub(prev_ts);
            if delta > self.effective_gap_threshold_ms() {
                let reason = self.pending_gap_reason.take().unwrap_or(if from_backfill {
                    GapReason::BackfillExpired
                } else {
                    GapReason::Disconnect
                });
                let marker = StaleGapMarker {
                    from_ts_ms: prev_ts,
                    to_ts_ms: sample_ts_ms,
                    reason,
                };
                if self.stale_gaps.len() >= MAX_RETAINED_GAP_MARKERS {
                    let _ = self.stale_gaps.remove(0);
                }
                self.stale_gaps.push(marker.clone());
                actions.push(SupervisorAction::RecordGap(marker));
            } else {
                // Backfill or timely sample bridged seamlessly with no gap.
                self.pending_gap_reason = None;
            }
        }
        if self
            .last_sample_ts_ms
            .is_none_or(|prev| sample_ts_ms > prev)
        {
            self.last_sample_ts_ms = Some(sample_ts_ms);
        }
        actions
    }
}
