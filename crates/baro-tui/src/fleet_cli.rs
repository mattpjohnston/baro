//! Scriptable CLI (`baro fleet`) for bounded concurrent multi-host fleet inspection.

use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::time::Duration;

use clap::error::{ContextKind, ContextValue, ErrorKind as ClapErrorKind};
use clap::{Args, ValueEnum};
use serde_json::json;

use baro_core::fleet::{
    DEFAULT_FLEET_TIMEOUT_MS, FleetSnapshot, FleetSort, MAX_FLEET_FILTER_CHARS,
    MAX_FLEET_TIMEOUT_MS, MIN_FLEET_TIMEOUT_MS,
};
use barod::fleet::probe_default_fleet;

/// Versioned schema identifier for structured JSON CLI error documents.
pub const ERROR_SCHEMA: &str = "baro.error.v1";

/// All reached hosts are healthy or idle (and no degraded/unreachable peers present).
pub const EXIT_OK: u8 = 0;
/// Fatal runtime failure (for example malformed `hosts.json` or output error).
pub const EXIT_FATAL: u8 = 1;
/// Invalid command-line arguments.
pub const EXIT_USAGE: u8 = 2;
/// One or more hosts are pressured, stalled, degraded, stale, reconnecting, or unreachable.
pub const EXIT_ATTENTION: u8 = 3;

/// Help text documenting partial results and exit codes for `baro fleet`.
pub const FLEET_AFTER_HELP: &str = "Partial results:\n  Local telemetry and active saved hosts are queried concurrently with a strict\n  per-host --timeout-ms budget so a slow or unreachable peer never delays healthy\n  peers indefinitely. Offline, stale, unavailable, and skipped inactive restored\n  hosts remain visible and distinct; inactive hosts are never dialed.\n\nExit codes:\n  0  All reached hosts are healthy or idle (no degraded or unreachable peers)\n  1  Fatal runtime error (invalid hosts.json or I/O failure)\n  2  Invalid command-line arguments\n  3  Pressured, stalled, notice, stale, reconnecting, partial, or unreachable peers present";

/// Sort order accepted by `baro fleet --sort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CliFleetSort {
    #[default]
    Attention,
    Name,
    Cpu,
    Memory,
    Age,
}

impl From<CliFleetSort> for FleetSort {
    fn from(value: CliFleetSort) -> Self {
        match value {
            CliFleetSort::Attention => Self::Attention,
            CliFleetSort::Name => Self::Name,
            CliFleetSort::Cpu => Self::Cpu,
            CliFleetSort::Memory => Self::Memory,
            CliFleetSort::Age => Self::Age,
        }
    }
}

/// CLI arguments for `baro fleet`.
#[derive(Debug, Clone, Args)]
pub struct FleetArgs {
    /// Emit versioned `baro.fleet.v1` JSON to stdout.
    #[arg(long)]
    pub json: bool,

    /// Deterministic sort order for fleet host rows.
    #[arg(long, value_enum, default_value_t = CliFleetSort::Attention)]
    pub sort: CliFleetSort,

    /// Filter hosts by label, state, dominant pressure, or connection text.
    #[arg(long, value_name = "QUERY", default_value = "")]
    pub filter: String,

    /// Strict per-host timeout in milliseconds (`50..=30000`).
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_FLEET_TIMEOUT_MS)]
    pub timeout_ms: u64,

    /// Query deterministic simulated multi-host telemetry instead of live hosts.
    #[arg(long)]
    pub demo_multi_host: bool,
}

/// Exit-code-carrying error returned by `baro fleet`.
#[derive(Debug)]
pub struct FleetCliError {
    pub exit_code: u8,
    pub code: &'static str,
    pub message: String,
}

impl FleetCliError {
    fn new(exit_code: u8, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            code,
            message: message.into(),
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Self::new(EXIT_USAGE, "usage", message)
    }

    fn fatal(message: impl Into<String>) -> Self {
        Self::new(EXIT_FATAL, "runtime", message)
    }

    fn attention(message: impl Into<String>) -> Self {
        Self::new(EXIT_ATTENTION, "attention", message)
    }
}

impl fmt::Display for FleetCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FleetCliError {}

/// Executes `baro fleet`, writing plain text or `baro.fleet.v1` JSON to `out`.
///
/// # Errors
/// Returns [`FleetCliError`] carrying exit code `2` for invalid flags, `1` for fatal I/O or
/// registry errors, or `3` (after writing the full fleet output to `out`) when any host needs
/// attention or is partial/unreachable.
pub fn run_fleet_action(args: &FleetArgs, out: &mut impl Write) -> Result<(), FleetCliError> {
    if let Err(err) = validate_args(args) {
        if args.json {
            let _ = emit_error_json(out, &err);
        }
        return Err(err);
    }

    let sort: FleetSort = args.sort.into();
    let snapshot = if args.demo_multi_host {
        FleetSnapshot::demo_multi_host(sort, &args.filter, Some(args.timeout_ms))
    } else if let Ok(snap) = probe_default_fleet(
        Duration::from_millis(args.timeout_ms),
        sort,
        args.filter.clone(),
    ) {
        snap
    } else {
        let err = FleetCliError::fatal(
            "Cannot load host registry (`hosts.json`). Repair this file or move it aside to use defaults.",
        );
        if args.json {
            let _ = emit_error_json(out, &err);
        }
        return Err(err);
    };

    emit_fleet_snapshot(&snapshot, args.json, out)
}

