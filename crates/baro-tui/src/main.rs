#![forbid(unsafe_code)]

mod automation_cli;
#[cfg(unix)]
mod hangup;
mod history;
mod lenses;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use clap::{ArgGroup, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use baro_collectors::NativeCollector;
use baro_core::collector::{Collector, HostSource, LocalHostSource};
use baro_core::handoff::{
    DebugHandoffState, DebugInterface, DebugWindowState, HandoffRequest, ShutdownReason,
    parse_handoff_uri, summarize_debug_streams,
};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerStatus};
use baro_core::lens::evaluate;
use baro_core::markers::MarkerKind;
use baro_core::pairing::AccessScope;
use baro_core::preferences::ClientPreferences;
use baro_core::presentation::{network_rate, power_label};
use baro_core::profiles::{LensBook, Profile};
use baro_core::report::load_incident_report_file;
use baro_core::settings::DaemonSettings;
use baro_core::sim::{DEMO_HOSTS, SimCollector, SimScenario, demo_host_index};
use baro_core::types::{HostId, Lens, SystemSnapshot, format_rate};
use baro_tui::app::{AppState, LoopAction};
use baro_tui::backup_cli::{BackupAction, BackupCliError, run_backup_action};
use baro_tui::client_prefs::{ClientPrefsCommand, ClientPrefsEvent, PrefsFlushOutcome};
use baro_tui::diagnostics_cli::{
    DiagnoseArgs, DiagnoseCliError, EXIT_UNREACHABLE, EXIT_USAGE, run_diagnose,
    sanitize_clap_diagnose_error, write_diagnose_json_error,
};
use baro_tui::diagnostics_ui::DiagnosticsWorker;
use baro_tui::explain_cli::{
    EXPLAIN_AFTER_HELP, ExplainArgs, ExplainCliError, run_explain, sanitize_clap_explain_error,
    write_explain_json_error,
};
use baro_tui::fleet_cli::{FleetArgs, FleetCliError, run_fleet_action};
use baro_tui::handoff_cli::{
    HandoffRouteError, OpenArgs, TuiSessionGuard, apply_handoff_to_tui_state,
    build_tui_debug_state, emit_debug_state, sync_tui_debug_state_write_result,
};
use baro_tui::host_manager::{HostCommand, HostEvent, HostProbeSummary};
use baro_tui::lens_manager::{LensCommand, LensEvent};
use baro_tui::mcp_cli::{MCP_AFTER_HELP, McpAction, McpCliError, run_mcp};
use baro_tui::pair_cli::{
    PairAcceptArgs, PairCliError, PairConfirmArgs, PairOpenArgs, PairRejectArgs, run_pair_accept,
    run_pair_confirm, run_pair_grants, run_pair_open, run_pair_reject, run_pair_revoke,
    run_pair_status,
};
use baro_tui::prefs_cli::{PrefsAction, PrefsCliError, run_prefs_action};
use baro_tui::report_cli::{
    ReportExportArgs, ReportMarkerArgs, run_report_export, run_report_inspect, run_report_marker,
};
use baro_tui::settings::{
    ActiveDaemonState, RemoteSettingsMeta, SettingsCommand, SettingsEvent, SettingsRequest,
    SettingsResponse, SettingsTarget,
};
use baro_tui::theme::{ThemeKind, ThemePalette, load_ghostty_theme_file};
use baro_tui::ui;
#[cfg(test)]
use barod::client::build_live_peer_plan;
use barod::client::{
    LivePeerPlan, LiveSessionConfig, MultiHostManager, PeerSpec, default_hosts_registry_path,
    ensure_local_daemon, fetch_backfill_snapshots, fetch_latest_snapshot, load_host_registry,
    load_lenses, probe_endpoints, resolve_target_endpoints, stop_local_daemon,
};
use barod::pairing::{AcceptInviteRequest, OpenPairingRequest, PairHelperClient};
use barod::preferences::{
    ClientPreferencesTarget, HostEdit, default_client_preferences_target, edit_hosts,
    load_client_preferences, load_client_preferences_for, save_client_preferences_for, save_host,
    save_lens_checked,
};
use barod::remote_config::{
    RemoteConfigError, RemoteConfigInspect, RemoteTarget, inspect_remote, reset_remote,
    resolve_remote_target, restart_remote, save_remote,
};
use barod::server::{default_socket_path, default_tcp_addr};
use barod::settings as daemon_settings;

#[derive(Debug)]
struct CliExitError {
    exit_code: u8,
    message: String,
}

impl std::fmt::Display for CliExitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliExitError {}

fn cli_usage_err(msg: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(CliExitError {
        exit_code: 2,
        message: msg.into(),
    })
}

