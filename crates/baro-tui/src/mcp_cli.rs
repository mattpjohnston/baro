//! Scriptable CLI for the opt-in, read-only stdio MCP adapter (`baro mcp`).

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};

use baro_core::diagnostics::{format_utc_timestamp_ms, now_unix_ms};
use baro_core::mcp::{
    MCP_GRANT_CREATED_SCHEMA, MCP_GRANT_REVOKED_SCHEMA, MCP_GRANTS_SCHEMA, MCP_STATUS_SCHEMA,
    McpGrantStatus, McpGrantSummary, McpTool, parse_tool_list, serve_mcp_stdio,
};
use baro_core::sim::SimScenario;
use barod::mcp::{
    LiveMcpBackend, LiveMcpConfig, McpStoreError, create_grant, default_grants_path, load_grants,
    prune_inactive_grants, read_token_file, revoke_all_grants, revoke_grant,
};
use barod::rollup_store::default_rollup_db_path;

/// Command succeeded.
pub const EXIT_OK: u8 = 0;
/// Runtime, store, token-file, or I/O failure.
pub const EXIT_RUNTIME: u8 = 1;
/// Invalid CLI arguments or tool list.
pub const EXIT_USAGE: u8 = 2;

/// Help text documenting security guarantees and exit codes for `baro mcp`.
pub const MCP_AFTER_HELP: &str = "Security guarantees:\n  - Opt-in and disabled by default (zero grants on fresh installs).\n  - Stdio NDJSON only: zero network listeners, zero daemon autostart, zero remote dialing.\n  - Four strictly read-only, redacted tools: baro.diagnose, baro.history_summary,\n    baro.hardware_sizing, and baro.cgroup_top.\n  - Pass bearer tokens via BARO_MCP_TOKEN or owner-only (0600) --token-file.\n    Tokens are never accepted on argv and only salted SHA-256 hashes are stored.\n\nExit codes:\n  0  Command succeeded\n  1  Store, token-file, revocation, or I/O error\n  2  Invalid arguments or unknown tool name";

/// Deterministic demo scenario for `baro mcp serve --demo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum McpDemoScenario {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl From<McpDemoScenario> for SimScenario {
    fn from(value: McpDemoScenario) -> Self {
        match value {
            McpDemoScenario::Ml => Self::MlDataloader,
            McpDemoScenario::Agents => Self::AgentsMemory,
            McpDemoScenario::Gaming => Self::GamingStutter,
        }
    }
}

/// Top-level `baro mcp` subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum McpAction {
    /// Run the bounded NDJSON JSON-RPC 2.0 MCP server over stdin/stdout.
    Serve(McpServeArgs),
    /// Show whether opt-in MCP access is enabled, active grant counts, and allowed tools.
    Status(McpStatusArgs),
    /// Create, list, revoke, or prune scoped MCP read-only grants.
    Grant {
        #[command(subcommand)]
        action: McpGrantAction,
    },
}

/// Flags for `baro mcp serve`.
#[derive(Debug, Clone, Args)]
pub struct McpServeArgs {
    /// Owner-only (0600) file holding the MCP bearer token (alternative to `BARO_MCP_TOKEN`).
    #[arg(long, value_name = "PATH")]
    pub token_file: Option<PathBuf>,
    /// Override path to `mcp_grants.json`.
    #[arg(long, value_name = "PATH")]
    pub grants_file: Option<PathBuf>,
    /// Explicit local `barod` Unix socket path.
    #[arg(long, value_name = "PATH", conflicts_with = "demo")]
    pub socket: Option<PathBuf>,
    /// Override path to the local SQLite WAL rollup database (`history.db`).
    #[arg(long, value_name = "PATH", conflicts_with = "demo")]
    pub db: Option<PathBuf>,
    /// Serve deterministic simulated telemetry instead of live local sources.
    #[arg(long)]
    pub demo: bool,
    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, requires = "demo")]
    pub demo_scenario: Option<McpDemoScenario>,
    /// Inspect simulated peak spike frame (tick 80) instead of healthy frame (tick 119).
    #[arg(long, requires = "demo")]
    pub peak: bool,
}

