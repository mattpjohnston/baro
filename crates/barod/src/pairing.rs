//! Process-isolated `baro-net-pair` (`pair-net-helper`) UDS JSON-RPC client, fail-closed OS
//! `device-policy.jsonc` evaluator, and raw bidirectional stream-splicing bridge (`#30`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::SocketAddr;
#[cfg(not(unix))]
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

use baro_core::hosts::MAX_PAIR_DIRECT_ADDRS;
use baro_core::pairing::{
    AccessScope, DevicePolicy, EndpointIdHex, PairingSession, PeerGrant, SasCode,
    sanitize_untrusted_display_text, validate_relay_url_syntax,
};
use baro_core::types::HostId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::{config_dir, lock_config_with_deadline};
use crate::server::default_socket_path;

/// Local stream type spliced by `baro-net-pair` (`UnixStream` on Unix, loopback `TcpStream` on Windows).
#[cfg(unix)]
pub type PairTransportStream = UnixStream;
/// Local stream type spliced by `baro-net-pair` (`UnixStream` on Unix, loopback `TcpStream` on Windows).
#[cfg(not(unix))]
pub type PairTransportStream = TcpStream;

/// Logical service name registered on `baro-net-pair` for framed `barod` telemetry tunneling.
pub const BARO_PAIR_SERVICE_NAME: &str = "baro-telemetry";

/// Logical service name registered on `baro-net-pair` for `BaroRemoteConfig` administration.
pub const BARO_PAIR_ADMIN_SERVICE_NAME: &str = "baro-admin";

const MAX_POLICY_FILE_BYTES: u64 = 1024 * 1024;
const MAX_GRANT_META_BYTES: u64 = 1024 * 1024;
const MAX_HELPER_LINE_BYTES: usize = 64 * 1024;
const MAX_PEER_LABEL_CHARS: usize = 64;
const MAX_REASON_CHARS: usize = 160;
const HELPER_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const HELPER_JOIN_TIMEOUT: Duration = Duration::from_secs(310);
const HELPER_START_TIMEOUT: Duration = Duration::from_secs(5);
/// A healthy Unix connect is immediate, so this only bounds a stalled helper; it leaves room for a
/// heavily loaded host because running out is reported as an error, not as an absent helper.
#[cfg(unix)]
const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(not(unix))]
const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
/// Unix connects allowed in flight at once, which caps the threads and descriptors that a stalled
/// helper can pin.
#[cfg(unix)]
const MAX_CONTROL_CONNECTS: usize = 8;
/// Longest a single `ps` ownership lookup may take, however generous the caller's deadline.
#[cfg(unix)]
const PID_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
const CHILD_POLL_SLICE: Duration = Duration::from_millis(25);
const HELPER_POLL_SLICE: Duration = Duration::from_millis(200);
static PAIR_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
static CONTROL_CONNECTS: AtomicUsize = AtomicUsize::new(0);

/// Result of evaluating an OS-protected `device-policy.jsonc` file with fail-closed semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    /// Safe effective policy (`remote_pairing_enabled == false` whenever `error.is_some()`).
    pub effective: DevicePolicy,
    /// Diagnostic reason when loading or validating the policy failed closed.
    pub error: Option<String>,
    /// Policy file path inspected.
    pub path: PathBuf,
    /// Whether a policy file existed at `path`.
    pub file_present: bool,
}

/// Errors produced by [`PairHelperClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairHelperError {
    /// Pairing helper is unavailable on this OS or `baro-net-pair` is not installed.
    NotSupported(String),
    /// Remote pairing, requested scope, or relay URL is disabled by `device-policy.jsonc`.
    PolicyDisabled(String),
    /// Helper or daemon rejected an unauthorized operation (`403`).
    PermissionDenied(String),
    /// Caller provided invalid arguments (maps to CLI exit code `2`).
    InvalidArgument(String),
    /// Helper returned a non-200 status (e.g. `409` already used, `410` expired, `404`).
    HelperRejected { status: u16, message: String },
    /// Local UDS, process spawn, or wire protocol I/O failure.
    Transport(String),
}

pub(crate) const PERMISSION_DENIED_PREFIXES: &[&str] =
    &["permission denied:", "permission_denied:"];
pub(crate) const POLICY_DISABLED_PREFIXES: &[&str] = &[
    "remote pairing disabled by policy:",
    "pairing disabled by device policy:",
    "permission denied:",
    "permission_denied:",
    "policy_disabled:",
];
const INVALID_ARGUMENT_PREFIXES: &[&str] = &["invalid argument:"];

pub(crate) fn strip_redundant_prefixes(raw: &str, prefixes: &[&str]) -> String {
    let mut cur = raw.trim();
    loop {
        let mut matched = false;
        for prefix in prefixes {
            if let Some(head) = cur.get(..prefix.len())
                && head.eq_ignore_ascii_case(prefix)
            {
                cur = cur.get(prefix.len()..).unwrap_or("").trim_start();
                matched = true;
                break;
            }
        }
        if !matched {
            return cur.to_owned();
        }
    }
}

pub(crate) fn format_prefixed_error(
    f: &mut fmt::Formatter<'_>,
    label: &str,
    raw: &str,
    redundant_prefixes: &[&str],
) -> fmt::Result {
    let inner = strip_redundant_prefixes(raw, redundant_prefixes);
    if inner.is_empty() {
        f.write_str(label)
    } else {
        write!(f, "{label}: {inner}")
    }
}

impl fmt::Display for PairHelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported(msg) => write!(f, "pairing not supported: {msg}"),
            Self::PolicyDisabled(msg) => format_prefixed_error(
                f,
                "pairing disabled by device policy",
                msg,
                POLICY_DISABLED_PREFIXES,
            ),
            Self::PermissionDenied(msg) => {
                format_prefixed_error(f, "permission denied", msg, PERMISSION_DENIED_PREFIXES)
            }
            Self::InvalidArgument(msg) => {
                format_prefixed_error(f, "invalid argument", msg, INVALID_ARGUMENT_PREFIXES)
            }
            Self::HelperRejected { status, message } => {
                write!(f, "pairing helper rejected request ({status}): {message}")
            }
            Self::Transport(msg) => write!(f, "pairing helper transport error: {msg}"),
        }
    }
}

impl std::error::Error for PairHelperError {}

/// High-level availability state reported to GUI, TUI, and CLI without spawning the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PairAvailability {
    /// Helper is installed (or already bound) with zero active outbound network connections.
    Idle,
    /// Helper is running with an active post-quantum QUIC endpoint.
    Online,
    /// `baro-net-pair` is not installed or local UDS helper is unsupported on this platform.
    NotSupported { reason: String },
    /// OS `device-policy.jsonc` disabled pairing or failed closed.
    PolicyDisabled { reason: String },
}

/// Consolidated status snapshot returned by [`PairHelperClient::status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingStatus {
    pub availability: PairAvailability,
    pub policy_enabled: bool,
    pub policy_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_error: Option<String>,
    pub helper_available: bool,
    pub endpoint_online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<EndpointIdHex>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(default)]
    pub grants: Vec<PeerGrant>,
    #[serde(default)]
    pub pending_sessions: Vec<PairingSession>,
}

impl PairingStatus {
    /// Returns `true` when the local pairing helper is supported and enabled by `device-policy.jsonc`.
    #[must_use]
    pub const fn allows_pairing_actions(&self) -> bool {
        matches!(
            self.availability,
            PairAvailability::Idle | PairAvailability::Online
        )
    }
}

/// Parameters for opening a single-use pairing window on the local machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPairingRequest {
    pub scope: AccessScope,
    pub ttl_secs: u64,
    pub grant_ttl_secs: Option<u64>,
    pub host_label: Option<String>,
    pub terminal_cols: Option<usize>,
    pub terminal_rows: Option<usize>,
}

impl Default for OpenPairingRequest {
    fn default() -> Self {
        Self {
            scope: AccessScope::MonitoringReadOnly,
            ttl_secs: 300,
            grant_ttl_secs: None,
            host_label: None,
            terminal_cols: None,
            terminal_rows: None,
        }
    }
}

/// Output returned after opening a local pairing window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPairingOutcome {
    pub session: PairingSession,
    pub host_endpoint_id: EndpointIdHex,
    pub direct_addrs: Vec<String>,
}

/// Parameters for joining a remote host using an out-of-band pairing invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptInviteRequest {
    pub invite: String,
    pub peer_label: Option<String>,
    pub direct_addrs: Vec<String>,
    pub wait_for_decision: bool,
}

/// Result returned when joining a remote host via an invite token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptInviteOutcome {
    pub invite_id: String,
    pub host_endpoint_id: EndpointIdHex,
    pub sas_code: SasCode,
    pub idempotent_retry: bool,
    pub approved: Option<bool>,
    pub scope: Option<AccessScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_addrs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
}

/// Reply returned by `baro-net-pair` `baro.request` capability checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaroHelperReply {
    pub ok: bool,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Configuration for locating `baro-net-pair`, its local control socket/descriptor, and `device-policy.jsonc`.
#[derive(Debug, Clone)]
pub struct PairHelperConfig {
    pub socket_path: PathBuf,
    pub state_dir: PathBuf,
    pub policy_path: PathBuf,
    pub helper_bin: Option<PathBuf>,
    pub relay_url: Option<String>,
    pub relay_auth_token: Option<String>,
    pub relay_ca_cert_der: Option<PathBuf>,
    pub relay_only: bool,
    pub baro_tcp_target: Option<String>,
    pub baro_admin_socket: Option<PathBuf>,
    pub baro_admin_target: Option<String>,
    pub direct_addrs: Vec<String>,
}

impl PairHelperConfig {
    /// Resolves helper configuration from environment variables and platform defaults.
    #[must_use]
    pub fn from_env() -> Self {
        let socket_path = std::env::var_os("BARO_PAIR_HELPER_SOCK")
            .filter(|v| !v.is_empty())
            .map_or_else(default_pair_socket_path, PathBuf::from);
        let state_dir = std::env::var_os("BARO_PAIR_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map_or_else(|| config_dir().join("pair"), PathBuf::from);
        let policy_path = default_policy_path();
        let helper_bin = resolve_helper_binary();
        let relay_url = std::env::var("BARO_PAIR_RELAY_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let relay_auth_token = std::env::var("BARO_PAIR_RELAY_AUTH_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let relay_ca_cert_der = std::env::var_os("BARO_PAIR_RELAY_CA_CERT_DER")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let relay_only = std::env::var("BARO_PAIR_RELAY_ONLY")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        let baro_tcp_target = std::env::var("BARO_PAIR_BARO_TCP_TARGET")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let baro_admin_socket = std::env::var_os("BARO_PAIR_BARO_ADMIN_SOCK")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let baro_admin_target = std::env::var("BARO_PAIR_BARO_ADMIN_TARGET")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let direct_addrs = std::env::var("BARO_PAIR_DIRECT_ADDRS").map_or_default(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        });

        Self {
            socket_path,
            state_dir,
            policy_path,
            helper_bin,
            relay_url,
            relay_auth_token,
            relay_ca_cert_der,
            relay_only,
            baro_tcp_target,
            baro_admin_socket,
            baro_admin_target,
            direct_addrs,
        }
    }

    fn resolved_admin_target(&self) -> Option<String> {
        self.baro_admin_target.clone().or_else(|| {
            self.baro_admin_socket
                .as_deref()
                .map(|p| format!("unix:{}", p.display()))
        })
    }
}

/// Default local UDS path for `baro-net-pair`.
#[must_use]
pub fn default_pair_socket_path() -> PathBuf {
    default_socket_path().with_file_name("baro-net-pair.sock")
}

/// Default OS-protected `device-policy.jsonc` path (overridable via `BARO_DEVICE_POLICY_PATH`).
#[must_use]
pub fn default_policy_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("BARO_DEVICE_POLICY_PATH")
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/Baro/device-policy.jsonc")
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\ProgramData\Baro\device-policy.jsonc")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        PathBuf::from("/etc/baro/device-policy.jsonc")
    }
}

/// Evaluates `device-policy.jsonc` at `path` with strict fail-closed semantics.
///
/// - Missing file: returns [`DevicePolicy::default_workstation`] (`file_present = false`).
/// - Symlink, FIFO/special file, group/world-writable (`mode & 0o022 != 0` on Unix), oversized,
///   unreadable, malformed JSONC, unknown field, or invalid type: returns [`DevicePolicy::disabled`]
///   with `error = Some(...)`.
#[must_use]
pub fn evaluate_policy_file(path: &Path) -> PolicyEvaluation {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => PolicyEvaluation {
            effective: DevicePolicy::default_workstation(),
            error: None,
            path: path.to_path_buf(),
            file_present: false,
        },
        Err(err) => PolicyEvaluation {
            effective: DevicePolicy::disabled(),
            error: Some(format!("unable to inspect policy file: {err}")),
            path: path.to_path_buf(),
            file_present: true,
        },
        Ok(_) => match read_verified_policy_file(path) {
            Ok(effective) => PolicyEvaluation {
                effective,
                error: None,
                path: path.to_path_buf(),
                file_present: true,
            },
            Err(err) => PolicyEvaluation {
                effective: DevicePolicy::disabled(),
                error: Some(err),
                path: path.to_path_buf(),
                file_present: true,
            },
        },
    }
}

fn read_verified_policy_file(path: &Path) -> Result<DevicePolicy, String> {
    let raw = read_verified_regular_file(path, false, MAX_POLICY_FILE_BYTES)?;
    let text = String::from_utf8(raw)
        .map_err(|_| String::from("device-policy.jsonc is not valid UTF-8"))?;
    DevicePolicy::parse_jsonc(&text).map_err(|err| err.to_string())
}