fn cli_runtime_err(msg: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(CliExitError {
        exit_code: 1,
        message: msg.into(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliScenario {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl From<CliScenario> for SimScenario {
    fn from(val: CliScenario) -> Self {
        match val {
            CliScenario::Ml => Self::MlDataloader,
            CliScenario::Agents => Self::AgentsMemory,
            CliScenario::Gaming => Self::GamingStutter,
        }
    }
}

fn demo_history(scenario: CliScenario) -> (SimCollector, Vec<SystemSnapshot>) {
    let mut sim = SimCollector::with_scenario(7, scenario.into());
    let history = sim.preseed_history(120);
    (sim, history)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliMarkerKind {
    Start,
    Finish,
    Fail,
}

impl From<CliMarkerKind> for MarkerKind {
    fn from(val: CliMarkerKind) -> Self {
        match val {
            CliMarkerKind::Start => Self::Start,
            CliMarkerKind::Finish => Self::Finish,
            CliMarkerKind::Fail => Self::Fail,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliPairScope {
    #[default]
    #[value(name = "monitoring-read-only")]
    MonitoringReadOnly,
    #[value(name = "remote-config")]
    RemoteConfig,
}

impl From<CliPairScope> for AccessScope {
    fn from(val: CliPairScope) -> Self {
        match val {
            CliPairScope::MonitoringReadOnly => Self::MonitoringReadOnly,
            CliPairScope::RemoteConfig => Self::RemoteConfig,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    version,
    name = "baro",
    about = "Calm system & workload monitor",
    after_help = "Getting started\n  baro                     Open live telemetry. Press ? for keys or q to quit.\n  baro --demo              Try sample data. Press c to investigate a peak.\n  baro history --demo --peak --json     Replay the example in a script.\n  baro-gui                 Open the desktop app.",
    args_conflicts_with_subcommands = true
)]
// REASON(2026-12-10): Clap CLI long flags mirror independent command-line switches rather than internal state.
#[allow(clippy::struct_excessive_bools)]
struct Cli {
    /// Inspect recorded samples or manage lenses, hosts and the local daemon.
    #[command(subcommand)]
    command: Option<Command>,

    /// Target host label or endpoint URI (`unix://`, `tcp://`, `pair://`, `ssh://`) to inspect or focus.
    #[arg(short = 'S', long = "host")]
    host: Option<String>,

    /// Additional peer host to include (`label=uri1,uri2`, plain URI, or configured label).
    #[arg(long = "peer", conflicts_with = "once")]
    peers: Vec<String>,

    /// Disable automatic startup of the local `barod` daemon.
    #[arg(long)]
    no_autostart: bool,

    /// Use deterministic simulated telemetry instead of live OS counters.
    #[arg(long, conflicts_with_all = ["host", "peers"])]
    demo: bool,

    /// Populate three simulated hosts (`linux-ml`, `mbp-m4`, `win-gaming`).
    #[arg(long, conflicts_with = "peers")]
    demo_multi_host: bool,

    /// Simulation scenario to preseed when `--demo` is enabled.
    #[arg(long, value_enum)]
    demo_scenario: Option<CliScenario>,

    /// Collect one snapshot and exit immediately.
    #[arg(long)]
    once: bool,

    /// Emit JSON snapshot to stdout (pair with --once).
    #[arg(long, requires = "once")]
    json: bool,

    /// Emit structured `baro.debug_state.v1` JSON introspection and exit cleanly.
    #[arg(long)]
    debug_state: bool,

    /// Optional file path for `--debug-state` JSON introspection (written atomically).
    #[arg(long, value_name = "PATH")]
    debug_state_out: Option<PathBuf>,

    /// Built-in color theme for the TUI.
    #[arg(long, value_enum, default_value_t = ThemeKind::Inherit)]
    theme: ThemeKind,

    /// Optional Ghostty color theme file overriding `--theme`.
    #[arg(long)]
    theme_file: Option<PathBuf>,

    /// Polling interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    tick_ms: u64,

    /// Optional NDJSON file of scoped task boundary markers for TUI inspection.
    #[arg(long)]
    markers_file: Option<PathBuf>,

    /// Open a saved redacted incident report offline in the TUI without connecting to a host.
    #[arg(long, conflicts_with = "once")]
    open_report: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List retained local samples or compare two samples with the Default lens.
    History(history::HistoryArgs),
    /// Describe the automation contract: schemas, units, scopes, error and exit codes.
    Capabilities(automation_cli::CapabilitiesArgs),
    /// Query recorded telemetry over a bounded range, optionally scoped to one session.
    Query(automation_cli::QueryArgs),
    /// Stream read-only telemetry events as `baro.events.v1` NDJSON.
    Events(automation_cli::EventsArgs),
    /// Manage saved workload lenses.
    Lenses {
        #[command(subcommand)]
        action: lenses::LensAction,
    },
    /// Manage saved remote hosts in `hosts.json`.
    Hosts {
        #[command(subcommand)]
        action: HostsAction,
    },
    /// Manage post-quantum peer pairing and access grants via `baro-net-pair`.
    #[command(
        after_help = "Exit codes:\n  0  Command succeeded\n  1  Runtime failure, policy disabled, permission denied, or helper unavailable\n  2  Invalid arguments"
    )]
    Pair {
        #[command(subcommand)]
        action: PairAction,
    },
    /// Manage the local `barod` telemetry daemon.
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
    /// Inspect, change, or reset shared client presentation preferences (`preferences.json`).
    #[command(
        after_help = "Notes:\n  Window density (`--density`) applies to the desktop GUI and stays independent from terminal colors (`--terminal-colors`).\n  Explicit launch flags (`baro --theme`, `baro-gui --theme`, `baro-gui --density`) override one run without writing preferences.json.\n\nExit codes:\n  0  Command succeeded\n  1  Runtime failure, malformed preferences file, conflict, or I/O error\n  2  Invalid arguments or unsupported option combination"
    )]
    Prefs {
        #[command(subcommand)]
        action: PrefsAction,
    },
    /// Export or inspect reproducible redacted incident reports and task markers.
    Report {
        #[command(subcommand)]
        action: ReportAction,
    },
    /// Open a validated `baro://` handoff URI targeting a host, window, lens, or workload.
    Open(OpenArgs),
    /// Export, validate, preview and restore portable settings backups.
    #[command(after_help = baro_tui::backup_cli::BACKUP_AFTER_HELP)]
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
    /// Diagnose a local or remote daemon and missing metrics (read-only).
    #[command(after_help = baro_tui::diagnostics_cli::DIAGNOSE_AFTER_HELP)]
    Diagnose(DiagnoseArgs),
    /// Explain the current workload bottleneck as one deterministic verdict (read-only).
    #[command(after_help = EXPLAIN_AFTER_HELP)]
    Explain(ExplainArgs),
    /// Compare health, pressure, and connection state across local and saved hosts.
    #[command(after_help = baro_tui::fleet_cli::FLEET_AFTER_HELP)]
    Fleet(FleetArgs),
    /// Summarize 48h/7d/30d hardware headroom and correlate Cede runs or cgroups.
    Sizing(baro_tui::sizing_cli::SizingArgs),
    /// Manage opt-in read-only stdio MCP grants and run the MCP server.
    #[command(after_help = MCP_AFTER_HELP)]
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
}

#[derive(Debug, Subcommand)]
enum ReportAction {
    /// Export a versioned, strictly redacted incident report locally (never uploads automatically).
    Export {
        /// Use deterministic simulated telemetry instead of live counters or a daemon.
        #[arg(long, conflicts_with_all = ["host", "socket"])]
        demo: bool,
        /// Simulation scenario when `--demo` is enabled.
        #[arg(long, value_enum)]
        demo_scenario: Option<CliScenario>,
        /// Number of deterministic frames to preseed in `--demo` mode (1..=900).
        #[arg(long)]
        frames: Option<usize>,
        /// Saved peer label or endpoint URI (`unix://`, `tcp://`, `ssh://`).
        #[arg(short = 'S', long = "host", conflicts_with = "socket")]
        host: Option<String>,
        /// Explicit local `barod` Unix socket path.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Inclusive window start timestamp in milliseconds.
        #[arg(long)]
        from_ms: Option<u64>,
        /// Inclusive window end timestamp in milliseconds.
        #[arg(long)]
        to_ms: Option<u64>,
        /// Target incident timestamp in milliseconds (defaults to peak spike or latest).
        #[arg(long)]
        at_ms: Option<u64>,
        /// Optional explicitly pinned baseline timestamp in milliseconds.
        #[arg(long)]
        baseline_ms: Option<u64>,
        /// Telemetry lens name (`Default`, `Auto`, a saved lens from `baro lenses list`, or legacy `agents`/`ml`/`gaming`).
        #[arg(long, default_value = "Default")]
        lens: String,
        /// Optional privacy-safe host alias (defaults to `host-1`).
        #[arg(long)]
        alias: Option<String>,
        /// Optional NDJSON file of scoped task boundary markers.
        #[arg(long)]
        markers: Option<PathBuf>,
        /// Write redacted JSON report atomically to a local file (`0o600` on Unix).
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Print canonical redacted JSON report to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Validate and inspect an offline redacted incident report file without original host access.
    Inspect {
        /// Path to the saved redacted incident report JSON file.
        path: PathBuf,
        /// Emit validated canonical JSON instead of readable summary text.
        #[arg(long)]
        json: bool,
    },
    /// Validate and emit one scoped task boundary marker JSON line (optional).
    Marker {
        #[arg(long)]
        producer: String,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        task_id: String,
        #[arg(long, value_enum)]
        kind: CliMarkerKind,
        #[arg(long)]
        timestamp_ms: u64,
        #[arg(long)]
        end_timestamp_ms: Option<u64>,
        #[arg(long)]
        summary: Option<String>,
        /// Explicitly mark summary text as approved for redacted report export.
        #[arg(long)]
        approve_export: bool,
        /// Safely append the validated JSON line to a local NDJSON markers file.
        #[arg(long)]
        append: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum PairAction {
    /// Inspect pairing helper availability, policy state, pending requests, and active grants.
    Status {
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Open a single-use local pairing window and display an out-of-band invite token.
    Open {
        /// Access scope granted upon local confirmation.
        #[arg(long, value_enum, default_value_t = CliPairScope::MonitoringReadOnly)]
        scope: CliPairScope,
        /// Pairing window expiration in seconds (10..=3600).
        #[arg(long, default_value_t = 300)]
        ttl: u64,
        /// Optional grant lifetime cap in seconds (clamped by device-policy.jsonc).
        #[arg(long)]
        grant_ttl: Option<u64>,
        /// Optional human-readable host label included in the invite.
        #[arg(long)]
        label: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Join a remote host using a `pair-invite/1:...` token, `#fragment` URL, or `-` for stdin.
    Accept {
        /// Out-of-band pairing invite string, or `-` to read from stdin (never echoed).
        invite: String,
        /// Optional device label shown to the host during local SAS confirmation.
        #[arg(long)]
        label: Option<String>,
        /// Optional direct socket address hint (repeatable, e.g. `127.0.0.1:12345`).
        #[arg(long = "direct-addr")]
        direct_addrs: Vec<String>,
        /// Block waiting for the host to approve/reject (default returns immediately with the 6-digit SAS).
        #[arg(long)]
        wait: bool,
        /// Save the paired `pair://` endpoint under this label in `hosts.json`.
        #[arg(long)]
        save_host: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Confirm a pending pairing request locally after verifying the 6-digit SAS code.
    Confirm {
        /// Peer 64-character hex device ID (or unique 6+ char hex prefix).
        device_id: String,
        /// Explicit pending invite ID (auto-resolved when only one invite matches `device_id`).
        #[arg(long)]
        invite_id: Option<String>,
        /// 6-digit Short Authentication String displayed on both devices.
        #[arg(long)]
        sas: String,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Reject a pending pairing request locally.
    Reject {
        /// Peer 64-character hex device ID (or unique 6+ char hex prefix).
        device_id: String,
        /// Explicit pending invite ID (auto-resolved when only one invite matches `device_id`).
        #[arg(long)]
        invite_id: Option<String>,
        /// Optional rejection reason sent to the waiting peer.
        #[arg(long)]
        reason: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// List active paired peer access grants.
    Grants {
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Revoke an active peer access grant immediately.
    Revoke {
        /// Peer 64-character hex device ID (or unique 6+ char hex prefix).
        device_id: String,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HostsAction {
    /// List configured hosts and endpoint priority lists.
    List {
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Add a host entry, or replace an existing one with `--replace`.
    Add {
        label: String,
        #[arg(required = true)]
        endpoints: Vec<String>,
        #[arg(long)]
        icon: Option<String>,
        /// Replace an existing host entry with the same label.
        #[arg(long)]
        replace: bool,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Remove a saved host entry by label.
    Remove {
        label: String,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Enable an imported-inactive host so live clients may connect to it.
    Enable {
        label: String,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Probe reachability, transport, RTT, and buffered history depth.
    Check {
        target: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ServerAction {
    /// Start the local `barod` daemon in the background.
    Start {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Probe the local or paired remote `barod` daemon status.
    Status {
        #[arg(long, conflicts_with_all = ["tcp", "host"])]
        socket: Option<PathBuf>,
        #[arg(long, conflicts_with = "host")]
        tcp: Option<String>,
        /// Target paired host label or `pair://` endpoint URI.
        #[arg(long)]
        host: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Stop the local `barod` daemon.
    Stop {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Install, enable, and start the per-user background `barod` service.
    Install {
        /// Print structured JSON output to stdout.
        #[arg(long, conflicts_with = "print")]
        json: bool,
        /// Print the generated OS service definition to stdout without installing it.
        #[arg(long, conflicts_with = "json")]
        print: bool,
    },
    /// Disable, stop, and remove the per-user background `barod` service.
    Uninstall {
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Inspect, change, or reset persistent local or paired remote `barod` settings.
    Config {
        #[command(subcommand)]
        action: ServerConfigAction,
    },
    /// Explicitly restart a local or paired remote `barod` daemon to apply saved settings (clears buffered history).
    Restart {
        /// Target paired host label or `pair://` endpoint URI.
        #[arg(long)]
        host: Option<String>,
        /// Required explicit confirmation when restarting a remote host (discards buffered history).
        #[arg(long)]
        confirm_restart: bool,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ServerConfigAction {
    /// Show saved and active local or paired remote `barod` settings.
    Show {
        /// Target paired host label or `pair://` endpoint URI.
        #[arg(long)]
        host: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Save persistent local or paired remote `barod` settings without restarting the daemon.
    #[command(group(
        ArgGroup::new("settings_update")
            .required(true)
            .multiple(true)
            .args(["tick_ms", "history_frames"])
    ))]
    Set {
        /// Target paired host label or `pair://` endpoint URI.
        #[arg(long)]
        host: Option<String>,
        /// Sampling interval in milliseconds (50..=60000).
        #[arg(long)]
        tick_ms: Option<u64>,
        /// Number of history frames buffered in memory (1..=7200).
        #[arg(long)]
        history_frames: Option<usize>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Reset persistent local or paired remote `barod` settings to defaults without restarting the daemon.
    Reset {
        /// Target paired host label or `pair://` endpoint URI.
        #[arg(long)]
        host: Option<String>,
        /// Print structured JSON output to stdout.
        #[arg(long)]
        json: bool,
    },
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        // Construct guard before entering alternate screen so raw mode always unwinds on error.
        let guard = Self;
        #[cfg(unix)]
        hangup::quit_when_terminal_closes()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), crossterm::cursor::Show, LeaveAlternateScreen);
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "baro: {err}");
            if let Some(pair_err) = err.downcast_ref::<PairCliError>() {
                return ExitCode::from(pair_err.exit_code);
            }
            if let Some(prefs_err) = err.downcast_ref::<PrefsCliError>() {
                return ExitCode::from(prefs_err.exit_code);
            }
            if let Some(backup_err) = err.downcast_ref::<BackupCliError>() {
                return ExitCode::from(backup_err.exit_code);
            }
            if let Some(diag_err) = err.downcast_ref::<DiagnoseCliError>() {
                return ExitCode::from(diag_err.exit_code);
            }
            if let Some(explain_err) = err.downcast_ref::<ExplainCliError>() {
                return ExitCode::from(explain_err.exit_code);
            }
            if let Some(mcp_err) = err.downcast_ref::<McpCliError>() {
                return ExitCode::from(mcp_err.exit_code);
            }
            if let Some(fleet_err) = err.downcast_ref::<FleetCliError>() {
                return ExitCode::from(fleet_err.exit_code);
            }
            if let Some(cli_err) = err.downcast_ref::<CliExitError>() {
                return ExitCode::from(cli_err.exit_code);
            }
            ExitCode::FAILURE
        }
    }
}

fn ensure_interactive_tty(for_offline_report: bool) {
    if !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var_os("TERM").is_some_and(|term| term == "dumb")
    {
        let message = if for_offline_report {
            "interactive report viewing needs a terminal on stdin and stdout with cursor support. Use `baro report inspect <path>` for noninteractive inspection."
        } else {
            "interactive mode needs a terminal on stdin and stdout with cursor support. Use `baro --once` or `baro --once --json` for noninteractive output."
        };
        Cli::command()
            .error(clap::error::ErrorKind::InvalidValue, message)
            .exit();
    }
}

fn load_host_registry_sanitized(path: &Path) -> Result<HostRegistry, String> {
    load_host_registry(path).map_err(|_| {
        String::from(
            "Cannot load host registry (`hosts.json`). Repair this file or move it aside to use defaults.",
        )
    })
}

const ROOT_VALUE_TAKING_FLAGS: &[&str] = &[
    "-S",
    "--host",
    "--peer",
    "--demo-scenario",
    "--debug-state-out",
    "--theme",
    "--theme-file",
    "--tick-ms",
    "--markers-file",
    "--open-report",
];

fn normalize_positional_handoff_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut expects_value = false;
    let mut found_baro_uri = false;
    for arg in args.iter().skip(1) {
        if expects_value {
            expects_value = false;
            continue;
        }
        let Some(text) = arg.to_str() else {
            continue;
        };
        if text == "--" {
            break;
        }
        if ROOT_VALUE_TAKING_FLAGS.contains(&text) {
            expects_value = true;
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        if text
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("baro://"))
        {
            found_baro_uri = true;
        }
        break;
    }
    if !found_baro_uri {
        return args;
    }
    let mut rewritten = Vec::with_capacity(args.len() + 1);
    let mut iter = args.into_iter();
    if let Some(bin) = iter.next() {
        rewritten.push(bin);
    }
    rewritten.push(std::ffi::OsString::from("open"));
    rewritten.extend(iter);
    rewritten
}

/// Returns `Some(json_requested)` when the invocation targets `subcommand`,
/// or `None` for any other subcommand or root invocation (including `--host <subcommand>`).
fn detect_subcommand_json_flag(raw_args: &[std::ffi::OsString], subcommand: &str) -> Option<bool> {
    let mut matched = false;
    let mut saw_json = false;
    let mut expects_root_value = false;
    for arg in raw_args.iter().skip(1) {
        let Some(text) = arg.to_str() else {
            expects_root_value = false;
            continue;
        };
        if !matched {
            if expects_root_value {
                expects_root_value = false;
                continue;
            }
            if text == "--" {
                return None;
            }
            if ROOT_VALUE_TAKING_FLAGS.contains(&text) {
                expects_root_value = true;
                continue;
            }
            if text == subcommand {
                matched = true;
            } else if !text.starts_with('-') {
                return None;
            }
        } else if text == "--json" {
            saw_json = true;
        }
    }
    matched.then_some(saw_json)
}

fn parse_cli() -> Result<(Cli, bool), Box<dyn std::error::Error>> {
    let raw_args = normalize_positional_handoff_args(std::env::args_os().collect());
    let diagnose_invocation = detect_subcommand_json_flag(&raw_args, "diagnose");
    let explain_invocation = detect_subcommand_json_flag(&raw_args, "explain");
    let matches = match Cli::command().try_get_matches_from(&raw_args) {
        Ok(matches) => matches,
        Err(err) => {
            if !matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) && let Some(inv) = automation_cli::detect_automation_command(&raw_args)
            {
                return Err(automation_cli::emit_parse_error(inv, &err));
            }
            if let Some(json_requested) = diagnose_invocation
                && err.use_stderr()
            {
                let message = sanitize_clap_diagnose_error(&err);
                if json_requested {
                    let mut out = io::stdout().lock();
                    let _ = write_diagnose_json_error(&mut out, EXIT_USAGE, "usage", &message);
                }
                return Err(Box::new(DiagnoseCliError {
                    exit_code: EXIT_USAGE,
                    message,
                }));
            }
            if let Some(json_requested) = explain_invocation
                && err.use_stderr()
            {
                let message = sanitize_clap_explain_error(&err);
                if json_requested {
                    let mut out = io::stdout().lock();
                    let _ = write_explain_json_error(
                        &mut out,
                        baro_tui::explain_cli::EXIT_USAGE,
                        "usage",
                        &message,
                    );
                }
                return Err(Box::new(ExplainCliError {
                    exit_code: baro_tui::explain_cli::EXIT_USAGE,
                    message,
                }));
            }
            let mut stdout = io::stdout().lock();
            if let Some(fleet_err) =
                baro_tui::fleet_cli::maybe_emit_fleet_clap_error(&raw_args, &err, &mut stdout)
            {
                let _ = stdout.flush();
                return Err(Box::new(fleet_err));
            }
            drop(stdout);
            if err.kind() == clap::error::ErrorKind::ArgumentConflict {
                let rendered = err.to_string();
                if rendered.contains("--open-report") && rendered.contains("--once") {
                    Cli::command()
                        .error(
                            clap::error::ErrorKind::ArgumentConflict,
                            "cannot combine `--open-report` with `--once`. Use `baro report inspect <path>` for noninteractive inspection.",
                        )
                        .exit();
                }
                if rendered.contains("--peer") && rendered.contains("--once") {
                    Cli::command()
                        .error(
                            clap::error::ErrorKind::ArgumentConflict,
                            "cannot combine `--peer` with `--once`. Use `--host <target> --once` to inspect a single host.",
                        )
                        .exit();
                }
            }
            err.exit();
        }
    };
    let cli = Cli::from_arg_matches(&matches)?;
    let cli_theme_override = cli.theme_file.is_some()
        || matches.value_source("theme") == Some(clap::parser::ValueSource::CommandLine);
    Ok((cli, cli_theme_override))
}

const URI_SCHEME_PREFIXES: &[&str] =
    &["unix:", "tcp:", "ssh:", "pair:", "http:", "https:", "file:"];

pub(crate) fn is_uri_like_target(value: &str) -> bool {
    if value.contains("://") || value.contains(['/', '\\', '@']) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    URI_SCHEME_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

pub(crate) fn resolve_host_endpoints_from_registry(
    target: &str,
    registry: &HostRegistry,
    usage_context: &str,
) -> Result<(Option<String>, Vec<Endpoint>), Box<dyn std::error::Error>> {
    let safe_label = (!is_uri_like_target(target))
        .then(|| {
            registry
                .get(target)
                .map(|entry| entry.label.as_str())
                .filter(|label| !is_uri_like_target(label))
                .map(str::to_owned)
        })
        .flatten();
    let (_, endpoints) = resolve_target_endpoints(target, registry).map_err(|_| {
        if is_uri_like_target(target) {
            format!(
                "Invalid endpoint URI for `{usage_context}`. Use `unix://`, `tcp://`, `pair://`, or `ssh://`."
            )
        } else {
            format!("unknown host `{target}` (add via `baro hosts add` or pass a URI)")
        }
    })?;
    Ok((safe_label, endpoints))
}

pub(crate) fn resolve_cli_host_endpoints(
    target: &str,
    usage_context: &str,
) -> Result<(Option<String>, Vec<Endpoint>), Box<dyn std::error::Error>> {
    let registry = load_host_registry_sanitized(&default_hosts_registry_path())?;
    resolve_host_endpoints_from_registry(target, &registry, usage_context)
}

fn run_host_once(
    target: &str,
    json: bool,
    debug_state: bool,
    debug_state_out: Option<&Path>,
    palette: ThemePalette,
) -> Result<(), Box<dyn std::error::Error>> {
    let (safe_label, endpoints) = resolve_cli_host_endpoints(target, "--host")?;
    let snap = fetch_latest_snapshot(&endpoints).map_err(|_| match safe_label.as_deref() {
        Some(label) => format!(
            "Cannot read snapshot for host {label}. Check connectivity and daemon version with 'baro hosts check'."
        ),
        None => String::from(
            "Cannot read snapshot from requested endpoint. Check connectivity and daemon version with 'baro hosts check'.",
        ),
    })?;
    if debug_state {
        let display_label = safe_label.as_deref().unwrap_or("endpoint");
        let transport = Endpoint::primary_transport(&endpoints)
            .unwrap_or("remote")
            .to_owned();
        let mut state = AppState::with_peers(
            vec![(
                HostId::new(display_label)?,
                PeerStatus::Connected {
                    transport,
                    rtt_ms: None,
                },
            )],
            0,
            palette,
        )
        .with_lenses(load_lenses()?);
        state.push_snapshot(snap);
        let debug_snap = build_tui_debug_state(&state, DebugInterface::Cli, None, false);
        let mut out = io::stdout().lock();
        emit_debug_state(&debug_snap, debug_state_out, &mut out)?;
        return Ok(());
    }
    emit_once(&snap, json)?;
    Ok(())
}

const LOCAL_ONCE_DAEMON_TIMEOUT: Duration = Duration::from_millis(200);

fn collect_local_once_snapshot() -> Result<SystemSnapshot, baro_core::collector::CollectError> {
    if let Some(snap) = barod::fleet::probe_fresh_local_snapshot(LOCAL_ONCE_DAEMON_TIMEOUT) {
        return Ok(snap);
    }
    // Two short samples give `--once` populated CPU/disk/network delta rates.
    let mut native = NativeCollector::new();
    let _ = native.collect()?;
    std::thread::sleep(Duration::from_millis(80));
    native.collect()
}

fn emit_local_once_or_debug_state(
    cli: &Cli,
    palette: ThemePalette,
) -> Result<(), Box<dyn std::error::Error>> {
    let snap = collect_local_once_snapshot()?;
    if cli.debug_state {
        let mut state = AppState::with_palette(palette).with_lenses(load_lenses()?);
        state.push_snapshot(snap);
        let debug_snap = build_tui_debug_state(&state, DebugInterface::Cli, None, false);
        let mut out = io::stdout().lock();
        emit_debug_state(&debug_snap, cli.debug_state_out.as_deref(), &mut out)?;
        return Ok(());
    }
    emit_once(&snap, cli.json)?;
    Ok(())
}

fn run_demo_single_cli(
    cli: &Cli,
    palette: ThemePalette,
    initial_client_prefs: Result<ClientPreferences, String>,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (sim, preseed) = demo_history(cli.demo_scenario.unwrap_or_default());
    if cli.debug_state {
        let mut state = AppState::with_history(preseed, palette)
            .with_demo_mode(true)
            .with_lenses(load_lenses()?);
        state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
        load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
        let debug_snap = build_tui_debug_state(&state, DebugInterface::Cli, None, false);
        let mut out = io::stdout().lock();
        emit_debug_state(&debug_snap, cli.debug_state_out.as_deref(), &mut out)?;
        return Ok(());
    }
    if cli.once {
        if let Some(last) = preseed.last() {
            emit_once(last, cli.json)?;
        }
        return Ok(());
    }
    let host_id = preseed
        .last()
        .map_or_else(HostId::localhost, |s| s.host.id.clone());
    let mut state = AppState::with_history(preseed, palette)
        .with_demo_mode(true)
        .with_client_preferences(initial_client_prefs.clone(), cli_theme_override);
    state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
    load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
    run_tui(
        LocalHostSource::new(host_id, sim),
        state,
        cli.tick_ms.max(100),
        false,
        initial_client_prefs,
        cli.debug_state_out.as_deref(),
        None,
    )
}

fn handle_diagnose_cmd(args: &DiagnoseArgs) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let registry = if args.demo {
        HostRegistry::default()
    } else {
        load_host_registry_sanitized(&default_hosts_registry_path()).map_err(|msg| {
            if args.json {
                let _ = write_diagnose_json_error(&mut out, EXIT_UNREACHABLE, "config", &msg);
            }
            Box::new(DiagnoseCliError {
                exit_code: EXIT_UNREACHABLE,
                message: msg,
            })
        })?
    };
    Ok(run_diagnose(args, &registry, &mut out)?)
}

fn handle_explain_cmd(args: &ExplainArgs) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let needs_registry =
        !(args.demo || args.socket.is_some() || args.tcp.is_some() || args.host.is_none());
    let registry = if needs_registry {
        load_host_registry_sanitized(&default_hosts_registry_path()).map_err(|msg| {
            if args.json {
                let _ = write_explain_json_error(
                    &mut out,
                    baro_tui::explain_cli::EXIT_RUNTIME,
                    "config",
                    &msg,
                );
            }
            Box::new(ExplainCliError {
                exit_code: baro_tui::explain_cli::EXIT_RUNTIME,
                message: msg,
            })
        })?
    } else {
        HostRegistry::default()
    };
    Ok(run_explain(args, &registry, &mut out)?)
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let (mut cli, cli_theme_override) = parse_cli()?;

    if let Some(cmd) = cli.command.take() {
        reject_misplaced_top_level_flags(&cli)?;
        match cmd {
            Command::History(args) => return history::run(&args),
            Command::Sizing(args) => return baro_tui::sizing_cli::run(&args),
            Command::Mcp { action } => {
                let mut out = io::stdout().lock();
                return Ok(run_mcp(&action, &mut out)?);
            }
            Command::Capabilities(args) => return automation_cli::run_capabilities(&args),
            Command::Query(args) => return automation_cli::run_query(&args),
            Command::Events(args) => return automation_cli::run_events_cmd(&args),
            Command::Lenses { action } => return Ok(lenses::run(action)?),
            Command::Hosts { action } => return handle_hosts_cmd(&action),
            Command::Pair { action } => return handle_pair_cmd(&action),
            Command::Server { action } => return handle_server_cmd(&action),
            Command::Prefs { action } => {
                let mut out = io::stdout().lock();
                return Ok(run_prefs_action(&action, &mut out)?);
            }
            Command::Report { action } => return handle_report_cmd(&action),
            Command::Open(args) => return handle_open_cmd(&args),
            Command::Backup { action } => {
                let mut out = io::stdout().lock();
                return Ok(run_backup_action(&action, &mut out)?);
            }
            Command::Diagnose(args) => return handle_diagnose_cmd(&args),
            Command::Explain(args) => return handle_explain_cmd(&args),
            Command::Fleet(args) => {
                let mut out = io::stdout().lock();
                return Ok(run_fleet_action(&args, &mut out)?);
            }
        }
    }

    if cli.demo_scenario.is_some() && !cli.demo && !cli.demo_multi_host {
        return Err("--demo-scenario requires --demo".into());
    }

    let noninteractive = cli.once || cli.debug_state;
    if (!noninteractive || cli.open_report.is_some()) && !cli.debug_state {
        ensure_interactive_tty(cli.open_report.is_some());
    }
    let initial_client_prefs = if noninteractive {
        Ok(ClientPreferences::default())
    } else {
        load_client_preferences().map_err(|err| err.to_string())
    };
    let palette = load_palette(&cli, cli_theme_override, &initial_client_prefs)?;

    if let Some(report_path) = &cli.open_report {
        let report = load_incident_report_file(report_path)?;
        let mut state = AppState::with_palette(palette);
        state.open_offline_viewer(report, Some(report_path.clone()));
        if cli.debug_state {
            let debug_snap = build_tui_debug_state(&state, DebugInterface::Cli, None, true);
            let mut out = io::stdout().lock();
            emit_debug_state(&debug_snap, cli.debug_state_out.as_deref(), &mut out)?;
            return Ok(());
        }
        return run_tui_offline_report(state, cli.debug_state_out.as_deref());
    }

    if cli.demo_multi_host {
        return handle_demo_multi(&cli, palette, initial_client_prefs, cli_theme_override);
    }

    if let Some(target) = &cli.host
        && noninteractive
    {
        return run_host_once(
            target,
            cli.json,
            cli.debug_state,
            cli.debug_state_out.as_deref(),
            palette,
        );
    }

    if cli.demo {
        return run_demo_single_cli(&cli, palette, initial_client_prefs, cli_theme_override);
    }

    if noninteractive {
        return emit_local_once_or_debug_state(&cli, palette);
    }

    run_live_multi(&cli, palette, initial_client_prefs, cli_theme_override)
}

fn handle_pair_cmd(action: &PairAction) -> Result<(), Box<dyn std::error::Error>> {
    let client = PairHelperClient::from_env();
    let mut out = io::stdout().lock();
    match action {
        PairAction::Status { json } => {
            let _ = run_pair_status(&client, *json, &mut out)?;
        }
        PairAction::Open {
            scope,
            ttl,
            grant_ttl,
            label,
            json,
        } => {
            let (terminal_cols, terminal_rows) = if !json && io::stdout().is_terminal() {
                crossterm::terminal::size()
                    .ok()
                    .map_or((None, None), |(c, r)| {
                        (Some(usize::from(c)), Some(usize::from(r)))
                    })
            } else {
                (None, None)
            };
            run_pair_open(
                &client,
                &PairOpenArgs {
                    scope: (*scope).into(),
                    ttl_secs: *ttl,
                    grant_ttl_secs: *grant_ttl,
                    host_label: label.clone(),
                    terminal_cols,
                    terminal_rows,
                    json: *json,
                },
                &mut out,
            )?;
        }
        PairAction::Accept {
            invite,
            label,
            direct_addrs,
            wait,
            save_host,
            json,
        } => {
            run_pair_accept(
                &client,
                &PairAcceptArgs {
                    invite: invite.clone(),
                    peer_label: label.clone(),
                    direct_addrs: direct_addrs.clone(),
                    wait_for_decision: *wait,
                    save_host: save_host.clone(),
                    json: *json,
                },
                &mut out,
            )?;
        }
        PairAction::Confirm {
            device_id,
            invite_id,
            sas,
            json,
        } => {
            let _ = run_pair_confirm(
                &client,
                &PairConfirmArgs {
                    device_id: device_id.clone(),
                    invite_id: invite_id.clone(),
                    sas: sas.clone(),
                    json: *json,
                },
                &mut out,
            )?;
        }
        PairAction::Reject {
            device_id,
            invite_id,
            reason,
            json,
        } => {
            run_pair_reject(
                &client,
                &PairRejectArgs {
                    device_id: device_id.clone(),
                    invite_id: invite_id.clone(),
                    reason: reason.clone(),
                    json: *json,
                },
                &mut out,
            )?;
        }
        PairAction::Grants { json } => {
            let _ = run_pair_grants(&client, *json, &mut out)?;
        }
        PairAction::Revoke { device_id, json } => {
            let _ = run_pair_revoke(&client, device_id, *json, &mut out)?;
        }
    }
    Ok(())
}

fn handle_hosts_cmd(action: &HostsAction) -> Result<(), Box<dyn std::error::Error>> {
    let reg_path = default_hosts_registry_path();
    let mut out = io::stdout().lock();
    let response = match action {
        HostsAction::List { json } => return list_hosts_cmd(&reg_path, *json, &mut out),
        HostsAction::Add {
            label,
            endpoints,
            icon,
            replace,
            json,
        } => {
            let host_id = HostId::new(label)?;
            let mut replaced = false;
            let updated = edit_hosts(|registry| {
                let existing = registry.get(host_id.as_str());
                if existing.is_some() && !replace {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("host `{label}` already exists. Use --replace to overwrite it"),
                    ));
                }
                replaced = existing.is_some();
                Ok(HostEdit::Save {
                    original: existing.map(|entry| entry.label.as_str().to_owned()),
                    label: host_id.as_str().to_owned(),
                    endpoints: endpoints.clone(),
                    icon: icon.clone(),
                })
            })?;
            let inactive = updated.is_inactive(host_id.as_str());
            if !json {
                writeln!(
                    out,
                    "Saved host {} -> {}",
                    host_id.as_str(),
                    reg_path.display()
                )?;
                if inactive {
                    writeln!(
                        out,
                        "Still inactive. Run `baro hosts enable {}` to connect.",
                        host_id.as_str()
                    )?;
                }
                return Ok(());
            }
            let entry = updated
                .get(host_id.as_str())
                .ok_or("Saved host missing from registry")?;
            serde_json::json!({"host":host_entry_json(entry, inactive), "replaced":replaced})
        }
        HostsAction::Remove { label, json } => {
            edit_hosts(|_| Ok(HostEdit::Remove(label.clone())))?;
            if !json {
                writeln!(out, "Removed host {label}")?;
                return Ok(());
            }
            serde_json::json!({"removed":true, "label":label})
        }
        HostsAction::Enable { label, json } => {
            let updated = edit_hosts(|_| Ok(HostEdit::Activate(label.clone())))?;
            if !json {
                writeln!(out, "Enabled host {label}")?;
                return Ok(());
            }
            let entry = updated
                .get(label)
                .ok_or("Enabled host missing from registry")?;
            serde_json::json!({"enabled":true, "host":host_entry_json(entry, false)})
        }
        HostsAction::Check { target, json } => {
            return check_hosts(
                target.as_deref(),
                &load_host_registry_sanitized(&reg_path)?,
                *json,
                &mut out,
            );
        }
    };
    writeln!(out, "{response}")?;
    Ok(())
}

fn list_hosts_cmd(
    reg_path: &Path,
    json: bool,
    out: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let registry = load_host_registry_sanitized(reg_path)?;
    if json {
        let entries: Vec<_> = registry
            .list()
            .iter()
            .map(|entry| host_entry_json(entry, registry.is_inactive(entry.label.as_str())))
            .collect();
        writeln!(out, "{}", serde_json::json!({"hosts": entries}))?;
        return Ok(());
    }
    if registry.list().is_empty() {
        writeln!(out, "No remote hosts configured ({})", reg_path.display())?;
    }
    for entry in registry.list() {
        let uris: Vec<_> = entry.endpoints.iter().map(ToString::to_string).collect();
        if registry.is_inactive(entry.label.as_str()) {
            writeln!(
                out,
                "{}\t{}\t[inactive]",
                entry.label.as_str(),
                uris.join(",")
            )?;
        } else {
            writeln!(out, "{}\t{}", entry.label.as_str(), uris.join(","))?;
        }
    }
    Ok(())
}

fn host_entry_json(entry: &HostEntry, inactive: bool) -> serde_json::Value {
    let endpoints: Vec<_> = entry.endpoints.iter().map(ToString::to_string).collect();
    if inactive {
        serde_json::json!({"label":entry.label, "endpoints":endpoints, "icon":entry.icon, "inactive":true})
    } else {
        serde_json::json!({"label":entry.label, "endpoints":endpoints, "icon":entry.icon})
    }
}

/// Hides saved labels that are themselves endpoint URIs.
fn printable_host_label(label: &str) -> &str {
    if is_uri_like_target(label) {
        "endpoint"
    } else {
        label
    }
}

fn check_hosts(
    target: Option<&str>,
    registry: &HostRegistry,
    json: bool,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let single;
    let active;
    let mut skipped: Vec<(String, String)> = Vec::new();
    let entries = if let Some(raw) = target {
        let (safe_label, endpoints) =
            resolve_host_endpoints_from_registry(raw, registry, "baro hosts check")?;
        let label = match safe_label {
            Some(saved) => HostId::new(saved)?,
            None => HostId::new("endpoint")?,
        };
        single = [HostEntry {
            label,
            endpoints,
            icon: None,
        }];
        &single[..]
    } else {
        // Restored hosts stay offline until enabled, so a bulk check reports them undialed.
        skipped.extend(
            registry
                .list()
                .iter()
                .map(|entry| entry.label.as_str())
                .filter(|label| registry.is_inactive(label))
                .map(|raw| (raw.to_owned(), printable_host_label(raw).to_owned())),
        );
        active = registry.active_registry();
        active.list()
    };
    let mut failed = 0;
    let mut results = Vec::new();
    for entry in entries {
        let label = printable_host_label(entry.label.as_str());
        match probe_endpoints(&entry.endpoints) {
            Ok(p) if json => results.push(serde_json::json!({
                "ok":true, "label":label, "host_id":p.host_id, "transport":p.transport,
                "rtt_ms":p.rtt_ms, "tick_ms":p.tick_ms, "history_len":p.history_len,
                "history_capacity":p.history_capacity,
            })),
            Ok(p) => writeln!(
                out,
                "OK  {label}  via {} ({}ms)  history {}/{}",
                p.transport, p.rtt_ms, p.history_len, p.history_capacity
            )?,
            Err(_) => {
                failed += 1;
                let error =
                    "No endpoint replied successfully. Check connectivity and the daemon version.";
                if json {
                    results.push(serde_json::json!({"ok":false, "label":label, "error":error}));
                } else {
                    writeln!(out, "ERR {label}  {error}")?;
                }
            }
        }
    }
    if json {
        let skipped_display: Vec<&str> = skipped.iter().map(|(_, disp)| disp.as_str()).collect();
        let report = serde_json::json!({
            "checked":entries.len(), "failed":failed, "results":results, "skipped_inactive":skipped_display,
        });
        writeln!(out, "{report}")?;
    } else if entries.is_empty() && skipped.is_empty() {
        writeln!(out, "No remote hosts configured.")?;
    } else {
        for (raw, disp) in &skipped {
            let cmd = inactive_enable_command(raw, disp);
            writeln!(out, "SKIP {disp}  Inactive. Run `{cmd}` to include it.")?;
        }
    }
    if failed > 0 {
        return Err(format!("{failed} host probe(s) failed").into());
    }
    Ok(())
}

fn inactive_enable_command(raw_label: &str, display_label: &str) -> String {
    if raw_label == display_label
        && !display_label.is_empty()
        && display_label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        format!("baro hosts enable {display_label}")
    } else {
        String::from("baro hosts enable <label>")
    }
}

fn handle_server_cmd(action: &ServerAction) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    match action {
        ServerAction::Start { socket } => {
            let sock = socket.clone().unwrap_or_else(default_socket_path);
            ensure_local_daemon(&sock, true)?;
            #[cfg(unix)]
            let (probe_ep, desc) = (Endpoint::Unix(sock.clone()), sock.display().to_string());
            #[cfg(not(unix))]
            let (probe_ep, desc) = {
                let addr = default_tcp_addr();
                (Endpoint::parse(&format!("tcp://{addr}"))?, addr)
            };
            let probe = probe_endpoints(&[probe_ep])?;
            writeln!(
                out,
                "barod listening on {desc} (host={}, transport={}, history={}/{})",
                probe.host_id.as_str(),
                probe.transport,
                probe.history_len,
                probe.history_capacity
            )?;
            Ok(())
        }
        ServerAction::Status {
            socket,
            tcp,
            host,
            json,
        } => handle_server_status_cmd(
            socket.as_deref(),
            tcp.as_deref(),
            host.as_deref(),
            *json,
            &mut out,
        ),
        ServerAction::Stop { socket } => {
            let sock = socket.clone().unwrap_or_else(default_socket_path);
            let pid = stop_local_daemon(&sock)
                .map_err(|err| format!("cannot stop barod ({}): {err}", sock.display()))?;
            writeln!(out, "Stopped barod (pid {pid})")?;
            Ok(())
        }
        ServerAction::Install { json, print } => handle_server_install_cmd(*json, *print, &mut out),
        ServerAction::Uninstall { json } => handle_server_uninstall_cmd(*json, &mut out),
        ServerAction::Config { action } => handle_server_config_cmd(action, &mut out),
        ServerAction::Restart {
            host,
            confirm_restart,
            json,
        } => handle_server_restart_cmd(host.as_deref(), *confirm_restart, *json, &mut out),
    }
}

fn handle_server_install_cmd(
    json: bool,
    print: bool,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if print {
        let exec = barod::service::resolve_service_barod_binary()
            .map_err(|err| cli_runtime_err(err.to_string()))?;
        let rendered = barod::service::render_service_definition(&exec)
            .map_err(|err| cli_runtime_err(err.to_string()))?;
        write!(out, "{rendered}")?;
        return Ok(());
    }
    let report = barod::service::install().map_err(|err| cli_runtime_err(err.to_string()))?;
    if json {
        serde_json::to_writer_pretty(&mut *out, &report)?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "Background service {}: {}",
            report.status.unit_name,
            report.status.short_label()
        )?;
        if let Some(ref note) = report.note {
            writeln!(out, "{note}")?;
        }
    }
    Ok(())
}

fn handle_server_uninstall_cmd(
    json: bool,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let report = barod::service::uninstall().map_err(|err| cli_runtime_err(err.to_string()))?;
    if json {
        serde_json::to_writer_pretty(&mut *out, &report)?;
        writeln!(out)?;
    } else if report.changed {
        writeln!(
            out,
            "Removed background service {}",
            report.status.unit_name
        )?;
    } else {
        writeln!(
            out,
            "Background service {} was not installed.",
            report.status.unit_name
        )?;
    }
    Ok(())
}

fn handle_server_status_cmd(
    socket: Option<&Path>,
    tcp: Option<&str>,
    host: Option<&str>,
    json: bool,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(target_spec) = host {
        let target = resolve_cli_remote_target(target_spec)?;
        let client = PairHelperClient::from_env();
        let inspected =
            inspect_remote(&client, &target).map_err(|err| cli_runtime_err(err.to_string()))?;
        return emit_remote_config_report(out, &target, &inspected, json);
    }
    let is_tcp_target = tcp.is_some();
    let endpoint = if let Some(raw_tcp) = tcp {
        let normalized = if raw_tcp.contains("://") {
            raw_tcp.to_owned()
        } else {
            format!("tcp://{raw_tcp}")
        };
        Endpoint::parse(&normalized)
            .map_err(|_| cli_usage_err("invalid `--tcp` endpoint address"))?
    } else if let Some(sock) = socket {
        Endpoint::Unix(sock.to_path_buf())
    } else if cfg!(unix) {
        Endpoint::Unix(default_socket_path())
    } else {
        Endpoint::parse(&format!("tcp://{}", default_tcp_addr()))?
    };
    let probe = probe_endpoints(&[endpoint]).map_err(|_| {
        if is_tcp_target {
            cli_runtime_err(
                "Cannot reach requested TCP barod endpoint. Check connectivity and daemon status.",
            )
        } else {
            cli_runtime_err("Cannot reach local barod daemon. Start it with `baro server start`.")
        }
    })?;
    let is_default_local = socket.is_none() && tcp.is_none() && host.is_none();
    let service_status = is_default_local.then(barod::service::status);
    if json {
        let mut payload = serde_json::json!({
            "target": "local",
            "host_id": probe.host_id.as_str(),
            "transport": probe.transport,
            "rtt_ms": probe.rtt_ms,
            "tick_ms": probe.tick_ms,
            "history_len": probe.history_len,
            "history_capacity": probe.history_capacity,
            "daemon_running": true,
        });
        if let (Some(obj), Some(svc)) = (payload.as_object_mut(), &service_status) {
            obj.insert(String::from("service"), serde_json::to_value(svc)?);
        }
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "barod running: host={} transport={} rtt={}ms history={}/{}",
            probe.host_id.as_str(),
            probe.transport,
            probe.rtt_ms,
            probe.history_len,
            probe.history_capacity
        )?;
        if let Some(ref svc) = service_status {
            writeln!(
                out,
                "Background service: {} ({})",
                svc.short_label(),
                svc.detail
            )?;
        }
    }
    Ok(())
}

fn resolve_cli_remote_target(spec: &str) -> Result<RemoteTarget, Box<dyn std::error::Error>> {
    let registry = load_host_registry(&default_hosts_registry_path()).unwrap_or_default();
    resolve_remote_target(spec, &registry).map_err(|err| match err {
        RemoteConfigError::InvalidTarget(_) => cli_usage_err(err.to_string()),
        other => cli_runtime_err(other.to_string()),
    })
}

fn remote_config_json(target: &RemoteTarget, inspected: &RemoteConfigInspect) -> serde_json::Value {
    match inspected {
        RemoteConfigInspect::Authorized(state) => serde_json::json!({
            "target": "remote",
            "label": target.label,
            "host_id": state.host_id.as_str(),
            "endpoint_id": target.endpoint_id.as_str(),
            "transport": target.transport_label(),
            "access_scope": state.access_scope.cli_name(),
            "persistent_daemon": state.persistent_daemon,
            "supported_operations": state.supported_operations,
            "saved": daemon_settings_json(state.saved),
            "active": daemon_settings_json(state.active),
            "restart_required": state.restart_required,
            "instance_id": state.instance_id,
            "read_only_reason": serde_json::Value::Null,
        }),
        RemoteConfigInspect::ReadOnly {
            host_id,
            active,
            access_scope,
            reason,
        } => serde_json::json!({
            "target": "remote",
            "label": target.label,
            "host_id": host_id.as_str(),
            "endpoint_id": target.endpoint_id.as_str(),
            "transport": target.transport_label(),
            "access_scope": access_scope.cli_name(),
            "persistent_daemon": serde_json::Value::Null,
            "supported_operations": ["inspect_readonly"],
            "saved": serde_json::Value::Null,
            "active": daemon_settings_json(*active),
            "restart_required": serde_json::Value::Null,
            "instance_id": serde_json::Value::Null,
            "read_only_reason": reason,
        }),
    }
}

fn emit_remote_config_report(
    out: &mut io::StdoutLock<'_>,
    target: &RemoteTarget,
    inspected: &RemoteConfigInspect,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        let payload = remote_config_json(target, inspected);
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }

    match inspected {
        RemoteConfigInspect::Authorized(state) => {
            writeln!(
                out,
                "Target: {} ({} via {})",
                target.label,
                state.host_id.as_str(),
                target.transport_label()
            )?;
            writeln!(out, "Access: {}", state.access_scope.label())?;
            writeln!(out, "Instance: {}", state.instance_id)?;
            writeln!(
                out,
                "Saved:  {} ms interval, {} frames (estimated retention {})",
                state.saved.tick_ms(),
                state.saved.history_frames(),
                state.saved.retention_label()
            )?;
            writeln!(
                out,
                "Active: {} ms interval, {} frames (estimated retention {})",
                state.active.tick_ms(),
                state.active.history_frames(),
                state.active.retention_label()
            )?;
            if state.restart_required {
                writeln!(
                    out,
                    "Status: restart required (run `baro server restart --host {} --confirm-restart`)",
                    target.label
                )?;
            } else {
                writeln!(out, "Status: up to date (active matches saved)")?;
            }
        }
        RemoteConfigInspect::ReadOnly {
            host_id,
            active,
            access_scope,
            reason,
        } => {
            writeln!(
                out,
                "Target: {} ({} via {})",
                target.label,
                host_id.as_str(),
                target.transport_label()
            )?;
            writeln!(out, "Access: {} ({reason})", access_scope.label())?;
            writeln!(
                out,
                "Active: {} ms interval, {} frames (estimated retention {})",
                active.tick_ms(),
                active.history_frames(),
                active.retention_label()
            )?;
            writeln!(
                out,
                "Status: read-only (remote config grant required for edits)"
            )?;
        }
    }
    Ok(())
}

fn daemon_settings_json(settings: DaemonSettings) -> serde_json::Value {
    serde_json::json!({
        "tick_ms": settings.tick_ms(),
        "history_frames": settings.history_frames(),
        "estimated_retention_ms": settings.retention_ms(),
    })
}

fn emit_server_config_report(
    out: &mut io::StdoutLock<'_>,
    path: &Path,
    saved: DaemonSettings,
    active: &io::Result<DaemonSettings>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let restart_required = active.as_ref().is_ok_and(|live| *live != saved);
    if json {
        let (active_json, daemon_running, daemon_error) = match active {
            Ok(live) => (daemon_settings_json(*live), true, serde_json::Value::Null),
            Err(err) => (
                serde_json::Value::Null,
                false,
                serde_json::Value::String(err.to_string()),
            ),
        };
        let payload = serde_json::json!({
            "target": "local",
            "config_path": path.display().to_string(),
            "saved": daemon_settings_json(saved),
            "active": active_json,
            "daemon_running": daemon_running,
            "daemon_error": daemon_error,
            "restart_required": restart_required,
        });
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }

    writeln!(out, "Target: local daemon")?;
    writeln!(out, "Config: {}", path.display())?;
    writeln!(
        out,
        "Saved:  {} ms interval, {} frames (estimated retention {})",
        saved.tick_ms(),
        saved.history_frames(),
        saved.retention_label()
    )?;
    if let Ok(live) = active {
        writeln!(
            out,
            "Active: {} ms interval, {} frames (estimated retention {})",
            live.tick_ms(),
            live.history_frames(),
            live.retention_label()
        )?;
        if restart_required {
            writeln!(
                out,
                "Status: restart required to apply saved settings (run `baro server restart`; discards buffered history)"
            )?;
        } else {
            writeln!(out, "Status: up to date (active matches saved)")?;
        }
    } else {
        writeln!(out, "Active: offline")?;
        writeln!(
            out,
            "Status: daemon offline (saved settings apply on next `baro server start`)"
        )?;
    }
    Ok(())
}

fn validate_cli_server_config_updates(
    tick_ms: Option<u64>,
    history_frames: Option<usize>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(ms) = tick_ms {
        let _ = DaemonSettings::validate_write_tick_ms(ms)
            .map_err(|err| cli_usage_err(err.to_string()))?;
    }
    if let Some(frames) = history_frames {
        let _ = DaemonSettings::validate_write_history_frames(frames)
            .map_err(|err| cli_usage_err(err.to_string()))?;
    }
    if let (Some(ms), Some(frames)) = (tick_ms, history_frames) {
        let _ = DaemonSettings::new_validated(ms, frames)
            .map_err(|err| cli_usage_err(err.to_string()))?;
    }
    Ok(())
}

fn handle_remote_server_config_cmd(
    action: &ServerConfigAction,
    out: &mut io::StdoutLock<'_>,
) -> Result<bool, Box<dyn std::error::Error>> {
    match action {
        ServerConfigAction::Show {
            host: Some(target_spec),
            json,
        } => {
            let target = resolve_cli_remote_target(target_spec)?;
            let client = PairHelperClient::from_env();
            let inspected =
                inspect_remote(&client, &target).map_err(|err| cli_runtime_err(err.to_string()))?;
            emit_remote_config_report(out, &target, &inspected, *json)?;
            Ok(true)
        }
        ServerConfigAction::Set {
            host: Some(target_spec),
            tick_ms,
            history_frames,
            json,
        } => {
            let target = resolve_cli_remote_target(target_spec)?;
            let client = PairHelperClient::from_env();
            let inspected =
                inspect_remote(&client, &target).map_err(|err| cli_runtime_err(err.to_string()))?;
            let state = match inspected {
                RemoteConfigInspect::Authorized(state) => state,
                RemoteConfigInspect::ReadOnly { reason, .. } => {
                    return Err(cli_runtime_err(
                        RemoteConfigError::PermissionDenied(reason).to_string(),
                    ));
                }
            };
            let updated = DaemonSettings::new_validated(
                tick_ms.unwrap_or(state.saved.tick_ms()),
                history_frames.unwrap_or(state.saved.history_frames()),
            )
            .map_err(|err| cli_usage_err(err.to_string()))?;
            let saved_state = save_remote(&client, &target, &state.host_id, state.saved, updated)
                .map_err(|err| cli_runtime_err(err.to_string()))?;
            emit_remote_config_report(
                out,
                &target,
                &RemoteConfigInspect::Authorized(saved_state),
                *json,
            )?;
            Ok(true)
        }
        ServerConfigAction::Reset {
            host: Some(target_spec),
            json,
        } => {
            let target = resolve_cli_remote_target(target_spec)?;
            let client = PairHelperClient::from_env();
            let inspected =
                inspect_remote(&client, &target).map_err(|err| cli_runtime_err(err.to_string()))?;
            let state = match inspected {
                RemoteConfigInspect::Authorized(state) => state,
                RemoteConfigInspect::ReadOnly { reason, .. } => {
                    return Err(cli_runtime_err(
                        RemoteConfigError::PermissionDenied(reason).to_string(),
                    ));
                }
            };
            let saved_state = reset_remote(&client, &target, &state.host_id, state.saved)
                .map_err(|err| cli_runtime_err(err.to_string()))?;
            emit_remote_config_report(
                out,
                &target,
                &RemoteConfigInspect::Authorized(saved_state),
                *json,
            )?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn handle_server_config_cmd(
    action: &ServerConfigAction,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let ServerConfigAction::Set {
        tick_ms,
        history_frames,
        ..
    } = action
    {
        validate_cli_server_config_updates(*tick_ms, *history_frames)?;
    }
    if handle_remote_server_config_cmd(action, out)? {
        return Ok(());
    }

    let path = daemon_settings::default_path();
    let expected = daemon_settings::load(&path)?;
    match action {
        ServerConfigAction::Show { json, .. } => {
            let active = daemon_settings::active();
            emit_server_config_report(out, &path, expected, &active, *json)
        }
        ServerConfigAction::Set {
            tick_ms,
            history_frames,
            json,
            ..
        } => {
            let updated = DaemonSettings::new_validated(
                tick_ms.unwrap_or(expected.tick_ms()),
                history_frames.unwrap_or(expected.history_frames()),
            )
            .map_err(|err| cli_usage_err(err.to_string()))?;
            daemon_settings::save(&path, expected, updated)?;
            let active = daemon_settings::active();
            emit_server_config_report(out, &path, updated, &active, *json)
        }
        ServerConfigAction::Reset { json, .. } => {
            let updated = DaemonSettings::default();
            daemon_settings::save(&path, expected, updated)?;
            let active = daemon_settings::active();
            emit_server_config_report(out, &path, updated, &active, *json)
        }
    }
}

fn handle_server_restart_cmd(
    host: Option<&str>,
    confirm_restart: bool,
    json: bool,
    out: &mut io::StdoutLock<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(target_spec) = host {
        if !confirm_restart {
            return Err(cli_usage_err(
                "remote restart discards buffered history; pass --confirm-restart to proceed",
            ));
        }
        let target = resolve_cli_remote_target(target_spec)?;
        let client = PairHelperClient::from_env();
        let inspected =
            inspect_remote(&client, &target).map_err(|err| cli_runtime_err(err.to_string()))?;
        let state = match inspected {
            RemoteConfigInspect::Authorized(state) => state,
            RemoteConfigInspect::ReadOnly { reason, .. } => {
                return Err(cli_runtime_err(
                    RemoteConfigError::PermissionDenied(reason).to_string(),
                ));
            }
        };
        let outcome = restart_remote(&client, &target, &state.host_id, state.saved)
            .map_err(|err| cli_runtime_err(err.to_string()))?;
        if json {
            let payload = serde_json::json!({
                "target": "remote",
                "label": target.label,
                "host_id": outcome.state.host_id.as_str(),
                "endpoint_id": target.endpoint_id.as_str(),
                "transport": target.transport_label(),
                "access_scope": outcome.state.access_scope.cli_name(),
                "restarted": true,
                "previous_instance_id": outcome.previous_instance_id,
                "instance_id": outcome.state.instance_id,
                "history_discarded": outcome.history_discarded,
                "samples_resumed": outcome.samples_resumed,
                "saved": daemon_settings_json(outcome.state.saved),
                "active": daemon_settings_json(outcome.state.active),
                "restart_required": outcome.state.restart_required,
            });
            serde_json::to_writer_pretty(&mut *out, &payload)?;
            writeln!(out)?;
            return Ok(());
        }
        writeln!(
            out,
            "Restarted {} ({}): instance {} -> {}, buffered history cleared, samples_resumed={}",
            target.label,
            outcome.state.host_id.as_str(),
            outcome.previous_instance_id,
            outcome.state.instance_id,
            outcome.samples_resumed
        )?;
        return Ok(());
    }

    let path = daemon_settings::default_path();
    let saved = daemon_settings::load(&path)?;
    let active = daemon_settings::restart(saved)?;
    if json {
        let payload = serde_json::json!({
            "target": "local",
            "config_path": path.display().to_string(),
            "restarted": true,
            "history_discarded": true,
            "saved": daemon_settings_json(saved),
            "active": daemon_settings_json(active),
            "daemon_running": true,
            "restart_required": false,
        });
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(
        out,
        "Restarted local barod (buffered history cleared): {} ms interval, {} frames (estimated retention {})",
        active.tick_ms(),
        active.history_frames(),
        active.retention_label()
    )?;
    Ok(())
}

fn handle_demo_multi(
    cli: &Cli,
    palette: ThemePalette,
    initial_client_prefs: Result<ClientPreferences, String>,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let tick_ms = cli.tick_ms.max(100);
    let active_idx = demo_host_index(cli.host.as_deref())?;
    let Some(&(scenario, seed)) = DEMO_HOSTS.get(active_idx) else {
        return Err("missing demo host".into());
    };
    let label = cli.host.as_deref().unwrap_or(scenario.host_name());
    if cli.debug_state {
        let mut state = build_preseeded_demo_multi_state(active_idx, label, palette)?;
        load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
        let debug_snap = build_tui_debug_state(&state, DebugInterface::Cli, None, false);
        let mut out = io::stdout().lock();
        emit_debug_state(&debug_snap, cli.debug_state_out.as_deref(), &mut out)?;
        return Ok(());
    }
    if cli.once {
        let mut sim = SimCollector::with_scenario(seed, scenario);
        let preseed = sim.preseed_history(120);
        if let Some(mut last) = preseed.into_iter().last() {
            last.host.id = HostId::new(label)?;
            emit_once(&last, cli.json)?;
        }
        return Ok(());
    }

    let DemoMultiSpecs {
        initial_slots,
        peer_specs,
    } = build_demo_multi_specs(active_idx, label, tick_ms)?;
    let mut state = AppState::with_peers(initial_slots, active_idx, palette)
        .with_demo_mode(true)
        .with_client_preferences(initial_client_prefs.clone(), cli_theme_override);
    state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
    load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
    let manager = MultiHostManager::start(peer_specs);
    run_tui_multi(
        manager,
        state,
        initial_client_prefs,
        None,
        None,
        cli.debug_state_out.as_deref(),
        None,
    )
}

struct DemoMultiSpecs {
    initial_slots: Vec<(HostId, PeerStatus)>,
    peer_specs: Vec<PeerSpec>,
}

fn build_demo_multi_specs(
    active_idx: usize,
    active_label: &str,
    tick_ms: u64,
) -> Result<DemoMultiSpecs, Box<dyn std::error::Error>> {
    let mut initial_slots = Vec::with_capacity(DEMO_HOSTS.len());
    let mut peer_specs = Vec::with_capacity(DEMO_HOSTS.len());
    for (idx, (scenario, seed)) in DEMO_HOSTS.into_iter().enumerate() {
        let name = if idx == active_idx {
            active_label
        } else {
            scenario.host_name()
        };
        let label = HostId::new(name)?;
        let status = demo_peer_status(scenario);
        initial_slots.push((label.clone(), status.clone()));
        peer_specs.push(PeerSpec::DemoSimulated {
            label,
            seed,
            scenario,
            preseed_count: 120,
            tick_ms,
            status,
        });
    }
    Ok(DemoMultiSpecs {
        initial_slots,
        peer_specs,
    })
}

fn demo_peer_status(scenario: SimScenario) -> PeerStatus {
    match scenario {
        SimScenario::AgentsMemory => PeerStatus::Local,
        SimScenario::MlDataloader => PeerStatus::Connected {
            transport: String::from("ts"),
            rtt_ms: Some(4),
        },
        SimScenario::GamingStutter => PeerStatus::Connected {
            transport: String::from("ssh"),
            rtt_ms: Some(12),
        },
    }
}

fn build_preseeded_demo_multi_state(
    active_idx: usize,
    active_label: &str,
    palette: ThemePalette,
) -> Result<AppState, Box<dyn std::error::Error>> {
    let mut initial_slots = Vec::with_capacity(DEMO_HOSTS.len());
    for (idx, (scenario, _)) in DEMO_HOSTS.into_iter().enumerate() {
        let name = if idx == active_idx {
            active_label
        } else {
            scenario.host_name()
        };
        initial_slots.push((HostId::new(name)?, demo_peer_status(scenario)));
    }
    let mut state = AppState::with_peers(initial_slots, active_idx, palette)
        .with_demo_mode(true)
        .with_lenses(load_lenses()?);
    state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
    for (idx, (scenario, seed)) in DEMO_HOSTS.into_iter().enumerate() {
        let mut sim = SimCollector::with_scenario(seed, scenario);
        let mut frames = sim.preseed_history(120);
        if idx == active_idx {
            let host_id = HostId::new(active_label)?;
            for frame in &mut frames {
                frame.host.id = host_id.clone();
            }
        }
        state.push_peer_backfill(idx, frames);
    }
    Ok(state)
}

fn build_live_launch_plan(
    cli: &Cli,
    registry: &HostRegistry,
) -> Result<(LiveSessionConfig, LivePeerPlan), String> {
    let session = LiveSessionConfig::new(
        cli.host.clone(),
        cli.peers.clone(),
        !cli.no_autostart,
        cli.tick_ms,
    );
    let launch = registry.launch_registry(cli.host.as_deref(), &cli.peers);
    let plan = session.build_initial_plan(&launch)?;
    Ok((session, plan))
}

fn run_live_multi(
    cli: &Cli,
    palette: ThemePalette,
    initial_client_prefs: Result<ClientPreferences, String>,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let registry = load_host_registry_sanitized(&default_hosts_registry_path())?;
    let (session, plan) = build_live_launch_plan(cli, &registry)?;
    let source_kind = if cli.no_autostart && cli.host.is_none() && cli.peers.is_empty() {
        baro_core::report::ReplaySourceKind::LocalCollector
    } else {
        baro_core::report::ReplaySourceKind::LiveDaemon
    };
    let mut state = AppState::with_peers(plan.initial_slots.clone(), plan.active_idx, palette)
        .with_plan_metadata(&plan)
        .with_client_preferences(initial_client_prefs.clone(), cli_theme_override);
    state.set_report_source_kind(source_kind);
    load_optional_tui_markers(&mut state, cli.markers_file.as_deref())?;
    let manager = MultiHostManager::start_plan(&plan);
    run_tui_multi(
        manager,
        state,
        initial_client_prefs,
        Some(&session),
        Some(registry),
        cli.debug_state_out.as_deref(),
        None,
    )
}

fn load_optional_tui_markers(
    state: &mut AppState,
    path: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(p) = path {
        let _ = state.markers.attach_file(p.to_path_buf())?;
    }
    Ok(())
}

fn reject_misplaced_top_level_flags(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let misplaced = cli.demo
        || cli.demo_multi_host
        || cli.demo_scenario.is_some()
        || cli.host.is_some()
        || !cli.peers.is_empty()
        || cli.no_autostart
        || cli.once
        || cli.json
        || cli.debug_state
        || cli.debug_state_out.is_some()
        || cli.markers_file.is_some()
        || cli.open_report.is_some();
    if misplaced {
        return Err(
            "source or output flags must follow the subcommand (for example: baro report export --demo --json)"
                .into(),
        );
    }
    Ok(())
}

fn map_handoff_route_err(err: HandoffRouteError) -> Box<dyn std::error::Error> {
    match err {
        HandoffRouteError::Usage(msg) => cli_usage_err(msg),
        HandoffRouteError::Runtime(msg) => cli_runtime_err(msg),
    }
}

fn handle_open_cmd(args: &OpenArgs) -> Result<(), Box<dyn std::error::Error>> {
    let cli_theme_override = args.theme_file.is_some() || args.theme != ThemeKind::Inherit;
    run_handoff_open(args, cli_theme_override)
}

fn run_handoff_open(
    args: &OpenArgs,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let request = parse_handoff_uri(&args.uri).map_err(|err| cli_usage_err(err.to_string()))?;
    if args.demo_scenario.is_some() && !args.demo && !args.demo_multi_host {
        return Err(cli_usage_err("--demo-scenario requires --demo"));
    }

    let noninteractive = args.once || args.debug_state;
    if !noninteractive {
        ensure_interactive_tty(false);
    }
    let initial_client_prefs = if noninteractive {
        Ok(ClientPreferences::default())
    } else {
        load_client_preferences().map_err(|err| err.to_string())
    };
    let palette = if let Some(path) = &args.theme_file {
        load_ghostty_theme_file(path)?
    } else if cli_theme_override {
        ThemePalette::from_kind(args.theme)
    } else {
        let kind = initial_client_prefs
            .as_ref()
            .map_or(ThemeKind::Inherit, |prefs| prefs.terminal_colors.into());
        ThemePalette::from_kind(kind)
    };

    if args.demo_multi_host {
        return run_handoff_open_demo_multi(
            args,
            &request,
            palette,
            initial_client_prefs,
            cli_theme_override,
        );
    }
    if args.demo {
        return run_handoff_open_demo_single(
            args,
            &request,
            palette,
            initial_client_prefs,
            cli_theme_override,
        );
    }
    run_handoff_open_live(
        args,
        &request,
        palette,
        initial_client_prefs,
        cli_theme_override,
    )
}

fn run_handoff_open_demo_multi(
    args: &OpenArgs,
    request: &HandoffRequest,
    palette: ThemePalette,
    initial_client_prefs: Result<ClientPreferences, String>,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let active_idx = demo_host_index(request.host.as_deref()).map_err(cli_runtime_err)?;
    let Some(&(scenario, _)) = DEMO_HOSTS.get(active_idx) else {
        return Err(cli_runtime_err("missing demo host"));
    };
    let label = request.host.as_deref().unwrap_or(scenario.host_name());

    if args.once || args.debug_state {
        let mut state = build_preseeded_demo_multi_state(active_idx, label, palette)?;
        load_optional_tui_markers(&mut state, args.markers_file.as_deref())?;
        let outcome =
            apply_handoff_to_tui_state(&mut state, request).map_err(map_handoff_route_err)?;
        return finish_handoff_noninteractive(args, &state, &outcome);
    }

    let tick_ms = args.tick_ms.max(100);
    let DemoMultiSpecs {
        initial_slots,
        peer_specs,
    } = build_demo_multi_specs(active_idx, label, tick_ms)?;
    let mut state = AppState::with_peers(initial_slots, active_idx, palette)
        .with_demo_mode(true)
        .with_lenses(load_lenses()?)
        .with_client_preferences(initial_client_prefs.clone(), cli_theme_override);
    state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
    load_optional_tui_markers(&mut state, args.markers_file.as_deref())?;
    let _ = apply_handoff_to_tui_state(&mut state, request).map_err(map_handoff_route_err)?;
    let manager = MultiHostManager::start(peer_specs);
    run_tui_multi(
        manager,
        state,
        initial_client_prefs,
        None,
        None,
        args.debug_state_out.as_deref(),
        Some(request.clone()),
    )
}

fn run_handoff_open_demo_single(
    args: &OpenArgs,
    request: &HandoffRequest,
    palette: ThemePalette,
    initial_client_prefs: Result<ClientPreferences, String>,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (scenario, seed) = if let Some(alias) = request.host.as_deref() {
        let idx = demo_host_index(Some(alias)).map_err(cli_runtime_err)?;
        let Some(&(matched_scenario, matched_seed)) = DEMO_HOSTS.get(idx) else {
            return Err(cli_runtime_err("missing demo host"));
        };
        if let Some(explicit) = args.demo_scenario
            && SimScenario::from(explicit) != matched_scenario
        {
            return Err(cli_usage_err(format!(
                "handoff host `{alias}` conflicts with explicit `--demo-scenario`"
            )));
        }
        (matched_scenario, matched_seed)
    } else {
        (SimScenario::from(args.demo_scenario.unwrap_or_default()), 7)
    };

    let mut sim = SimCollector::with_scenario(seed, scenario);
    let preseed = sim.preseed_history(120);
    let host_id = preseed
        .last()
        .map_or_else(HostId::localhost, |s| s.host.id.clone());
    let mut state = AppState::with_history(preseed, palette)
        .with_demo_mode(true)
        .with_lenses(load_lenses()?)
        .with_client_preferences(initial_client_prefs.clone(), cli_theme_override);
    state.set_report_source_kind(baro_core::report::ReplaySourceKind::DemoSimulation);
    load_optional_tui_markers(&mut state, args.markers_file.as_deref())?;
    let outcome = apply_handoff_to_tui_state(&mut state, request).map_err(map_handoff_route_err)?;

    if args.once || args.debug_state {
        return finish_handoff_noninteractive(args, &state, &outcome);
    }

    run_tui(
        LocalHostSource::new(host_id, sim),
        state,
        args.tick_ms.max(100),
        false,
        initial_client_prefs,
        args.debug_state_out.as_deref(),
        Some(request),
    )
}

fn run_handoff_open_live(
    args: &OpenArgs,
    request: &HandoffRequest,
    palette: ThemePalette,
    initial_client_prefs: Result<ClientPreferences, String>,
    cli_theme_override: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let registry = load_host_registry_sanitized(&default_hosts_registry_path())?;
    let target_remote = match request.host.as_deref() {
        None => None,
        Some(alias) if alias.eq_ignore_ascii_case("local") => None,
        Some(alias) => {
            let Some(entry) = registry.get(alias) else {
                return Err(cli_runtime_err(format!(
                    "unknown host `{alias}` (add via `baro hosts add` before opening via `baro://`)"
                )));
            };
            if registry.is_inactive(entry.label.as_str()) {
                let disp = printable_host_label(entry.label.as_str());
                let cmd = inactive_enable_command(entry.label.as_str(), disp);
                return Err(cli_runtime_err(format!(
                    "host `{disp}` is inactive (run `{cmd}` before opening via `baro://`)"
                )));
            }
            Some(entry.clone())
        }
    };

    if args.once || args.debug_state {
        let lenses = load_lenses()?;
        let mut state = if let Some(entry) = target_remote {
            let transport = Endpoint::primary_transport(&entry.endpoints)
                .unwrap_or("remote")
                .to_owned();
            let frames = match fetch_backfill_snapshots(&entry.endpoints, None) {
                Ok(frames) if !frames.is_empty() => frames,
                _ => vec![fetch_latest_snapshot(&entry.endpoints).map_err(|_| {
                    cli_runtime_err(format!(
                        "Cannot read snapshot for host {}. Check connectivity and daemon version with 'baro hosts check'.",
                        entry.label.as_str()
                    ))
                })?],
            };
            let mut st = AppState::with_peers(
                vec![(
                    entry.label,
                    PeerStatus::Connected {
                        transport,
                        rtt_ms: None,
                    },
                )],
                0,
                palette,
            )
            .with_lenses(lenses);
            st.push_peer_backfill(0, frames);
            st
        } else {
            let local_frames = load_local_daemon_backfill_for_handoff();
            if local_frames.is_empty() {
                let mut native = NativeCollector::new();
                let _ = native.collect()?;
                std::thread::sleep(Duration::from_millis(80));
                let snap = native.collect()?;
                let mut st = AppState::with_palette(palette).with_lenses(lenses);
                st.push_snapshot(snap);
                st
            } else {
                AppState::with_history(local_frames, palette).with_lenses(lenses)
            }
        };
        load_optional_tui_markers(&mut state, args.markers_file.as_deref())?;
        let outcome =
            apply_handoff_to_tui_state(&mut state, request).map_err(map_handoff_route_err)?;
        return finish_handoff_noninteractive(args, &state, &outcome);
    }

    let host_target = target_remote.map(|entry| entry.label.as_str().to_owned());
    let session = LiveSessionConfig::new(host_target, Vec::new(), !args.no_autostart, args.tick_ms);
    let plan = session.build_initial_plan(&registry.active_registry())?;
    let source_kind = if args.no_autostart && request.host.is_none() {
        baro_core::report::ReplaySourceKind::LocalCollector
    } else {
        baro_core::report::ReplaySourceKind::LiveDaemon
    };
    let mut state = AppState::with_peers(plan.initial_slots.clone(), plan.active_idx, palette)
        .with_plan_metadata(&plan)
        .with_lenses(load_lenses()?)
        .with_client_preferences(initial_client_prefs.clone(), cli_theme_override);
    state.set_report_source_kind(source_kind);
    load_optional_tui_markers(&mut state, args.markers_file.as_deref())?;
    let _ = apply_handoff_to_tui_state(&mut state, request).map_err(map_handoff_route_err)?;
    let manager = MultiHostManager::start_plan(&plan);
    run_tui_multi(
        manager,
        state,
        initial_client_prefs,
        Some(&session),
        Some(registry),
        args.debug_state_out.as_deref(),
        Some(request.clone()),
    )
}

fn load_local_daemon_backfill_for_handoff() -> Vec<SystemSnapshot> {
    #[cfg(unix)]
    let endpoint = Some(Endpoint::Unix(default_socket_path()));
    #[cfg(not(unix))]
    let endpoint = Endpoint::parse(&format!("tcp://{}", default_tcp_addr())).ok();
    endpoint
        .and_then(|ep| fetch_backfill_snapshots(&[ep], None).ok())
        .unwrap_or_default()
}

fn finish_handoff_noninteractive(
    args: &OpenArgs,
    state: &AppState,
    outcome: &DebugHandoffState,
) -> Result<(), Box<dyn std::error::Error>> {
    if args.debug_state {
        let debug_snap = build_tui_debug_state(state, DebugInterface::Cli, None, false);
        let mut out = io::stdout().lock();
        emit_debug_state(&debug_snap, args.debug_state_out.as_deref(), &mut out)?;
        return Ok(());
    }
    if !outcome.applied {
        let msg = outcome
            .notice
            .clone()
            .unwrap_or_else(|| String::from("requested handoff target is unavailable"));
        return Err(cli_runtime_err(msg));
    }
    if let Some(snap) = state.active_snapshot() {
        emit_once(&snap, args.json)?;
    }
    Ok(())
}

fn profile_uses_custom_thresholds(profile: &Profile) -> bool {
    let preset = Profile::preset(profile.base);
    profile.memory_warning != preset.memory_warning
        || profile.cpu_psi_warning != preset.cpu_psi_warning
}

fn resolve_report_lens(raw: &str) -> Result<(Lens, bool), Box<dyn std::error::Error>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(cli_usage_err(
            "lens name cannot be empty (use `Default`, `Auto`, or a saved lens from `baro lenses list`)",
        ));
    }
    let key = trimmed.to_lowercase();
    if key == "default" {
        return Ok((Lens::General, false));
    }
    let book = load_lenses()?;
    if key == "auto" {
        let custom = if book.config().hide_auto {
            let mut unhidden = book.config().clone();
            unhidden.hide_auto = false;
            LensBook::try_from(unhidden).is_ok_and(|effective| effective.uses_custom_thresholds(1))
        } else {
            book.uses_custom_thresholds(1)
        };
        return Ok((Lens::Auto, custom));
    }
    if let Some(profile) = book
        .config()
        .profiles
        .iter()
        .find(|p| p.name.to_lowercase() == key)
    {
        let custom = book
            .visible()
            .position(|name| name.to_lowercase() == key)
            .map_or_else(
                || profile_uses_custom_thresholds(profile),
                |idx| book.uses_custom_thresholds(idx),
            );
        return Ok((profile.base, custom));
    }
    let builtin = match key.as_str() {
        "general" => Some(Lens::General),
        "agents" | "development" => Some(Lens::Agents),
        "ml" | "ml-compute" | "compute" => Some(Lens::MlCompute),
        "gaming" => Some(Lens::Gaming),
        "server" => Some(Lens::Server),
        _ => None,
    };
    builtin.map_or_else(
        || {
            Err(cli_usage_err(format!(
                "unknown lens `{trimmed}` (use `Default`, `Auto`, or a saved lens from `baro lenses list`)"
            )))
        },
        |lens| Ok((lens, false)),
    )
}

fn handle_report_cmd(action: &ReportAction) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    match action {
        ReportAction::Export {
            demo,
            demo_scenario,
            frames,
            host,
            socket,
            from_ms,
            to_ms,
            at_ms,
            baseline_ms,
            lens,
            alias,
            markers,
            output,
            json,
        } => {
            if !*demo && (demo_scenario.is_some() || frames.is_some()) {
                return Err("--demo-scenario and --frames require --demo".into());
            }
            let (resolved_lens, custom_thresholds_active) = resolve_report_lens(lens)?;
            let args = ReportExportArgs {
                demo: *demo,
                demo_scenario: demo_scenario.unwrap_or(CliScenario::Ml).into(),
                demo_frames: frames.unwrap_or(120),
                host: host.clone(),
                socket: socket.clone(),
                from_ms: *from_ms,
                to_ms: *to_ms,
                at_ms: *at_ms,
                baseline_ms: *baseline_ms,
                lens: resolved_lens,
                custom_thresholds_active,
                alias: alias.clone(),
                markers: markers.clone(),
                output: output.clone(),
                json: *json,
            };
            let _ = run_report_export(&args, &mut out)?;
            Ok(())
        }
        ReportAction::Inspect { path, json } => {
            let _ = run_report_inspect(path, *json, &mut out)?;
            Ok(())
        }
        ReportAction::Marker {
            producer,
            scope,
            task_id,
            kind,
            timestamp_ms,
            end_timestamp_ms,
            summary,
            approve_export,
            append,
        } => {
            let args = ReportMarkerArgs {
                producer: producer.clone(),
                scope: scope.clone(),
                task_id: task_id.clone(),
                kind: (*kind).into(),
                timestamp_ms: *timestamp_ms,
                end_timestamp_ms: *end_timestamp_ms,
                summary: summary.clone(),
                approve_export: *approve_export,
                append: append.clone(),
            };
            let _ = run_report_marker(&args, &mut out)?;
            Ok(())
        }
    }
}

fn tui_window_state(terminal: &Terminal<CrosstermBackend<io::Stdout>>) -> Option<DebugWindowState> {
    terminal.size().ok().map(|size| DebugWindowState {
        width: f32::from(size.width),
        height: f32::from(size.height),
        scale_factor: None,
        focused: true,
        visible: true,
        rail_collapsed: false,
    })
}

fn write_optional_tui_debug_state(
    state: &mut AppState,
    terminal: &Terminal<CrosstermBackend<io::Stdout>>,
    out_path: Option<&Path>,
    detached: bool,
    last_write_error: &mut Option<String>,
) -> bool {
    let Some(path) = out_path else {
        return false;
    };
    let snap = build_tui_debug_state(
        state,
        DebugInterface::Tui,
        tui_window_state(terminal),
        detached,
    );
    let mut sink = io::sink();
    let result = emit_debug_state(&snap, Some(path), &mut sink);
    sync_tui_debug_state_write_result(state, result, last_write_error)
}

fn finish_tui_terminal(
    state: &mut AppState,
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    guard: TerminalGuard,
    debug_state_out: Option<&Path>,
    flush_warning: Option<String>,
    debug_state_write_error: &mut Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _ = write_optional_tui_debug_state(
        state,
        &terminal,
        debug_state_out,
        true,
        debug_state_write_error,
    );
    drop(terminal);
    drop(guard);
    if let Some(warning) = flush_warning {
        let _ = writeln!(io::stderr(), "{warning}");
    }
    if let Some(err) = debug_state_write_error.take() {
        return Err(cli_runtime_err(format!(
            "failed to write debug state output: {err}"
        )));
    }
    Ok(())
}

fn run_tui_offline_report(
    mut state: AppState,
    debug_state_out: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    ensure_interactive_tty(true);
    let guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut needs_redraw = true;
    let mut debug_state_write_error: Option<String> = None;

    loop {
        if needs_redraw {
            terminal.draw(|frame| ui::render(frame, &state))?;
            needs_redraw = write_optional_tui_debug_state(
                &mut state,
                &terminal,
                debug_state_out,
                true,
                &mut debug_state_write_error,
            );
        }
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) => match state.handle_key(key) {
                    LoopAction::Quit => break,
                    LoopAction::Redraw => needs_redraw = true,
                    LoopAction::Ignore => {}
                },
                Event::Resize(_, _) => needs_redraw = true,
                _ => {}
            }
        }
    }
    finish_tui_terminal(
        &mut state,
        terminal,
        guard,
        debug_state_out,
        None,
        &mut debug_state_write_error,
    )
}

fn load_palette(
    cli: &Cli,
    cli_theme_override: bool,
    initial_prefs: &Result<ClientPreferences, String>,
) -> Result<ThemePalette, Box<dyn std::error::Error>> {
    if let Some(path) = &cli.theme_file {
        return Ok(load_ghostty_theme_file(path)?);
    }
    if cli_theme_override {
        return Ok(ThemePalette::from_kind(cli.theme));
    }
    let kind = initial_prefs
        .as_ref()
        .map_or(ThemeKind::Inherit, |prefs| prefs.terminal_colors.into());
    Ok(ThemePalette::from_kind(kind))
}

fn emit_once(snapshot: &SystemSnapshot, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, snapshot)?;
        writeln!(out)?;
    } else {
        let view = evaluate(snapshot, Lens::General);
        let mem = &snapshot.memory;
        write!(
            out,
            "baro {} ({})  {}  CPU {:.0}%  Memory {:.0}% used  {} available  Pressure score {:.0}/100",
            snapshot.host.id.as_str(),
            snapshot.host.os_name,
            view.health.label(),
            snapshot.cpu.total_pct.value(),
            mem.used_pct.value(),
            mem.available.format_compact(),
            mem.pressure_pct.value(),
        )?;
        if let Some(psi) = mem.psi {
            write!(out, "  Memory wait (10s)")?;
            if let Some(some) = psi.some_avg10 {
                write!(out, " {:.1}% some", some.value())?;
            }
            write!(out, " {:.1}% full", psi.full_avg10.value())?;
        }
        if let Some(note) = baro_core::presentation::memory_vmstat_note(mem) {
            write!(out, "  {note}")?;
        }
        if let Some(qd) = snapshot.storage.queue_depth {
            write!(out, "  Q {:.1}", qd.value())?;
        }
        write!(
            out,
            "  GPUs {}  Network {}",
            snapshot.gpus.len(),
            format_rate(network_rate(snapshot))
        )?;
        let power = power_label(snapshot);
        if !power.is_empty() {
            write!(out, "  {power}")?;
        }
        if let Some(cg) = baro_core::presentation::top_active_cgroup_summary(&snapshot.cgroups) {
            write!(out, "  Top host cgroup {cg}")?;
        }
        let banner = baro_core::explain::banner_verdict(&view);
        if banner.state != baro_core::types::HealthState::Healthy {
            write!(out, "  {}  {}", banner.title, banner.detail)?;
        }
        writeln!(out)?;
    }
    Ok(())
}

struct SettingsWorker {
    cmd_tx: mpsc::Sender<SettingsRequest>,
    ev_rx: mpsc::Receiver<SettingsResponse>,
}

impl SettingsWorker {
    fn spawn() -> io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<SettingsRequest>();
        let (ev_tx, ev_rx) = mpsc::channel::<SettingsResponse>();
        thread::Builder::new()
            .name(String::from("baro-tui-settings"))
            .spawn(move || {
                while let Ok(req) = cmd_rx.recv() {
                    let refresh_service = matches!(req.target, SettingsTarget::Local)
                        && matches!(
                            req.command,
                            SettingsCommand::Refresh { .. }
                                | SettingsCommand::Start { .. }
                                | SettingsCommand::Stop
                                | SettingsCommand::Restart { .. }
                        );
                    let event = match &req.target {
                        SettingsTarget::Local => execute_settings_command(req.command),
                        SettingsTarget::Remote {
                            target,
                            verified_host_id,
                            ..
                        } => execute_remote_settings_command(
                            target,
                            verified_host_id.as_ref(),
                            req.command,
                        ),
                        SettingsTarget::UnsupportedRemote { reason, .. } => {
                            SettingsEvent::RemoteFailed {
                                message: reason.clone(),
                                active: None,
                            }
                        }
                    };
                    if ev_tx
                        .send(SettingsResponse {
                            generation: req.generation,
                            event,
                        })
                        .is_err()
                    {
                        break;
                    }
                    if refresh_service
                        && ev_tx
                            .send(SettingsResponse {
                                generation: req.generation,
                                event: SettingsEvent::ServiceStatusUpdated(
                                    barod::service::status(),
                                ),
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self { cmd_tx, ev_rx })
    }
}

fn remote_meta_from_state(state: &baro_core::protocol::RemoteConfigState) -> RemoteSettingsMeta {
    RemoteSettingsMeta {
        host_id: state.host_id.clone(),
        access_scope: state.access_scope,
        instance_id: Some(state.instance_id),
        persistent_daemon: state.persistent_daemon,
        can_edit: state.persistent_daemon
            && state.supported_operations.iter().any(|op| op == "save"),
        can_restart: state.persistent_daemon
            && state.supported_operations.iter().any(|op| op == "restart"),
        read_only_reason: None,
    }
}

fn map_remote_config_err(err: RemoteConfigError) -> SettingsEvent {
    match err {
        RemoteConfigError::Conflict { message, current } => SettingsEvent::RemoteConflict {
            message,
            meta: remote_meta_from_state(&current),
            latest_saved: current.saved,
            active: ActiveDaemonState::Running(current.active),
        },
        RemoteConfigError::UnknownOutcome {
            message,
            reconciled,
        } => SettingsEvent::RemoteUnknownOutcome {
            message,
            reconciled: reconciled.map(|state| {
                (
                    remote_meta_from_state(&state),
                    state.saved,
                    ActiveDaemonState::Running(state.active),
                )
            }),
        },
        RemoteConfigError::Offline(msg) => SettingsEvent::RemoteFailed {
            message: msg.clone(),
            active: Some(ActiveDaemonState::Offline(msg)),
        },
        other => SettingsEvent::RemoteFailed {
            message: other.to_string(),
            active: None,
        },
    }
}

fn execute_remote_settings_command(
    target: &RemoteTarget,
    expected_host_id: Option<&HostId>,
    cmd: SettingsCommand,
) -> SettingsEvent {
    let client = PairHelperClient::from_env();
    match cmd {
        SettingsCommand::Refresh { overwrite_draft } => match inspect_remote(&client, target) {
            Ok(RemoteConfigInspect::Authorized(state)) => SettingsEvent::RemoteRefreshed {
                meta: remote_meta_from_state(&state),
                saved: Some(state.saved),
                active: ActiveDaemonState::Running(state.active),
                overwrite_draft,
            },
            Ok(RemoteConfigInspect::ReadOnly {
                host_id,
                active,
                access_scope,
                reason,
            }) => SettingsEvent::RemoteRefreshed {
                meta: RemoteSettingsMeta {
                    host_id,
                    access_scope,
                    instance_id: None,
                    persistent_daemon: false,
                    can_edit: false,
                    can_restart: false,
                    read_only_reason: Some(reason),
                },
                saved: None,
                active: ActiveDaemonState::Running(active),
                overwrite_draft,
            },
            Err(err) => map_remote_config_err(err),
        },
        SettingsCommand::Save { expected, updated } => {
            let Some(host_id) = expected_host_id else {
                return SettingsEvent::RemoteFailed {
                    message: String::from("Reload remote host identity before saving."),
                    active: None,
                };
            };
            match save_remote(&client, target, host_id, expected, updated) {
                Ok(state) => SettingsEvent::RemoteSaved {
                    meta: remote_meta_from_state(&state),
                    saved: state.saved,
                    active: ActiveDaemonState::Running(state.active),
                },
                Err(err) => map_remote_config_err(err),
            }
        }
        SettingsCommand::Restart { expected } => {
            let Some(host_id) = expected_host_id else {
                return SettingsEvent::RemoteFailed {
                    message: String::from("Reload remote host identity before restarting."),
                    active: None,
                };
            };
            match restart_remote(&client, target, host_id, expected) {
                Ok(outcome) => SettingsEvent::RemoteRestarted {
                    meta: remote_meta_from_state(&outcome.state),
                    saved: outcome.state.saved,
                    active: ActiveDaemonState::Running(outcome.state.active),
                    previous_instance_id: outcome.previous_instance_id,
                    samples_resumed: outcome.samples_resumed,
                },
                Err(err) => map_remote_config_err(err),
            }
        }
        SettingsCommand::Start { .. }
        | SettingsCommand::Stop
        | SettingsCommand::InstallService
        | SettingsCommand::UninstallService => SettingsEvent::RemoteFailed {
            message: String::from("Start, Stop, and background service controls are local-only."),
            active: None,
        },
    }
}

fn probe_active_daemon() -> ActiveDaemonState {
    match daemon_settings::active() {
        Ok(settings) => ActiveDaemonState::Running(settings),
        Err(err) => ActiveDaemonState::Offline(err.to_string()),
    }
}

fn execute_settings_command(cmd: SettingsCommand) -> SettingsEvent {
    let path = daemon_settings::default_path();
    match cmd {
        SettingsCommand::Refresh { overwrite_draft } => SettingsEvent::Refreshed {
            saved: daemon_settings::load(&path).map_err(|e| e.to_string()),
            active: probe_active_daemon(),
            overwrite_draft,
        },
        SettingsCommand::Save { expected, updated } => {
            match daemon_settings::save(&path, expected, updated) {
                Ok(()) => SettingsEvent::Saved {
                    saved: updated,
                    active: probe_active_daemon(),
                },
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    SettingsEvent::SaveConflict {
                        message: err.to_string(),
                        latest_saved: daemon_settings::load(&path).map_err(|e| e.to_string()),
                        active: probe_active_daemon(),
                    }
                }
                Err(err) => SettingsEvent::SaveFailed(err.to_string()),
            }
        }
        SettingsCommand::Start { expected } => match daemon_settings::start(expected) {
            Ok(active) => SettingsEvent::Started { active },
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => SettingsEvent::StartConflict {
                message: err.to_string(),
                latest_saved: daemon_settings::load(&path).map_err(|e| e.to_string()),
                active: probe_active_daemon(),
            },
            Err(err) => SettingsEvent::StartFailed {
                message: err.to_string(),
                active: probe_active_daemon(),
            },
        },
        SettingsCommand::Stop => match daemon_settings::stop() {
            Ok(()) => SettingsEvent::Stopped,
            Err(err) => SettingsEvent::StopFailed {
                message: err.to_string(),
                active: probe_active_daemon(),
            },
        },
        SettingsCommand::Restart { expected } => match daemon_settings::restart(expected) {
            Ok(active) => SettingsEvent::Restarted { active },
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => SettingsEvent::RestartConflict {
                message: err.to_string(),
                latest_saved: daemon_settings::load(&path).map_err(|e| e.to_string()),
                active: probe_active_daemon(),
            },
            Err(err) => SettingsEvent::RestartFailed {
                message: err.to_string(),
                active: probe_active_daemon(),
            },
        },
        SettingsCommand::InstallService => match barod::service::install() {
            Ok(report) => SettingsEvent::ServiceInstalled {
                report,
                active: probe_active_daemon(),
            },
            Err(err) => SettingsEvent::ServiceInstallFailed {
                message: err.to_string(),
                service: barod::service::status(),
            },
        },
        SettingsCommand::UninstallService => match barod::service::uninstall() {
            Ok(report) => SettingsEvent::ServiceUninstalled {
                report,
                active: probe_active_daemon(),
            },
            Err(err) => SettingsEvent::ServiceUninstallFailed {
                message: err.to_string(),
                service: barod::service::status(),
            },
        },
    }
}

fn pump_settings_worker(state: &mut AppState, worker: Option<&SettingsWorker>) -> bool {
    let Some(worker) = worker else {
        let _ = state.take_settings_request();
        return false;
    };
    if let Some(req) = state.take_settings_request() {
        let _ = worker.cmd_tx.send(req);
    }
    let mut changed = false;
    while let Ok(response) = worker.ev_rx.try_recv() {
        state.apply_settings_response(response);
        changed = true;
    }
    changed
}

enum PrefsCommand {
    Lens(LensCommand),
    Host(HostCommand),
}

enum PrefsEvent {
    Lens(LensEvent),
    Host(HostEvent),
    ExternalBatch {
        hosts: Option<HostEvent>,
        lenses: Option<LensEvent>,
    },
}

struct PrefsWorker {
    cmd_tx: mpsc::Sender<PrefsCommand>,
    ev_rx: mpsc::Receiver<PrefsEvent>,
}

struct PrefsWatchState {
    lenses: Option<LensBook>,
    lenses_err: Option<String>,
    hosts: Option<HostRegistry>,
    hosts_err: Option<String>,
    hosts_path: Option<PathBuf>,
    lenses_path: Option<PathBuf>,
}

impl PrefsWatchState {
    fn load_hosts(&self) -> io::Result<HostRegistry> {
        match &self.hosts_path {
            Some(path) => load_host_registry(path),
            None => load_host_registry(&default_hosts_registry_path()),
        }
    }

    fn load_lenses(&self) -> io::Result<LensBook> {
        match &self.lenses_path {
            Some(path) => barod::client::load_lenses_from(path),
            None => load_lenses(),
        }
    }
}

impl PrefsWorker {
    fn spawn(initial_lenses: LensBook, initial_hosts: HostRegistry) -> io::Result<Self> {
        Self::spawn_with_paths(initial_lenses, initial_hosts, None, None)
    }

    fn spawn_with_paths(
        initial_lenses: LensBook,
        initial_hosts: HostRegistry,
        hosts_path: Option<PathBuf>,
        lenses_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<PrefsCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<PrefsEvent>();
        thread::Builder::new()
            .name(String::from("baro-tui-prefs"))
            .spawn(move || {
                let mut watch = PrefsWatchState {
                    lenses: Some(initial_lenses),
                    lenses_err: None,
                    hosts: Some(initial_hosts),
                    hosts_err: None,
                    hosts_path,
                    lenses_path,
                };
                loop {
                    match cmd_rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(cmd) => {
                            if !execute_prefs_command(cmd, &mut watch, &ev_tx) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if !poll_external_prefs(&mut watch, &ev_tx) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self { cmd_tx, ev_rx })
    }
}

fn execute_prefs_command(
    cmd: PrefsCommand,
    watch: &mut PrefsWatchState,
    ev_tx: &mpsc::Sender<PrefsEvent>,
) -> bool {
    match cmd {
        PrefsCommand::Lens(LensCommand::Reload) => {
            let host_ev = poll_hosts_if_changed(watch);
            let lens_ev = match watch.load_lenses() {
                Ok(book) => {
                    watch.lenses = Some(book.clone());
                    watch.lenses_err = None;
                    LensEvent::Reloaded(Ok(book))
                }
                Err(err) => {
                    let msg = err.to_string();
                    watch.lenses_err = Some(msg.clone());
                    LensEvent::Reloaded(Err(msg))
                }
            };
            ev_tx
                .send(PrefsEvent::ExternalBatch {
                    hosts: host_ev,
                    lenses: Some(lens_ev),
                })
                .is_ok()
        }
        PrefsCommand::Lens(lens_cmd) => {
            let ev = execute_lens_command(lens_cmd, watch);
            ev_tx.send(PrefsEvent::Lens(ev)).is_ok()
        }
        PrefsCommand::Host(HostCommand::Reload) => {
            let host_ev = match watch.load_hosts() {
                Ok(reg) => {
                    watch.hosts = Some(reg.clone());
                    watch.hosts_err = None;
                    HostEvent::Reloaded(Ok(reg))
                }
                Err(err) => {
                    let msg = err.to_string();
                    watch.hosts_err = Some(msg.clone());
                    HostEvent::Reloaded(Err(msg))
                }
            };
            let lens_ev = poll_lenses_if_changed(watch);
            ev_tx
                .send(PrefsEvent::ExternalBatch {
                    hosts: Some(host_ev),
                    lenses: lens_ev,
                })
                .is_ok()
        }
        PrefsCommand::Host(HostCommand::Probe {
            probe_id,
            target,
            endpoints,
        }) => {
            let tx = ev_tx.clone();
            let worker_target = target.clone();
            let spawned = thread::Builder::new()
                .name(String::from("baro-tui-probe"))
                .spawn(move || {
                    let result = probe_endpoints(&endpoints)
                        .map(|probe| HostProbeSummary {
                            transport: probe.transport,
                            rtt_ms: probe.rtt_ms,
                            history_len: probe.history_len,
                            history_capacity: probe.history_capacity,
                        })
                        .map_err(|err| err.to_string());
                    let _ = tx.send(PrefsEvent::Host(HostEvent::Probed {
                        probe_id,
                        target: worker_target,
                        result,
                    }));
                });
            if let Err(err) = spawned {
                return ev_tx
                    .send(PrefsEvent::Host(HostEvent::Probed {
                        probe_id,
                        target,
                        result: Err(format!("could not spawn probe thread: {err}")),
                    }))
                    .is_ok();
            }
            true
        }
        PrefsCommand::Host(host_cmd) => {
            let ev = execute_host_command(host_cmd, watch);
            ev_tx.send(PrefsEvent::Host(ev)).is_ok()
        }
    }
}

fn execute_lens_command(cmd: LensCommand, watch: &mut PrefsWatchState) -> LensEvent {
    match cmd {
        LensCommand::Reload => match load_lenses() {
            Ok(book) => {
                watch.lenses = Some(book.clone());
                watch.lenses_err = None;
                LensEvent::Reloaded(Ok(book))
            }
            Err(err) => {
                let msg = err.to_string();
                watch.lenses_err = Some(msg.clone());
                LensEvent::Reloaded(Err(msg))
            }
        },
        LensCommand::Save {
            expected,
            edit,
            intent,
            prefer_guard,
        } => match save_lens_checked(&expected, *edit, prefer_guard.as_deref()) {
            Ok(book) => {
                watch.lenses = Some(book.clone());
                watch.lenses_err = None;
                LensEvent::Saved { book, intent }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                let latest = load_lenses().map_err(|e| e.to_string());
                match &latest {
                    Ok(book) => {
                        watch.lenses = Some(book.clone());
                        watch.lenses_err = None;
                    }
                    Err(e) => watch.lenses_err = Some(e.clone()),
                }
                LensEvent::SaveConflict {
                    message: err.to_string(),
                    latest,
                }
            }
            Err(err) => LensEvent::SaveFailed(err.to_string()),
        },
    }
}

fn execute_host_command(cmd: HostCommand, watch: &mut PrefsWatchState) -> HostEvent {
    let path = default_hosts_registry_path();
    match cmd {
        HostCommand::Reload => match load_host_registry(&path) {
            Ok(reg) => {
                watch.hosts = Some(reg.clone());
                watch.hosts_err = None;
                HostEvent::Reloaded(Ok(reg))
            }
            Err(err) => {
                let msg = err.to_string();
                watch.hosts_err = Some(msg.clone());
                HostEvent::Reloaded(Err(msg))
            }
        },
        HostCommand::Save {
            expected,
            edit,
            focus_label,
        } => {
            let summary = match &edit {
                HostEdit::Save {
                    original: None,
                    label,
                    ..
                } => format!("Added host '{label}'."),
                HostEdit::Save {
                    original: Some(_),
                    label,
                    ..
                } => format!("Saved host '{label}'."),
                HostEdit::Remove(label) => format!("Removed host '{label}'."),
                HostEdit::Activate(label) => format!("Enabled host '{label}'."),
            };
            match save_host(&expected, edit) {
                Ok(registry) => {
                    watch.hosts = Some(registry.clone());
                    watch.hosts_err = None;
                    HostEvent::Saved {
                        registry,
                        focus_label,
                        summary,
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let latest = load_host_registry(&path).map_err(|e| e.to_string());
                    match &latest {
                        Ok(reg) => {
                            watch.hosts = Some(reg.clone());
                            watch.hosts_err = None;
                        }
                        Err(e) => watch.hosts_err = Some(e.clone()),
                    }
                    HostEvent::SaveConflict {
                        message: err.to_string(),
                        latest,
                    }
                }
                Err(err) => HostEvent::SaveFailed(err.to_string()),
            }
        }
        HostCommand::Probe {
            probe_id, target, ..
        } => HostEvent::Probed {
            probe_id,
            target,
            result: Err(String::from("probe dispatched separately")),
        },
        other => execute_pair_host_command(other, watch),
    }
}

fn execute_pair_host_command(cmd: HostCommand, watch: &mut PrefsWatchState) -> HostEvent {
    let client = PairHelperClient::from_env();
    match cmd {
        HostCommand::PairRefresh => {
            HostEvent::PairStatusLoaded(client.status().map_err(|err| err.to_string()))
        }
        HostCommand::PairOpen { scope, ttl_secs } => {
            let res = client
                .open_pairing(&OpenPairingRequest {
                    scope,
                    ttl_secs,
                    ..OpenPairingRequest::default()
                })
                .map_err(|err| err.to_string());
            HostEvent::PairOpened(res)
        }
        HostCommand::PairAccept {
            invite,
            peer_label,
            direct_addrs,
            save_host,
        } => {
            let mut updated_hosts = None;
            let mut save_error = None;
            let outcome = client
                .accept_invite(&AcceptInviteRequest {
                    invite,
                    peer_label,
                    direct_addrs: direct_addrs.clone(),
                    wait_for_decision: false,
                })
                .map_err(|err| err.to_string())
                .inspect(|outcome| {
                    // Never drop the 6-digit SAS if persisting hosts.json fails.
                    if let Some(ref save_label) = save_host
                        && outcome.approved != Some(false)
                    {
                        match HostId::new(save_label)
                            .map_err(|err| err.to_string())
                            .and_then(|label| {
                                let ep = barod::preferences::build_paired_host_endpoint(
                                    &client,
                                    outcome,
                                    &direct_addrs,
                                );
                                barod::preferences::save_accepted_pair_host(&label, ep)
                                    .map_err(|err| err.to_string())
                            }) {
                            Ok(reg) => {
                                watch.hosts = Some(reg.clone());
                                watch.hosts_err = None;
                                updated_hosts = Some(reg);
                            }
                            Err(err) => save_error = Some(err),
                        }
                    }
                });
            HostEvent::PairAccepted {
                outcome,
                hosts: updated_hosts,
                save_error,
            }
        }
        HostCommand::PairConfirm {
            invite_id,
            peer_id,
            sas,
        } => match client.confirm_pairing(&invite_id, &peer_id, &sas) {
            Ok(grant) => HostEvent::PairActionDone {
                summary: format!(
                    "Confirmed pairing for {} ({}).",
                    grant.peer_id.short_id(),
                    grant.scope.label()
                ),
                status: client.status().map_err(|err| err.to_string()),
            },
            Err(err) => HostEvent::PairActionFailed(err.to_string()),
        },
        HostCommand::PairReject { invite_id } => {
            match client.reject_pairing(&invite_id, Some("rejected locally in TUI")) {
                Ok(()) => HostEvent::PairActionDone {
                    summary: String::from("Rejected pending pairing request."),
                    status: client.status().map_err(|err| err.to_string()),
                },
                Err(err) => HostEvent::PairActionFailed(err.to_string()),
            }
        }
        HostCommand::PairRevoke { peer_id } => match client.revoke_peer(&peer_id) {
            Ok(true) => HostEvent::PairActionDone {
                summary: format!("Revoked access grant for {}.", peer_id.short_id()),
                status: client.status().map_err(|err| err.to_string()),
            },
            Ok(false) => HostEvent::PairActionDone {
                summary: format!("Grant {} was already revoked.", peer_id.short_id()),
                status: client.status().map_err(|err| err.to_string()),
            },
            Err(err) => HostEvent::PairActionFailed(err.to_string()),
        },
        HostCommand::Reload | HostCommand::Save { .. } | HostCommand::Probe { .. } => {
            HostEvent::PairActionFailed(String::from("unexpected non-pair command"))
        }
    }
}

fn poll_hosts_if_changed(watch: &mut PrefsWatchState) -> Option<HostEvent> {
    match watch.load_hosts() {
        Ok(reg) => {
            if watch.hosts.as_ref() != Some(&reg) || watch.hosts_err.is_some() {
                watch.hosts = Some(reg.clone());
                watch.hosts_err = None;
                Some(HostEvent::ExternalUpdated(Ok(reg)))
            } else {
                None
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if watch.hosts_err.as_deref() == Some(msg.as_str()) {
                None
            } else {
                watch.hosts_err = Some(msg.clone());
                Some(HostEvent::ExternalUpdated(Err(msg)))
            }
        }
    }
}

fn poll_lenses_if_changed(watch: &mut PrefsWatchState) -> Option<LensEvent> {
    match watch.load_lenses() {
        Ok(book) => {
            if watch.lenses.as_ref() != Some(&book) || watch.lenses_err.is_some() {
                watch.lenses = Some(book.clone());
                watch.lenses_err = None;
                Some(LensEvent::ExternalUpdated(Ok(book)))
            } else {
                None
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if watch.lenses_err.as_deref() == Some(msg.as_str()) {
                None
            } else {
                watch.lenses_err = Some(msg.clone());
                Some(LensEvent::ExternalUpdated(Err(msg)))
            }
        }
    }
}

fn poll_external_prefs(watch: &mut PrefsWatchState, ev_tx: &mpsc::Sender<PrefsEvent>) -> bool {
    let host_event = poll_hosts_if_changed(watch);
    let lens_event = poll_lenses_if_changed(watch);

    if host_event.is_some() || lens_event.is_some() {
        return ev_tx
            .send(PrefsEvent::ExternalBatch {
                hosts: host_event,
                lenses: lens_event,
            })
            .is_ok();
    }
    true
}

fn pump_prefs_worker(
    state: &mut AppState,
    worker: &PrefsWorker,
    mut live_sync: Option<(&mut MultiHostManager, &LiveSessionConfig)>,
) -> bool {
    while let Some(cmd) = state.take_lens_command() {
        let _ = worker.cmd_tx.send(PrefsCommand::Lens(cmd));
    }
    while let Some(cmd) = state.take_host_command() {
        let _ = worker.cmd_tx.send(PrefsCommand::Host(cmd));
    }
    let mut changed = false;
    while let Ok(event) = worker.ev_rx.try_recv() {
        match event {
            PrefsEvent::Lens(ev) => state.apply_lens_event(&ev),
            PrefsEvent::Host(ev) => {
                state.apply_host_event_live(ev, live_sync.as_mut().map(|(m, s)| (&mut **m, *s)));
            }
            PrefsEvent::ExternalBatch { hosts, lenses } => {
                state.apply_external_prefs_batch(
                    hosts,
                    lenses.as_ref(),
                    live_sync.as_mut().map(|(m, s)| (&mut **m, *s)),
                );
            }
        }
        changed = true;
    }
    changed
}

struct ClientPrefsWorker {
    cmd_tx: mpsc::Sender<ClientPrefsCommand>,
    ev_rx: mpsc::Receiver<ClientPrefsEvent>,
}

const PREFS_QUIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(1_500);

impl ClientPrefsWorker {
    fn spawn(initial: Result<ClientPreferences, String>) -> io::Result<Self> {
        Self::spawn_for(initial, default_client_preferences_target())
    }

    fn spawn_for(
        initial: Result<ClientPreferences, String>,
        target: ClientPreferencesTarget,
    ) -> io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ClientPrefsCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<ClientPrefsEvent>();
        thread::Builder::new()
            .name(String::from("baro-tui-client-prefs"))
            .spawn(move || {
                let mut last_ok = initial.as_ref().ok().copied();
                let mut last_err = initial.as_ref().err().cloned();
                loop {
                    match cmd_rx.recv_timeout(Duration::from_millis(350)) {
                        Ok(cmd) => {
                            let ev = execute_client_prefs_command(
                                cmd,
                                &target,
                                &mut last_ok,
                                &mut last_err,
                            );
                            if ev_tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if !poll_external_client_prefs(
                                &target,
                                &mut last_ok,
                                &mut last_err,
                                &ev_tx,
                            ) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self { cmd_tx, ev_rx })
    }

    fn flush_pending_saves(&self, state: &mut AppState, max_wait: Duration) -> PrefsFlushOutcome {
        while let Some(cmd) = state.take_client_prefs_command() {
            let _ = self.cmd_tx.send(cmd);
        }
        while let Ok(event) = self.ev_rx.try_recv() {
            state.apply_client_prefs_event(event);
        }
        if !state.client_prefs.has_pending_save() {
            return state
                .client_prefs
                .unresolved_save_outcome()
                .unwrap_or(PrefsFlushOutcome::Clean);
        }
        let deadline = Instant::now() + max_wait;
        while state.client_prefs.has_pending_save() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return PrefsFlushOutcome::TimedOut;
            };
            if remaining.is_zero() {
                return PrefsFlushOutcome::TimedOut;
            }
            match self
                .ev_rx
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(event) => {
                    state.apply_client_prefs_event(event);
                    while let Some(cmd) = state.take_client_prefs_command() {
                        let _ = self.cmd_tx.send(cmd);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return PrefsFlushOutcome::Failed(String::from(
                        "preferences worker exited before completing save",
                    ));
                }
            }
        }
        state
            .client_prefs
            .unresolved_save_outcome()
            .unwrap_or(PrefsFlushOutcome::Clean)
    }
}

fn execute_client_prefs_command(
    cmd: ClientPrefsCommand,
    target: &ClientPreferencesTarget,
    last_ok: &mut Option<ClientPreferences>,
    last_err: &mut Option<String>,
) -> ClientPrefsEvent {
    match cmd {
        ClientPrefsCommand::Reload { overwrite_draft } => match load_client_preferences_for(target)
        {
            Ok(prefs) => {
                *last_ok = Some(prefs);
                *last_err = None;
                ClientPrefsEvent::Reloaded {
                    result: Ok(prefs),
                    overwrite_draft,
                }
            }
            Err(err) => {
                let msg = err.to_string();
                *last_err = Some(msg.clone());
                ClientPrefsEvent::Reloaded {
                    result: Err(msg),
                    overwrite_draft,
                }
            }
        },
        ClientPrefsCommand::Save { expected, updated } => {
            match save_client_preferences_for(target, &expected, &updated) {
                Ok(saved) => {
                    *last_ok = Some(saved);
                    *last_err = None;
                    ClientPrefsEvent::Saved(saved)
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let latest = load_client_preferences_for(target).map_err(|e| e.to_string());
                    match &latest {
                        Ok(prefs) => {
                            *last_ok = Some(*prefs);
                            *last_err = None;
                        }
                        Err(e) => *last_err = Some(e.clone()),
                    }
                    ClientPrefsEvent::SaveConflict {
                        message: err.to_string(),
                        latest,
                    }
                }
                Err(err) => ClientPrefsEvent::SaveFailed(err.to_string()),
            }
        }
    }
}

fn poll_external_client_prefs(
    target: &ClientPreferencesTarget,
    last_ok: &mut Option<ClientPreferences>,
    last_err: &mut Option<String>,
    ev_tx: &mpsc::Sender<ClientPrefsEvent>,
) -> bool {
    match load_client_preferences_for(target) {
        Ok(prefs) => {
            if *last_ok != Some(prefs) || last_err.is_some() {
                *last_ok = Some(prefs);
                *last_err = None;
                return ev_tx
                    .send(ClientPrefsEvent::ExternalUpdated(Ok(prefs)))
                    .is_ok();
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if last_err.as_deref() != Some(msg.as_str()) {
                *last_err = Some(msg.clone());
                return ev_tx
                    .send(ClientPrefsEvent::ExternalUpdated(Err(msg)))
                    .is_ok();
            }
        }
    }
    true
}

fn pump_client_prefs_worker(state: &mut AppState, worker: &ClientPrefsWorker) -> bool {
    while let Some(cmd) = state.take_client_prefs_command() {
        let _ = worker.cmd_tx.send(cmd);
    }
    let mut changed = false;
    while let Ok(event) = worker.ev_rx.try_recv() {
        state.apply_client_prefs_event(event);
        changed = true;
    }
    changed
}

fn pump_diagnostics_worker(state: &mut AppState, worker: Option<&DiagnosticsWorker>) -> bool {
    let Some(worker) = worker else {
        let _ = state.diagnostics.take_job();
        return false;
    };
    worker.pump(state)
}

fn pump_sizing_worker(
    state: &mut AppState,
    worker: Option<&baro_tui::sizing_ui::SizingWorker>,
) -> bool {
    let Some(worker) = worker else {
        let _ = state.sizing.take_job();
        return false;
    };
    worker.pump(state)
}

struct TuiWorkers {
    settings: Option<SettingsWorker>,
    diagnostics: Option<DiagnosticsWorker>,
    sizing: Option<baro_tui::sizing_ui::SizingWorker>,
    prefs: PrefsWorker,
    client_prefs: ClientPrefsWorker,
}

impl TuiWorkers {
    fn spawn(
        demo_mode: bool,
        initial_lenses: LensBook,
        initial_hosts: HostRegistry,
        initial_client_prefs: Result<ClientPreferences, String>,
    ) -> io::Result<Self> {
        Ok(Self {
            settings: if demo_mode {
                None
            } else {
                Some(SettingsWorker::spawn()?)
            },
            diagnostics: if demo_mode {
                None
            } else {
                Some(DiagnosticsWorker::spawn()?)
            },
            sizing: if demo_mode {
                None
            } else {
                Some(baro_tui::sizing_ui::SizingWorker::spawn()?)
            },
            prefs: PrefsWorker::spawn(initial_lenses, initial_hosts)?,
            client_prefs: ClientPrefsWorker::spawn(initial_client_prefs)?,
        })
    }

    fn pump(
        &self,
        state: &mut AppState,
        live: Option<(&mut MultiHostManager, &LiveSessionConfig)>,
    ) -> bool {
        let mut changed = pump_settings_worker(state, self.settings.as_ref());
        changed |= pump_diagnostics_worker(state, self.diagnostics.as_ref());
        changed |= pump_sizing_worker(state, self.sizing.as_ref());
        changed |= pump_prefs_worker(state, &self.prefs, live);
        changed |= pump_client_prefs_worker(state, &self.client_prefs);
        changed
    }
}

fn run_tui(
    mut source: impl HostSource,
    mut state: AppState,
    tick_ms: u64,
    fast_first_delta: bool,
    initial_client_prefs: Result<ClientPreferences, String>,
    debug_state_out: Option<&Path>,
    initial_handoff: Option<&HandoffRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    let initial_lenses = load_lenses()?;
    let initial_hosts = load_host_registry(&default_hosts_registry_path()).unwrap_or_default();
    state = state
        .with_host_registry(initial_hosts.clone())
        .with_lenses(initial_lenses.clone());
    if let Some(req) = initial_handoff {
        let _ = apply_handoff_to_tui_state(&mut state, req);
    }
    let workers = TuiWorkers::spawn(
        state.settings.demo_mode,
        initial_lenses,
        initial_hosts,
        initial_client_prefs,
    )?;
    let guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let tick_rate = Duration::from_millis(tick_ms);
    let mut next_tick = Instant::now()
        + if fast_first_delta {
            Duration::from_millis(150)
        } else {
            tick_rate
        };
    let mut needs_redraw = true;
    let mut debug_state_write_error: Option<String> = None;

    loop {
        if workers.pump(&mut state, None) {
            needs_redraw = true;
        }
        if needs_redraw {
            terminal.draw(|frame| ui::render(frame, &state))?;
            needs_redraw = write_optional_tui_debug_state(
                &mut state,
                &terminal,
                debug_state_out,
                false,
                &mut debug_state_write_error,
            );
        }

        let mut timeout = next_tick
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(200));
        if state.has_pending_background_work() {
            timeout = timeout.min(Duration::from_millis(50));
        }
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(key) => match state.handle_key(key) {
                    LoopAction::Quit => break,
                    LoopAction::Redraw => {
                        let _ = workers.pump(&mut state, None);
                        needs_redraw = true;
                    }
                    LoopAction::Ignore => {}
                },
                Event::Resize(_, _) => needs_redraw = true,
                _ => {}
            }
        }

        if Instant::now() >= next_tick {
            match source.poll() {
                Ok(snap) => state.push_snapshot(snap),
                Err(err) => state.last_poll_error = Some(err.to_string()),
            }
            let _ = state.refresh_markers_file();
            needs_redraw = true;
            next_tick = Instant::now() + tick_rate;
        }
    }

    let flush_outcome = workers
        .client_prefs
        .flush_pending_saves(&mut state, PREFS_QUIT_FLUSH_TIMEOUT);
    finish_tui_terminal(
        &mut state,
        terminal,
        guard,
        debug_state_out,
        flush_outcome.warning_message(),
        &mut debug_state_write_error,
    )
}

fn current_tui_stream_summary(state: &AppState) -> baro_core::handoff::DebugStreamSummary {
    let summaries = state.peer_summaries();
    summarize_debug_streams(
        summaries.iter().map(|peer| &peer.status),
        state.is_demo_mode(),
        state.is_offline_only(),
        false,
    )
}

fn drain_tui_multi_updates(
    session_guard: &mut TuiSessionGuard,
    state: &mut AppState,
    pending_handoff: &mut Option<HandoffRequest>,
    marker_poll_interval: Duration,
    next_marker_poll: &mut Instant,
) -> bool {
    let Some(mgr) = session_guard.manager_mut() else {
        return false;
    };
    let _ = mgr.retry_dead_workers();
    let updates = mgr.drain_updates();
    if !updates.is_empty() {
        for upd in updates {
            state.apply_peer_update(upd);
        }
        if !state.history.is_empty()
            && let Some(req) = pending_handoff.take()
        {
            let _ = apply_handoff_to_tui_state(state, &req);
        }
        let _ = state.refresh_markers_file();
        *next_marker_poll = Instant::now() + marker_poll_interval;
        return true;
    }
    if Instant::now() >= *next_marker_poll {
        *next_marker_poll = Instant::now() + marker_poll_interval;
        return state.refresh_markers_file();
    }
    false
}

fn run_tui_multi(
    manager: MultiHostManager,
    mut state: AppState,
    initial_client_prefs: Result<ClientPreferences, String>,
    session: Option<&LiveSessionConfig>,
    initial_hosts: Option<HostRegistry>,
    debug_state_out: Option<&Path>,
    mut pending_handoff: Option<HandoffRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut session_guard = TuiSessionGuard::new(manager, current_tui_stream_summary(&state));
    let initial_lenses = load_lenses()?;
    let initial_hosts = initial_hosts
        .unwrap_or_else(|| load_host_registry(&default_hosts_registry_path()).unwrap_or_default());
    state = state
        .with_host_registry(initial_hosts.clone())
        .with_lenses(initial_lenses.clone());
    if let Some(req) = pending_handoff.as_ref() {
        let _ = apply_handoff_to_tui_state(&mut state, req);
        if !state.history.is_empty() {
            pending_handoff = None;
        }
    }
    let workers = TuiWorkers::spawn(
        state.settings.demo_mode,
        initial_lenses,
        initial_hosts,
        initial_client_prefs,
    )?;
    let guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut needs_redraw = true;
    let mut debug_state_write_error: Option<String> = None;
    let marker_poll_interval = Duration::from_millis(250);
    let mut next_marker_poll = Instant::now() + marker_poll_interval;

    loop {
        if drain_tui_multi_updates(
            &mut session_guard,
            &mut state,
            &mut pending_handoff,
            marker_poll_interval,
            &mut next_marker_poll,
        ) {
            needs_redraw = true;
        }
        session_guard.update_streams(current_tui_stream_summary(&state));
        let live = session_guard.manager_mut().zip(session);
        if workers.pump(&mut state, live) {
            needs_redraw = true;
        }

        if needs_redraw {
            terminal.draw(|frame| ui::render(frame, &state))?;
            needs_redraw = write_optional_tui_debug_state(
                &mut state,
                &terminal,
                debug_state_out,
                false,
                &mut debug_state_write_error,
            );
        }

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) => match state.handle_key(key) {
                    LoopAction::Quit => break,
                    LoopAction::Redraw => {
                        let live = session_guard.manager_mut().zip(session);
                        let _ = workers.pump(&mut state, live);
                        needs_redraw = true;
                    }
                    LoopAction::Ignore => {}
                },
                Event::Resize(_, _) => needs_redraw = true,
                _ => {}
            }
        }
    }

    let shutdown_report = session_guard.detach(ShutdownReason::TuiQuit);
    state.record_shutdown(shutdown_report);
    let flush_outcome = workers
        .client_prefs
        .flush_pending_saves(&mut state, PREFS_QUIT_FLUSH_TIMEOUT);
    finish_tui_terminal(
        &mut state,
        terminal,
        guard,
        debug_state_out,
        flush_outcome.warning_message(),
        &mut debug_state_write_error,
    )
}

#[cfg(test)]
mod tests {
    use baro_core::hosts::HostRegistry;

    use super::*;

    #[test]
    fn launch_plan_for_builtin_local_never_dials_an_inactive_host_named_local() {
        let saved = |label: &str, uri: &str| HostEntry {
            label: HostId::new(label).expect("id"),
            endpoints: vec![Endpoint::parse(uri).expect("uri")],
            icon: None,
        };
        let mut registry = HostRegistry::default();
        registry.upsert(saved("local", "tcp://10.0.0.66:47621"));
        registry.upsert(saved("lab", "tcp://10.0.0.5:47621"));
        let remotes = |registry: &HostRegistry, args: &[&str]| -> Vec<String> {
            let cli = Cli::try_parse_from([&["baro"], args].concat()).expect("cli");
            let (_, plan) = build_live_launch_plan(&cli, registry).expect("plan");
            plan.peer_endpoints()
                .iter()
                .flatten()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(remotes(&registry, &["-S", "local"]).len(), 2);

        registry.mark_inactive("local");
        registry.mark_inactive("lab");
        assert_eq!(remotes(&registry, &[]), Vec::<String>::new());
        assert_eq!(remotes(&registry, &["-S", "local"]), Vec::<String>::new());
        let lab = ["tcp://10.0.0.5:47621"];
        assert_eq!(remotes(&registry, &["-S", "lab"]), lab);
        assert_eq!(remotes(&registry, &["-S", "local", "--peer", "lab"]), lab);
    }

    #[test]
    fn parse_peer_spec_preserves_ssh_bin_query_and_explicit_host_uri_overrides_collision() {
        let mut registry = HostRegistry::default();
        registry.upsert(HostEntry {
            label: HostId::new("linux-ml").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("linux-ml"),
                port: 47621,
            }],
            icon: None,
        });

        // H5: Plain ssh:// URI containing `?bin=` query param must not split on `=`.
        let (derived_label, eps) = barod::client::parse_peer_spec(
            "ssh://matt@linux-ml?bin=/usr/local/bin/barod",
            &registry,
        )
        .expect("ssh bin uri");
        assert_eq!(derived_label.as_str(), "linux-ml");
        assert_eq!(
            eps,
            vec![Endpoint::Ssh {
                target: String::from("matt@linux-ml"),
                port: None,
                remote_bin: Some(String::from("/usr/local/bin/barod")),
            }]
        );

        // Aliased multi-endpoint `--peer label=uri1,uri2` works cleanly alongside `?bin=`.
        let (alias, multi_eps) = barod::client::parse_peer_spec(
            "gpu=ssh://matt@linux-ml?bin=/opt/barod,tcp://10.0.0.5:47621",
            &registry,
        )
        .expect("aliased peer");
        assert_eq!(alias.as_str(), "gpu");
        assert_eq!(multi_eps.len(), 2);

        // Explicit `-S tcp://linux-ml:47699` keeps its own `CliAdHoc` slot (disambiguated label)
        // and leaves the saved `linux-ml` registry entry untouched on port 47621.
        let cli = Cli::try_parse_from(["baro", "-S", "tcp://linux-ml:47699"]).expect("cli");
        let plan = build_live_peer_plan(
            cli.host.as_deref(),
            &cli.peers,
            !cli.no_autostart,
            cli.tick_ms,
            &registry,
        )
        .expect("specs");
        assert_eq!(plan.active_idx, 2);
        assert!(matches!(
            plan.specs.get(1),
            Some(PeerSpec::Remote { label, endpoints }) if label.as_str() == "linux-ml"
                && endpoints == &vec![Endpoint::Tcp {
                    host: String::from("linux-ml"),
                    port: 47621,
                }]
        ));
        assert!(matches!(
            plan.specs.get(plan.active_idx),
            Some(PeerSpec::Remote { label, endpoints }) if label.as_str() == "linux-ml-2"
                && endpoints == &vec![Endpoint::Tcp {
                    host: String::from("linux-ml"),
                    port: 47699,
                }]
        ));
        assert_eq!(
            plan.origins.get(plan.active_idx),
            Some(&baro_core::hosts::PeerOrigin::CliAdHoc {
                endpoints: vec![Endpoint::Tcp {
                    host: String::from("linux-ml"),
                    port: 47699,
                }],
            })
        );
    }

    #[test]
    fn client_prefs_worker_flush_pending_saves_completes_and_bounds_wait() -> io::Result<()> {
        use baro_core::preferences::AppearanceChoice;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let dir = std::env::temp_dir().join(format!("baro-tui-prefs-flush-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let prefs_path = dir.join("preferences.json");
        let lock_path = dir.join("preferences.json.lock");
        let target = ClientPreferencesTarget::canonical(prefs_path.clone(), None);
        let initial = ClientPreferences::default();
        save_client_preferences_for(&target, &initial, &initial)?;

        let worker = ClientPrefsWorker::spawn_for(Ok(initial), target.clone())?;
        let mut state =
            AppState::new(ThemeKind::Inherit).with_client_preferences(Ok(initial), false);
        state.open_client_preferences();
        let _ = state.take_client_prefs_command();

        // Hold lock briefly on a background thread; flush_pending_saves waits and persists cleanly.
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let lock_path_bg = lock_path.clone();
        let holder = thread::spawn(move || {
            let file = std::fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path_bg)
                .expect("open lock");
            file.lock().expect("lock");
            let _ = locked_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        locked_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("lock acquired");

        state.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(state.client_prefs.has_pending_save());

        // Bounded timeout returns TimedOut cleanly while lock stays held.
        let started = Instant::now();
        let timed_out = worker.flush_pending_saves(&mut state, Duration::from_millis(100));
        assert_eq!(
            timed_out,
            PrefsFlushOutcome::TimedOut,
            "stalled writer lock must bound quit flush wait"
        );
        assert!(timed_out.warning_message().is_some());
        assert!(started.elapsed() < Duration::from_secs(1));

        // Release lock and flush again: pending save completes cleanly and persists to disk.
        let _ = release_tx.send(());
        let _ = holder.join();
        assert_eq!(
            worker.flush_pending_saves(&mut state, Duration::from_millis(1_500)),
            PrefsFlushOutcome::Clean,
            "pending save must flush cleanly once writer lock is released"
        );
        assert!(!state.client_prefs.has_pending_save());
        assert_eq!(
            load_client_preferences_for(&target)?.appearance,
            AppearanceChoice::Light
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn client_prefs_worker_flush_reports_conflict_and_failure_outcomes() -> io::Result<()> {
        use baro_core::preferences::MotionStyle;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let dir =
            std::env::temp_dir().join(format!("baro-tui-prefs-flush-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let prefs_path = dir.join("preferences.json");
        let lock_path = dir.join("preferences.json.lock");
        let target = ClientPreferencesTarget::canonical(prefs_path.clone(), None);
        let initial = ClientPreferences::default();
        save_client_preferences_for(&target, &initial, &initial)?;

        // Conflict outcome on quit flush reports PrefsFlushOutcome::Conflict and preserves disk.
        let competing = ClientPreferences {
            motion: MotionStyle::Off,
            ..initial
        };
        save_client_preferences_for(&target, &initial, &competing)?;
        let worker = ClientPrefsWorker::spawn_for(Ok(initial), target.clone())?;
        let mut state =
            AppState::new(ThemeKind::Inherit).with_client_preferences(Ok(initial), false);
        state.open_client_preferences();
        let _ = state.take_client_prefs_command();
        state.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let conflict = worker.flush_pending_saves(&mut state, Duration::from_millis(1_500));
        assert!(
            matches!(conflict, PrefsFlushOutcome::Conflict(_)),
            "expected Conflict outcome, got {conflict:?}"
        );
        assert!(conflict.warning_message().is_some());
        assert_eq!(load_client_preferences_for(&target)?, competing);

        // SaveFailed outcome (directory obstructing lock path) reports PrefsFlushOutcome::Failed.
        let _ = std::fs::remove_file(&lock_path);
        std::fs::create_dir(&lock_path)?;
        state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let failed = worker.flush_pending_saves(&mut state, Duration::from_millis(1_500));
        assert!(
            matches!(failed, PrefsFlushOutcome::Failed(_)),
            "expected Failed outcome, got {failed:?}"
        );
        assert!(failed.warning_message().is_some());

        // Clear the prior SaveFailed state cleanly and prove a fresh Clean editor records a
        // brand-new SaveFailed delivered via normal dashboard pumping (after Esc closes Settings).
        std::fs::remove_dir(&lock_path)?;
        let mut clean_state =
            AppState::new(ThemeKind::Inherit).with_client_preferences(Ok(competing), false);
        assert_eq!(
            worker.flush_pending_saves(&mut clean_state, Duration::from_millis(1_500)),
            PrefsFlushOutcome::Clean,
            "fresh state must start Clean before testing dashboard-pumped failure"
        );
        let _ = std::fs::remove_file(&lock_path);
        std::fs::create_dir(&lock_path)?;
        clean_state.open_client_preferences();
        let _ = clean_state.take_client_prefs_command();
        clean_state.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        clean_state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        clean_state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let deadline = Instant::now() + Duration::from_secs(2);
        while clean_state.client_prefs.has_pending_save() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for dashboard pump to receive SaveFailed"
            );
            let _ = pump_client_prefs_worker(&mut clean_state, &worker);
            thread::sleep(Duration::from_millis(10));
        }
        let retained = worker.flush_pending_saves(&mut clean_state, Duration::from_millis(1_500));
        assert!(
            matches!(retained, PrefsFlushOutcome::Failed(_)),
            "dashboard-pumped SaveFailed must remain reported on quit flush, got {retained:?}"
        );

        // Removing lock obstruction and explicitly reloading clears the retained outcome.
        std::fs::remove_dir(&lock_path)?;
        clean_state.open_client_preferences();
        clean_state.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        let deadline = Instant::now() + Duration::from_secs(2);
        while clean_state.client_prefs.pending {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for explicit reload"
            );
            let _ = pump_client_prefs_worker(&mut clean_state, &worker);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            worker.flush_pending_saves(&mut clean_state, Duration::from_millis(1_500)),
            PrefsFlushOutcome::Clean,
            "explicit clean reload must clear retained quit warning"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn host_reload_command_batches_simultaneous_host_and_lens_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
        use baro_core::types::HostId;
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let dir =
            std::env::temp_dir().join(format!("baro-tui-host-reload-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let hosts_path = dir.join("hosts.json");
        let lenses_path = dir.join("lenses.json");

        // Initial disk state: empty hosts.json, and lenses.json with `registry:lab -> Gaming`
        // while `Gaming` is hidden.
        let initial_hosts = HostRegistry::default();
        let mut cfg = LensBook::default().config().clone();
        cfg.peer_hosts
            .insert(String::from("registry:lab"), String::from("Gaming"));
        if let Some(gaming) = cfg.profiles.iter_mut().find(|p| p.name == "Gaming") {
            gaming.hidden = true;
        }
        let initial_lenses = LensBook::try_from(cfg.clone())?;
        barod::client::save_host_registry(&hosts_path, &initial_hosts)?;
        std::fs::write(&lenses_path, serde_json::to_string_pretty(&initial_lenses)?)?;

        let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let initial_plan = session.build_initial_plan(&initial_hosts)?;
        let mut manager = MultiHostManager::start_plan_with_config(
            &initial_plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let mut state = AppState::with_peers(
            initial_plan.initial_slots.clone(),
            0,
            ThemePalette::from_kind(ThemeKind::Dark),
        )
        .with_plan_metadata(&initial_plan)
        .with_host_registry(initial_hosts.clone())
        .with_lenses(initial_lenses.clone());

        let worker = PrefsWorker::spawn_with_paths(
            initial_lenses,
            initial_hosts,
            Some(hosts_path.clone()),
            Some(lenses_path.clone()),
        )?;

        // Another client simultaneously adds saved `lab` and unhides `Gaming`.
        let mut next_hosts = HostRegistry::default();
        next_hosts.upsert(HostEntry {
            label: HostId::new("lab")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
            icon: None,
        });
        if let Some(gaming) = cfg.profiles.iter_mut().find(|p| p.name == "Gaming") {
            gaming.hidden = false;
        }
        let next_lenses = LensBook::try_from(cfg)?;
        barod::client::save_host_registry(&hosts_path, &next_hosts)?;
        std::fs::write(&lenses_path, serde_json::to_string_pretty(&next_lenses)?)?;

        // Trigger explicit `HostCommand::Reload` immediately (opening Manage hosts) before any poll.
        state.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        state.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        assert!(state.host_manager.pending_io);
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.host_manager.pending_io {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for HostCommand::Reload batch"
            );
            let _ = pump_prefs_worker(&mut state, &worker, Some((&mut manager, &session)));
            thread::sleep(Duration::from_millis(10));
        }
        drop(manager);

        assert!(state.host_manager.registry.get("lab").is_some());
        let lab_idx = state
            .peer_summaries()
            .iter()
            .position(|p| p.label.as_str() == "lab")
            .ok_or("lab missing after HostCommand::Reload")?;
        state.switch_host(lab_idx);
        assert_eq!(
            state.lenses.label(state.lens),
            "Gaming",
            "explicit HostCommand::Reload must apply incoming lenses before initializing new lab slot"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn positional_baro_uri_normalizes_without_breaking_subcommand_usage() {
        let to_os = |slice: &[&str]| -> Vec<std::ffi::OsString> {
            slice.iter().map(std::ffi::OsString::from).collect()
        };
        assert_eq!(
            normalize_positional_handoff_args(to_os(&["baro", "-S", "lab", "history"])),
            to_os(&["baro", "-S", "lab", "history"])
        );
        assert_eq!(
            normalize_positional_handoff_args(to_os(&[
                "baro",
                "baro://host/mbp-m4?window=30",
                "--demo-multi-host",
                "--once",
                "--debug-state"
            ])),
            to_os(&[
                "baro",
                "open",
                "baro://host/mbp-m4?window=30",
                "--demo-multi-host",
                "--once",
                "--debug-state"
            ])
        );
        assert_eq!(
            normalize_positional_handoff_args(to_os(&[
                "baro",
                "--demo",
                "baro://host/linux-ml",
                "--once"
            ])),
            to_os(&["baro", "open", "--demo", "baro://host/linux-ml", "--once"])
        );
        assert_eq!(
            normalize_positional_handoff_args(to_os(&[
                "baro",
                "-S",
                "baro://host/linux-ml",
                "--once"
            ])),
            to_os(&["baro", "-S", "baro://host/linux-ml", "--once"])
        );
    }

    #[test]
    fn inactive_enable_command_uses_placeholder_for_unsafe_or_redacted_labels() {
        assert_eq!(
            inactive_enable_command("lab", "lab"),
            "baro hosts enable lab"
        );
        assert_eq!(
            inactive_enable_command("office pc", "office pc"),
            "baro hosts enable <label>"
        );
        assert_eq!(
            inactive_enable_command("tcp://secret:47621", "endpoint"),
            "baro hosts enable <label>"
        );
    }
}
