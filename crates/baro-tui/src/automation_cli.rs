//! `baro capabilities`, `baro query` and `baro events`: the scriptable face of the shared
//! automation contract in `baro_core::automation`.

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use baro_core::automation::{
    AutomationError, Capabilities, DEFAULT_EVENT_BUFFER, ErrorCode, EventCursor, MAX_EVENT_BUFFER,
    QueryReport, QueryRequest, QueryStatus, SessionFilter, SessionResolution, TimeSelection,
    capabilities,
};
use baro_core::hosts::HostRegistry;
use baro_core::types::Bytes;
use barod::automation::{
    EventOptions, StopReason, TelemetryTarget, caller_context, default_local_endpoint,
    execute_query, run_events_with_deadline, write_bytes_bounded,
};
use barod::client::default_hosts_registry_path;

use crate::{CliExitError, CliScenario};

const AUTOMATION_AFTER_HELP: &str = "Exit codes:\n  0  Success\n  1  Runtime failure (daemon unreachable, inconsistent history, output error)\n  2  Invalid arguments, time range, cursor or unknown host\n  3  Explicit empty outcome (no samples in range, unresolved or ambiguous --session)\n  4  Host refused by policy (inactive saved host, permission denied)\n\nRun `baro capabilities --json` for schemas, units and error codes.";

