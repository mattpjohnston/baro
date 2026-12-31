//! Secure local `mcp_grants.json` store and strictly read-only `LiveMcpBackend` (`#47`).
//!
//! Grants store only per-grant random salt + SHA-256 digest (never raw tokens). Files are
//! created `0o600`, symlink-rejected (including `.lock` and `--token-file`), capped in size,
//! and excluded from `baro.settings_backup.v1`. `LiveMcpBackend` re-reads `mcp_grants.json`
//! on every MCP request so revocations and expirations apply mid-session immediately.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use baro_collectors::NativeCollector;
use baro_core::collector::Collector;
use baro_core::diagnostics::{
    DemoDiagnosticsScenario, DiagnosticsReport, TargetKind, demo_report_with_max_logs, now_unix_ms,
    redact_diagnostic_text,
};
use baro_core::explain::{ExplainSourceKind, build_explain_report};
use baro_core::hosts::{Endpoint, HostRegistry};
use baro_core::mcp::{
    AuthorizedGrant, MCP_15M_WINDOW_MS, MCP_DIAGNOSE_SCHEMA, MCP_HARDWARE_SIZING_SCHEMA,
    McpAuthError, McpBackend, McpCgroupTopParams, McpCgroupTopPayload, McpCgroupWindow,
    McpDiagnoseParams, McpDiagnosePayload, McpGrantStore, McpGrantSummary, McpHardwareSizingParams,
    McpHardwareSizingPayload, McpHistorySummaryParams, McpHistorySummaryPayload,
    McpHostCapabilities, McpTool, build_live_cgroup_top, build_live_history_summary,
    build_rollup_cgroup_top, build_rollup_history_summary, demo_mcp_rollup_cgroups,
    demo_mcp_sizing_report, hex_encode, redact_explain_report_for_mcp,
    redact_sizing_report_for_mcp,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::sizing::SizingWindow;
use baro_core::types::{Bytes, CgroupSample, NonNegF32, Percent, PsiMetric, SystemSnapshot};

use crate::client::{config_dir, fetch_backfill_snapshots, fetch_latest_snapshot};
use crate::diagnostics::{DiagnoseRequest, DiagnosticsTarget, diagnose};
use crate::fleet::probe_fresh_local_snapshot;
use crate::pairing::open_nofollow_readonly;
use crate::rollup_store::{
    default_rollup_db_path, query_rollup_cgroups_redacted, query_sizing_report_redacted_filter,
};
use crate::service::reject_if_symlink;

/// Maximum permitted byte size of `mcp_grants.json`.
pub const MAX_GRANTS_FILE_BYTES: u64 = 262_144;
/// Maximum permitted byte size of a `--token-file` secret input.
pub const MAX_TOKEN_FILE_BYTES: u64 = 4_096;

const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const DEMO_SEED: u64 = 7;
const DEMO_HISTORY_FRAMES: usize = 120;
const DEMO_PEAK_TICK: usize = 80;
const DEMO_HEALTHY_TICK: usize = 119;

static GRANTS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors returned by the `mcp_grants.json` store and `--token-file` loader.
#[derive(Debug)]
pub enum McpStoreError {
    InvalidPath(String),
    InvalidFormat(String),
    InvalidInput(String),
    InsecurePermissions(String),
    NotFound(String),
    Io(io::Error),
}

impl fmt::Display for McpStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid MCP path: {msg}"),
            Self::InvalidFormat(msg) => write!(f, "invalid mcp_grants.json: {msg}"),
            Self::InvalidInput(msg) | Self::InsecurePermissions(msg) | Self::NotFound(msg) => {
                write!(f, "{msg}")
            }
            Self::Io(err) => write!(f, "MCP store I/O error: {err}"),
        }
    }
}

impl std::error::Error for McpStoreError {}