fn read_verified_regular_file(
    path: &Path,
    reject_group_world_read: bool,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let pre = fs::symlink_metadata(path).map_err(|err| format!("metadata failed: {err}"))?;
    if pre.file_type().is_symlink() {
        return Err(String::from("refusing to open symlink"));
    }
    if !pre.file_type().is_file() {
        return Err(String::from("path is not a regular file"));
    }

    let file = open_nofollow_readonly(path)?;
    let handle_meta = file
        .metadata()
        .map_err(|err| format!("fstat failed: {err}"))?;
    if handle_meta.file_type().is_symlink() || !handle_meta.file_type().is_file() {
        return Err(String::from("opened descriptor is not a regular file"));
    }

    #[cfg(unix)]
    {
        let mode = handle_meta.permissions().mode() & 0o777;
        let forbidden = if reject_group_world_read {
            0o077
        } else {
            0o022
        };
        if (mode & forbidden) != 0 {
            return Err(format!("insecure file permissions {mode:#o}"));
        }
    }
    #[cfg(not(unix))]
    let _ = reject_group_world_read;

    if handle_meta.len() > max_bytes {
        return Err(format!("file exceeds maximum size ({max_bytes} bytes)"));
    }

    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|err| format!("read failed: {err}"))?;
    if (buf.len() as u64) > max_bytes {
        return Err(format!("file exceeds maximum size ({max_bytes} bytes)"));
    }
    Ok(buf)
}

fn open_nofollow_readonly(path: &Path) -> Result<File, String> {
    let mut opts = OpenOptions::new();
    let _ = opts.read(true);
    #[cfg(unix)]
    {
        let _ = opts.custom_flags(unix_open_nofollow_flags());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const REPARSE_POINT_FLAG: u32 = 0x0020_0000;
        let _ = opts.custom_flags(REPARSE_POINT_FLAG);
    }
    opts.open(path)
        .map_err(|err| format!("refused or failed to open regular file safely: {err}"))
}

#[cfg(unix)]
const fn unix_open_nofollow_flags() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    const FLAGS: i32 = 0o100_000 | 0o4_000;

    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    const FLAGS: i32 = 0o400_000 | 0o200;

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    const FLAGS: i32 = 0o400_000 | 0o40_000;

    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    const FLAGS: i32 = 0o400_000 | 0o4_000;

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    const FLAGS: i32 = 0x0100 | 0x0004;

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    const FLAGS: i32 = 0;

    FLAGS
}

/// Synchronous local JSON-RPC + stream-splicing client for the process-isolated `baro-net-pair` binary.
#[derive(Debug, Clone)]
pub struct PairHelperClient {
    config: PairHelperConfig,
}

impl PairHelperClient {
    /// Constructs a client from explicit [`PairHelperConfig`].
    #[must_use]
    pub const fn new(config: PairHelperConfig) -> Self {
        Self { config }
    }