#[derive(Debug, clap::Args)]
pub(super) struct CapabilitiesArgs {
    /// Print the `baro.capabilities.v1` document as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
pub(super) struct SourceArgs {
    /// Host label or endpoint URI (`unix://`, `tcp://`, `ssh://`, `pair://`). Defaults to the local daemon.
    #[arg(long, value_name = "HOST")]
    host: Option<String>,
    /// Read deterministic simulated telemetry without contacting a daemon.
    #[arg(long)]
    demo: bool,
    /// Simulation scenario for `--demo`.
    #[arg(long, value_enum)]
    demo_scenario: Option<CliScenario>,
    /// Limit to one session tag, or `self` for the calling process's own session.
    #[arg(long, value_name = "ID|self")]
    session: Option<String>,
}

#[derive(Debug, clap::Args)]
#[command(after_help = AUTOMATION_AFTER_HELP)]
pub(super) struct QueryArgs {
    #[command(flatten)]
    source: SourceArgs,
    /// Range start in Unix milliseconds (inclusive, pair with --to).
    #[arg(long, value_name = "MS")]
    from: Option<u64>,
    /// Range end in Unix milliseconds (inclusive, pair with --from).
    #[arg(long, value_name = "MS")]
    to: Option<u64>,
    /// Last N seconds ending at the newest retained sample.
    #[arg(long, value_name = "SECS")]
    window: Option<u64>,
    /// Print the `baro.query.v1` document as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
#[command(after_help = AUTOMATION_AFTER_HELP)]
pub(super) struct EventsArgs {
    #[command(flatten)]
    source: SourceArgs,
    /// Resume after a cursor printed by an earlier stream.
    #[arg(long, value_name = "CURSOR")]
    cursor: Option<String>,
    /// Stop after writing N lines (the `hello` line counts).
    #[arg(long, value_name = "N")]
    max_events: Option<u64>,
    /// Events buffered for a slow reader before the oldest are dropped.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_EVENT_BUFFER)]
    max_buffer: usize,
    /// Stop after this many milliseconds.
    #[arg(long, value_name = "MS")]
    timeout_ms: Option<u64>,
}

fn exit_error(exit_code: u8, message: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(CliExitError {
        exit_code,
        message: message.into(),
    })
}

/// Writes `baro.error.v1` to stdout for machine readers, then fails with the stable exit code.
fn fail(
    out: &mut impl Write,
    command: &str,
    json: bool,
    err: &AutomationError,
) -> Box<dyn std::error::Error> {
    if json {
        let _ = serde_json::to_writer(&mut *out, &err.report(command));
        let _ = writeln!(out);
        let _ = out.flush();
    }
    exit_error(err.exit_code(), err.message.clone())
}

/// Writes `baro.error.v1` to stdout bounded strictly by `deadline` (granting zero extra grace
/// once `deadline` has expired) so a full stdout pipe never hangs past `--timeout-ms`, then
/// returns the exact CLI exit error.
fn fail_stdout_bounded(
    command: &str,
    json: bool,
    err: &AutomationError,
    deadline: Option<Instant>,
) -> Box<dyn std::error::Error> {
    if json && let Ok(mut bytes) = serde_json::to_vec(&err.report(command)) {
        bytes.push(b'\n');
        if let Some(d) = deadline {
            let _ = write_bytes_bounded(io::stdout(), bytes, Some(d));
        } else {
            let mut out = io::stdout().lock();
            let _ = out.write_all(&bytes);
            let _ = out.flush();
        }
    }
    exit_error(err.exit_code(), err.message.clone())
}

#[derive(Debug, Clone, Copy)]
pub(super) struct AutomationInvocation {
    pub command: &'static str,
    pub json: bool,
    pub timeout_ms: Option<u64>,
}

/// If `raw_args` targets an automation subcommand (`capabilities`, `query`, or `events`),
/// returns its command name, JSON mode, and optional `--timeout-ms` so Clap syntax errors never
/// leak raw untrusted values, emit `baro.error.v1` JSON on stdout when applicable, and honor
/// `--timeout-ms` even on a full stdout pipe.
pub(super) fn detect_automation_command(
    raw_args: &[std::ffi::OsString],
) -> Option<AutomationInvocation> {
    let mut subcommand: Option<&'static str> = None;
    let mut saw_json = false;
    let mut timeout_ms: Option<u64> = None;
    let mut expect_value = false;
    let mut expect_timeout = false;
    for arg in raw_args.iter().skip(1) {
        let Some(text) = arg.to_str() else {
            expect_value = false;
            expect_timeout = false;
            continue;
        };
        if text == "--" {
            break;
        }
        // An option token (starting with `-`) after a flag expecting a value is a missing value,
        // never a value that consumes `--json` or hides an unexpected flag.
        if expect_value {
            let was_timeout = expect_timeout;
            expect_value = false;
            expect_timeout = false;
            if !text.starts_with('-') {
                if was_timeout
                    && let Ok(ms) = text.parse::<u64>()
                    && ms > 0
                {
                    timeout_ms = Some(ms);
                }
                continue;
            }
        }
        if text == "--json" {
            saw_json = true;
            continue;
        }
        if let Some(raw_ms) = text.strip_prefix("--timeout-ms=") {
            if let Ok(ms) = raw_ms.parse::<u64>()
                && ms > 0
            {
                timeout_ms = Some(ms);
            }
            continue;
        }
        if subcommand.is_none() {
            if matches!(
                text,
                "-S" | "--host"
                    | "--peer"
                    | "--demo-scenario"
                    | "--debug-state-out"
                    | "--theme"
                    | "--theme-file"
                    | "--tick-ms"
                    | "--markers-file"
                    | "--open-report"
            ) {
                expect_value = true;
                continue;
            }
            if text.starts_with('-') {
                continue;
            }
            subcommand = match text {
                "capabilities" => Some("capabilities"),
                "query" => Some("query"),
                "events" => Some("events"),
                _ => return None,
            };
        } else if text == "--timeout-ms" {
            expect_value = true;
            expect_timeout = true;
        } else if matches!(
            text,
            "--host"
                | "--demo-scenario"
                | "--session"
                | "--from"
                | "--to"
                | "--window"
                | "--cursor"
                | "--max-events"
                | "--max-buffer"
        ) {
            expect_value = true;
        }
    }
    subcommand.map(|command| AutomationInvocation {
        command,
        json: command == "events" || saw_json,
        timeout_ms: (command == "events").then_some(timeout_ms).flatten(),
    })
}

/// Returns a safe known option name from Clap's error context without ever echoing untrusted
/// user values or credential-bearing argument text.
fn safe_clap_option_name(err: &clap::Error) -> Option<String> {
    let raw = err.get(clap::error::ContextKind::InvalidArg)?.to_string();
    let trimmed = raw.trim();
    let is_known_flag = trimmed.starts_with("--")
        && !trimmed.contains([':', '@', '=', '/', '\\', '?', '#'])
        && !trimmed.chars().any(char::is_control);
    is_known_flag.then(|| trimmed.to_owned())
}

/// Emits a sanitized Clap syntax error (with `baro.error.v1` JSON on stdout when `json` is true)
/// without ever echoing raw `--host` values or untrusted argument payloads.
pub(super) fn emit_parse_error(
    inv: AutomationInvocation,
    err: &clap::Error,
) -> Box<dyn std::error::Error> {
    use clap::error::ErrorKind;
    let command = inv.command;
    let message = match err.kind() {
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => match safe_clap_option_name(err) {
            Some(opt) => format!("Invalid value for {opt}."),
            None => format!("Invalid option value. Run `baro {command} --help`."),
        },
        ErrorKind::MissingRequiredArgument | ErrorKind::TooFewValues => {
            match safe_clap_option_name(err) {
                Some(opt) => format!("Missing value for {opt}."),
                None => format!("Missing required value. Run `baro {command} --help`."),
            }
        }
        ErrorKind::UnknownArgument => {
            format!("Unknown option or misplaced argument. Run `baro {command} --help`.")
        }
        ErrorKind::ArgumentConflict => {
            format!("Conflicting options. Run `baro {command} --help`.")
        }
        _ => format!("Invalid arguments. Run `baro {command} --help`."),
    };
    let auto_err = AutomationError::new(ErrorCode::InvalidArguments, message);
    let deadline = inv
        .timeout_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    fail_stdout_bounded(command, inv.json, &auto_err, deadline)
}

fn resolve_target(source: &SourceArgs) -> Result<TelemetryTarget, AutomationError> {
    if source.demo && source.host.is_some() {
        return Err(AutomationError::new(
            ErrorCode::InvalidArguments,
            "--demo reads simulated telemetry; drop --host or --demo",
        ));
    }
    if let Some(scenario) = source.demo_scenario {
        if !source.demo {
            return Err(AutomationError::new(
                ErrorCode::InvalidArguments,
                "--demo-scenario requires --demo",
            ));
        }
        return Ok(TelemetryTarget::Demo(scenario.into()));
    }
    if source.demo {
        return Ok(TelemetryTarget::Demo(CliScenario::default().into()));
    }
    let registry = match source.host {
        Some(_) => crate::load_host_registry_sanitized(&default_hosts_registry_path())
            .map_err(|msg| AutomationError::new(ErrorCode::Io, msg))?,
        None => HostRegistry::default(),
    };
    TelemetryTarget::resolve(source.host.as_deref(), &registry, default_local_endpoint()?)
}

fn parse_session(source: &SourceArgs) -> Result<Option<SessionFilter>, AutomationError> {
    source
        .session
        .as_deref()
        .map(SessionFilter::parse)
        .transpose()
}

pub(super) fn run_capabilities(args: &CapabilitiesArgs) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let doc = capabilities();
    if args.json {
        serde_json::to_writer(&mut out, &doc)?;
        writeln!(out)?;
    } else {
        write_capabilities_text(&mut out, &doc)?;
    }
    Ok(())
}

fn write_capabilities_text(out: &mut impl Write, doc: &Capabilities) -> io::Result<()> {
    writeln!(out, "Baro automation contract {}", doc.baro_version)?;
    writeln!(out, "Schemas")?;
    for schema in &doc.schemas {
        writeln!(out, "  {}  {}", schema.name, schema.produced_by)?;
    }
    for (title, rules) in [
        ("Host scope", &doc.host_scope),
        ("Permissions", &doc.permissions),
        ("Session filters", &doc.session_filters),
        ("Attribution", &doc.attribution),
        ("Event kinds", &doc.event_kinds),
    ] {
        writeln!(out, "{title}")?;
        for rule in rules {
            writeln!(out, "  {}  {}", rule.name, rule.rule)?;
        }
    }
    writeln!(out, "Exit codes")?;
    for code in &doc.exit_codes {
        writeln!(out, "  {}  {}", code.exit_code, code.meaning)?;
    }
    writeln!(
        out,
        "Use --json for units, freshness, error codes and limits."
    )
}

pub(super) fn run_query(args: &QueryArgs) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let prepared = (|| {
        let time = TimeSelection::from_args(args.from, args.to, args.window)?;
        let session = parse_session(&args.source)?;
        let target = resolve_target(&args.source)?;
        let caller = caller_context(target.is_local());
        execute_query(&target, &QueryRequest { time, session }, &caller)
    })();
    let report = prepared.map_err(|err| fail(&mut out, "query", args.json, &err))?;
    if args.json {
        serde_json::to_writer(&mut out, &report)?;
        writeln!(out)?;
    } else {
        write_query_text(&mut out, &report)?;
    }
    out.flush()?;
    match report.status {
        QueryStatus::Ok => Ok(()),
        QueryStatus::Empty => Err(exit_error(
            report.exit_code(),
            "No samples in the requested range. Nothing outside it was returned.",
        )),
        QueryStatus::Unresolved | QueryStatus::Ambiguous => Err(exit_error(
            report.exit_code(),
            report.session.as_ref().map_or_else(
                || String::from("Session filter could not be resolved; nothing was widened."),
                |s| {
                    format!(
                        "Session {} could not be resolved ({}); nothing was widened.",
                        s.requested,
                        s.reason.map_or("unresolved", |r| r.as_str())
                    )
                },
            ),
        )),
    }
}

