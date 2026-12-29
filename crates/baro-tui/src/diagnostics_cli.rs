//! Scriptable read-only `baro diagnose [<host>]` command.

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Args, ValueEnum};

use baro_core::collector::Collector;
use baro_core::diagnostics::{
    DEFAULT_DIAGNOSTIC_LOG_ENTRIES, DemoDiagnosticsScenario, DiagnosticTone, DiagnosticsReport,
    MAX_DIAGNOSTIC_LOG_ENTRIES, MetricDiagnosticStatus, TargetKind, demo_report_with_max_logs,
    redact_diagnostic_text,
};
use baro_core::hosts::HostRegistry;
use baro_core::sim::{DEMO_HOSTS, SimCollector, demo_host_index};
use barod::diagnostics::{DiagnoseRequest, DiagnosticsTarget, diagnose};

/// Healthy: daemon answered, samples are fresh and no expected metric is missing.
pub const EXIT_HEALTHY: u8 = 0;
/// Unreachable daemon, denied or revoked access, or a runtime error.
pub const EXIT_UNREACHABLE: u8 = 1;
/// Invalid arguments or an unknown host.
pub const EXIT_USAGE: u8 = 2;
/// Degraded: stale samples, missing metrics, recent collector errors or partial facts.
pub const EXIT_DEGRADED: u8 = 3;

/// Help text listing exit codes and guarantees for `baro diagnose`.
pub const DIAGNOSE_AFTER_HELP: &str = "Exit codes:\n  0  Healthy: the daemon answered, samples are fresh and no expected metric is missing\n  1  Unreachable daemon, access denied or revoked, or a runtime error\n  2  Invalid arguments or unknown host\n  3  Degraded: stale samples, missing permissions, recent collector errors, a daemon\n     that predates diagnostics, or an inactive restored host that was not contacted\n\nDiagnostics are read-only. They never change settings or access grants and never\nrestart a service. Credentials, command-line arguments, tokens and endpoint\naddresses are redacted before anything is printed.";

/// Deterministic `--demo` scenarios.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliDiagnoseScenario {
    Healthy,
    Degraded,
    Stale,
    Disconnected,
    Legacy,
    Denied,
    Revoked,
}

impl From<CliDiagnoseScenario> for DemoDiagnosticsScenario {
    fn from(val: CliDiagnoseScenario) -> Self {
        match val {
            CliDiagnoseScenario::Healthy => Self::Healthy,
            CliDiagnoseScenario::Degraded => Self::Degraded,
            CliDiagnoseScenario::Stale => Self::Stale,
            CliDiagnoseScenario::Disconnected => Self::Disconnected,
            CliDiagnoseScenario::Legacy => Self::Legacy,
            CliDiagnoseScenario::Denied => Self::Denied,
            CliDiagnoseScenario::Revoked => Self::Revoked,
        }
    }
}

/// Arguments for `baro diagnose`.
#[derive(Debug, Clone, Args)]
pub struct DiagnoseArgs {
    /// Saved host label or endpoint URI (`tcp://`, `pair://`, `ssh://`). Defaults to the local daemon.
    pub host: Option<String>,
    /// Print the validated `baro.diagnostics.v1` report as JSON on stdout.
    #[arg(long)]
    pub json: bool,
    /// Explicit local `barod` Unix socket path.
    #[arg(long, conflicts_with_all = ["host", "tcp", "demo"])]
    pub socket: Option<PathBuf>,
    /// Explicit daemon TCP address (`host:port`).
    #[arg(long, conflicts_with_all = ["host", "demo"])]
    pub tcp: Option<String>,
    /// Use deterministic simulated diagnostics instead of contacting a daemon.
    #[arg(long)]
    pub demo: bool,
    /// Simulated diagnostics scenario when `--demo` is enabled.
    #[arg(long, value_enum, requires = "demo")]
    pub demo_scenario: Option<CliDiagnoseScenario>,
    /// Most recent daemon log entries to include (1..=64).
    #[arg(long, default_value_t = DEFAULT_DIAGNOSTIC_LOG_ENTRIES, value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_DIAGNOSTIC_LOG_ENTRIES)))]
    pub max_logs: u16,
    /// Contact an inactive restored host anyway (otherwise it is reported without dialing).
    #[arg(long)]
    pub dial_inactive: bool,
}