    /// Constructs a client using environment overrides and platform defaults.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(PairHelperConfig::from_env())
    }

    /// Returns the configured [`PairHelperConfig`].
    #[must_use]
    pub const fn config(&self) -> &PairHelperConfig {
        &self.config
    }

    /// Evaluates `device-policy.jsonc` with fail-closed semantics.
    #[must_use]
    pub fn evaluate_policy(&self) -> PolicyEvaluation {
        evaluate_policy_file(&self.config.policy_path)
    }

    /// Inspects pairing helper status and active grants WITHOUT spawning the helper when idle.
    ///
    /// # Errors
    /// Returns [`PairHelperError::PermissionDenied`] when the control socket is refused, or
    /// [`PairHelperError::Transport`] when a running helper stalls or returns malformed data.
    pub fn status(&self) -> Result<PairingStatus, PairHelperError> {
        let policy = self.evaluate_policy();
        let policy_path = policy.path.display().to_string();

        if !policy.effective.remote_pairing_enabled {
            return Ok(self.status_when_policy_disabled(&policy, policy_path));
        }

        if let Some(mut conn) = probe_existing_control(&self.config.socket_path)? {
            let wire: HelperStatusWire = send_rpc_on_stream(
                &mut conn.stream,
                conn.auth_token.as_deref(),
                "status",
                serde_json::json!({}),
                HELPER_RPC_TIMEOUT,
                None,
            )?;
            return Ok(self.assemble_live_status(&policy, wire));
        }

        let Some(_) = self.config.helper_bin.as_ref() else {
            return Ok(PairingStatus {
                availability: PairAvailability::NotSupported {
                    reason: String::from("baro-net-pair helper is not installed on this machine"),
                },
                policy_enabled: true,
                policy_path,
                policy_error: None,
                helper_available: false,
                endpoint_online: false,
                endpoint_id: None,
                relay_url: self.config.relay_url.clone(),
                direct_addrs: Vec::new(),
                grants: Vec::new(),
                pending_sessions: Vec::new(),
            });
        };

        let idle_grants = self.load_local_grants(None);
        Ok(PairingStatus {
            availability: PairAvailability::Idle,
            policy_enabled: true,
            policy_path,
            policy_error: None,
            helper_available: true,
            endpoint_online: false,
            endpoint_id: None,
            relay_url: self.config.relay_url.clone(),
            direct_addrs: Vec::new(),
            grants: idle_grants,
            pending_sessions: Vec::new(),
        })
    }

    /// Returns true if persisted `trusted_peers.json` currently contains at least one active grant.
    #[must_use]
    pub fn has_active_persisted_grants(&self) -> bool {
        !self.load_local_grants(None).is_empty()
    }

    /// Records the running `barod` daemon's loopback `RemoteReadOnly` TCP target in a private
    /// file inside `state_dir` (and remembers the preferred port for restarts) so
    /// `baro-net-pair` automatically bridges `baro-telemetry`.
    ///
    /// # Errors
    /// Returns an `io::Error` if `addr` is not a loopback address or the target file cannot be written.
    pub fn record_barod_tcp_target(&self, addr: SocketAddr) -> io::Result<()> {
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "barod pair telemetry target must be a loopback address with non-zero port",
            ));
        }
        let payload = format!("{addr}\n");
        write_private_0600(&self.barod_target_path(), payload.as_bytes())?;
        let _ = write_private_0600(&self.barod_last_port_path(), payload.as_bytes());
        Ok(())
    }

    /// Returns the loopback address most recently bound by `barod` so restarts can rebind the same port.
    #[must_use]
    pub fn preferred_barod_tcp_target(&self) -> Option<SocketAddr> {
        read_loopback_addr_file(&self.barod_last_port_path())
    }

    /// Removes the recorded `barod` loopback target file on daemon shutdown if it still matches `addr`.
    pub fn clear_barod_tcp_target(&self, addr: SocketAddr) {
        if self
            .read_recorded_barod_tcp_target()
            .is_some_and(|saved| saved == addr.to_string())
        {
            let _ = fs::remove_file(self.barod_target_path());
        }
    }

    /// Records the running `barod` daemon's `baro-admin` Unix socket path in `0600` metadata.
    ///
    /// # Errors
    /// Returns an `io::Error` if `admin_sock` is not absolute or the file cannot be written.
    pub fn record_barod_admin_socket(&self, admin_sock: &Path) -> io::Result<()> {
        if !admin_sock.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "barod admin socket path must be absolute",
            ));
        }
        self.record_barod_admin_target(&format!("unix:{}", admin_sock.display()))
    }

    /// Records the running `barod` daemon's canonical `baro-admin` target string
    /// (`unix:/abs/path` or `tcp-auth:<addr>;token_file=<abs_path>`).
    ///
    /// # Errors
    /// Returns an `io::Error` if `admin_target` is invalid or cannot be written.
    pub fn record_barod_admin_target(&self, admin_target: &str) -> io::Result<()> {
        if admin_target.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "barod admin target must not contain NUL bytes",
            ));
        }
        let valid_unix = cfg!(unix)
            && admin_target
                .strip_prefix("unix:")
                .is_some_and(|p| Path::new(p).is_absolute());
        let valid_tcp_auth = admin_target
            .strip_prefix("tcp-auth:")
            .and_then(|rest| rest.split_once(";token_file="))
            .is_some_and(|(addr, token)| {
                addr.parse::<SocketAddr>()
                    .is_ok_and(|a| a.ip().is_loopback() && a.port() != 0)
                    && Path::new(token).is_absolute()
            });
        if !valid_unix && !valid_tcp_auth {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "barod admin target must be unix:<abs> or tcp-auth:<loopback:port>;token_file=<abs>",
            ));
        }
        let payload = format!("{admin_target}\n");
        write_private_0600(&self.barod_admin_target_path(), payload.as_bytes())
    }

    /// Removes the recorded `barod` admin socket path if it still matches `admin_sock`.
    pub fn clear_barod_admin_socket(&self, admin_sock: &Path) {
        self.clear_barod_admin_target(&format!("unix:{}", admin_sock.display()));
    }

    /// Removes the recorded `barod` admin target if it still matches `admin_target`.
    pub fn clear_barod_admin_target(&self, admin_target: &str) {
        if self
            .read_recorded_barod_admin_target()
            .is_some_and(|saved| saved == admin_target)
        {
            let _ = fs::remove_file(self.barod_admin_target_path());
        }
    }

    fn read_recorded_barod_admin_target(&self) -> Option<String> {
        let bytes =
            read_verified_regular_file(&self.barod_admin_target_path(), true, 4_096).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?.trim();
        if text.is_empty() {
            None
        } else {
            Some(text.to_owned())
        }
    }

    /// Reconciles any already-running `baro-net-pair` helper against `new_target` (and optional
    /// configured admin target). Prefers live `service.retarget` so active PQ endpoints stay up
    /// across `barod` self-restarts; falls back to verified helper restart when `service.retarget` fails.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] if reconciliation or startup fails.
    pub fn reconcile_helper_for_target(
        &self,
        new_target: SocketAddr,
    ) -> Result<bool, PairHelperError> {
        let admin_target = self.config.resolved_admin_target();
        self.reconcile_helper_for_admin_target(new_target, admin_target.as_deref())
    }

    /// Reconciles `baro-telemetry` and `baro-admin` Unix socket registrations on `baro-net-pair`.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] if reconciliation or startup fails.
    pub fn reconcile_helper_for_targets(
        &self,
        new_target: SocketAddr,
        admin_socket: Option<&Path>,
    ) -> Result<bool, PairHelperError> {
        let admin_target = admin_socket.map(|sock| format!("unix:{}", sock.display()));
        self.reconcile_helper_for_admin_target(new_target, admin_target.as_deref())
    }

    /// Reconciles `baro-telemetry` and canonical `baro-admin` service registrations on `baro-net-pair`.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] if reconciliation or startup fails.
    pub fn reconcile_helper_for_admin_target(
        &self,
        new_target: SocketAddr,
        admin_target: Option<&str>,
    ) -> Result<bool, PairHelperError> {
        let policy = self.evaluate_policy();
        if !policy.effective.remote_pairing_enabled || self.config.helper_bin.is_none() {
            return Ok(false);
        }
        let target_str = new_target.to_string();
        let admin_owned = admin_target.map(ToOwned::to_owned);
        let _lock = self.acquire_helper_lock_with_deadline(None, None)?;
        if connect_existing_control(&self.config.socket_path).is_ok() {
            let prev_runtime = self.load_helper_runtime();
            let retarget_ok = self
                .retarget_service(BARO_PAIR_SERVICE_NAME, &target_str, "baro_read_telemetry")
                .is_ok()
                && match admin_owned.as_deref() {
                    Some(target) => self
                        .retarget_service(
                            BARO_PAIR_ADMIN_SERVICE_NAME,
                            target,
                            "baro_remote_config",
                        )
                        .is_ok(),
                    None => true,
                };
            if retarget_ok {
                if let Some(mut rt) = prev_runtime {
                    rt.target = Some(target_str);
                    rt.admin_target = admin_owned;
                    let _ = self.save_helper_runtime(&rt);
                }
                return Ok(true);
            }
            let Some(prev_rt) = prev_runtime else {
                return Err(PairHelperError::Transport(String::from(
                    "running baro-net-pair rejected service.retarget and helper_runtime.json is unavailable",
                )));
            };
            let prev_relay = prev_rt
                .relay_url
                .filter(|u| policy.effective.allows_relay_url(u));
            if !self.stop_verified_helper_under_lock(None, None) {
                return Err(PairHelperError::Transport(String::from(
                    "running baro-net-pair rejected service.retarget and could not be stopped for restart",
                )));
            }
            self.spawn_helper_under_lock(
                prev_relay.as_deref(),
                Some(&target_str),
                admin_owned.as_deref(),
                None,
                None,
            )?;
            return Ok(true);
        }
        if !self.has_active_persisted_grants() {
            return Ok(false);
        }
        self.spawn_helper_under_lock(None, Some(&target_str), admin_owned.as_deref(), None, None)?;
        Ok(true)
    }

    fn retarget_service(
        &self,
        name: &str,
        target: &str,
        required_capability: &str,
    ) -> Result<(), PairHelperError> {
        let params = serde_json::json!({
            "name": name,
            "target": target,
            "required_capability": required_capability,
        });
        let _: Value = self.call_rpc("service.retarget", params, HELPER_RPC_TIMEOUT)?;
        Ok(())
    }

    /// Lazily starts `baro-net-pair` at `barod` boot ONLY when policy allows pairing AND at least
    /// one active persisted grant exists (preserves zero outbound network when idle).
    ///
    /// # Errors
    /// Returns [`PairHelperError`] if spawning fails while active grants exist.
    pub fn start_helper_if_active_grants(&self) -> Result<bool, PairHelperError> {
        let policy = self.evaluate_policy();
        if !policy.effective.remote_pairing_enabled
            || self.config.helper_bin.is_none()
            || !self.has_active_persisted_grants()
        {
            return Ok(false);
        }
        self.ensure_helper_running_locked(&policy.effective, None, None, None)?;
        Ok(true)
    }

    /// Lists currently active paired peer grants without starting an idle helper.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] if status query fails.
    pub fn list_grants(&self) -> Result<Vec<PeerGrant>, PairHelperError> {
        Ok(self.status()?.grants)
    }

    /// Opens a single-use pairing window on this host (lazily spawns `baro-net-pair` if idle).
    ///
    /// # Errors
    /// Returns [`PairHelperError`] when policy disables pairing/scope, helper is absent, or RPC fails.
    pub fn open_pairing(
        &self,
        req: &OpenPairingRequest,
    ) -> Result<OpenPairingOutcome, PairHelperError> {
        if req.ttl_secs < 10 || req.ttl_secs > 3_600 {
            return Err(PairHelperError::InvalidArgument(String::from(
                "pairing TTL must be between 10 and 3600 seconds",
            )));
        }
        let policy = self.enforce_policy_enabled()?;
        if !policy.allows_scope(req.scope) {
            return Err(PairHelperError::PolicyDisabled(format!(
                "scope `{}` is disallowed by device-policy.jsonc",
                req.scope.cli_name()
            )));
        }
        let effective_grant_ttl = policy.effective_grant_ttl(req.grant_ttl_secs);

        self.ensure_helper_running_locked(&policy, None, None, None)?;
        let params = serde_json::json!({
            "scope": req.scope.to_helper_wire_scope(),
            "ttl_secs": req.ttl_secs,
            "grant_ttl_secs": effective_grant_ttl,
            "host_label": req.host_label,
            "terminal_cols": req.terminal_cols,
            "terminal_rows": req.terminal_rows,
        });
        let wire: OpenPairingWire = self.call_rpc("pairing.open", params, HELPER_RPC_TIMEOUT)?;
        let host_eid = EndpointIdHex::new(&wire.host_eid)
            .map_err(|err| PairHelperError::Transport(err.to_string()))?;
        let now = now_unix_secs();
        let expires_at_unix = now.saturating_add(req.ttl_secs);

        let session = PairingSession {
            invite_id: wire.invite_id,
            invite_token: Some(wire.invite),
            scope: req.scope,
            peer_id: None,
            peer_label: None,
            sas_code: None,
            expires_at_unix,
            relay_url: sanitize_wire_relay_url(&wire.relay_url),
            qr_text: wire.qr,
            qr_error: wire
                .qr_error
                .map(|e| sanitize_untrusted_display_text(&e, MAX_REASON_CHARS)),
        };
        Ok(OpenPairingOutcome {
            session,
            host_endpoint_id: host_eid,
            direct_addrs: wire.direct_addrs,
        })
    }

    /// Joins a remote host using an out-of-band pairing invite string (lazily spawns helper if idle).
    ///
    /// # Errors
    /// Returns [`PairHelperError`] on invalid invite, disabled policy, rejected join, or helper error.
    pub fn accept_invite(
        &self,
        req: &AcceptInviteRequest,
    ) -> Result<AcceptInviteOutcome, PairHelperError> {
        let trimmed = req.invite.trim();
        if trimmed.is_empty()
            || (!trimmed.starts_with("pair-invite/1:")
                && !trimmed.starts_with("https://")
                && !trimmed.starts_with("http://"))
        {
            return Err(PairHelperError::InvalidArgument(String::from(
                "invite must start with `pair-invite/1:` or an invite `#fragment` URL",
            )));
        }
        let policy = self.enforce_policy_enabled()?;

        self.ensure_helper_running_locked(&policy, None, None, None)?;
        let mut direct_addrs = req.direct_addrs.clone();
        if direct_addrs.is_empty() {
            direct_addrs.clone_from(&self.config.direct_addrs);
        }
        let sanitized_label = req
            .peer_label
            .as_deref()
            .map(|s| sanitize_untrusted_display_text(s, MAX_PEER_LABEL_CHARS))
            .filter(|s| !s.is_empty());
        let params = serde_json::json!({
            "invite": trimmed,
            "peer_label": sanitized_label,
            "direct_addrs": direct_addrs,
            "wait_for_decision": req.wait_for_decision,
        });
        let timeout = if req.wait_for_decision {
            HELPER_JOIN_TIMEOUT
        } else {
            HELPER_RPC_TIMEOUT
        };
        let wire: JoinWire = self.call_rpc("join", params, timeout)?;
        let host_endpoint_id = EndpointIdHex::new(&wire.host_eid)
            .map_err(|err| PairHelperError::Transport(err.to_string()))?;
        let sas_code =
            SasCode::parse(&wire.sas).map_err(|err| PairHelperError::Transport(err.to_string()))?;
        let scope = wire.scope.as_deref().and_then(AccessScope::from_wire_scope);
        let outcome_direct_addrs = sanitize_direct_addrs(&wire.direct_addrs);
        let outcome_relay_url = wire.relay_url.as_deref().and_then(sanitize_wire_relay_url);

        Ok(AcceptInviteOutcome {
            invite_id: sanitize_untrusted_display_text(&wire.invite_id, MAX_PEER_LABEL_CHARS),
            host_endpoint_id,
            sas_code,
            idempotent_retry: wire.idempotent_retry,
            approved: wire.approved,
            scope,
            reason: wire
                .reason
                .map(|r| sanitize_untrusted_display_text(&r, MAX_REASON_CHARS))
                .filter(|r| !r.is_empty()),
            direct_addrs: outcome_direct_addrs,
            relay_url: outcome_relay_url,
        })
    }

    /// Confirms a reserved pending pairing session strictly over the local helper control channel after SAS check.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] on policy denial, SAS mismatch, or helper failure.
    pub fn confirm_pairing(
        &self,
        invite_id: &str,
        peer_id: &EndpointIdHex,
        sas: &SasCode,
    ) -> Result<PeerGrant, PairHelperError> {
        let trimmed_id = invite_id.trim();
        if trimmed_id.is_empty() {
            return Err(PairHelperError::InvalidArgument(String::from(
                "invite_id cannot be empty",
            )));
        }
        let _policy = self.enforce_policy_enabled()?;

        let params = serde_json::json!({
            "invite_id": trimmed_id,
            "peer_eid": peer_id.as_str(),
            "sas": sas.digits(),
        });
        let wire: HelperGrantWire = self.call_rpc("pairing.confirm", params, HELPER_RPC_TIMEOUT)?;
        let scope =
            AccessScope::from_wire_scope(&wire.scope).unwrap_or(AccessScope::MonitoringReadOnly);
        let verified_host_id = wire
            .verified_host_id
            .as_deref()
            .and_then(|hid| HostId::new(hid).ok());
        Ok(PeerGrant {
            peer_id: EndpointIdHex::new(&wire.peer_eid)
                .map_err(|err| PairHelperError::Transport(err.to_string()))?,
            label: sanitize_optional_label(wire.label),
            scope,
            created_at_unix: wire.created_at_unix,
            expires_at_unix: wire.expires_at_unix,
            verified_host_id,
            revoked: wire.revoked,
        })
    }

    /// Rejects a pending pairing session locally.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] on invalid arguments or helper failure.
    pub fn reject_pairing(
        &self,
        invite_id: &str,
        reason: Option<&str>,
    ) -> Result<(), PairHelperError> {
        let trimmed_id = invite_id.trim();
        if trimmed_id.is_empty() {
            return Err(PairHelperError::InvalidArgument(String::from(
                "invite_id cannot be empty",
            )));
        }

        let params = serde_json::json!({
            "invite_id": trimmed_id,
            "reason": reason,
        });
        let _: Value = self.call_rpc("pairing.reject", params, HELPER_RPC_TIMEOUT)?;
        Ok(())
    }

    /// Revokes an active peer grant locally, dropping live connections and returning to idle when none remain.
    ///
    /// If the helper is stopped (e.g., after reboot) and the grant exists on disk, briefly starts
    /// the helper under the exclusive spawn lock so revocation persists cleanly; if no persisted
    /// grant matches `peer_id`, returns `Ok(false)` without starting the helper.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] when the control socket is refused, or the helper is unavailable
    /// or rejects revocation.
    pub fn revoke_peer(&self, peer_id: &EndpointIdHex) -> Result<bool, PairHelperError> {
        let params = serde_json::json!({
            "peer_eid": peer_id.as_str(),
        });
        if let Some(mut conn) = probe_existing_control(&self.config.socket_path)? {
            let resp: RevokeWire = send_rpc_on_stream(
                &mut conn.stream,
                conn.auth_token.as_deref(),
                "pairing.revoke",
                params,
                HELPER_RPC_TIMEOUT,
                None,
            )?;
            return Ok(resp.revoked);
        }

        let persisted = self.load_local_grants(None);
        if !persisted.iter().any(|g| &g.peer_id == peer_id) {
            return Ok(false);
        }
        let _lock = self.acquire_helper_lock_with_deadline(None, None)?;
        self.spawn_helper_under_lock(None, None, None, None, None)?;
        let resp: RevokeWire = self.call_rpc("pairing.revoke", params, HELPER_RPC_TIMEOUT)?;
        Ok(resp.revoked)
    }

    /// Sends a capability-checked Baro control frame (`snapshot`, `request_backfill`, `shutdown`)
    /// over `ALPN_PAIR_BARO` via `baro-net-pair` `baro.request`.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] if policy denies pairing or the helper transport fails.
    pub fn baro_request(
        &self,
        peer_id: &EndpointIdHex,
        op: &str,
        direct_addrs: &[String],
    ) -> Result<BaroHelperReply, PairHelperError> {
        let policy = self.enforce_policy_enabled()?;

        self.ensure_helper_running_locked(&policy, None, None, None)?;
        let addrs = if direct_addrs.is_empty() {
            &self.config.direct_addrs
        } else {
            direct_addrs
        };
        let params = serde_json::json!({
            "peer_eid": peer_id.as_str(),
            "op": op,
            "direct_addrs": addrs,
        });
        let mut reply: BaroHelperReply =
            self.call_rpc("baro.request", params, HELPER_RPC_TIMEOUT)?;
        reply.error = reply
            .error
            .map(|e| sanitize_untrusted_display_text(&e, MAX_REASON_CHARS));
        Ok(reply)
    }

    /// Opens a raw bidirectional stream spliced to the remote peer's `baro-telemetry` service via `dial`.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] when policy disables pairing/relay, helper is absent, or dialing fails.
    pub fn dial_baro_stream(
        &self,
        peer_id: &EndpointIdHex,
        relay_url: Option<&str>,
        direct_addrs: &[String],
    ) -> Result<PairTransportStream, PairHelperError> {
        self.dial_baro_stream_cancellable(peer_id, relay_url, direct_addrs, None)
    }

    /// Opens a raw bidirectional stream spliced to the remote peer's `baro-admin` service via `dial`.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] when policy disables pairing/relay, helper is absent, access is denied, or dialing fails.
    pub fn dial_baro_admin_stream(
        &self,
        peer_id: &EndpointIdHex,
        relay_url: Option<&str>,
        direct_addrs: &[String],
    ) -> Result<PairTransportStream, PairHelperError> {
        self.dial_named_service_stream(
            BARO_PAIR_ADMIN_SERVICE_NAME,
            peer_id,
            relay_url,
            direct_addrs,
            None,
            None,
        )
    }

    /// Opens a raw bidirectional stream spliced to `baro-telemetry`, aborting promptly if `shutdown` triggers.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] when cancelled, disabled by policy, helper is absent, or dialing fails.
    pub fn dial_baro_stream_cancellable(
        &self,
        peer_id: &EndpointIdHex,
        relay_url: Option<&str>,
        direct_addrs: &[String],
        shutdown: Option<&AtomicBool>,
    ) -> Result<PairTransportStream, PairHelperError> {
        self.dial_baro_stream_cancellable_with_deadline(
            peer_id,
            relay_url,
            direct_addrs,
            shutdown,
            None,
        )
    }

    /// Opens a raw bidirectional stream spliced to `baro-telemetry`, bounded by an optional
    /// absolute `deadline` across helper startup, relay validation, and control-socket dial I/O.
    ///
    /// # Errors
    /// Returns [`PairHelperError`] when cancelled, timed out, disabled by policy, helper is absent, or dialing fails.
    pub fn dial_baro_stream_cancellable_with_deadline(
        &self,
        peer_id: &EndpointIdHex,
        relay_url: Option<&str>,
        direct_addrs: &[String],
        shutdown: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<PairTransportStream, PairHelperError> {
        self.dial_named_service_stream(
            BARO_PAIR_SERVICE_NAME,
            peer_id,
            relay_url,
            direct_addrs,
            shutdown,
            deadline,
        )
    }

    fn dial_named_service_stream(
        &self,
        service_name: &str,
        peer_id: &EndpointIdHex,
        relay_url: Option<&str>,
        direct_addrs: &[String],
        shutdown: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<PairTransportStream, PairHelperError> {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(PairHelperError::Transport(String::from("dial cancelled")));
        }
        let policy = self.enforce_policy_enabled()?;
        if let Some(relay) = relay_url {
            if !policy.allows_relay_url(relay) {
                return Err(PairHelperError::PolicyDisabled(format!(
                    "relay url `{relay}` is not allowlisted by device-policy.jsonc"
                )));
            }
            if let Some(ref configured) = self.config.relay_url
                && canonical_relay_url(configured) != canonical_relay_url(relay)
            {
                return Err(PairHelperError::InvalidArgument(format!(
                    "endpoint relay `{relay}` conflicts with configured BARO_PAIR_RELAY_URL `{configured}`"
                )));
            }
        }
        let _ = bounded_pair_timeout(deadline, HELPER_RPC_TIMEOUT)?;
        self.ensure_helper_running_locked(&policy, relay_url, shutdown, deadline)?;
        if let Some(relay) = relay_url {
            let connect_timeout = live_pair_timeout(deadline, shutdown, CONTROL_CONNECT_TIMEOUT)?;
            if let Some(mut check_conn) =
                probe_existing_control_within(&self.config.socket_path, connect_timeout)?
            {
                // Connecting may have used up the budget or outlasted the caller.
                let status_timeout = live_pair_timeout(deadline, shutdown, Duration::from_secs(2))?;
                match send_rpc_on_stream::<HelperStatusWire>(
                    &mut check_conn.stream,
                    check_conn.auth_token.as_deref(),
                    "status",
                    serde_json::json!({}),
                    status_timeout,
                    shutdown,
                ) {
                    Ok(wire) => {
                        if let Some(live_relay) = wire.relay_url.as_deref()
                            && canonical_relay_url(live_relay) != canonical_relay_url(relay)
                        {
                            return Err(PairHelperError::InvalidArgument(format!(
                                "endpoint relay `{relay}` conflicts with running baro-net-pair relay `{live_relay}`"
                            )));
                        }
                    }
                    Err(
                        err @ (PairHelperError::PermissionDenied(_)
                        | PairHelperError::PolicyDisabled(_)
                        | PairHelperError::InvalidArgument(_)),
                    ) => return Err(err),
                    // The relay check is advisory: `dial` below reports transport failures itself.
                    Err(_) => {}
                }
            }
        }

        let connect_timeout = live_pair_timeout(deadline, shutdown, CONTROL_CONNECT_TIMEOUT)?;
        let mut conn = connect_existing_control_within(&self.config.socket_path, connect_timeout)
            .map_err(|err| match err.kind() {
            io::ErrorKind::PermissionDenied => PairHelperError::PermissionDenied(err.to_string()),
            _ => PairHelperError::Transport(format!("connect helper control: {err}")),
        })?;
        let write_timeout = live_pair_timeout(deadline, shutdown, HELPER_RPC_TIMEOUT)?;
        let _ = conn.stream.set_write_timeout(Some(write_timeout));

        let addrs = if direct_addrs.is_empty() {
            &self.config.direct_addrs
        } else {
            direct_addrs
        };
        let req = UdsRpcRequest {
            method: String::from("dial"),
            params: serde_json::json!({
                "peer_eid": peer_id.as_str(),
                "service": service_name,
                "direct_addrs": addrs,
            }),
            auth_token: conn.auth_token,
        };
        write_json_line(&mut conn.stream, &req)?;
        let read_timeout = bounded_pair_timeout(deadline, HELPER_RPC_TIMEOUT)?;
        let resp: UdsRpcResponse =
            read_json_line_unbuffered(&mut conn.stream, read_timeout, shutdown)?;
        if !resp.ok {
            let clean_err = resp.error.map_or_else(
                || String::from("dial rejected by helper"),
                |e| sanitize_untrusted_display_text(&e, MAX_REASON_CHARS),
            );
            return Err(map_helper_error(resp.status, clean_err));
        }
        Ok(conn.stream)
    }

    /// Notifies a running `baro-net-pair` helper of an OS network or suspend/wake transition.
    /// Does nothing when the helper is idle (never wakes an offline helper).
    pub fn notify_network_change(&self) {
        if let Ok(mut conn) = connect_existing_control(&self.config.socket_path) {
            let _: Result<Value, _> = send_rpc_on_stream(
                &mut conn.stream,
                conn.auth_token.as_deref(),
                "network.change",
                serde_json::json!({}),
                Duration::from_secs(2),
                None,
            );
        }
    }

    fn status_when_policy_disabled(
        &self,
        policy: &PolicyEvaluation,
        policy_path: String,
    ) -> PairingStatus {
        let base_reason = policy
            .error
            .clone()
            .unwrap_or_else(|| String::from("remote_pairing_enabled is false"));
        if let Ok(mut conn) = connect_existing_control(&self.config.socket_path)
            && let Ok(wire) = send_rpc_on_stream::<HelperStatusWire>(
                &mut conn.stream,
                conn.auth_token.as_deref(),
                "status",
                serde_json::json!({}),
                HELPER_RPC_TIMEOUT,
                None,
            )
        {
            let mut live = self.assemble_live_status(policy, wire);
            let reason = if live.endpoint_online {
                format!(
                    "{base_reason}; running baro-net-pair helper is still online (revoke peers or restart baro-net-pair to disconnect)"
                )
            } else {
                base_reason
            };
            live.availability = PairAvailability::PolicyDisabled { reason };
            live.policy_enabled = false;
            return live;
        }

        let persisted_grants = self.load_local_grants(None);
        PairingStatus {
            availability: PairAvailability::PolicyDisabled {
                reason: base_reason,
            },
            policy_enabled: false,
            policy_path,
            policy_error: policy.error.clone(),
            helper_available: self.config.helper_bin.is_some(),
            endpoint_online: false,
            endpoint_id: None,
            relay_url: self.config.relay_url.clone(),
            direct_addrs: Vec::new(),
            grants: persisted_grants,
            pending_sessions: Vec::new(),
        }
    }

    fn enforce_policy_enabled(&self) -> Result<DevicePolicy, PairHelperError> {
        let eval = self.evaluate_policy();
        if !eval.effective.remote_pairing_enabled {
            let reason = eval
                .error
                .unwrap_or_else(|| String::from("remote_pairing_enabled is false"));
            return Err(PairHelperError::PolicyDisabled(reason));
        }
        if let Some(ref relay) = self.config.relay_url
            && !eval.effective.allows_relay_url(relay)
        {
            return Err(PairHelperError::PolicyDisabled(format!(
                "configured relay url `{relay}` is not allowlisted by device-policy.jsonc"
            )));
        }
        Ok(eval.effective)
    }

    fn acquire_helper_lock_with_deadline(
        &self,
        deadline: Option<Instant>,
        shutdown: Option<&AtomicBool>,
    ) -> Result<File, PairHelperError> {
        let lock_base = self.config.state_dir.join("helper_spawn");
        lock_config_with_deadline(&lock_base, "lock", deadline, shutdown)
            .map_err(|err| PairHelperError::Transport(format!("acquire helper lock: {err}")))
    }

    fn ensure_helper_running_locked(
        &self,
        policy: &DevicePolicy,
        relay_override: Option<&str>,
        shutdown: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<(), PairHelperError> {
        if !policy.remote_pairing_enabled {
            return Err(PairHelperError::PolicyDisabled(String::from(
                "remote pairing disabled by device-policy.jsonc",
            )));
        }
        let desired_target = self
            .config
            .baro_tcp_target
            .clone()
            .or_else(|| self.read_recorded_barod_tcp_target());
        let desired_admin = self
            .config
            .resolved_admin_target()
            .or_else(|| self.read_recorded_barod_admin_target());
        let runtime_stale = |rt: &HelperRuntimeMeta| {
            desired_target
                .as_deref()
                .is_some_and(|wanted| rt.target.as_deref() != Some(wanted))
                || desired_admin
                    .as_deref()
                    .is_some_and(|wanted| rt.admin_target.as_deref() != Some(wanted))
        };
        let needs_target_reconcile = self
            .load_helper_runtime()
            .is_some_and(|rt| runtime_stale(&rt));
        let connect_timeout = live_pair_timeout(deadline, shutdown, CONTROL_CONNECT_TIMEOUT)?;
        if probe_existing_control_within(&self.config.socket_path, connect_timeout)?.is_some()
            && !needs_target_reconcile
        {
            return Ok(());
        }
        let _lock = self.acquire_helper_lock_with_deadline(deadline, shutdown)?;
        let mut preserved_relay: Option<String> = None;
        let connect_timeout = live_pair_timeout(deadline, shutdown, CONTROL_CONNECT_TIMEOUT)?;
        if probe_existing_control_within(&self.config.socket_path, connect_timeout)?.is_some() {
            let prev_runtime = self.load_helper_runtime();
            let stale_target = prev_runtime.as_ref().is_some_and(runtime_stale);
            if !stale_target {
                return Ok(());
            }
            preserved_relay = prev_runtime
                .and_then(|rt| rt.relay_url)
                .filter(|u| policy.allows_relay_url(u));
            if !self.stop_verified_helper_under_lock(deadline, shutdown) {
                return Ok(());
            }
        }
        let effective_relay = relay_override.or(preserved_relay.as_deref());
        self.spawn_helper_under_lock(
            effective_relay,
            desired_target.as_deref(),
            desired_admin.as_deref(),
            shutdown,
            deadline,
        )
    }

    fn spawn_helper_under_lock(
        &self,
        relay_override: Option<&str>,
        target_override: Option<&str>,
        admin_override: Option<&str>,
        shutdown: Option<&AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<(), PairHelperError> {
        let connect_timeout = live_pair_timeout(deadline, shutdown, CONTROL_CONNECT_TIMEOUT)?;
        if probe_existing_control_within(&self.config.socket_path, connect_timeout)?.is_some() {
            return Ok(());
        }
        let Some(bin) = self.config.helper_bin.as_ref() else {
            return Err(PairHelperError::NotSupported(String::from(
                "baro-net-pair helper binary is not installed",
            )));
        };
        let max_wait = bounded_pair_timeout(deadline, HELPER_START_TIMEOUT)?;
        let mut effective_cfg = self.config.clone();
        if effective_cfg.relay_url.is_none()
            && let Some(relay) = relay_override
        {
            effective_cfg.relay_url = Some(relay.to_owned());
        }
        if let Some(target) = target_override {
            effective_cfg.baro_tcp_target = Some(target.to_owned());
        } else if effective_cfg.baro_tcp_target.is_none() {
            effective_cfg.baro_tcp_target = self.read_recorded_barod_tcp_target();
        }
        let effective_admin = admin_override
            .map(ToOwned::to_owned)
            .or_else(|| effective_cfg.resolved_admin_target())
            .or_else(|| self.read_recorded_barod_admin_target());
        effective_cfg.baro_admin_target.clone_from(&effective_admin);

        let mut child = spawn_pair_helper_command(bin, &effective_cfg)?;
        let pid = child.id();
        let start_deadline = Instant::now() + max_wait;
        loop {
            if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PairHelperError::Transport(String::from(
                    "helper startup cancelled",
                )));
            }
            // A denial here can be transient while the new helper is still publishing its control
            // file, so keep polling and report it only if startup never succeeds.
            // The floor gives the last pass a real chance to connect.
            let connect_timeout = start_deadline
                .saturating_duration_since(Instant::now())
                .clamp(CHILD_POLL_SLICE, CONTROL_CONNECT_TIMEOUT);
            let denial =
                match probe_existing_control_within(&self.config.socket_path, connect_timeout) {
                    Ok(Some(_)) => {
                        let _ = self.save_helper_runtime(&HelperRuntimeMeta {
                            pid,
                            target: effective_cfg.baro_tcp_target.clone(),
                            admin_target: effective_admin,
                            relay_url: effective_cfg.relay_url.clone(),
                        });
                        reap_child_in_background(child);
                        return Ok(());
                    }
                    Ok(None) => None,
                    Err(err) => Some(err),
                };
            if let Ok(Some(status)) = child.try_wait() {
                return Err(PairHelperError::Transport(format!(
                    "baro-net-pair exited during startup ({status})"
                )));
            }
            let remaining = start_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(denial.unwrap_or_else(|| {
                    PairHelperError::Transport(String::from(
                        "timed out waiting for baro-net-pair local control socket",
                    ))
                }));
            }
            std::thread::sleep(CHILD_POLL_SLICE.min(remaining));
        }
    }

    fn barod_target_path(&self) -> PathBuf {
        self.config.state_dir.join("barod_tcp_target")
    }

    fn barod_last_port_path(&self) -> PathBuf {
        self.config.state_dir.join("barod_last_port")
    }

    fn barod_admin_target_path(&self) -> PathBuf {
        self.config.state_dir.join("barod_admin_target")
    }

    fn helper_runtime_path(&self) -> PathBuf {
        self.config.state_dir.join("helper_runtime.json")
    }

    fn load_helper_runtime(&self) -> Option<HelperRuntimeMeta> {
        let bytes = read_verified_regular_file(&self.helper_runtime_path(), true, 4_096).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save_helper_runtime(&self, meta: &HelperRuntimeMeta) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(meta)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        write_private_0600(&self.helper_runtime_path(), &bytes)
    }

    /// Stops the running helper, returning `false` if it could not be stopped before `deadline`
    /// or `shutdown`. Each teardown phase is also capped at [`HELPER_START_TIMEOUT`].
    fn stop_verified_helper_under_lock(
        &self,
        deadline: Option<Instant>,
        shutdown: Option<&AtomicBool>,
    ) -> bool {
        let Some(connect_timeout) = live_pair_budget(deadline, shutdown, CONTROL_CONNECT_TIMEOUT)
        else {
            return false;
        };
        let shutdown_sent = connect_existing_control_within(
            &self.config.socket_path,
            connect_timeout,
        )
        .is_ok_and(|mut conn| {
            // Connecting may have used up the budget or outlasted the caller.
            let Some(rpc_timeout) = live_pair_budget(deadline, shutdown, Duration::from_secs(2))
            else {
                return false;
            };
            send_rpc_on_stream::<Value>(
                &mut conn.stream,
                conn.auth_token.as_deref(),
                "helper.shutdown",
                serde_json::json!({}),
                rpc_timeout,
                shutdown,
            )
            .is_ok()
        });
        // `pair-net-helper` removes its own socket/descriptor only after shutting down its endpoint.
        if shutdown_sent && poll_teardown(deadline, shutdown, || !self.config.socket_path.exists())
        {
            let _ = fs::remove_file(self.helper_runtime_path());
            return true;
        }
        #[cfg(unix)]
        {
            if live_pair_budget(deadline, shutdown, HELPER_START_TIMEOUT).is_none() {
                return false;
            }
            let Some(runtime) = self.load_helper_runtime() else {
                return false;
            };
            if !interrupt_verified_helper(runtime.pid, &self.config.socket_path, deadline, shutdown)
            {
                return false;
            }
            let stopped = poll_teardown(deadline, shutdown, || {
                // Only a definite "gone" counts: a lookup or connect that ran out of time must not
                // delete the socket of a live helper.
                pid_matches_helper_socket(runtime.pid, &self.config.socket_path, deadline, shutdown)
                    == Some(false)
                    && live_pair_budget(deadline, shutdown, CONTROL_CONNECT_TIMEOUT).is_some_and(
                        |timeout| {
                            matches!(
                                probe_existing_control_within(&self.config.socket_path, timeout),
                                Ok(None)
                            )
                        },
                    )
            });
            if stopped {
                let _ = fs::remove_file(&self.config.socket_path);
                let _ = fs::remove_file(self.helper_runtime_path());
            }
            stopped
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn read_recorded_barod_tcp_target(&self) -> Option<String> {
        read_loopback_addr_file(&self.barod_target_path()).map(|addr| addr.to_string())
    }

    fn call_rpc<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, PairHelperError> {
        let Some(mut conn) = probe_existing_control(&self.config.socket_path)? else {
            return Err(if self.config.helper_bin.is_none() {
                PairHelperError::NotSupported(String::from(
                    "baro-net-pair helper is not installed or not running",
                ))
            } else {
                PairHelperError::Transport(format!(
                    "helper control socket unavailable: no helper is listening on {}",
                    self.config.socket_path.display()
                ))
            });
        };
        send_rpc_on_stream(
            &mut conn.stream,
            conn.auth_token.as_deref(),
            method,
            params,
            timeout,
            None,
        )
    }

    fn assemble_live_status(
        &self,
        policy: &PolicyEvaluation,
        wire: HelperStatusWire,
    ) -> PairingStatus {
        let endpoint_id = EndpointIdHex::new(&wire.endpoint_id).ok();
        let active_set: Vec<EndpointIdHex> = wire
            .active_peers
            .iter()
            .filter_map(|raw| EndpointIdHex::new(raw).ok())
            .collect();

        let grants = if let Some(inline) = wire.grants {
            inline
                .into_iter()
                .filter_map(|g| {
                    let pid = EndpointIdHex::new(&g.peer_eid).ok()?;
                    let scope = AccessScope::from_wire_scope(&g.scope)
                        .unwrap_or(AccessScope::MonitoringReadOnly);
                    let verified_host_id = g
                        .verified_host_id
                        .as_deref()
                        .and_then(|s| HostId::new(s).ok());
                    Some(PeerGrant {
                        peer_id: pid,
                        label: sanitize_optional_label(g.label),
                        scope,
                        created_at_unix: g.created_at_unix,
                        expires_at_unix: g.expires_at_unix,
                        verified_host_id,
                        revoked: g.revoked,
                    })
                })
                .filter(|g| g.is_active(now_unix_secs()))
                .collect()
        } else {
            self.load_local_grants(Some(&active_set))
        };

        let status_relay_url = wire.relay_url.as_deref().and_then(sanitize_wire_relay_url);

        let pending_sessions = wire
            .pending_invites
            .into_iter()
            .map(|inv| {
                let scope = AccessScope::from_wire_scope(&inv.scope)
                    .unwrap_or(AccessScope::MonitoringReadOnly);
                PairingSession {
                    invite_id: sanitize_untrusted_display_text(
                        &inv.invite_id,
                        MAX_PEER_LABEL_CHARS,
                    ),
                    invite_token: None,
                    scope,
                    peer_id: inv
                        .reserved_by
                        .as_deref()
                        .and_then(|raw| EndpointIdHex::new(raw).ok()),
                    peer_label: sanitize_optional_label(inv.peer_label),
                    sas_code: inv
                        .pending_sas
                        .as_deref()
                        .and_then(|raw| SasCode::parse(raw).ok()),
                    expires_at_unix: inv.expires_at_unix,
                    relay_url: status_relay_url.clone(),
                    qr_text: None,
                    qr_error: None,
                }
            })
            .collect();

        let availability = if !wire.policy_enabled {
            PairAvailability::PolicyDisabled {
                reason: String::from("helper reported remote pairing disabled by policy"),
            }
        } else if wire.endpoint_online {
            PairAvailability::Online
        } else {
            PairAvailability::Idle
        };

        PairingStatus {
            availability,
            policy_enabled: policy.effective.remote_pairing_enabled && wire.policy_enabled,
            policy_path: policy.path.display().to_string(),
            policy_error: policy.error.clone(),
            helper_available: true,
            endpoint_online: wire.endpoint_online,
            endpoint_id,
            relay_url: status_relay_url,
            direct_addrs: wire.direct_addrs,
            grants,
            pending_sessions,
        }
    }

    fn load_local_grants(&self, active_filter: Option<&[EndpointIdHex]>) -> Vec<PeerGrant> {
        let now = now_unix_secs();
        let mut by_peer: BTreeMap<EndpointIdHex, PeerGrant> = BTreeMap::new();

        let peers_path = self.config.state_dir.join("trusted_peers.json");
        if let Ok(raw) = read_verified_regular_file(&peers_path, true, MAX_GRANT_META_BYTES)
            && let Ok(file) = serde_json::from_slice::<HelperTrustedPeersFile>(&raw)
        {
            for item in file.peers {
                if let Ok(pid) = EndpointIdHex::new(&item.peer_eid) {
                    let scope = AccessScope::from_wire_scope(&item.scope)
                        .unwrap_or(AccessScope::MonitoringReadOnly);
                    let verified_host_id = item
                        .verified_host_id
                        .as_deref()
                        .and_then(|hid| HostId::new(hid).ok());
                    let grant = PeerGrant {
                        peer_id: pid.clone(),
                        label: sanitize_optional_label(item.label),
                        scope,
                        created_at_unix: item.created_at_unix,
                        expires_at_unix: item.expires_at_unix,
                        verified_host_id,
                        revoked: item.revoked,
                    };
                    if grant.is_active(now) {
                        by_peer.insert(pid, grant);
                    }
                }
            }
        }

        if let Some(active) = active_filter {
            for pid in active {
                by_peer.entry(pid.clone()).or_insert_with(|| PeerGrant {
                    peer_id: pid.clone(),
                    label: None,
                    scope: AccessScope::MonitoringReadOnly,
                    created_at_unix: 0,
                    expires_at_unix: None,
                    verified_host_id: None,
                    revoked: false,
                });
            }
            by_peer.retain(|pid, grant| active.contains(pid) && grant.is_active(now));
        }

        by_peer.into_values().collect()
    }
}

fn bounded_pair_timeout(
    deadline: Option<Instant>,
    cap: Duration,
) -> Result<Duration, PairHelperError> {
    match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                Err(PairHelperError::Transport(String::from(
                    "timed out waiting for pair helper",
                )))
            } else {
                Ok(rem.min(cap))
            }
        }
        None => Ok(cap),
    }
}