fn write_session_text(out: &mut impl Write, session: &SessionResolution) -> io::Result<()> {
    if !session.is_resolved() {
        writeln!(
            out,
            "Session {} unresolved: {}",
            session.requested, session.explanation
        )?;
        if !session.candidates.is_empty() {
            writeln!(out, "Candidates {}", session.candidates.join(", "))?;
        }
        return Ok(());
    }
    let tag = session.session_tag.as_deref().unwrap_or("-");
    let kind = session.kind.map_or("Unknown", |k| k.label());
    let source = session.source.map_or("-", |s| s.label());
    let confidence = session.confidence.map_or("unknown", |c| c.label());
    write!(
        out,
        "Session {tag} · {kind} · {source} · {confidence} confidence"
    )?;
    if let Some(life) = &session.lifetime {
        write!(
            out,
            " · seen {} to {} ms in {} samples",
            life.first_seen_ms, life.last_seen_ms, life.sample_count
        )?;
    }
    writeln!(out)
}

fn write_query_text(out: &mut impl Write, report: &QueryReport) -> io::Result<()> {
    let range = &report.range;
    if matches!(report.source, baro_core::automation::SourceKind::Demo) {
        writeln!(out, "Sample data")?;
    }
    write!(out, "Host {}  {} samples", report.host, range.sample_count)?;
    if let (Some(first), Some(last)) = (range.first_ms, range.last_ms) {
        write!(out, "  {first} to {last} ms")?;
    }
    writeln!(
        out,
        "  (retained {} to {} ms)",
        range.retained_first_ms, range.retained_last_ms
    )?;
    match &report.session {
        Some(session) => write_session_text(out, session)?,
        None => writeln!(out, "Scope all workloads, standalone included")?,
    }
    if let Some(reason) = report.empty_reason {
        let text = match reason {
            baro_core::automation::EmptyReason::RangePrecedesRetention => {
                "Requested range precedes retained history"
            }
            baro_core::automation::EmptyReason::RangeFollowsLatest => {
                "Requested range follows the newest sample"
            }
            baro_core::automation::EmptyReason::NoSamplesInRange => "No samples in requested range",
        };
        writeln!(out, "{text}")?;
    }
    if range.partial_samples > 0 {
        writeln!(
            out,
            "Partial process data in {} samples; workload totals are lower bounds",
            range.partial_samples
        )?;
    }
    if report.workloads.is_empty() {
        return Ok(());
    }
    writeln!(out, "Workloads")?;
    for wl in &report.workloads {
        writeln!(
            out,
            "  {}  {}  peak {:.0}%  mean {:.1}%  RSS {}  seen {} samples",
            wl.display_name,
            wl.attribution.summary(),
            wl.peak_cpu_pct,
            wl.mean_cpu_pct,
            Bytes(wl.peak_rss_bytes).format_compact(),
            wl.samples_present
        )?;
    }
    Ok(())
}