/// Exit-code-carrying error for `baro diagnose`.
#[derive(Debug)]
pub struct DiagnoseCliError {
    pub exit_code: u8,
    pub message: String,
}

impl DiagnoseCliError {
    fn new(exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            message: message.into(),
        }
    }
}

impl fmt::Display for DiagnoseCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DiagnoseCliError {}

/// Schema identifier for structured JSON usage/runtime errors emitted by `baro diagnose --json`.
pub const DIAGNOSTICS_ERROR_SCHEMA_ID: &str = "baro.diagnostics.error.v1";

/// Writes a structured, redacted `baro.diagnostics.error.v1` JSON document to `out`.
///
/// # Errors
/// Returns any I/O error from `out`.
pub fn write_diagnose_json_error(
    out: &mut dyn Write,
    exit_code: u8,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let sanitized = redact_diagnostic_text(message);
    let payload = serde_json::json!({
        "schema": DIAGNOSTICS_ERROR_SCHEMA_ID,
        "read_only": true,
        "exit_code": exit_code,
        "code": code,
        "message": sanitized,
    });
    serde_json::to_writer_pretty(&mut *out, &payload).map_err(io::Error::other)?;
    writeln!(out)
}

/// Sanitizes a Clap parse error for `baro diagnose` using only allowlisted `ErrorKind`
/// categories and known flag names so untrusted argument values, credentials, URIs, or paths
/// can never leak into JSON or stderr.
#[must_use]
pub fn sanitize_clap_diagnose_error(err: &clap::Error) -> String {
    use clap::error::{ContextKind, ErrorKind};

    const KNOWN_FLAGS: &[&str] = &[
        "--json",
        "--socket",
        "--tcp",
        "--demo",
        "--demo-scenario",
        "--max-logs",
        "--dial-inactive",
    ];
    let known_flag = err
        .get(ContextKind::InvalidArg)
        .map(std::string::ToString::to_string)
        .and_then(|arg| {
            let token = arg.split_whitespace().next()?;
            KNOWN_FLAGS.iter().copied().find(|flag| *flag == token)
        });

    match (err.kind(), known_flag) {
        (ErrorKind::InvalidValue | ErrorKind::ValueValidation, Some(flag)) => {
            format!("invalid value for `{flag}` in `baro diagnose`")
        }
        (ErrorKind::InvalidValue | ErrorKind::ValueValidation, None) => {
            String::from("invalid argument value for `baro diagnose`")
        }
        (ErrorKind::UnknownArgument, _) => String::from("unknown argument for `baro diagnose`"),
        (ErrorKind::ArgumentConflict, _) => {
            String::from("conflicting arguments for `baro diagnose`")
        }
        (ErrorKind::MissingRequiredArgument, _) => {
            String::from("missing required argument for `baro diagnose`")
        }
        (
            ErrorKind::TooManyValues | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues,
            _,
        ) => String::from("unexpected number of arguments for `baro diagnose`"),
        _ => String::from("invalid arguments for `baro diagnose`"),
    }
}