impl From<io::Error> for McpStoreError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Output returned once when creating a new MCP grant (includes one-time bearer token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedMcpGrant {
    pub summary: McpGrantSummary,
    pub bearer_token: String,
}

/// Default location of `mcp_grants.json`, honoring `BARO_MCP_GRANTS_PATH`.
#[must_use]
pub fn default_grants_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os("BARO_MCP_GRANTS_PATH").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    config_dir().join("mcp_grants.json")
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn ensure_private_parent(path: &Path) -> Result<(), McpStoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        reject_if_symlink(parent).map_err(|e| McpStoreError::InvalidPath(e.to_string()))?;
        if !parent.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(parent)?;
            }
        }
    }
    Ok(())
}

fn open_grants_lock(path: &Path) -> Result<File, McpStoreError> {
    ensure_private_parent(path)?;
    let lock_path = lock_path_for(path);
    reject_if_symlink(&lock_path).map_err(|e| McpStoreError::InvalidPath(e.to_string()))?;
    let mut opts = OpenOptions::new();
    let _ = opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.mode(0o600);
        let _ = opts.custom_flags(crate::pairing::unix_open_nofollow_flags());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const REPARSE_POINT_FLAG: u32 = 0x0020_0000;
        let _ = opts.custom_flags(REPARSE_POINT_FLAG);
    }
    let file = opts.open(&lock_path)?;
    file.lock()?;
    Ok(file)
}

fn cgroup_sizing_window(window: McpCgroupWindow, now_ms: u64) -> SizingWindow {
    match window {
        McpCgroupWindow::Min15 => SizingWindow::Custom {
            from_ms: now_ms.saturating_sub(MCP_15M_WINDOW_MS),
            to_ms: now_ms,
        },
        McpCgroupWindow::Hours48 => SizingWindow::Hours48,
        McpCgroupWindow::Days30 => SizingWindow::Days30,
        McpCgroupWindow::Live | McpCgroupWindow::Days7 => SizingWindow::Days7,
    }
}

fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, McpStoreError> {
    reject_if_symlink(path).map_err(|e| McpStoreError::InvalidPath(e.to_string()))?;
    let file = open_nofollow_readonly(path).map_err(McpStoreError::InvalidPath)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(McpStoreError::InvalidPath(format!(
            "refusing non-regular file '{}'",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if (meta.permissions().mode() & 0o022) != 0 {
            return Err(McpStoreError::InsecurePermissions(String::from(
                "mcp_grants.json must not be group- or world-writable",
            )));
        }
    }
    if meta.len() > max_bytes {
        return Err(McpStoreError::InvalidFormat(format!(
            "file exceeds {max_bytes} byte limit"
        )));
    }
    let mut buf = Vec::new();
    let _ = file
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(McpStoreError::InvalidFormat(format!(
            "file exceeds {max_bytes} byte limit"
        )));
    }
    Ok(buf)
}

/// Loads and validates `mcp_grants.json` fail-closed.
/// Returns an empty store only when the file does not exist yet.
///
/// # Errors
/// Rejects symlinks, oversized files, invalid JSON, unknown fields, and unsupported schema versions.
pub fn load_grants(path: &Path) -> Result<McpGrantStore, McpStoreError> {
    reject_if_symlink(path).map_err(|e| McpStoreError::InvalidPath(e.to_string()))?;
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(McpGrantStore::default()),
        Err(err) => return Err(McpStoreError::Io(err)),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(McpStoreError::InvalidPath(format!(
                "refusing symlink path '{}'",
                path.display()
            )));
        }
        Ok(_) => {}
    }
    let bytes = read_regular_bounded(path, MAX_GRANTS_FILE_BYTES)?;
    let store: McpGrantStore = serde_json::from_slice(&bytes).map_err(|_| {
        McpStoreError::InvalidFormat(String::from("malformed JSON or unknown field"))
    })?;
    store.validate().map_err(McpStoreError::InvalidFormat)?;
    Ok(store)
}

fn save_grants_atomic(path: &Path, store: &McpGrantStore) -> Result<(), McpStoreError> {
    store.validate().map_err(McpStoreError::InvalidFormat)?;
    ensure_private_parent(path)?;
    reject_if_symlink(path).map_err(|e| McpStoreError::InvalidPath(e.to_string()))?;
    let json = serde_json::to_string_pretty(store)
        .map_err(|e| McpStoreError::InvalidFormat(e.to_string()))?;
    let seq = GRANTS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mcp_grants.json");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        let _ = opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            let _ = opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        writeln!(file, "{json}")?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(McpStoreError::Io(err));
    }
    Ok(())
}