/// Like [`bounded_pair_timeout`], but also fails once `shutdown` is set.
fn live_pair_timeout(
    deadline: Option<Instant>,
    shutdown: Option<&AtomicBool>,
    cap: Duration,
) -> Result<Duration, PairHelperError> {
    if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(PairHelperError::Transport(String::from("dial cancelled")));
    }
    bounded_pair_timeout(deadline, cap)
}

/// Remaining budget capped at `cap`, or `None` once `deadline` has passed or `shutdown` is set.
fn live_pair_budget(
    deadline: Option<Instant>,
    shutdown: Option<&AtomicBool>,
    cap: Duration,
) -> Option<Duration> {
    live_pair_timeout(deadline, shutdown, cap).ok()
}

/// Polls `done` until it holds, bounded by [`HELPER_START_TIMEOUT`], `deadline`, and `shutdown`.
fn poll_teardown(
    deadline: Option<Instant>,
    shutdown: Option<&AtomicBool>,
    done: impl Fn() -> bool,
) -> bool {
    let phase_end = Instant::now() + HELPER_START_TIMEOUT;
    let phase_end = deadline.map_or(phase_end, |dl| dl.min(phase_end));
    loop {
        if done() {
            return true;
        }
        let remaining = phase_end.saturating_duration_since(Instant::now());
        if remaining.is_zero() || shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return false;
        }
        std::thread::sleep(CHILD_POLL_SLICE.min(remaining));
    }
}