/// Flags for `baro mcp status`.
#[derive(Debug, Clone, Args)]
pub struct McpStatusArgs {
    /// Override path to `mcp_grants.json`.
    #[arg(long, value_name = "PATH")]
    pub grants_file: Option<PathBuf>,
    /// Emit structured `baro.mcp.status.v1` JSON.
    #[arg(long)]
    pub json: bool,
}

/// Subcommands under `baro mcp grant`.
#[derive(Debug, Clone, Subcommand)]
pub enum McpGrantAction {
    /// Create a new scoped read-only grant and print its one-time bearer token once.
    Create(McpGrantCreateArgs),
    /// List configured grants (never prints tokens or hashes).
    List(McpGrantListArgs),
    /// Revoke one active grant immediately (takes effect on the next MCP request).
    Revoke(McpGrantRevokeArgs),
    /// Revoke all active grants immediately.
    RevokeAll(McpGrantStoreArgs),
    /// Remove revoked and expired grant records from `mcp_grants.json`.
    Prune(McpGrantStoreArgs),
}

/// Flags for `baro mcp grant create`.
#[derive(Debug, Clone, Args)]
pub struct McpGrantCreateArgs {
    /// Human-readable label for this client grant (1..=48 characters).
    #[arg(long)]
    pub label: String,
    /// Comma-separated read-only tools (`diagnose,history_summary,hardware_sizing,cgroup_top`).
    #[arg(
        long,
        default_value = "diagnose,history_summary,hardware_sizing,cgroup_top"
    )]
    pub tools: String,
    /// Optional expiration time in seconds (60..=31536000).
    #[arg(long)]
    pub ttl_secs: Option<u64>,
    /// Override path to `mcp_grants.json`.
    #[arg(long, value_name = "PATH")]
    pub grants_file: Option<PathBuf>,
    /// Emit structured `baro.mcp.grant.created.v1` JSON (includes one-time token).
    #[arg(long)]
    pub json: bool,
}

/// Flags for `baro mcp grant list`.
#[derive(Debug, Clone, Args)]
pub struct McpGrantListArgs {
    /// Override path to `mcp_grants.json`.
    #[arg(long, value_name = "PATH")]
    pub grants_file: Option<PathBuf>,
    /// Emit structured `baro.mcp.grants.v1` JSON.
    #[arg(long)]
    pub json: bool,
}

/// Flags for `baro mcp grant revoke`.
#[derive(Debug, Clone, Args)]
pub struct McpGrantRevokeArgs {
    /// Grant identifier (for example `mcp-1a2b3c4d`).
    pub id: String,
    /// Override path to `mcp_grants.json`.
    #[arg(long, value_name = "PATH")]
    pub grants_file: Option<PathBuf>,
    /// Emit structured `baro.mcp.grant.revoked.v1` JSON.
    #[arg(long)]
    pub json: bool,
}

/// Shared flags for `baro mcp grant revoke-all` and `prune`.
#[derive(Debug, Clone, Args)]
pub struct McpGrantStoreArgs {
    /// Override path to `mcp_grants.json`.
    #[arg(long, value_name = "PATH")]
    pub grants_file: Option<PathBuf>,
    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Exit-code-carrying error for `baro mcp`.
#[derive(Debug)]
pub struct McpCliError {
    pub exit_code: u8,
    pub message: String,
}

impl McpCliError {
    fn new(exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            message: message.into(),
        }
    }
}

impl fmt::Display for McpCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for McpCliError {}

fn resolve_grants_path(explicit: Option<&Path>) -> PathBuf {
    explicit.map_or_else(default_grants_path, Path::to_path_buf)
}