fn event_options(args: &EventsArgs) -> Result<EventOptions, AutomationError> {
    let invalid = |msg: &str| AutomationError::new(ErrorCode::InvalidArguments, msg);
    let max_buffer = NonZeroUsize::new(args.max_buffer)
        .filter(|n| n.get() <= MAX_EVENT_BUFFER)
        .ok_or_else(|| invalid("--max-buffer must be between 1 and 65536"))?;
    if args.max_events == Some(0) {
        return Err(invalid("--max-events must be at least 1"));
    }
    if args.timeout_ms == Some(0) {
        return Err(invalid("--timeout-ms must be at least 1"));
    }
    Ok(EventOptions {
        session: parse_session(&args.source)?,
        cursor: args.cursor.as_deref().map(EventCursor::parse).transpose()?,
        max_events: args.max_events,
        max_buffer,
        timeout: args.timeout_ms.map(Duration::from_millis),
        ..EventOptions::default()
    })
}

enum EventStdout {
    Raw(std::fs::File),
    Buffered(io::Stdout),
}

impl Write for EventStdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Raw(file) => file.write(buf),
            Self::Buffered(stdout) => stdout.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Raw(file) => file.flush(),
            Self::Buffered(stdout) => stdout.flush(),
        }
    }
}

/// Returns an unbuffered stdout handle so `<= PIPE_BUF` NDJSON chunks hit the OS pipe directly
/// without `std::io::Stdout`'s `LineWriter` coalescing chunks across line boundaries.
fn event_stdout() -> EventStdout {
    let mut stdout = io::stdout();
    let _ = stdout.flush();
    #[cfg(unix)]
    {
        std::os::fd::AsFd::as_fd(&stdout)
            .try_clone_to_owned()
            .map_or_else(
                |_| EventStdout::Buffered(io::stdout()),
                |fd| EventStdout::Raw(std::fs::File::from(fd)),
            )
    }
    #[cfg(windows)]
    {
        std::os::windows::io::AsHandle::as_handle(&stdout)
            .try_clone_to_owned()
            .map_or_else(
                |_| EventStdout::Buffered(io::stdout()),
                |handle| EventStdout::Raw(std::fs::File::from(handle)),
            )
    }
    #[cfg(not(any(unix, windows)))]
    {
        EventStdout::Buffered(stdout)
    }
}