/// Connects to a `pair://<endpoint_id>` endpoint via
/// [`PairHelperClient::dial_baro_stream_cancellable_with_deadline`].
pub(crate) fn connect_pair_endpoint(
    endpoint_id: &str,
    relay_url: Option<&str>,
    direct_addrs: &[String],
    shutdown: Option<&AtomicBool>,
    deadline: Option<Instant>,
) -> io::Result<PairTransportStream> {
    let eid = EndpointIdHex::new(endpoint_id)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
    let client = PairHelperClient::from_env();
    client
        .dial_baro_stream_cancellable_with_deadline(
            &eid,
            relay_url,
            direct_addrs,
            shutdown,
            deadline,
        )
        .map_err(pair_error_to_io)
}

fn pair_error_to_io(err: PairHelperError) -> io::Error {
    match err {
        PairHelperError::NotSupported(msg) => io::Error::new(io::ErrorKind::Unsupported, msg),
        PairHelperError::PolicyDisabled(msg) | PairHelperError::PermissionDenied(msg) => {
            io::Error::new(io::ErrorKind::PermissionDenied, msg)
        }
        PairHelperError::InvalidArgument(msg) => io::Error::new(io::ErrorKind::InvalidInput, msg),
        PairHelperError::HelperRejected { status, message } => {
            io::Error::other(format!("pair helper ({status}): {message}"))
        }
        PairHelperError::Transport(msg) => {
            if msg.to_ascii_lowercase().contains("timed out") {
                io::Error::new(io::ErrorKind::TimedOut, msg)
            } else {
                io::Error::other(msg)
            }
        }
    }
}

fn resolve_helper_binary() -> Option<PathBuf> {
    for env_key in ["BARO_PAIR_HELPER_BIN", "BARO_LIVE_PAIR_HELPER"] {
        if let Some(raw) = std::env::var_os(env_key)
            && !raw.is_empty()
        {
            let path = PathBuf::from(raw);
            if path.is_file() {
                return Some(path);
            }
        }
    }

    let cur = std::env::current_exe().ok()?;
    resolve_helper_binary_from(&cur, std::env::var_os("PATH").as_deref())
}

/// Resolves the bundled `baro-net-pair` binary relative to `cur_exe` (including canonicalized
/// symlink targets and Homebrew-style `../libexec`), then falls back to `path_var`.
#[must_use]
pub fn resolve_helper_binary_from(
    cur_exe: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["baro-net-pair.exe", "pair-net-helper.exe"]
    } else {
        &["baro-net-pair", "pair-net-helper"]
    };

    if let Some(dir) = cur_exe.parent() {
        for name in names {
            let sibling = dir.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }

    if let Ok(canon) = fs::canonicalize(cur_exe)
        && let Some(canon_dir) = canon.parent()
    {
        for name in names {
            let sibling = canon_dir.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        if let Some(prefix_dir) = canon_dir.parent() {
            let libexec = prefix_dir.join("libexec");
            for name in names {
                let candidate = libexec.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

struct LocalControlConn {
    stream: PairTransportStream,
    auth_token: Option<String>,
}

/// Connects to a running helper, returning `Ok(None)` when none is listening.
///
/// A refused control path (symlink, non-socket, or access denied) is an error rather than an
/// absent helper, so callers never spawn over a path they must not trust. So is a Unix connect
/// that stalls, because something is listening there.
fn probe_existing_control(path: &Path) -> Result<Option<LocalControlConn>, PairHelperError> {
    probe_existing_control_within(path, CONTROL_CONNECT_TIMEOUT)
}

fn probe_existing_control_within(
    path: &Path,
    timeout: Duration,
) -> Result<Option<LocalControlConn>, PairHelperError> {
    match connect_existing_control_within(path, timeout) {
        Ok(conn) => Ok(Some(conn)),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            Err(PairHelperError::PermissionDenied(err.to_string()))
        }
        // Windows loopback connects to a dead port time out rather than being refused, so there a
        // timeout still means an absent helper.
        #[cfg(unix)]
        Err(err) if err.kind() == io::ErrorKind::TimedOut => Err(PairHelperError::Transport(
            format!("connect helper control: {err}"),
        )),
        Err(_) => Ok(None),
    }
}

fn connect_existing_control(path: &Path) -> io::Result<LocalControlConn> {
    connect_existing_control_within(path, CONTROL_CONNECT_TIMEOUT)
}

#[cfg(unix)]
fn connect_existing_control_within(path: &Path, timeout: Duration) -> io::Result<LocalControlConn> {
    let owned = path.to_path_buf();
    Ok(LocalControlConn {
        stream: run_connect_within(&CONTROL_CONNECTS, timeout, move || {
            connect_existing_uds(&owned)
        })?,
        auth_token: None,
    })
}

/// One of the [`MAX_CONTROL_CONNECTS`] in-flight connects, released on drop.
#[cfg(unix)]
struct ConnectSlot(&'static AtomicUsize);

#[cfg(unix)]
impl ConnectSlot {
    fn try_acquire(in_flight: &'static AtomicUsize) -> Option<Self> {
        in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_CONTROL_CONNECTS).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(in_flight))
    }
}

#[cfg(unix)]
impl Drop for ConnectSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs a blocking `connect` on a helper thread, giving up with `TimedOut` after `timeout`.
///
/// `std` cannot open a Unix socket without blocking while the listener's accept queue is full. An
/// abandoned thread keeps its slot until the kernel ends the connect (the helper accepts, closes,
/// or exits), then drops the late stream and frees the slot.
#[cfg(unix)]
fn run_connect_within<T: Send + 'static>(
    in_flight: &'static AtomicUsize,
    timeout: Duration,
    connect: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out connecting to the helper control socket",
        )
    };
    let deadline = Instant::now() + timeout;
    let slot = loop {
        if let Some(slot) = ConnectSlot::try_acquire(in_flight) {
            break slot;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out());
        }
        std::thread::sleep(Duration::from_millis(5).min(remaining));
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(String::from("barod-pair-connect"))
        .spawn(move || {
            let result = connect();
            drop(slot);
            // Fails only when the caller has given up, which drops (closes) the stream here.
            let _ = tx.send(result);
        })
        // Without a thread the helper's state is unknown, so report a timeout, not an absent helper.
        .map_err(|err| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("start helper control connect: {err}"),
            )
        })?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|_| Err(timed_out()))
}

#[cfg(not(unix))]
#[derive(Debug, Deserialize)]
struct ControlDescriptorWire {
    version: u32,
    addr: String,
    token: String,
    pid: u32,
}