/// Emits an already-collected [`FleetSnapshot`] in text or JSON format and applies the exit contract.
///
/// # Errors
/// Returns [`FleetCliError`] with exit code `1` on write failure or `3` when degraded/partial peers exist.
pub fn emit_fleet_snapshot(
    snapshot: &FleetSnapshot,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<(), FleetCliError> {
    if json_mode {
        serde_json::to_writer_pretty(&mut *out, snapshot)
            .and_then(|()| {
                writeln!(out).map_err(serde_json::Error::io)?;
                Ok(())
            })
            .map_err(|err| FleetCliError::fatal(err.to_string()))?;
    } else {
        out.write_all(snapshot.format_text().as_bytes())
            .map_err(|err| FleetCliError::fatal(err.to_string()))?;
    }

    if snapshot.recommended_exit_code() == EXIT_ATTENTION {
        let reason = snapshot
            .summary
            .degraded_reason()
            .unwrap_or_else(|| String::from("fleet attention required"));
        return Err(FleetCliError::attention(format!(
            "fleet attention required: {reason}"
        )));
    }
    Ok(())
}

fn validate_args(args: &FleetArgs) -> Result<(), FleetCliError> {
    if !(MIN_FLEET_TIMEOUT_MS..=MAX_FLEET_TIMEOUT_MS).contains(&args.timeout_ms) {
        return Err(FleetCliError::usage(format!(
            "--timeout-ms must be between {MIN_FLEET_TIMEOUT_MS} and {MAX_FLEET_TIMEOUT_MS} ms (got {})",
            args.timeout_ms
        )));
    }
    if args.filter.chars().any(char::is_control) {
        return Err(FleetCliError::usage(
            "--filter cannot contain control characters",
        ));
    }
    if args.filter.chars().count() > MAX_FLEET_FILTER_CHARS {
        return Err(FleetCliError::usage(format!(
            "--filter must be at most {MAX_FLEET_FILTER_CHARS} characters"
        )));
    }
    Ok(())
}

/// Handles Clap parse failures on `baro fleet ...` invocations (both `--json` and plain-text),
/// returning a sanitized `Some(FleetCliError)` (exit `2`) without ever echoing raw untrusted
/// argument values. When `--json` is present, also writes a `baro.error.v1` JSON document to `out`.
///
/// Only matches when `fleet` is the actual subcommand token (`argv[1] == "fleet"`), never when
/// `fleet` is a value passed to a top-level flag like `--host fleet`.
pub fn maybe_emit_fleet_clap_error(
    raw_args: &[OsString],
    err: &clap::Error,
    out: &mut impl Write,
) -> Option<FleetCliError> {
    if matches!(
        err.kind(),
        ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion
    ) {
        return None;
    }
    // Top-level `Cli` uses `args_conflicts_with_subcommands = true`, so `baro fleet` always has
    // `"fleet"` as the first argument (`argv[1]`). Checking `argv[1]` directly prevents top-level
    // flags such as `baro --host fleet --once --peer abc --json` from ever matching.
    if raw_args.get(1).and_then(|arg| arg.to_str()) != Some("fleet") {
        return None;
    }
    let saw_json = raw_args
        .iter()
        .skip(2)
        .take_while(|arg| arg.to_str() != Some("--"))
        .any(|arg| arg.to_str() == Some("--json"));
    let message = safe_clap_usage_message(err);
    let cli_err = FleetCliError::usage(message);
    if saw_json {
        let _ = emit_error_json(out, &cli_err);
    }
    Some(cli_err)
}

fn safe_clap_usage_message(err: &clap::Error) -> String {
    let known_flag = err.get(ContextKind::InvalidArg).and_then(|val| match val {
        ContextValue::String(s) => allowlisted_fleet_flag(s),
        _ => None,
    });
    match (err.kind(), known_flag) {
        (ClapErrorKind::InvalidValue | ClapErrorKind::ValueValidation, Some("--sort")) => {
            String::from("Invalid value for --sort (expected: attention, name, cpu, memory, age)")
        }
        (ClapErrorKind::InvalidValue | ClapErrorKind::ValueValidation, Some("--timeout-ms")) => {
            format!(
                "Invalid value for --timeout-ms (expected integer between {MIN_FLEET_TIMEOUT_MS} and {MAX_FLEET_TIMEOUT_MS})"
            )
        }
        (ClapErrorKind::InvalidValue | ClapErrorKind::ValueValidation, Some(flag)) => {
            format!("Invalid value for {flag}")
        }
        (ClapErrorKind::InvalidValue | ClapErrorKind::ValueValidation, None) => {
            String::from("Invalid option value for `baro fleet` (run `baro fleet --help`)")
        }
        (ClapErrorKind::UnknownArgument, _) => {
            String::from("Unknown flag or argument for `baro fleet` (run `baro fleet --help`)")
        }
        (ClapErrorKind::TooFewValues | ClapErrorKind::MissingRequiredArgument, Some(flag)) => {
            format!("Missing required value for {flag}")
        }
        _ => String::from("Invalid arguments for `baro fleet` (run `baro fleet --help`)"),
    }
}

fn allowlisted_fleet_flag(raw: &str) -> Option<&'static str> {
    const KNOWN: &[&str] = &[
        "--sort",
        "--timeout-ms",
        "--filter",
        "--json",
        "--demo-multi-host",
    ];
    KNOWN.iter().copied().find(|flag| raw.starts_with(flag))
}

fn emit_error_json(out: &mut impl Write, err: &FleetCliError) -> Result<(), FleetCliError> {
    let payload = json!({
        "ok": false,
        "schema": ERROR_SCHEMA,
        "exit_code": err.exit_code,
        "error": {
            "code": err.code,
            "message": err.message,
        }
    });
    serde_json::to_writer_pretty(&mut *out, &payload)
        .map_err(|e| FleetCliError::fatal(e.to_string()))?;
    writeln!(out).map_err(|e| FleetCliError::fatal(e.to_string()))
}