pub(super) fn run_events_cmd(args: &EventsArgs) -> Result<(), Box<dyn std::error::Error>> {
    // Capture one absolute deadline at command entry so early validation, policy-refusal, or
    // invalid-host error writes to a full stdout pipe still honor `--timeout-ms`.
    let deadline = args
        .timeout_ms
        .filter(|ms| *ms > 0)
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let outcome = (|| {
        let opts = event_options(args)?;
        let target = resolve_target(&args.source)?;
        let caller = caller_context(target.is_local());
        run_events_with_deadline(&target, &opts, &caller, event_stdout(), deadline)
    })();
    match outcome {
        Ok(outcome) if outcome.stop == StopReason::SessionUnresolved => Err(exit_error(
            baro_core::automation::EXIT_NO_MATCH,
            if outcome.delivered > 0 {
                "Session filter could not be resolved; see the hello line. Nothing was widened."
            } else {
                "Session filter could not be resolved; nothing was widened."
            },
        )),
        Ok(_) => Ok(()),
        Err(err) => {
            // Do not attempt a second stdout write when stdout itself timed out or broke
            // mid-record (which could block again or corrupt an already-truncated line).
            let stdout_failed = err.code == ErrorCode::Io
                && (err.message.contains("timed out")
                    || err.message.contains("mid-record")
                    || err.message.contains("flush failed"));
            if stdout_failed {
                return Err(exit_error(err.exit_code(), err.message));
            }
            Err(fail_stdout_bounded("events", true, &err, deadline))
        }
    }
}