#[cfg(not(unix))]
fn connect_existing_control_within(path: &Path, timeout: Duration) -> io::Result<LocalControlConn> {
    let _ = fs::symlink_metadata(path)?;
    let raw = read_verified_regular_file(path, true, 4_096)
        .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err))?;
    let desc: ControlDescriptorWire = serde_json::from_slice(&raw)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if desc.version != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unsupported helper control descriptor version {}",
                desc.version
            ),
        ));
    }
    if desc.pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "helper control descriptor pid must be non-zero",
        ));
    }
    let addr: SocketAddr = desc
        .addr
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "helper control descriptor address must be loopback with non-zero port",
        ));
    }
    if desc.token.len() != 64 || !desc.token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "helper control descriptor token must be 64 hex characters",
        ));
    }
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    Ok(LocalControlConn {
        stream,
        auth_token: Some(desc.token),
    })
}

#[cfg(unix)]
fn connect_existing_uds(path: &Path) -> io::Result<UnixStream> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to connect to non-socket path {}", path.display()),
        ));
    }
    UnixStream::connect(path)
}

// REASON(2026-12-23): Process-isolated `baro-net-pair` helper is spawned lazily strictly inside `barod` only when pairing or a `pair://` peer is active.
#[allow(clippy::disallowed_types)]
fn spawn_pair_helper_command(
    bin: &Path,
    cfg: &PairHelperConfig,
) -> Result<std::process::Child, PairHelperError> {
    let mut cmd = std::process::Command::new(bin);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    {
        baro_collectors::windows::prevent_stdio_pipe_inheritance().map_err(|err| {
            PairHelperError::Transport(format!("prevent stdio pipe inheritance: {err}"))
        })?;
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
        );
    }
    cmd.arg("--uds-path")
        .arg(&cfg.socket_path)
        .arg("--state-dir")
        .arg(&cfg.state_dir);
    if cfg.policy_path.exists() {
        cmd.arg("--policy-path").arg(&cfg.policy_path);
    }
    if let Some(ref relay) = cfg.relay_url {
        cmd.arg("--relay-url").arg(relay);
    }
    if let Some(ref token) = cfg.relay_auth_token {
        cmd.arg("--relay-auth-token").arg(token);
    }
    if let Some(ref cert) = cfg.relay_ca_cert_der {
        cmd.arg("--relay-ca-cert-der").arg(cert);
    }
    if cfg.relay_only {
        cmd.arg("--relay-only");
    }
    if let Some(ref target) = cfg.baro_tcp_target {
        cmd.arg("--service").arg(format!(
            "{BARO_PAIR_SERVICE_NAME}=baro_read_telemetry={target}"
        ));
    }
    if let Some(admin_target) = cfg.resolved_admin_target() {
        cmd.arg("--service").arg(format!(
            "{BARO_PAIR_ADMIN_SERVICE_NAME}=baro_remote_config={admin_target}"
        ));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| PairHelperError::Transport(format!("spawn {}: {err}", bin.display())))
}

#[derive(Debug, Serialize)]
struct UdsRpcRequest {
    method: String,
    params: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UdsRpcResponse {
    ok: bool,
    status: u16,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HelperStatusWire {
    endpoint_id: String,
    endpoint_online: bool,
    #[serde(default)]
    relay_url: Option<String>,
    #[serde(default)]
    direct_addrs: Vec<String>,
    policy_enabled: bool,
    #[serde(default)]
    active_peers: Vec<String>,
    #[serde(default)]
    pending_invites: Vec<HelperPendingInviteWire>,
    #[serde(default)]
    grants: Option<Vec<HelperGrantWire>>,
}

#[derive(Debug, Deserialize)]
struct HelperPendingInviteWire {
    invite_id: String,
    scope: String,
    #[serde(default)]
    reserved_by: Option<String>,
    #[serde(default)]
    pending_sas: Option<String>,
    #[serde(default)]
    peer_label: Option<String>,
    expires_at_unix: u64,
}

#[derive(Debug, Deserialize)]
struct OpenPairingWire {
    invite_id: String,
    invite: String,
    host_eid: String,
    relay_url: String,
    #[serde(default)]
    direct_addrs: Vec<String>,
    #[serde(default)]
    qr: Option<String>,
    #[serde(default)]
    qr_error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JoinWire {
    invite_id: String,
    host_eid: String,
    sas: String,
    #[serde(default)]
    idempotent_retry: bool,
    #[serde(default)]
    approved: Option<bool>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    direct_addrs: Vec<String>,
    #[serde(default)]
    relay_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HelperGrantWire {
    peer_eid: String,
    #[serde(default)]
    label: Option<String>,
    scope: String,
    created_at_unix: u64,
    #[serde(default)]
    expires_at_unix: Option<u64>,
    #[serde(default)]
    revoked: bool,
    #[serde(default)]
    verified_host_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HelperTrustedPeersFile {
    #[serde(default)]
    peers: Vec<HelperGrantWire>,
}

#[derive(Debug, Deserialize)]
struct RevokeWire {
    revoked: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct HelperRuntimeMeta {
    pid: u32,
    #[serde(default)]
    target: Option<String>,
    #[serde(default, alias = "admin_socket")]
    admin_target: Option<String>,
    #[serde(default)]
    relay_url: Option<String>,
}

fn write_private_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(existing) = fs::symlink_metadata(path)
        && existing.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to write over symlink {}", path.display()),
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let seq = PAIR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    let _ = opts.write(true).create_new(true);
    #[cfg(unix)]
    let _ = opts.mode(0o600);
    let mut file = opts.open(&tmp)?;
    let res = {
        #[cfg(unix)]
        let perm = file.set_permissions(fs::Permissions::from_mode(0o600));
        #[cfg(not(unix))]
        let perm: io::Result<()> = Ok(());
        perm.and_then(|()| file.write_all(bytes))
            .and_then(|()| file.sync_all())
    };
    drop(file);
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn read_loopback_addr_file(path: &Path) -> Option<SocketAddr> {
    let bytes = read_verified_regular_file(path, true, 128).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    let addr: SocketAddr = text.parse().ok()?;
    (addr.ip().is_loopback() && addr.port() != 0).then_some(addr)
}

/// Whether `pid` is the helper serving `socket_path`, or `None` when `ps` could not answer before
/// `deadline`, `shutdown`, or [`PID_CHECK_TIMEOUT`].
#[cfg(unix)]
// REASON(2026-12-23): Inspects POSIX `ps` argv strictly inside `barod` to verify PID ownership before signaling our own helper.
#[allow(clippy::disallowed_types)]
fn pid_matches_helper_socket(
    pid: u32,
    socket_path: &Path,
    deadline: Option<Instant>,
    shutdown: Option<&AtomicBool>,
) -> Option<bool> {
    if pid == 0 {
        return Some(false);
    }
    let end = Instant::now() + live_pair_budget(deadline, shutdown, PID_CHECK_TIMEOUT)?;
    let ps = std::process::Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "args="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let (status, stdout) = wait_for_output_until(ps, end, shutdown)?;
    if !status.success() {
        return Some(false);
    }
    let cmdline = String::from_utf8_lossy(&stdout);
    let sock_str = socket_path.to_string_lossy();
    Some(
        cmdline.contains("--uds-path")
            && cmdline.contains(sock_str.as_ref())
            && (cmdline.contains("baro-net-pair") || cmdline.contains("pair-net-helper")),
    )
}

/// Returns `child`'s exit status and piped stdout, or `None` after killing it at `end` or on
/// `shutdown`.
///
/// Stdout is read after exit, so a child that overfills the pipe is treated as timed out.
#[cfg(unix)]
fn wait_for_output_until(
    mut child: std::process::Child,
    end: Instant,
    shutdown: Option<&AtomicBool>,
) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let mut stdout = Vec::new();
            child.stdout.take()?.read_to_end(&mut stdout).ok()?;
            return Some((status, stdout));
        }
        let Some(slice) = live_pair_budget(Some(end), shutdown, CHILD_POLL_SLICE) else {
            let _ = child.kill();
            // Reaped off-thread because a process stuck in the kernel can outlive its SIGKILL.
            reap_child_in_background(child);
            return None;
        };
        std::thread::sleep(slice);
    }
}

/// Sends SIGINT to `pid` if it is our helper and the caller is still live, returning whether it did.
#[cfg(unix)]
fn interrupt_verified_helper(
    pid: u32,
    socket_path: &Path,
    deadline: Option<Instant>,
    shutdown: Option<&AtomicBool>,
) -> bool {
    // The `ps` lookup takes time, so liveness is checked again after it, right before signalling.
    if pid_matches_helper_socket(pid, socket_path, deadline, shutdown) != Some(true)
        || live_pair_budget(deadline, shutdown, HELPER_START_TIMEOUT).is_none()
    {
        return false;
    }
    send_sigint_to_pid(pid);
    true
}

#[cfg(unix)]
// REASON(2026-12-23): Sends graceful SIGINT to a verified baro-net-pair PID strictly inside `barod` without unsafe libc calls.
#[allow(clippy::disallowed_types)]
fn send_sigint_to_pid(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub(crate) fn sanitize_direct_addrs(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        if out.len() >= MAX_PAIR_DIRECT_ADDRS {
            break;
        }
        let Ok(parsed) = item.trim().parse::<SocketAddr>() else {
            continue;
        };
        if parsed.port() == 0 {
            continue;
        }
        let canonical = parsed.to_string();
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

fn sanitize_wire_relay_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (validate_relay_url_syntax(trimmed).is_ok() && !is_placeholder_relay_url(trimmed))
        .then(|| trimmed.to_owned())
}

fn is_placeholder_relay_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (443_u16, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (80_u16, r)
    } else {
        return false;
    };
    let (authority_raw, path) = match rest.split_once('/') {
        Some((a, p)) => (a, p),
        None => (rest, ""),
    };
    if !path.is_empty() {
        return false;
    }
    let authority = authority_raw.to_ascii_lowercase();
    let (host, has_default_port) = if let Some(stripped) = authority.strip_suffix(":443") {
        (stripped, default_port == 443)
    } else if let Some(stripped) = authority.strip_suffix(":80") {
        (stripped, default_port == 80)
    } else {
        (authority.as_str(), true)
    };
    has_default_port && matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

fn sanitize_optional_label(raw: Option<String>) -> Option<String> {
    raw.map(|s| sanitize_untrusted_display_text(&s, MAX_PEER_LABEL_CHARS))
        .filter(|s| !s.is_empty())
}

fn canonical_relay_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return trimmed.to_ascii_lowercase();
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let (authority_raw, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, String::new()),
    };
    let mut authority = authority_raw.to_ascii_lowercase();
    if scheme == "https"
        && let Some(stripped) = authority.strip_suffix(":443")
    {
        authority = stripped.to_owned();
    } else if scheme == "http"
        && let Some(stripped) = authority.strip_suffix(":80")
    {
        authority = stripped.to_owned();
    }
    format!("{scheme}://{authority}{path}")
}

fn reap_child_in_background(mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name(String::from("barod-pair-reap"))
        .spawn(move || {
            let _ = child.wait();
        });
}

fn send_rpc_on_stream<T: serde::de::DeserializeOwned>(
    stream: &mut PairTransportStream,
    auth_token: Option<&str>,
    method: &str,
    params: Value,
    timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<T, PairHelperError> {
    let deadline = Instant::now() + timeout;
    let _ = stream.set_write_timeout(Some(timeout.min(HELPER_RPC_TIMEOUT)));
    let req = UdsRpcRequest {
        method: method.to_owned(),
        params,
        auth_token: auth_token.map(ToOwned::to_owned),
    };
    write_json_line(stream, &req)?;
    let read_timeout = deadline.saturating_duration_since(Instant::now());
    let resp: UdsRpcResponse = read_json_line_unbuffered(stream, read_timeout, shutdown)?;
    if !resp.ok {
        let clean_err = resp.error.map_or_else(
            || format!("helper returned status {}", resp.status),
            |e| sanitize_untrusted_display_text(&e, MAX_REASON_CHARS),
        );
        return Err(map_helper_error(resp.status, clean_err));
    }
    let val = resp.result.unwrap_or(Value::Null);
    serde_json::from_value(val).map_err(|err| {
        PairHelperError::Transport(format!("invalid helper response payload: {err}"))
    })
}

fn write_json_line<W: io::Write, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), PairHelperError> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|err| PairHelperError::Transport(format!("encode rpc: {err}")))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .and_then(|()| writer.flush())
        .map_err(|err| PairHelperError::Transport(format!("write rpc: {err}")))
}