/// Creates a new scoped MCP grant under lock, storing only its random salt and SHA-256 hash.
///
/// # Errors
/// Fails on invalid label/tools/TTL, symlink or corrupt store, CSPRNG failure, or I/O error.
pub fn create_grant(
    path: &Path,
    label: &str,
    tools: Vec<McpTool>,
    ttl_secs: Option<u64>,
    now_ms: u64,
) -> Result<CreatedMcpGrant, McpStoreError> {
    let _lock = open_grants_lock(path)?;
    let mut store = load_grants(path)?;
    let mut id_bytes = [0_u8; 4];
    let mut salt = [0_u8; 16];
    let mut secret = [0_u8; 32];
    getrandom::fill(&mut id_bytes)
        .map_err(|e| McpStoreError::Io(io::Error::other(format!("CSPRNG failed: {e}"))))?;
    getrandom::fill(&mut salt)
        .map_err(|e| McpStoreError::Io(io::Error::other(format!("CSPRNG failed: {e}"))))?;
    getrandom::fill(&mut secret)
        .map_err(|e| McpStoreError::Io(io::Error::other(format!("CSPRNG failed: {e}"))))?;
    let mut grant_id = format!("mcp-{}", hex_encode(&id_bytes));
    if store.grants.iter().any(|g| g.id == grant_id) {
        getrandom::fill(&mut id_bytes)
            .map_err(|e| McpStoreError::Io(io::Error::other(format!("CSPRNG failed: {e}"))))?;
        grant_id = format!("mcp-{}", hex_encode(&id_bytes));
    }
    let (summary, bearer_token) = store
        .add_grant_from_entropy(grant_id, label, tools, salt, secret, now_ms, ttl_secs)
        .map_err(McpStoreError::InvalidInput)?;
    save_grants_atomic(path, &store)?;
    Ok(CreatedMcpGrant {
        summary,
        bearer_token,
    })
}

/// Revokes one grant by ID under lock and persists atomically.
///
/// # Errors
/// Fails if the store is unreadable/corrupt or the grant ID is unknown.
pub fn revoke_grant(
    path: &Path,
    grant_id: &str,
    now_ms: u64,
) -> Result<McpGrantSummary, McpStoreError> {
    let _lock = open_grants_lock(path)?;
    let mut store = load_grants(path)?;
    let summary = store
        .revoke(grant_id, now_ms)
        .map_err(McpStoreError::NotFound)?;
    save_grants_atomic(path, &store)?;
    Ok(summary)
}

/// Revokes all active grants under lock and persists atomically.
///
/// # Errors
/// Fails if the store is unreadable/corrupt or cannot be saved.
pub fn revoke_all_grants(path: &Path, now_ms: u64) -> Result<usize, McpStoreError> {
    let _lock = open_grants_lock(path)?;
    let mut store = load_grants(path)?;
    let count = store.revoke_all(now_ms);
    if count > 0 {
        save_grants_atomic(path, &store)?;
    }
    Ok(count)
}

/// Removes revoked and expired grants under lock and persists atomically.
///
/// # Errors
/// Fails if the store is unreadable/corrupt or cannot be saved.
pub fn prune_inactive_grants(path: &Path, now_ms: u64) -> Result<usize, McpStoreError> {
    let _lock = open_grants_lock(path)?;
    let mut store = load_grants(path)?;
    let count = store.prune_inactive(now_ms);
    if count > 0 {
        save_grants_atomic(path, &store)?;
    }
    Ok(count)
}

