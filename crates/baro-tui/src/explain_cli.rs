//! Scriptable read-only `baro explain [<host>]` command (`baro.explain.v1`).

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, ValueEnum};

use baro_collectors::NativeCollector;
use baro_core::collector::Collector;
use baro_core::diagnostics::{now_unix_ms, redact_diagnostic_text};
use baro_core::explain::{
    EXPLAIN_ERROR_SCHEMA_ID, ExplainReport, ExplainSourceKind, build_explain_report,
    format_explain_report_text,
};
use baro_core::hosts::{Endpoint, HostRegistry};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::SystemSnapshot;
use barod::client::{fetch_latest_snapshot, resolve_target_endpoints};

/// Success: explanation emitted (for both healthy and bottleneck verdicts).
pub const EXIT_OK: u8 = 0;
/// Unreachable daemon, collection failure, or runtime error.
pub const EXIT_RUNTIME: u8 = 1;
/// Invalid arguments, unsupported URI scheme, or unknown host.
pub const EXIT_USAGE: u8 = 2;

const LOCAL_DAEMON_TIMEOUT: Duration = Duration::from_millis(200);
const DEMO_HISTORY_FRAMES: usize = 120;
const DEMO_PEAK_TICK: usize = 80;
const DEMO_HEALTHY_TICK: usize = 119;

/// Help text documenting exit codes and read-only guarantees for `baro explain`.
pub const EXPLAIN_AFTER_HELP: &str = "Exit codes:\n  0  Explanation emitted (both healthy headroom and active bottlenecks)\n  1  Unreachable daemon, collection failure, or runtime error\n  2  Invalid arguments, unsupported URI scheme, or unknown host\n\n`baro explain` is strictly read-only. It never starts `barod`, never changes\nsettings or grants, and redacts sensitive tokens from JSON error output.";

/// Deterministic simulation scenario accepted by `baro explain --demo-scenario`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ExplainDemoScenario {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl From<ExplainDemoScenario> for SimScenario {
    fn from(value: ExplainDemoScenario) -> Self {
        match value {
            ExplainDemoScenario::Ml => Self::MlDataloader,
            ExplainDemoScenario::Agents => Self::AgentsMemory,
            ExplainDemoScenario::Gaming => Self::GamingStutter,
        }
    }
}

/// CLI arguments for `baro explain`.
#[derive(Debug, Clone, Args)]
// REASON(2026-12-31): Clap CLI long flags mirror independent command-line switches rather than internal state.
#[allow(clippy::struct_excessive_bools)]
pub struct ExplainArgs {
    /// Saved host label or endpoint URI (`unix://`, `tcp://`, `pair://`, `ssh://`). Defaults to local.
    pub host: Option<String>,
    /// Explicit local `barod` Unix socket path.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["host", "tcp", "demo"])]
    pub socket: Option<PathBuf>,
    /// Explicit daemon TCP address (`host:port` or `tcp://host:port`).
    #[arg(long, value_name = "ADDR", conflicts_with_all = ["host", "demo"])]
    pub tcp: Option<String>,
    /// Explain deterministic simulated telemetry without contacting a daemon.
    #[arg(long)]
    pub demo: bool,
    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, requires = "demo")]
    pub demo_scenario: Option<ExplainDemoScenario>,
    /// Inspect the simulated spike frame (tick 80) instead of the healthy latest frame (tick 119).
    #[arg(long, requires = "demo")]
    pub peak: bool,
    /// Print structured `baro.explain.v1` JSON to stdout.
    #[arg(long)]
    pub json: bool,
    /// Print only the single-line bottleneck verdict.
    #[arg(long, conflicts_with = "json")]
    pub one_line: bool,
}

/// Exit-code-carrying error for `baro explain`.
#[derive(Debug)]
pub struct ExplainCliError {
    pub exit_code: u8,
    pub message: String,
}