/// Builds the deterministic demo report for `--demo`.
///
/// # Errors
/// Returns a usage error for an unknown demo host without echoing untrusted input.
pub fn demo_diagnostics(
    host: Option<&str>,
    scenario: Option<CliDiagnoseScenario>,
    max_logs: u16,
) -> Result<DiagnosticsReport, DiagnoseCliError> {
    let idx = demo_host_index(host).map_err(|_| {
        DiagnoseCliError::new(
            EXIT_USAGE,
            "unknown demo host. Choose linux-ml, mbp-m4 or win-gaming",
        )
    })?;
    let Some(&(sim_scenario, seed)) = DEMO_HOSTS.get(idx) else {
        return Err(DiagnoseCliError::new(
            EXIT_USAGE,
            "unknown demo host. Choose linux-ml, mbp-m4 or win-gaming",
        ));
    };
    let mut sim = SimCollector::with_scenario(seed, sim_scenario);
    let snap = sim
        .collect()
        .map_err(|err| DiagnoseCliError::new(EXIT_UNREACHABLE, err.to_string()))?;
    let label = sim_scenario.host_name();
    let scenario = scenario.map_or_else(
        || DemoDiagnosticsScenario::for_demo_host(label),
        DemoDiagnosticsScenario::from,
    );
    let kind = if host.is_some() {
        TargetKind::Remote
    } else {
        TargetKind::Local
    };
    Ok(demo_report_with_max_logs(
        scenario, label, kind, &snap, max_logs,
    ))
}

/// Runs `baro diagnose`, writing the report to `out`.
///
/// Returns `Ok(())` only for a healthy report; degraded, unreachable and denied reports are
/// still printed in full before the matching exit-code error is returned. When `--json` is set,
/// usage and target-resolution errors emit a structured `baro.diagnostics.error.v1` JSON document
/// on `out` before returning exit code `2`.
///
/// # Errors
/// Returns [`DiagnoseCliError`] carrying the documented exit code.
pub fn run_diagnose(
    args: &DiagnoseArgs,
    registry: &HostRegistry,
    out: &mut dyn Write,
) -> Result<(), DiagnoseCliError> {
    let report_res = if args.demo {
        demo_diagnostics(args.host.as_deref(), args.demo_scenario, args.max_logs)
    } else {
        let target = match (&args.socket, &args.tcp, &args.host) {
            (_, Some(tcp), _) => DiagnosticsTarget::Tcp(tcp.clone()),
            (_, None, Some(host)) => DiagnosticsTarget::Host(host.clone()),
            (socket, None, None) => DiagnosticsTarget::Local {
                socket: socket.clone(),
            },
        };
        let request = DiagnoseRequest {
            target,
            max_log_entries: args.max_logs,
            dial_inactive: args.dial_inactive,
            cached_snapshot: None,
        };
        diagnose(&request, registry).map_err(|err| DiagnoseCliError::new(EXIT_USAGE, err.0))
    };
    let report = match report_res {
        Ok(report) => report,
        Err(err) => {
            if args.json {
                let code = if err.exit_code == EXIT_USAGE {
                    "usage"
                } else {
                    "runtime"
                };
                let _ = write_diagnose_json_error(out, err.exit_code, code, &err.message);
            }
            return Err(err);
        }
    };
    if let Err(err) = report.validate() {
        let msg = format!("refusing to print diagnostics that failed validation: {err}");
        if args.json {
            let _ = write_diagnose_json_error(out, EXIT_UNREACHABLE, "validation", &msg);
        }
        return Err(DiagnoseCliError::new(EXIT_UNREACHABLE, msg));
    }
    let written = if args.json {
        serde_json::to_writer_pretty(&mut *out, &report)
            .map_err(io::Error::other)
            .and_then(|()| writeln!(out))
    } else {
        render_text(&report, args.max_logs, out)
    };
    written.map_err(|err| DiagnoseCliError::new(EXIT_UNREACHABLE, err.to_string()))?;
    verdict_result(&report)
}

fn verdict_result(report: &DiagnosticsReport) -> Result<(), DiagnoseCliError> {
    let code = report.exit_code();
    if code == EXIT_HEALTHY {
        return Ok(());
    }
    let missing = report.missing_metrics().count();
    let message = match report.verdict {
        baro_core::diagnostics::DiagnosticsVerdict::Denied => {
            format!(
                "diagnostics: {}",
                report.client.connection.label().to_lowercase()
            )
        }
        baro_core::diagnostics::DiagnosticsVerdict::Unreachable => {
            String::from("diagnostics: daemon unreachable")
        }
        _ if missing == 1 => String::from("diagnostics degraded: 1 metric missing or stale"),
        _ if missing > 0 => format!("diagnostics degraded: {missing} metrics missing or stale"),
        _ => String::from("diagnostics degraded: partial facts"),
    };
    Err(DiagnoseCliError::new(code, message))
}