/// Reads an MCP bearer token from `path` safely (rejects symlinks, files > 4 KiB, and
/// non-owner-readable permissions on Unix).
///
/// # Errors
/// Rejects symlinks, world/group-accessible files on Unix, oversized files, and empty tokens.
pub fn read_token_file(path: &Path) -> Result<String, McpStoreError> {
    reject_if_symlink(path).map_err(|e| McpStoreError::InvalidPath(e.to_string()))?;
    let file = open_nofollow_readonly(path).map_err(McpStoreError::InvalidPath)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(McpStoreError::InvalidPath(format!(
            "refusing non-regular token file '{}'",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if (meta.permissions().mode() & 0o077) != 0 {
            return Err(McpStoreError::InsecurePermissions(String::from(
                "token file must have owner-only permissions (0600)",
            )));
        }
    }
    if meta.len() > MAX_TOKEN_FILE_BYTES {
        return Err(McpStoreError::InvalidFormat(format!(
            "token file exceeds {MAX_TOKEN_FILE_BYTES} byte limit"
        )));
    }
    let mut raw = String::new();
    let _ = file
        .take(MAX_TOKEN_FILE_BYTES.saturating_add(1))
        .read_to_string(&mut raw)?;
    if raw.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(McpStoreError::InvalidFormat(format!(
            "token file exceeds {MAX_TOKEN_FILE_BYTES} byte limit"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpStoreError::InvalidInput(String::from(
            "token file is empty",
        )));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------------------------
// Live read-only MCP backend (no autostart, no remote dialing, live re-auth per request)
// ---------------------------------------------------------------------------------------------

/// Configuration for [`LiveMcpBackend`].
#[derive(Debug, Clone)]
pub struct LiveMcpConfig {
    pub grants_path: PathBuf,
    pub socket_path: Option<PathBuf>,
    pub rollup_db_path: PathBuf,
    pub demo: Option<(SimScenario, bool)>,
    pub token: Option<String>,
}

impl Default for LiveMcpConfig {
    fn default() -> Self {
        Self {
            grants_path: default_grants_path(),
            socket_path: None,
            rollup_db_path: default_rollup_db_path(),
            demo: None,
            token: None,
        }
    }
}

/// Strictly read-only, local-only backend implementing [`McpBackend`].
#[derive(Debug, Clone)]
pub struct LiveMcpBackend {
    cfg: LiveMcpConfig,
}

impl LiveMcpBackend {
    /// Constructs a backend bound to local files and sockets only.
    #[must_use]
    pub const fn new(cfg: LiveMcpConfig) -> Self {
        Self { cfg }
    }

    fn demo_snapshots(scenario: SimScenario) -> Vec<SystemSnapshot> {
        let mut sim = SimCollector::with_scenario(DEMO_SEED, scenario);
        sim.preseed_history(DEMO_HISTORY_FRAMES)
    }

    fn demo_cgroups() -> Vec<CgroupSample> {
        vec![
            CgroupSample {
                path: Arc::from("/user.slice/user-1000.slice/ml-train.service"),
                cpu_pct: NonNegF32::new(64.5),
                cpu_throttled_pct: Some(NonNegF32::new(4.0)),
                memory_current: Bytes(6 * 1_073_741_824),
                memory_peak: Some(Bytes(8 * 1_073_741_824)),
                memory_psi: Some(PsiMetric::new(Percent::new(2.5), Percent::new(0.4))),
                io_read_bytes_per_sec: 48 * 1_048_576,
                io_write_bytes_per_sec: 12 * 1_048_576,
                oom_kills_delta: 0,
                memory_high_events_delta: 0,
                memory_max_events_delta: 0,
                is_leaf: true,
            },
            CgroupSample {
                path: Arc::from("/workloads.slice/cargo-build-session-abc123.scope"),
                cpu_pct: NonNegF32::new(38.0),
                cpu_throttled_pct: Some(NonNegF32::new(12.0)),
                memory_current: Bytes(3 * 1_073_741_824),
                memory_peak: Some(Bytes(4 * 1_073_741_824)),
                memory_psi: Some(PsiMetric::new(Percent::new(0.8), Percent::ZERO)),
                io_read_bytes_per_sec: 8 * 1_048_576,
                io_write_bytes_per_sec: 24 * 1_048_576,
                oom_kills_delta: 0,
                memory_high_events_delta: 0,
                memory_max_events_delta: 0,
                is_leaf: true,
            },
        ]
    }

    // REASON(2026-12-31): Non-Unix fallback parses the loopback TCP endpoint and may return None.
    #[cfg_attr(unix, allow(clippy::unnecessary_wraps))]
    fn local_endpoint(&self) -> Option<Endpoint> {
        if let Some(sock) = &self.cfg.socket_path {
            return Some(Endpoint::Unix(sock.clone()));
        }
        #[cfg(unix)]
        {
            Some(Endpoint::Unix(crate::server::default_socket_path()))
        }
        #[cfg(not(unix))]
        {
            Endpoint::parse(&format!("tcp://{}", crate::server::default_tcp_addr())).ok()
        }
    }

    fn latest_local_snapshot_no_autostart(&self) -> Option<SystemSnapshot> {
        if let Some(sock) = &self.cfg.socket_path {
            return fetch_latest_snapshot(&[Endpoint::Unix(sock.clone())]).ok();
        }
        probe_fresh_local_snapshot(LOCAL_PROBE_TIMEOUT)
    }

    fn latest_local_snapshot_or_collect(
        &self,
    ) -> Result<(SystemSnapshot, ExplainSourceKind), String> {
        if let Some(sock) = &self.cfg.socket_path {
            let snap = fetch_latest_snapshot(&[Endpoint::Unix(sock.clone())])
                .map_err(|_| String::from("cannot reach requested local daemon socket"))?;
            return Ok((snap, ExplainSourceKind::LiveDaemon));
        }
        if let Some(snap) = probe_fresh_local_snapshot(LOCAL_PROBE_TIMEOUT) {
            return Ok((snap, ExplainSourceKind::LiveDaemon));
        }
        let mut collector = NativeCollector::new();
        let snap = collector
            .collect()
            .map_err(|err| redact_diagnostic_text(&format!("direct collector failed: {err}")))?;
        Ok((snap, ExplainSourceKind::DirectCollector))
    }

    fn redact_diagnostics(mut report: DiagnosticsReport) -> DiagnosticsReport {
        report.client.target_label =
            baro_core::diagnostics::safe_target_label(&report.client.target_label);
        if let Some(d) = &mut report.daemon {
            d.host_label = baro_core::diagnostics::safe_target_label(&d.host_label);
        }
        if let Some(note) = report.capability_note.take() {
            report.capability_note = Some(redact_diagnostic_text(&note));
        }
        for m in &mut report.metrics {
            m.detail = redact_diagnostic_text(&m.detail);
        }
        for l in &mut report.logs {
            l.message = redact_diagnostic_text(&l.message);
        }
        report
    }

    fn rollup_db_ready(&self) -> bool {
        if self.cfg.demo.is_some() {
            return true;
        }
        reject_if_symlink(&self.cfg.rollup_db_path).is_ok() && self.cfg.rollup_db_path.is_file()
    }
}

impl McpBackend for LiveMcpBackend {
    fn now_ms(&self) -> u64 {
        now_unix_ms()
    }

    fn authorize(&self) -> Result<AuthorizedGrant, McpAuthError> {
        let store = load_grants(&self.cfg.grants_path)
            .map_err(|err| McpAuthError::StoreUnavailable(err.to_string()))?;
        store.authorize(self.cfg.token.as_deref(), now_unix_ms())
    }

    fn host_capabilities(&self) -> McpHostCapabilities {
        if self.cfg.demo.is_some() {
            return McpHostCapabilities {
                demo_mode: true,
                daemon_reachable: true,
                rollup_db_available: true,
                cgroup_v2_available: true,
            };
        }
        let snap = self.latest_local_snapshot_no_autostart();
        let daemon_reachable = snap.is_some();
        let cgroup_v2_available = snap.as_ref().is_some_and(|s| !s.cgroups.is_empty());
        McpHostCapabilities {
            demo_mode: false,
            daemon_reachable,
            rollup_db_available: self.rollup_db_ready(),
            cgroup_v2_available,
        }
    }

    fn diagnose(&self, params: &McpDiagnoseParams) -> Result<McpDiagnosePayload, String> {
        let max_logs = params.resolved_max_logs()?;
        if let Some((scenario, peak)) = self.cfg.demo {
            let frames = Self::demo_snapshots(scenario);
            let idx = if peak {
                DEMO_PEAK_TICK
            } else {
                DEMO_HEALTHY_TICK
            };
            let snap = frames
                .get(idx)
                .cloned()
                .ok_or_else(|| String::from("demo snapshot missing"))?;
            let diagnostics = Self::redact_diagnostics(demo_report_with_max_logs(
                DemoDiagnosticsScenario::Healthy,
                "local",
                TargetKind::Local,
                &snap,
                max_logs,
            ));
            let explain = redact_explain_report_for_mcp(build_explain_report(
                &snap,
                ExplainSourceKind::DemoSimulation,
                snap.timestamp_ms,
            ));
            return Ok(McpDiagnosePayload {
                schema: String::from(MCP_DIAGNOSE_SCHEMA),
                read_only: true,
                redacted: true,
                diagnostics,
                unknowns: explain.verdict.unknowns.clone(),
                explain: Some(explain),
            });
        }

        let target = DiagnosticsTarget::Local {
            socket: self.cfg.socket_path.clone(),
        };
        let req = DiagnoseRequest {
            target,
            max_log_entries: max_logs,
            dial_inactive: false,
            cached_snapshot: None,
        };
        let diagnostics = Self::redact_diagnostics(
            diagnose(&req, &HostRegistry::default())
                .map_err(|err| redact_diagnostic_text(&err.to_string()))?,
        );
        let mut unknowns = Vec::new();
        let explain = match self.latest_local_snapshot_or_collect() {
            Ok((snap, source)) => {
                let report = redact_explain_report_for_mcp(build_explain_report(
                    &snap,
                    source,
                    now_unix_ms(),
                ));
                unknowns.clone_from(&report.verdict.unknowns);
                Some(report)
            }
            Err(err) => {
                unknowns.push(redact_diagnostic_text(&err));
                None
            }
        };
        Ok(McpDiagnosePayload {
            schema: String::from(MCP_DIAGNOSE_SCHEMA),
            read_only: true,
            redacted: true,
            diagnostics,
            explain,
            unknowns,
        })
    }

    fn history_summary(
        &self,
        params: &McpHistorySummaryParams,
    ) -> Result<McpHistorySummaryPayload, String> {
        let now_ms = now_unix_ms();
        let (window_label, from_ms, to_ms) = params.resolve_bounds(now_ms)?;
        let max_events = params.resolved_max_events();
        let is_15m = params.from_ms.is_none() && window_label == "15m";

        if let Some((scenario, _)) = self.cfg.demo {
            if is_15m {
                let frames = Self::demo_snapshots(scenario);
                let end = frames.last().map_or(now_ms, |f| f.timestamp_ms);
                let start = end.saturating_sub(MCP_15M_WINDOW_MS);
                return Ok(build_live_history_summary(
                    &frames,
                    start,
                    end,
                    end,
                    params.cgroup.as_deref(),
                    max_events,
                    true,
                ));
            }
            let win = match (params.from_ms, params.to_ms) {
                (Some(f), Some(t)) => SizingWindow::Custom {
                    from_ms: f,
                    to_ms: t,
                },
                _ => match window_label.as_str() {
                    "48h" => SizingWindow::Hours48,
                    "30d" => SizingWindow::Days30,
                    _ => SizingWindow::Days7,
                },
            };
            let report = demo_mcp_sizing_report(scenario, win, params.cgroup.as_deref());
            return Ok(build_rollup_history_summary(
                report, now_ms, max_events, true,
            ));
        }

        if is_15m
            && let Some(ep) = self.local_endpoint()
            && let Ok(frames) = fetch_backfill_snapshots(&[ep], Some(from_ms))
            && !frames.is_empty()
        {
            return Ok(build_live_history_summary(
                &frames,
                from_ms,
                to_ms,
                now_ms,
                params.cgroup.as_deref(),
                max_events,
                false,
            ));
        }

        let win = match (params.from_ms, params.to_ms) {
            (Some(f), Some(t)) => SizingWindow::Custom {
                from_ms: f,
                to_ms: t,
            },
            _ => match window_label.as_str() {
                "48h" => SizingWindow::Hours48,
                "30d" => SizingWindow::Days30,
                "15m" => SizingWindow::Custom { from_ms, to_ms },
                _ => SizingWindow::Days7,
            },
        };
        let report = query_sizing_report_redacted_filter(
            &self.cfg.rollup_db_path,
            win,
            params.cgroup.as_deref(),
            now_ms,
        )
        .map_err(|err| redact_diagnostic_text(&err.to_string()))?;
        Ok(build_rollup_history_summary(
            report, now_ms, max_events, false,
        ))
    }

    fn hardware_sizing(
        &self,
        params: &McpHardwareSizingParams,
    ) -> Result<McpHardwareSizingPayload, String> {
        let win = params.resolve_window()?;
        let now_ms = now_unix_ms();
        let (source, report) = if let Some((scenario, _)) = self.cfg.demo {
            (
                "demo_simulation",
                demo_mcp_sizing_report(scenario, win, params.cgroup.as_deref()),
            )
        } else {
            let r = query_sizing_report_redacted_filter(
                &self.cfg.rollup_db_path,
                win,
                params.cgroup.as_deref(),
                now_ms,
            )
            .map_err(|err| redact_diagnostic_text(&err.to_string()))?;
            ("sqlite_rollups", r)
        };
        Ok(McpHardwareSizingPayload {
            schema: String::from(MCP_HARDWARE_SIZING_SCHEMA),
            read_only: true,
            redacted: true,
            source: String::from(source),
            observed_at_ms: now_ms,
            sizing: redact_sizing_report_for_mcp(report),
        })
    }

    fn cgroup_top(&self, params: &McpCgroupTopParams) -> Result<McpCgroupTopPayload, String> {
        params.validate()?;
        let sort = params.sort.unwrap_or_default();
        let limit = params.resolved_limit();
        let window = params.window.unwrap_or_default();
        let now_ms = now_unix_ms();

        if let Some((scenario, peak)) = self.cfg.demo {
            if window == McpCgroupWindow::Live {
                let frames = Self::demo_snapshots(scenario);
                let idx = if peak {
                    DEMO_PEAK_TICK
                } else {
                    DEMO_HEALTHY_TICK
                };
                let mut snap = frames
                    .get(idx)
                    .cloned()
                    .ok_or_else(|| String::from("demo snapshot missing"))?;
                if snap.cgroups.is_empty() {
                    snap.cgroups = Self::demo_cgroups();
                }
                return Ok(build_live_cgroup_top(
                    Some(&snap),
                    snap.timestamp_ms,
                    sort,
                    limit,
                    params.cgroup.as_deref(),
                    true,
                ));
            }
            let win = cgroup_sizing_window(window, now_ms);
            let cgroups = demo_mcp_rollup_cgroups(scenario, win, params.cgroup.as_deref());
            return Ok(build_rollup_cgroup_top(
                cgroups,
                window.as_str(),
                "demo_simulation",
                now_ms,
                sort,
                limit,
            ));
        }

        if window == McpCgroupWindow::Live {
            let snap = self.latest_local_snapshot_no_autostart();
            return Ok(build_live_cgroup_top(
                snap.as_ref(),
                now_ms,
                sort,
                limit,
                params.cgroup.as_deref(),
                false,
            ));
        }

        let win = cgroup_sizing_window(window, now_ms);
        let cgroups = query_rollup_cgroups_redacted(
            &self.cfg.rollup_db_path,
            win,
            params.cgroup.as_deref(),
            now_ms,
        )
        .map_err(|err| redact_diagnostic_text(&err.to_string()))?;
        Ok(build_rollup_cgroup_top(
            cgroups,
            window.as_str(),
            "sqlite_rollups",
            now_ms,
            sort,
            limit,
        ))
    }
}
