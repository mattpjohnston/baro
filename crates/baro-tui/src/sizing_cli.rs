//! Scriptable CLI implementation for `baro sizing` (48h/7d/30d rollups and Cede correlation).

use std::io::{self, Write};
use std::path::PathBuf;

use baro_core::diagnostics::now_unix_ms;
use baro_core::sim::SimScenario;
use baro_core::sizing::{
    SizingReport, SizingWindow, demo_sizing_report, format_sizing_report_text,
};
use clap::{CommandFactory, Parser, ValueEnum, error::ErrorKind};

/// Preset rollup windows accepted by `baro sizing --window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum SizingWindowArg {
    #[value(name = "48h")]
    Hours48,
    #[default]
    #[value(name = "7d")]
    Days7,
    #[value(name = "30d")]
    Days30,
}

impl From<SizingWindowArg> for SizingWindow {
    fn from(value: SizingWindowArg) -> Self {
        match value {
            SizingWindowArg::Hours48 => Self::Hours48,
            SizingWindowArg::Days7 => Self::Days7,
            SizingWindowArg::Days30 => Self::Days30,
        }
    }
}

/// Deterministic simulation scenarios accepted by `baro sizing --demo-scenario`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum SizingDemoScenario {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl From<SizingDemoScenario> for SimScenario {
    fn from(value: SizingDemoScenario) -> Self {
        match value {
            SizingDemoScenario::Ml => Self::MlDataloader,
            SizingDemoScenario::Agents => Self::AgentsMemory,
            SizingDemoScenario::Gaming => Self::GamingStutter,
        }
    }
}

/// CLI arguments for `baro sizing`.
#[derive(Debug, Parser)]
#[command(
    name = "baro sizing",
    about = "Summarize 48h/7d/30d hardware headroom and correlate Cede runs or cgroups",
    after_help = "Exit codes:\n  0  Report generated (including insufficient data when no rollups exist yet)\n  1  Database read or schema error\n  2  Invalid arguments"
)]
pub struct SizingArgs {
    /// Rolling window preset (`48h`, `7d`, or `30d`).
    #[arg(long, value_enum, default_value_t = SizingWindowArg::Days7, conflicts_with_all = ["from", "to"])]
    pub window: SizingWindowArg,
    /// Exact correlation window start in Unix milliseconds.
    #[arg(long, value_name = "MS", requires = "to")]
    pub from: Option<u64>,
    /// Exact correlation window end in Unix milliseconds.
    #[arg(long, value_name = "MS", requires = "from")]
    pub to: Option<u64>,
    /// Optional cgroup v2 path filter (exact path, substring, or `*` glob).
    #[arg(long, value_name = "PATTERN")]
    pub cgroup: Option<String>,
    /// Path to the local SQLite WAL rollup database.
    #[arg(long, value_name = "PATH", conflicts_with = "demo")]
    pub db: Option<PathBuf>,
    /// Emit deterministic simulated sizing data without reading a database.
    #[arg(long)]
    pub demo: bool,
    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, requires = "demo")]
    pub demo_scenario: Option<SizingDemoScenario>,
    /// Print structured `baro.sizing.v1` JSON to stdout.
    #[arg(long)]
    pub json: bool,
}

/// Resolves `--window` or `--from`/`--to`, returning an error message when bounds are invalid.
///
/// # Errors
/// Returns an error string when `--from >= --to`.
pub fn resolve_sizing_window(args: &SizingArgs) -> Result<SizingWindow, &'static str> {
    if let (Some(from_ms), Some(to_ms)) = (args.from, args.to) {
        if from_ms >= to_ms {
            return Err("--from must be earlier than --to");
        }
        return Ok(SizingWindow::Custom { from_ms, to_ms });
    }
    Ok(args.window.into())
}

/// Evaluates the sizing report requested by `args` against demo data or the local SQLite store.
///
/// # Errors
/// Returns an error when bounds are invalid or reading the SQLite rollup DB fails.
pub fn load_sizing_report(args: &SizingArgs) -> Result<SizingReport, Box<dyn std::error::Error>> {
    let window = resolve_sizing_window(args)?;
    if args.demo {
        let scenario: SimScenario = args.demo_scenario.unwrap_or_default().into();
        return Ok(demo_sizing_report(scenario, window, args.cgroup.as_deref()));
    }
    let db_path = args
        .db
        .clone()
        .unwrap_or_else(barod::rollup_store::default_rollup_db_path);
    Ok(barod::rollup_store::query_sizing_report(
        &db_path,
        window,
        args.cgroup.as_deref(),
        now_unix_ms(),
    )?)
}

/// Executes `baro sizing` and writes either plain text or `baro.sizing.v1` JSON to stdout.
///
/// # Errors
/// Exits with code 2 on invalid bounds; returns runtime DB/I/O errors otherwise.
pub fn run(args: &SizingArgs) -> Result<(), Box<dyn std::error::Error>> {
    if let Err(msg) = resolve_sizing_window(args) {
        SizingArgs::command()
            .error(ErrorKind::ValueValidation, msg)
            .exit();
    }
    let report = load_sizing_report(args)?;
    let mut out = io::stdout().lock();
    if args.json {
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
    } else {
        out.write_all(format_sizing_report_text(&report).as_bytes())?;
    }
    Ok(())
}