/// Executes a `baro mcp` action using `out` for stdout output.
///
/// # Errors
/// Returns [`McpCliError`] with exit code `1` (runtime/store) or `2` (usage).
pub fn run_mcp(action: &McpAction, out: &mut dyn Write) -> Result<(), McpCliError> {
    match action {
        McpAction::Serve(args) => run_serve(args, out),
        McpAction::Status(args) => run_status(args, out),
        McpAction::Grant { action } => run_grant_action(action, out),
    }
}

fn run_serve(args: &McpServeArgs, out: &mut dyn Write) -> Result<(), McpCliError> {
    let token = if let Some(path) = &args.token_file {
        Some(read_token_file(path).map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?)
    } else {
        std::env::var("BARO_MCP_TOKEN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let grants_path = resolve_grants_path(args.grants_file.as_deref());
    let rollup_db_path = args.db.clone().unwrap_or_else(default_rollup_db_path);
    let demo = args
        .demo
        .then(|| (args.demo_scenario.unwrap_or_default().into(), args.peak));
    let backend = LiveMcpBackend::new(LiveMcpConfig {
        grants_path,
        socket_path: args.socket.clone(),
        rollup_db_path,
        demo,
        token,
    });
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    serve_mcp_stdio(&mut reader, out, &backend)
        .map_err(|err| McpCliError::new(EXIT_RUNTIME, format!("MCP stdio I/O error: {err}")))
}

fn run_status(args: &McpStatusArgs, out: &mut dyn Write) -> Result<(), McpCliError> {
    let grants_path = resolve_grants_path(args.grants_file.as_deref());
    let store =
        load_grants(&grants_path).map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?;
    let now_ms = now_unix_ms();
    let active_grants = store.active_count(now_ms);
    let enabled = active_grants > 0;
    let total_grants = store.grants.len();
    if args.json {
        let payload = serde_json::json!({
            "schema": MCP_STATUS_SCHEMA,
            "enabled": enabled,
            "transport": "stdio",
            "network_listener": false,
            "read_only": true,
            "redacted": true,
            "active_grants": active_grants,
            "total_grants": total_grants,
            "tools": McpTool::ALL.iter().copied().map(McpTool::name).collect::<Vec<_>>(),
        });
        write_json(out, &payload)
    } else {
        let state = if enabled { "enabled" } else { "disabled" };
        let lines = format!(
            "MCP read-only access: {state} ({active_grants} active, {total_grants} stored)\n\
             Transport: local stdio NDJSON only (no network listener)\n\
             Tools: baro.diagnose, baro.history_summary, baro.hardware_sizing, baro.cgroup_top\n\
             Guarantees: read-only, redacted, no shell, no writes, no remote dialing\n"
        );
        out.write_all(lines.as_bytes())
            .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
    }
}

fn run_grant_action(action: &McpGrantAction, out: &mut dyn Write) -> Result<(), McpCliError> {
    match action {
        McpGrantAction::Create(args) => run_grant_create(args, out),
        McpGrantAction::List(args) => run_grant_list(args, out),
        McpGrantAction::Revoke(args) => {
            let path = resolve_grants_path(args.grants_file.as_deref());
            let summary = revoke_grant(&path, &args.id, now_unix_ms())
                .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?;
            if args.json {
                let payload = serde_json::json!({
                    "schema": MCP_GRANT_REVOKED_SCHEMA,
                    "grant": summary,
                });
                write_json(out, &payload)
            } else {
                writeln!(out, "Revoked MCP grant {} ({})", summary.id, summary.label)
                    .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
            }
        }
        McpGrantAction::RevokeAll(args) => {
            let path = resolve_grants_path(args.grants_file.as_deref());
            let count = revoke_all_grants(&path, now_unix_ms())
                .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?;
            if args.json {
                let payload = serde_json::json!({
                    "schema": MCP_GRANT_REVOKED_SCHEMA,
                    "revoked_count": count,
                });
                write_json(out, &payload)
            } else {
                writeln!(out, "Revoked {count} active MCP grant(s).")
                    .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
            }
        }
        McpGrantAction::Prune(args) => {
            let path = resolve_grants_path(args.grants_file.as_deref());
            let count = prune_inactive_grants(&path, now_unix_ms())
                .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?;
            if args.json {
                let payload = serde_json::json!({
                    "schema": MCP_GRANTS_SCHEMA,
                    "pruned_count": count,
                });
                write_json(out, &payload)
            } else {
                writeln!(out, "Pruned {count} inactive MCP grant(s).")
                    .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
            }
        }
    }
}

fn run_grant_create(args: &McpGrantCreateArgs, out: &mut dyn Write) -> Result<(), McpCliError> {
    let tools = parse_tool_list(&args.tools).map_err(|err| McpCliError::new(EXIT_USAGE, err))?;
    let path = resolve_grants_path(args.grants_file.as_deref());
    let created =
        create_grant(&path, &args.label, tools, args.ttl_secs, now_unix_ms()).map_err(|err| {
            let code = match err {
                McpStoreError::InvalidInput(_) => EXIT_USAGE,
                _ => EXIT_RUNTIME,
            };
            McpCliError::new(code, err.to_string())
        })?;
    if args.json {
        let payload = serde_json::json!({
            "schema": MCP_GRANT_CREATED_SCHEMA,
            "grant": created.summary,
            "token": created.bearer_token,
            "env_var": "BARO_MCP_TOKEN",
            "command": ["baro", "mcp", "serve"],
            "shown_once": true,
        });
        return write_json(out, &payload);
    }
    let expiry = created
        .summary
        .expires_at_ms
        .map_or_else(|| String::from("never"), format_utc_timestamp_ms);
    let tool_list = format_tools(&created.summary.tools);
    let text = format!(
        "Created MCP grant {} ({})\n\
         Tools: {tool_list}\n\
         Expires: {expiry}\n\
         Token (shown once): {}\n\
         Run: BARO_MCP_TOKEN=\"{}\" baro mcp serve\n",
        created.summary.id, created.summary.label, created.bearer_token, created.bearer_token
    );
    out.write_all(text.as_bytes())
        .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
}

fn run_grant_list(args: &McpGrantListArgs, out: &mut dyn Write) -> Result<(), McpCliError> {
    let path = resolve_grants_path(args.grants_file.as_deref());
    let store =
        load_grants(&path).map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?;
    let summaries = store.summaries(now_unix_ms());
    if args.json {
        let payload = serde_json::json!({
            "schema": MCP_GRANTS_SCHEMA,
            "grants": summaries,
        });
        return write_json(out, &payload);
    }
    if summaries.is_empty() {
        return out
            .write_all(b"No MCP grants configured (access disabled).\n")
            .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()));
    }
    let mut text = String::new();
    for g in &summaries {
        let expiry = g
            .expires_at_ms
            .map_or_else(|| String::from("no expiry"), format_utc_timestamp_ms);
        let _ = fmt::Write::write_fmt(
            &mut text,
            format_args!(
                "{}  {}  {}  [{}]  expires: {expiry}\n",
                g.id,
                g.status.label(),
                g.label,
                format_tools(&g.tools),
            ),
        );
    }
    out.write_all(text.as_bytes())
        .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
}

fn format_tools(tools: &[McpTool]) -> String {
    tools
        .iter()
        .copied()
        .map(McpTool::short_key)
        .collect::<Vec<_>>()
        .join(",")
}

/// Concise status summary line shared by CLI/TUI/GUI tests.
#[must_use]
pub fn count_active_grants(summaries: &[McpGrantSummary]) -> usize {
    summaries
        .iter()
        .filter(|g| g.status == McpGrantStatus::Active)
        .count()
}

fn write_json(out: &mut dyn Write, value: &serde_json::Value) -> Result<(), McpCliError> {
    serde_json::to_writer_pretty(&mut *out, value)
        .map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))?;
    writeln!(out).map_err(|err| McpCliError::new(EXIT_RUNTIME, err.to_string()))
}