impl ExplainCliError {
    fn new(exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ExplainCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExplainCliError {}

/// Writes a structured, redacted `baro.explain.error.v1` JSON payload to `out`.
///
/// # Errors
/// Returns any I/O error from `out`.
pub fn write_explain_json_error(
    out: &mut dyn Write,
    exit_code: u8,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let payload = serde_json::json!({
        "schema": EXPLAIN_ERROR_SCHEMA_ID,
        "read_only": true,
        "exit_code": exit_code,
        "code": code,
        "message": redact_diagnostic_text(message),
    });
    serde_json::to_writer_pretty(&mut *out, &payload).map_err(io::Error::other)?;
    writeln!(out)
}

/// Sanitizes a Clap parse error for `baro explain` so untrusted values, URIs, or paths never leak.
#[must_use]
pub fn sanitize_clap_explain_error(err: &clap::Error) -> String {
    use clap::error::ErrorKind;
    let detail = match err.kind() {
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => "invalid argument value",
        ErrorKind::UnknownArgument => "unknown argument",
        ErrorKind::ArgumentConflict => "conflicting arguments",
        ErrorKind::MissingRequiredArgument => "missing required argument",
        ErrorKind::TooManyValues | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => {
            "unexpected number of arguments"
        }
        _ => "invalid arguments",
    };
    format!("{detail} for `baro explain`")
}

/// Runs `baro explain` strictly read-only, writing text, `--one-line`, or `baro.explain.v1` JSON.
///
/// # Errors
/// Returns [`ExplainCliError`] with exit code `1` (runtime/unreachable) or `2` (usage).
pub fn run_explain(
    args: &ExplainArgs,
    registry: &HostRegistry,
    out: &mut dyn Write,
) -> Result<(), ExplainCliError> {
    let report = match load_report(args, registry) {
        Ok(report) => report,
        Err(err) => {
            if args.json {
                let code = if err.exit_code == EXIT_USAGE {
                    "usage"
                } else {
                    "runtime"
                };
                let _ = write_explain_json_error(out, err.exit_code, code, &err.message);
            }
            return Err(err);
        }
    };
    let res = if args.json {
        serde_json::to_writer_pretty(&mut *out, &report)
            .map_err(io::Error::other)
            .and_then(|()| writeln!(out))
    } else if args.one_line {
        writeln!(out, "{}", report.one_line)
    } else {
        out.write_all(format_explain_report_text(&report).as_bytes())
    };
    res.map_err(|err| ExplainCliError::new(EXIT_RUNTIME, err.to_string()))
}

fn load_report(
    args: &ExplainArgs,
    registry: &HostRegistry,
) -> Result<ExplainReport, ExplainCliError> {
    let (snapshot, source) = if args.demo {
        (load_demo_snapshot(args)?, ExplainSourceKind::DemoSimulation)
    } else if let Some(sock) = &args.socket {
        let snap = fetch_latest_snapshot(&[Endpoint::Unix(sock.clone())]).map_err(|_| {
            ExplainCliError::new(
                EXIT_RUNTIME,
                "cannot reach local daemon socket for `baro explain`",
            )
        })?;
        (snap, ExplainSourceKind::LiveDaemon)
    } else if let Some(tcp_raw) = &args.tcp {
        let endpoint = parse_tcp_endpoint(tcp_raw)?;
        let snap = fetch_latest_snapshot(&[endpoint]).map_err(|_| {
            ExplainCliError::new(
                EXIT_RUNTIME,
                "cannot reach TCP daemon endpoint for `baro explain`",
            )
        })?;
        (snap, ExplainSourceKind::RemoteHost)
    } else if let Some(target) = &args.host {
        let (_, endpoints) = resolve_target_endpoints(target, registry).map_err(|_| {
            ExplainCliError::new(
                EXIT_USAGE,
                "unknown host or invalid endpoint URI for `baro explain`",
            )
        })?;
        let snap = fetch_latest_snapshot(&endpoints).map_err(|_| {
            ExplainCliError::new(
                EXIT_RUNTIME,
                "cannot read snapshot from requested host for `baro explain`",
            )
        })?;
        let source = if !endpoints.is_empty()
            && endpoints.iter().all(|ep| matches!(ep, Endpoint::Unix(_)))
        {
            ExplainSourceKind::LiveDaemon
        } else {
            ExplainSourceKind::RemoteHost
        };
        (snap, source)
    } else {
        load_local_snapshot()?
    };

    let observed_at_ms = if matches!(source, ExplainSourceKind::DemoSimulation) {
        snapshot.timestamp_ms
    } else {
        now_unix_ms()
    };
    Ok(build_explain_report(&snapshot, source, observed_at_ms))
}

fn load_demo_snapshot(args: &ExplainArgs) -> Result<SystemSnapshot, ExplainCliError> {
    let scenario: SimScenario = args.demo_scenario.unwrap_or_default().into();
    let mut sim = SimCollector::with_scenario(7, scenario);
    let frames = sim.preseed_history(DEMO_HISTORY_FRAMES);
    let idx = if args.peak {
        DEMO_PEAK_TICK
    } else {
        DEMO_HEALTHY_TICK
    };
    frames
        .get(idx)
        .cloned()
        .ok_or_else(|| ExplainCliError::new(EXIT_RUNTIME, "demo simulation produced no snapshot"))
}

fn parse_tcp_endpoint(raw: &str) -> Result<Endpoint, ExplainCliError> {
    let trimmed = raw.trim();
    if let Some((scheme, _)) = trimmed.split_once("://")
        && !scheme.eq_ignore_ascii_case("tcp")
    {
        return Err(ExplainCliError::new(
            EXIT_USAGE,
            "`--tcp` only accepts `host:port` or `tcp://host:port`",
        ));
    }
    let addr = trimmed
        .strip_prefix("tcp://")
        .or_else(|| trimmed.strip_prefix("TCP://"))
        .unwrap_or(trimmed);
    Endpoint::parse(&format!("tcp://{addr}")).map_err(|_| {
        ExplainCliError::new(
            EXIT_USAGE,
            "invalid `--tcp` endpoint; expected `host:port` or `tcp://host:port`",
        )
    })
}

fn load_local_snapshot() -> Result<(SystemSnapshot, ExplainSourceKind), ExplainCliError> {
    if let Some(snap) = barod::fleet::probe_fresh_local_snapshot(LOCAL_DAEMON_TIMEOUT) {
        return Ok((snap, ExplainSourceKind::LiveDaemon));
    }
    let mut collector = NativeCollector::new();
    let _ = collector
        .collect()
        .map_err(|err| ExplainCliError::new(EXIT_RUNTIME, err.to_string()))?;
    std::thread::sleep(Duration::from_millis(80));
    let snap = collector
        .collect()
        .map_err(|err| ExplainCliError::new(EXIT_RUNTIME, err.to_string()))?;
    Ok((snap, ExplainSourceKind::DirectCollector))
}