fn read_json_line_unbuffered<T: serde::de::DeserializeOwned>(
    stream: &mut PairTransportStream,
    timeout: Duration,
    shutdown: Option<&AtomicBool>,
) -> Result<T, PairHelperError> {
    let deadline = Instant::now() + timeout;
    let _ = stream.set_read_timeout(Some(HELPER_POLL_SLICE));
    let mut line = Vec::with_capacity(256);
    let mut byte = [0_u8; 1];
    loop {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(PairHelperError::Transport(String::from(
                "helper rpc cancelled",
            )));
        }
        // Checked before every read so a peer trickling bytes cannot extend the deadline.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PairHelperError::Transport(String::from(
                "helper rpc timed out",
            )));
        }
        if remaining < HELPER_POLL_SLICE {
            let _ = stream.set_read_timeout(Some(remaining));
        }
        match stream.read(&mut byte) {
            Ok(0) => {
                if line.is_empty() {
                    return Err(PairHelperError::Transport(String::from(
                        "helper closed connection before replying",
                    )));
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
                if line.len() > MAX_HELPER_LINE_BYTES {
                    return Err(PairHelperError::Transport(String::from(
                        "helper response exceeded 64 KiB line limit",
                    )));
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(err) => {
                return Err(PairHelperError::Transport(format!("read rpc: {err}")));
            }
        }
    }
    let _ = stream.set_read_timeout(None);
    serde_json::from_slice(&line)
        .map_err(|err| PairHelperError::Transport(format!("invalid json reply: {err}")))
}

fn map_helper_error(status: u16, message: String) -> PairHelperError {
    if status == 403 {
        let lower = message.to_ascii_lowercase();
        if lower.contains("policy") {
            PairHelperError::PolicyDisabled(message)
        } else {
            PairHelperError::PermissionDenied(message)
        }
    } else if status == 400 {
        PairHelperError::InvalidArgument(message)
    } else {
        PairHelperError::HelperRejected { status, message }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_wire_relay_url_omits_placeholders_and_keeps_real_relays() {
        for placeholder in [
            "https://localhost/",
            "http://127.0.0.1/",
            "https://[::1]/",
            "   https://LOCALHOST:443/   ",
        ] {
            assert_eq!(sanitize_wire_relay_url(placeholder), None, "{placeholder}");
        }
        assert_eq!(
            sanitize_wire_relay_url("https://relay.example.com/"),
            Some(String::from("https://relay.example.com/"))
        );
        assert_eq!(
            sanitize_wire_relay_url(" https://localhost:34221/ "),
            Some(String::from("https://localhost:34221/"))
        );
        assert_eq!(sanitize_wire_relay_url("not-a-url"), None);
    }

    #[test]
    fn map_helper_error_deduplicates_prefixes_and_handles_empty_remainder() {
        for (status, raw, expected) in [
            (
                403,
                "permission denied: peer_revoked: access was revoked by host",
                "permission denied: peer_revoked: access was revoked by host",
            ),
            (
                403,
                "permission denied: permission denied: revoked",
                "permission denied: revoked",
            ),
            (
                403,
                "permission denied: permission_denied: scope baro_read_only lacks capability baro_remote_config for service baro-admin",
                "permission denied: scope baro_read_only lacks capability baro_remote_config for service baro-admin",
            ),
            (
                403,
                "permission_denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations",
                "permission denied: MonitoringReadOnly (BaroReadOnly) scope forbids remote config mutations",
            ),
            (403, "permission denied:", "permission denied"),
            (
                403,
                "remote pairing disabled by policy: org lock",
                "pairing disabled by device policy: org lock",
            ),
            (
                403,
                "permission denied: policy_disabled: remote pairing off",
                "pairing disabled by device policy: remote pairing off",
            ),
            (
                403,
                "remote pairing disabled by policy:",
                "pairing disabled by device policy",
            ),
            (
                403,
                "permission_denied: policy_disabled:",
                "pairing disabled by device policy",
            ),
            (
                400,
                "invalid argument: bad ttl",
                "invalid argument: bad ttl",
            ),
            (400, "invalid argument:", "invalid argument"),
        ] {
            assert_eq!(
                map_helper_error(status, String::from(raw)).to_string(),
                expected,
                "status={status} raw={raw}"
            );
        }
        assert_eq!(
            strip_redundant_prefixes("éé", PERMISSION_DENIED_PREFIXES),
            "éé"
        );
    }

    #[test]
    fn pair_error_to_io_preserves_denial_and_policy_context() {
        let policy_err = pair_error_to_io(map_helper_error(
            403,
            String::from("permission denied: policy_disabled: remote pairing off"),
        ));
        assert_eq!(policy_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            policy_err.to_string(),
            "permission denied: policy_disabled: remote pairing off"
        );

        let bare_err = pair_error_to_io(map_helper_error(403, String::from("permission denied:")));
        assert_eq!(bare_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(bare_err.to_string(), "permission denied:");
    }

    #[test]
    fn placeholder_relay_url_matches_only_default_port_loopback() {
        for placeholder in [
            "https://localhost",
            "https://localhost/",
            "https://LOCALHOST:443/",
            "http://localhost/",
            "http://localhost:80/",
            "https://127.0.0.1/",
            "https://127.0.0.1:443",
            "http://127.0.0.1:80/",
            "https://[::1]/",
            "https://[::1]:443/",
            "http://[::1]:80/",
        ] {
            assert!(is_placeholder_relay_url(placeholder), "{placeholder}");
        }
        for real in [
            "https://localhost:34221/",
            "http://127.0.0.1:8080/",
            "https://[::1]:8443/",
            "https://localhost/relay",
            "http://localhost:443/",
            "https://localhost:80/",
            "https://relay.example.com/",
            "ftp://localhost/",
            "not-a-url",
        ] {
            assert!(!is_placeholder_relay_url(real), "{real}");
        }
    }

    #[test]
    fn sanitize_direct_addrs_validates_canonicalizes_dedups_and_caps() {
        let raw: Vec<String> = vec![
            String::from("not-a-socket"),
            String::from("192.168.1.1:0"),
            String::from(" 192.168.1.10:5000 "),
            String::from("192.168.1.10:5000"),
            String::from("[fd00:0000::1]:5001"),
            String::from("[fd00::1]:5001"),
        ]
        .into_iter()
        .chain((1..=10).map(|n| format!("10.0.0.{n}:5002")))
        .collect();
        let cleaned = sanitize_direct_addrs(&raw);
        assert_eq!(cleaned.len(), MAX_PAIR_DIRECT_ADDRS);
        assert_eq!(
            cleaned,
            vec![
                "192.168.1.10:5000",
                "[fd00::1]:5001",
                "10.0.0.1:5002",
                "10.0.0.2:5002",
                "10.0.0.3:5002",
                "10.0.0.4:5002",
                "10.0.0.5:5002",
                "10.0.0.6:5002",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn dial_baro_stream_cancellable_with_deadline_bounds_stalling_helper() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("b_pair_dl_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let sock_path = dir.join("helper.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind fake helper");
        let hold_stop = Arc::new(AtomicBool::new(false));
        let hold_stop_srv = Arc::clone(&hold_stop);
        let srv = std::thread::spawn(move || {
            if let Ok((_sock, _)) = listener.accept() {
                let until = Instant::now() + Duration::from_secs(3);
                while !hold_stop_srv.load(Ordering::Acquire) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let mut cfg = PairHelperConfig::from_env();
        cfg.socket_path = sock_path;
        cfg.state_dir = dir.clone();
        cfg.policy_path = dir.join("missing-policy.jsonc");
        cfg.helper_bin = None;
        let client = PairHelperClient::new(cfg);
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");

        let t0 = Instant::now();
        let err = client
            .dial_baro_stream_cancellable_with_deadline(
                &peer,
                None,
                &[],
                None,
                Some(Instant::now() + Duration::from_millis(180)),
            )
            .expect_err("stalling helper dial must honor tight deadline");
        let elapsed = t0.elapsed();
        hold_stop.store(true, Ordering::Release);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);

        let io_err = pair_error_to_io(err);
        assert_eq!(io_err.kind(), io::ErrorKind::TimedOut, "got: {io_err}");
        assert!(
            elapsed < Duration::from_millis(900),
            "helper dial ignored deadline: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    fn test_client(name: &str) -> (PathBuf, PairHelperClient) {
        let dir = std::env::temp_dir().join(format!("b_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = PairHelperConfig::from_env();
        cfg.socket_path = dir.join("helper.sock");
        cfg.state_dir = dir.clone();
        cfg.policy_path = dir.join("missing-policy.jsonc");
        cfg.helper_bin = None;
        cfg.relay_url = None;
        (dir, PairHelperClient::new(cfg))
    }

    /// Replies to each control request via `reply(method)`; exits after `stop` is set.
    #[cfg(unix)]
    fn spawn_fake_helper(
        sock_path: &Path,
        stop: std::sync::Arc<AtomicBool>,
        reply: impl Fn(&str) -> &'static str + Send + 'static,
    ) -> std::thread::JoinHandle<Vec<String>> {
        use std::io::BufRead as _;

        let listener = std::os::unix::net::UnixListener::bind(sock_path).expect("bind helper");
        listener.set_nonblocking(true).expect("nonblocking");
        std::thread::spawn(move || {
            let mut methods = Vec::new();
            while !stop.load(Ordering::Acquire) {
                let Ok((mut sock, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = sock.set_nonblocking(false);
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                let _ = io::BufReader::new(&sock).read_line(&mut line);
                // Bare connection probes close without sending a request.
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let method = req
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let _ = writeln!(sock, "{}", reply(&method));
                methods.push(method);
            }
            methods
        })
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_control_path_is_permission_denied_and_never_spawns() {
        let (dir, base) = test_client("pair_denied");
        let marker = dir.join("spawned");
        let helper = dir.join("fake-helper.sh");
        fs::write(&helper, format!("#!/bin/sh\n: > '{}'\n", marker.display()))
            .expect("write helper");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("chmod");

        let real_sock = dir.join("real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real_sock).expect("bind");
        let link = dir.join("link.sock");
        std::os::unix::fs::symlink(&real_sock, &link).expect("symlink");
        let regular = dir.join("regular.sock");
        fs::write(&regular, b"not a socket").expect("write regular");

        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        for path in [link, regular] {
            assert!(matches!(
                probe_existing_control(&path),
                Err(PairHelperError::PermissionDenied(_))
            ));
            let mut cfg = base.config.clone();
            cfg.socket_path.clone_from(&path);
            cfg.helper_bin = Some(helper.clone());
            let client = PairHelperClient::new(cfg);
            let err = client
                .dial_baro_stream(&peer, None, &[])
                .expect_err("untrusted control path must be refused");
            assert!(
                matches!(err, PairHelperError::PermissionDenied(_)),
                "{}: {err:?}",
                path.display()
            );
            let err = client
                .spawn_helper_under_lock(None, None, None, None, None)
                .expect_err("spawn must refuse untrusted control path");
            assert!(
                matches!(err, PairHelperError::PermissionDenied(_)),
                "{err:?}"
            );
        }
        assert!(!marker.exists(), "helper was spawned over a denied path");
        assert!(
            matches!(probe_existing_control(&dir.join("absent.sock")), Ok(None)),
            "a missing socket is an absent helper, not a denial"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn relay_status_denial_is_propagated_before_dialing() {
        let (dir, client) = test_client("pair_relay403");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let srv = spawn_fake_helper(
            &client.config.socket_path,
            std::sync::Arc::clone(&stop),
            |_| r#"{"ok":false,"status":403,"error":"permission denied: revoked"}"#,
        );
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        let err = client
            .dial_baro_stream(&peer, Some("https://relay.example.com/"), &[])
            .expect_err("status denial must fail the dial");
        stop.store(true, Ordering::Release);
        let methods = srv.join().expect("join helper");
        let _ = fs::remove_dir_all(&dir);
        assert!(
            matches!(err, PairHelperError::PermissionDenied(_)),
            "{err:?}"
        );
        assert_eq!(methods, ["status"], "denied relay check must not dial");
    }

    #[cfg(unix)]
    #[test]
    fn helper_lock_wait_honors_deadline_and_shutdown() {
        let (dir, client) = test_client("pair_lock");
        let held = client
            .acquire_helper_lock_with_deadline(None, None)
            .expect("uncontended lock");

        let t0 = Instant::now();
        let err = client
            .acquire_helper_lock_with_deadline(Some(t0 + Duration::from_millis(150)), None)
            .expect_err("held lock must time out");
        let elapsed = t0.elapsed();
        assert_eq!(pair_error_to_io(err).kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(900),
            "lock wait missed its deadline: {elapsed:?}"
        );

        let t0 = Instant::now();
        let cancelled = AtomicBool::new(true);
        let _ = client
            .acquire_helper_lock_with_deadline(Some(t0 + Duration::from_secs(5)), Some(&cancelled))
            .expect_err("shutdown must cancel the lock wait");
        assert!(t0.elapsed() < Duration::from_secs(1));

        drop(held);
        let _ = client
            .acquire_helper_lock_with_deadline(Some(Instant::now() + Duration::from_secs(5)), None)
            .expect("released lock");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stale_helper_teardown_honors_dial_deadline() {
        let (dir, base) = test_client("pair_stop");
        let mut cfg = base.config.clone();
        cfg.baro_tcp_target = Some(String::from("127.0.0.1:7002"));
        let client = PairHelperClient::new(cfg);
        client
            .save_helper_runtime(&HelperRuntimeMeta {
                pid: 0,
                target: Some(String::from("127.0.0.1:7001")),
                admin_target: None,
                relay_url: None,
            })
            .expect("save runtime");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        // Acknowledges shutdown but never removes its socket.
        let srv = spawn_fake_helper(
            &client.config.socket_path,
            std::sync::Arc::clone(&stop),
            |_| r#"{"ok":true,"status":200}"#,
        );
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        let t0 = Instant::now();
        let err = client
            .dial_baro_stream_cancellable_with_deadline(
                &peer,
                None,
                &[],
                None,
                Some(t0 + Duration::from_millis(300)),
            )
            .expect_err("teardown must stop at the dial deadline");
        let elapsed = t0.elapsed();
        stop.store(true, Ordering::Release);
        let methods = srv.join().expect("join helper");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(pair_error_to_io(err).kind(), io::ErrorKind::TimedOut);
        assert_eq!(methods, ["helper.shutdown"]);
        assert!(
            elapsed < Duration::from_millis(1_500),
            "teardown ignored deadline: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_lock_wait_neither_acquires_nor_stops_helper() {
        let (dir, base) = test_client("pair_cancel");
        let mut cfg = base.config.clone();
        cfg.baro_tcp_target = Some(String::from("127.0.0.1:7002"));
        let client = PairHelperClient::new(cfg);
        client
            .save_helper_runtime(&HelperRuntimeMeta {
                pid: 0,
                target: Some(String::from("127.0.0.1:7001")),
                admin_target: None,
                relay_url: None,
            })
            .expect("save runtime");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let srv = spawn_fake_helper(
            &client.config.socket_path,
            std::sync::Arc::clone(&stop),
            |_| r#"{"ok":true,"status":200}"#,
        );
        let held = client
            .acquire_helper_lock_with_deadline(None, None)
            .expect("uncontended lock");
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        let cancelled = AtomicBool::new(false);
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let result = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                client.dial_baro_stream_cancellable_with_deadline(
                    &peer,
                    None,
                    &[],
                    Some(&cancelled),
                    deadline,
                )
            });
            std::thread::sleep(Duration::from_millis(100));
            // Cancel before releasing, so the waiter can wake to a free lock.
            cancelled.store(true, Ordering::Release);
            drop(held);
            waiter.join().expect("join waiter")
        });
        // Let the fake helper record any request the waiter left queued.
        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::Release);
        let methods = srv.join().expect("join helper");
        let _ = result.expect_err("cancelled wait must fail the dial");
        assert!(
            !methods.iter().any(|method| method == "helper.shutdown"),
            "cancelled waiter stopped the helper: {methods:?}"
        );

        // A free lock must still be refused to a cancelled or expired caller.
        let _ = client
            .acquire_helper_lock_with_deadline(deadline, Some(&cancelled))
            .expect_err("cancelled caller must not acquire");
        let err = client
            .acquire_helper_lock_with_deadline(Some(Instant::now()), None)
            .expect_err("expired caller must not acquire");
        assert_eq!(pair_error_to_io(err).kind(), io::ErrorKind::TimedOut);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    // REASON(2026-12-28): Needs a live process whose argv passes the helper PID check to observe real signals.
    #[allow(clippy::disallowed_types)]
    fn expired_or_cancelled_teardown_never_signals_helper() {
        let sock = std::env::temp_dir().join(format!("b_sigint_{}.sock", std::process::id()));
        let mut child = std::process::Command::new("sh")
            .args(["-c", "trap 'exit 0' INT; while :; do sleep 0.05; done"])
            .args(["baro-net-pair", "--uds-path"])
            .arg(&sock)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn fake helper");
        let pid = child.id();
        let matched = pid_matches_helper_socket(pid, &sock, None, None) == Some(true);
        let cancelled = AtomicBool::new(true);
        let expired = interrupt_verified_helper(pid, &sock, Some(Instant::now()), None);
        let stopped = interrupt_verified_helper(pid, &sock, None, Some(&cancelled));
        std::thread::sleep(Duration::from_millis(300));
        let survived = matches!(child.try_wait(), Ok(None));
        // Control: the same process does exit once a live caller signals it.
        let signalled = interrupt_verified_helper(pid, &sock, None, None);
        let exited = poll_teardown(None, None, || {
            pid_matches_helper_socket(pid, &sock, None, None) == Some(false)
        });
        let _ = child.kill();
        let _ = child.wait();
        assert!(matched, "fake helper must pass the PID check");
        assert!(!expired && !stopped, "signalled after deadline or shutdown");
        assert!(
            survived,
            "helper received SIGINT after deadline or shutdown"
        );
        assert!(signalled && exited, "live teardown must stop the helper");
    }

    #[cfg(unix)]
    #[test]
    fn trickled_reply_cannot_extend_rpc_deadline() {
        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        // 40 bytes at 50 ms each would take 2 s to complete.
        let srv = std::thread::spawn(move || {
            for byte in [b' '; 40] {
                if writer.write_all(&[byte]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t0 = Instant::now();
        let err = read_json_line_unbuffered::<Value>(&mut reader, Duration::from_millis(150), None)
            .expect_err("trickled reply must time out");
        let elapsed = t0.elapsed();
        drop(reader);
        let _ = srv.join();
        assert_eq!(pair_error_to_io(err).kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(800),
            "trickle deadline missed: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refused_control_socket_is_permission_denied_for_every_rpc() {
        let (dir, base) = test_client("pair_rpc_denied");
        let real_sock = dir.join("real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real_sock).expect("bind");
        let link = dir.join("link.sock");
        std::os::unix::fs::symlink(&real_sock, &link).expect("symlink");
        let regular = dir.join("regular.sock");
        fs::write(&regular, b"not a socket").expect("write regular");
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        let sas = SasCode::parse("123456").expect("sas");

        for path in [link, regular] {
            for helper_bin in [None, Some(dir.join("never-run"))] {
                let mut cfg = base.config.clone();
                cfg.socket_path.clone_from(&path);
                cfg.helper_bin = helper_bin;
                let client = PairHelperClient::new(cfg);
                for (call, err) in [
                    ("status", client.status().err()),
                    ("revoke", client.revoke_peer(&peer).err()),
                    ("confirm", client.confirm_pairing("inv", &peer, &sas).err()),
                    ("reject", client.reject_pairing("inv", None).err()),
                ] {
                    assert!(
                        matches!(err, Some(PairHelperError::PermissionDenied(_))),
                        "{call} on {}: {err:?}",
                        path.display()
                    );
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn absent_or_dead_helper_is_not_a_denial() {
        let (dir, base) = test_client("pair_absent");
        let dead = dir.join("dead.sock");
        // The socket file outlives its listener, so connecting is refused.
        drop(std::os::unix::net::UnixListener::bind(&dead).expect("bind"));
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");

        for path in [dir.join("missing.sock"), dead] {
            let mut cfg = base.config.clone();
            cfg.socket_path = path;
            let uninstalled = PairHelperClient::new(cfg.clone());
            cfg.helper_bin = Some(dir.join("never-run"));
            let installed = PairHelperClient::new(cfg);

            assert!(matches!(
                uninstalled.status().expect("status").availability,
                PairAvailability::NotSupported { .. }
            ));
            assert!(matches!(
                installed.status().expect("status").availability,
                PairAvailability::Idle
            ));
            for client in [&uninstalled, &installed] {
                assert_eq!(client.revoke_peer(&peer), Ok(false));
            }
            assert!(matches!(
                uninstalled.reject_pairing("inv", None),
                Err(PairHelperError::NotSupported(_))
            ));
            assert!(matches!(
                installed.reject_pairing("inv", None),
                Err(PairHelperError::Transport(_))
            ));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn relay_status_check_uses_only_the_remaining_deadline() {
        let (dir, client) = test_client("pair_relay_dl");
        // Accepts connections in its backlog but never replies.
        let _listener =
            std::os::unix::net::UnixListener::bind(&client.config.socket_path).expect("bind");
        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        let t0 = Instant::now();
        let err = client
            .dial_baro_stream_cancellable_with_deadline(
                &peer,
                Some("https://relay.example.com/"),
                &[],
                None,
                Some(t0 + Duration::from_millis(200)),
            )
            .expect_err("silent helper must time out");
        let elapsed = t0.elapsed();
        assert_eq!(pair_error_to_io(err).kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed < Duration::from_millis(1_500),
            "relay check outlived the dial deadline: {elapsed:?}"
        );

        // Cancelling during the relay check must not go on to dial.
        let cancelled = AtomicBool::new(false);
        let err = std::thread::scope(|scope| {
            let dial = scope.spawn(|| {
                client.dial_baro_stream_cancellable(
                    &peer,
                    Some("https://relay.example.com/"),
                    &[],
                    Some(&cancelled),
                )
            });
            std::thread::sleep(Duration::from_millis(100));
            cancelled.store(true, Ordering::Release);
            dial.join().expect("join dial")
        })
        .expect_err("cancelled dial must fail");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            err,
            PairHelperError::Transport(String::from("dial cancelled"))
        );
    }

    #[test]
    fn live_pair_timeout_shrinks_with_the_deadline_and_stops_on_shutdown() {
        let cap = Duration::from_secs(2);
        let flag = AtomicBool::new(false);
        assert_eq!(live_pair_timeout(None, Some(&flag), cap), Ok(cap));
        let soon = Some(Instant::now() + Duration::from_millis(500));
        let left = live_pair_timeout(soon, Some(&flag), cap).expect("live");
        assert!(left <= Duration::from_millis(500), "{left:?}");
        let err = live_pair_timeout(Some(Instant::now()), None, cap).expect_err("expired");
        assert_eq!(pair_error_to_io(err).kind(), io::ErrorKind::TimedOut);
        flag.store(true, Ordering::Release);
        assert!(live_pair_timeout(None, Some(&flag), cap).is_err());
    }

    #[cfg(unix)]
    #[test]
    // REASON(2026-12-28): Needs a real child that never exits to prove it is killed and reaped.
    #[allow(clippy::disallowed_types)]
    fn stalled_child_is_killed_and_reaped_on_deadline_or_shutdown() {
        let spawn = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn child")
        };
        let cancelled = AtomicBool::new(true);
        let far = Duration::from_secs(20);
        for (why, wait, shutdown) in [
            ("deadline", Duration::from_millis(150), None),
            ("shutdown", far, Some(&cancelled)),
        ] {
            let child = spawn("exec sleep 30");
            let pid = rustix::process::Pid::from_child(&child);
            let t0 = Instant::now();
            assert!(
                wait_for_output_until(child, t0 + wait, shutdown).is_none(),
                "{why}"
            );
            assert!(t0.elapsed() < Duration::from_secs(5), "{why} ignored");
            // Signal 0 still reaches a zombie, so an error proves the child was also reaped.
            assert!(
                poll_teardown(None, None, || {
                    rustix::process::test_kill_process(pid).is_err()
                }),
                "{why}: child was left running or unreaped"
            );
        }

        let (status, stdout) =
            wait_for_output_until(spawn("echo ok; exit 3"), Instant::now() + far, None)
                .expect("quick child");
        assert_eq!((status.code(), stdout.as_slice()), (Some(3), &b"ok\n"[..]));
    }

    #[cfg(unix)]
    #[test]
    fn unanswered_pid_check_is_unknown_not_gone() {
        let sock = Path::new("/nonexistent/helper.sock");
        let own = std::process::id();
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            pid_matches_helper_socket(own, sock, Some(Instant::now()), None),
            None
        );
        assert_eq!(
            pid_matches_helper_socket(own, sock, None, Some(&cancelled)),
            None
        );
        assert_eq!(
            pid_matches_helper_socket(own, sock, None, None),
            Some(false)
        );
    }

    #[cfg(unix)]
    #[test]
    fn stalled_connects_are_capped_and_release_their_slots() {
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let started = std::sync::Arc::new(AtomicUsize::new(0));
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
        let live_streams = std::sync::Arc::new(());
        let stalled = |timeout: Duration| {
            let (started, gate, stream) = (
                std::sync::Arc::clone(&started),
                std::sync::Arc::clone(&gate),
                std::sync::Arc::clone(&live_streams),
            );
            run_connect_within(&IN_FLIGHT, timeout, move || {
                started.fetch_add(1, Ordering::AcqRel);
                // Returns once `release` is dropped.
                let _ = gate.lock().map(|rx| rx.recv());
                Ok(stream)
            })
        };
        for _ in 0..MAX_CONTROL_CONNECTS + 3 {
            let t0 = Instant::now();
            let err = stalled(Duration::from_millis(40)).expect_err("stalled connect");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(t0.elapsed() < Duration::from_secs(2), "connect not bounded");
        }
        assert!(
            poll_teardown(None, None, || started.load(Ordering::Acquire)
                == MAX_CONTROL_CONNECTS),
            "every slot should hold one stalled connect"
        );
        assert_eq!(IN_FLIGHT.load(Ordering::Acquire), MAX_CONTROL_CONNECTS);

        drop(release);
        assert!(
            poll_teardown(None, None, || {
                IN_FLIGHT.load(Ordering::Acquire) == 0
                    && std::sync::Arc::strong_count(&live_streams) == 1
            }),
            "late connects leaked a slot or a stream"
        );
        assert_eq!(started.load(Ordering::Acquire), MAX_CONTROL_CONNECTS);
        let ok = run_connect_within(&IN_FLIGHT, Duration::from_secs(5), || Ok(7));
        assert_eq!(ok.expect("freed slot"), 7);
    }

    #[cfg(target_os = "linux")]
    #[test]
    // REASON(2026-12-28): `std` cannot choose a listen backlog, so python3 provides a full accept queue.
    #[allow(clippy::disallowed_types)]
    fn full_accept_queue_times_out_and_never_spawns_a_second_helper() {
        const STALLED_HELPER: &str = "import socket, sys, time\n\
            s = socket.socket(socket.AF_UNIX)\n\
            s.bind(sys.argv[1])\n\
            s.listen(0)\n\
            c = socket.socket(socket.AF_UNIX)\n\
            c.connect(sys.argv[1])\n\
            open(sys.argv[2], 'w').close()\n\
            time.sleep(60)\n";
        let (dir, base) = test_client("pair_backlog");
        let ready = dir.join("ready");
        let marker = dir.join("spawned");
        let helper = dir.join("fake-helper.sh");
        fs::write(&helper, format!("#!/bin/sh\n: > '{}'\n", marker.display()))
            .expect("write helper");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("chmod");
        let mut cfg = base.config.clone();
        cfg.helper_bin = Some(helper);
        let client = PairHelperClient::new(cfg);
        let mut listener = std::process::Command::new("python3")
            .args(["-c", STALLED_HELPER])
            .arg(&client.config.socket_path)
            .arg(&ready)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn stalled helper");
        let listening = poll_teardown(None, None, || ready.exists());

        let peer = EndpointIdHex::new("c".repeat(64)).expect("eid");
        let t0 = Instant::now();
        let dial = client.dial_baro_stream_cancellable_with_deadline(
            &peer,
            None,
            &[],
            None,
            Some(t0 + Duration::from_millis(200)),
        );
        let dial_elapsed = t0.elapsed();
        let status = client.status();
        let elapsed = t0.elapsed();
        let _ = listener.kill();
        let _ = listener.wait();
        let spawned = marker.exists();
        let _ = fs::remove_dir_all(&dir);

        assert!(listening, "stalled helper never started");
        let dial = dial.expect_err("stalled connect must fail the dial");
        assert_eq!(pair_error_to_io(dial).kind(), io::ErrorKind::TimedOut);
        assert!(
            dial_elapsed < Duration::from_millis(900),
            "connect ignored the dial deadline: {dial_elapsed:?}"
        );
        let status = status.expect_err("a stalled helper is not an absent one");
        assert_eq!(pair_error_to_io(status).kind(), io::ErrorKind::TimedOut);
        assert!(elapsed < Duration::from_secs(5), "status hung: {elapsed:?}");
        assert!(!spawned, "spawned a second helper over a stalled one");
    }
}