fn tone_marker(tone: DiagnosticTone) -> &'static str {
    match tone {
        DiagnosticTone::Normal | DiagnosticTone::Muted => " ",
        DiagnosticTone::Warning => "!",
        DiagnosticTone::Error => "x",
    }
}

/// Renders bounded, plain-text diagnostics (no box drawing, sentence-case labels).
///
/// # Errors
/// Returns any I/O error from `out`.
pub fn render_text(
    report: &DiagnosticsReport,
    max_logs: u16,
    out: &mut dyn Write,
) -> io::Result<()> {
    writeln!(out, "Diagnostics for {}", report.client.target_label)?;
    for row in report.health_rows() {
        writeln!(
            out,
            "{} {:<20} {}",
            tone_marker(row.tone),
            row.label,
            row.value
        )?;
    }
    if !report.metrics.is_empty() {
        writeln!(out)?;
        match report.metrics_provenance_label() {
            Some(prov) => writeln!(out, "Metrics ({prov})")?,
            None => writeln!(out, "Metrics")?,
        }
        for m in &report.metrics {
            let detail = if m.status == MetricDiagnosticStatus::Available {
                ""
            } else {
                m.detail.as_str()
            };
            let line = format!(
                "{} {:<20} {:<24} {detail}",
                tone_marker(m.status.tone()),
                m.metric.label(),
                m.status.label()
            );
            writeln!(out, "{}", line.trim_end())?;
        }
    }
    if report.daemon.is_some() {
        writeln!(out)?;
        let shown: Vec<_> = report
            .logs
            .iter()
            .rev()
            .take(usize::from(max_logs))
            .collect();
        writeln!(
            out,
            "Recent Baro logs ({} shown, {} older omitted)",
            shown.len(),
            report
                .logs_omitted
                .saturating_add((report.logs.len() - shown.len()) as u64)
        )?;
        if shown.is_empty() {
            writeln!(out, "  No log entries")?;
        }
        for entry in shown.into_iter().rev() {
            writeln!(
                out,
                "  {:<12} {:<8} {:<10} {}",
                report.log_age_label(entry),
                entry.level.label(),
                entry.category.label(),
                entry.message
            )?;
        }
    }
    if let Some(note) = &report.capability_note {
        writeln!(out)?;
        writeln!(out, "Note: {note}")?;
    }
    if !report.recovery.is_empty() {
        writeln!(out)?;
        writeln!(out, "Recovery")?;
        for item in &report.recovery {
            writeln!(out, "  {}", item.summary)?;
            writeln!(out, "    {}", item.detail)?;
            if !item.metrics.is_empty() {
                let labels: Vec<&str> = item.metrics.iter().map(|m| m.label()).collect();
                writeln!(out, "    Affects {}", labels.join(", "))?;
            }
            if let Some(hint) = &item.cli_hint {
                writeln!(out, "    Run `{hint}`")?;
            }
        }
    }
    writeln!(out)?;
    writeln!(
        out,
        "Read-only: nothing was changed and no service was restarted."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(scenario: Option<CliDiagnoseScenario>, json: bool) -> DiagnoseArgs {
        DiagnoseArgs {
            host: None,
            json,
            socket: None,
            tcp: None,
            demo: true,
            demo_scenario: scenario,
            max_logs: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
            dial_inactive: false,
        }
    }

    #[test]
    fn demo_scenarios_return_documented_exit_codes_and_print_reports() {
        let cases = [
            (CliDiagnoseScenario::Healthy, EXIT_HEALTHY, "Healthy"),
            (
                CliDiagnoseScenario::Degraded,
                EXIT_DEGRADED,
                "Insufficient permissions",
            ),
            (
                CliDiagnoseScenario::Stale,
                EXIT_DEGRADED,
                "Stale cached data",
            ),
            (
                CliDiagnoseScenario::Disconnected,
                EXIT_UNREACHABLE,
                "Start the Baro daemon",
            ),
            (
                CliDiagnoseScenario::Legacy,
                EXIT_DEGRADED,
                "predates diagnostics",
            ),
            (
                CliDiagnoseScenario::Denied,
                EXIT_UNREACHABLE,
                "Ask the host owner",
            ),
            (
                CliDiagnoseScenario::Revoked,
                EXIT_UNREACHABLE,
                "Pair this device again",
            ),
        ];
        for (scenario, code, needle) in cases {
            let mut out = Vec::new();
            let res = run_diagnose(
                &args(Some(scenario), false),
                &HostRegistry::default(),
                &mut out,
            );
            let got = res.as_ref().map_or_else(|e| e.exit_code, |()| EXIT_HEALTHY);
            assert_eq!(got, code, "{scenario:?}");
            let text = String::from_utf8(out).expect("utf8");
            assert!(
                text.contains(needle),
                "{scenario:?} missing {needle}: {text}"
            );
            assert!(text.contains("Read-only"));
            for corner in ['┌', '┐', '└', '┘', '╭', '╮'] {
                assert!(!text.contains(corner));
            }
        }
    }

    #[test]
    fn json_output_is_the_validated_schema() {
        let mut out = Vec::new();
        let res = run_diagnose(
            &args(Some(CliDiagnoseScenario::Degraded), true),
            &HostRegistry::default(),
            &mut out,
        );
        assert_eq!(res.map_err(|e| e.exit_code).err(), Some(EXIT_DEGRADED));
        let report: DiagnosticsReport = serde_json::from_slice(&out).expect("json report");
        report.validate().expect("valid");
        assert_eq!(report.schema, "baro.diagnostics.v1");
        assert!(report.read_only);
    }

    #[test]
    fn unknown_demo_host_is_a_usage_error_and_redacts_uris_with_json_error() {
        let mut a = args(None, true);
        a.host = Some(String::from("ssh://example.invalid"));
        let mut out = Vec::new();
        let err = run_diagnose(&a, &HostRegistry::default(), &mut out).expect_err("usage");
        assert_eq!(err.exit_code, EXIT_USAGE);
        assert!(!err.message.contains("example.invalid"));
        assert!(!err.message.contains("ssh://"));
        let val: serde_json::Value = serde_json::from_slice(&out).expect("structured json error");
        assert_eq!(
            val.get("schema").and_then(serde_json::Value::as_str),
            Some(DIAGNOSTICS_ERROR_SCHEMA_ID)
        );
        assert_eq!(
            val.get("exit_code").and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert_eq!(
            val.get("read_only").and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert!(!String::from_utf8_lossy(&out).contains("example.invalid"));
    }

    #[test]
    fn demo_max_logs_and_offline_provenance_appear_in_output() {
        let mut a = args(Some(CliDiagnoseScenario::Degraded), true);
        a.max_logs = 1;
        let mut out = Vec::new();
        let _ = run_diagnose(&a, &HostRegistry::default(), &mut out);
        let parsed: DiagnosticsReport = serde_json::from_slice(&out).expect("json");
        assert_eq!(parsed.logs.len(), 1);
        assert_eq!(parsed.logs_omitted, 3);

        let mut text_out = Vec::new();
        let _ = run_diagnose(
            &args(Some(CliDiagnoseScenario::Disconnected), false),
            &HostRegistry::default(),
            &mut text_out,
        );
        let text = String::from_utf8(text_out).expect("utf8");
        assert!(text.contains("Observed"), "{text}");
        assert!(text.contains("observed by this client"), "{text}");
        assert!(text.contains("UTC"), "{text}");
    }
}
