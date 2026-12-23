//! Bounded CLI subcommand handlers for `baro report` (`export`, `inspect`, `marker`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use baro_collectors::NativeCollector;
use baro_core::collector::Collector as _;
use baro_core::hosts::Endpoint;
use baro_core::markers::{
    MAX_MARKER_INPUT_BYTES, MarkerKind, MarkerProducer, MarkerScope, MarkerText, TaskId,
    TaskMarker, TaskMarkerStore,
};
use baro_core::report::{
    HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions, load_incident_report_file,
    save_incident_report_file,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Lens, SystemSnapshot};
use barod::client::{
    default_hosts_registry_path, fetch_backfill_snapshots, load_host_registry,
    resolve_target_endpoints,
};
use barod::server::{default_socket_path, default_tcp_addr};

/// Maximum frames generated in deterministic `--demo` report exports.
pub const MAX_DEMO_REPORT_FRAMES: usize = 900;

/// Options for `baro report export`.
#[derive(Debug, Clone)]
pub struct ReportExportArgs {
    pub demo: bool,
    pub demo_scenario: SimScenario,
    pub demo_frames: usize,
    pub host: Option<String>,
    pub socket: Option<PathBuf>,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub at_ms: Option<u64>,
    pub baseline_ms: Option<u64>,
    pub lens: Lens,
    pub alias: Option<String>,
    pub markers: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub json: bool,
}

/// Options for `baro report marker`.
#[derive(Debug, Clone)]
pub struct ReportMarkerArgs {
    pub producer: String,
    pub scope: String,
    pub task_id: String,
    pub kind: MarkerKind,
    pub timestamp_ms: u64,
    pub end_timestamp_ms: Option<u64>,
    pub summary: Option<String>,
    pub approve_export: bool,
    pub append: Option<PathBuf>,
}

/// Executes `baro report export`, emitting strictly redacted JSON or human text locally (never uploading).
///
/// # Errors
/// Returns an error if options, host resolution, daemon fetch, marker file read, or file output fail.
pub fn run_report_export(
    args: &ReportExportArgs,
    out: &mut impl io::Write,
) -> Result<IncidentReport, Box<dyn std::error::Error>> {
    let host_alias = match &args.alias {
        Some(raw) => HostAlias::new(raw)?,
        None => HostAlias::default_alias(),
    };

    let marker_store = match &args.markers {
        Some(path) => {
            let mut store = TaskMarkerStore::new();
            let _ = store.load_ndjson_file(path)?;
            Some(store)
        }
        None => None,
    };

    let collected = collect_report_snapshots(args)?;

    let report = IncidentReport::from_snapshots(
        &collected.snapshots,
        marker_store.as_ref(),
        ReportBuildOptions {
            host_alias,
            requested_lens: args.lens,
            from_ms: args.from_ms,
            to_ms: args.to_ms,
            target_ms: args.at_ms,
            baseline_ms: args.baseline_ms,
            source_kind: collected.source_kind,
            history_capacity_frames: collected.capacity_hint,
            replay_hint: Some(collected.replay_hint),
        },
    )?;

    if let Some(output_path) = &args.output {
        let bytes = save_incident_report_file(output_path, &report)?;
        if args.json {
            let payload = report.to_json_pretty()?;
            writeln!(out, "{payload}")?;
        } else {
            writeln!(
                out,
                "Exported redacted incident report ({bytes} bytes) -> {}",
                output_path.display()
            )?;
            write!(out, "{}", report.render_text_summary())?;
        }
        return Ok(report);
    }

    if args.json {
        let payload = report.to_json_pretty()?;
        writeln!(out, "{payload}")?;
    } else {
        write!(out, "{}", report.render_text_summary())?;
    }
    Ok(report)
}

/// Executes `baro report inspect <path>`, validating and printing an offline redacted report.
///
/// # Errors
/// Returns an error if the file cannot be read, exceeds size bounds, or fails schema validation.
pub fn run_report_inspect(
    path: &Path,
    json: bool,
    out: &mut impl io::Write,
) -> Result<IncidentReport, Box<dyn std::error::Error>> {
    let report = load_incident_report_file(path)?;
    if json {
        let payload = report.to_json_pretty()?;
        writeln!(out, "{payload}")?;
    } else {
        write!(out, "{}", report.render_text_summary())?;
    }
    Ok(report)
}

/// Validates and emits one optional scoped task marker JSON line (to stdout or safely appended to a local file).
///
/// # Errors
/// Returns an error if validation fails, the destination is a symlink, or appending would exceed [`MAX_MARKER_INPUT_BYTES`].
pub fn run_report_marker(
    args: &ReportMarkerArgs,
    out: &mut impl io::Write,
) -> Result<TaskMarker, Box<dyn std::error::Error>> {
    let mut marker = TaskMarker::new(
        MarkerProducer::new(&args.producer)?,
        MarkerScope::new(&args.scope)?,
        TaskId::new(&args.task_id)?,
        args.kind,
        args.timestamp_ms,
    );
    if let Some(end_ms) = args.end_timestamp_ms {
        marker = marker.with_end_timestamp_ms(end_ms)?;
    }
    if let Some(raw_summary) = &args.summary {
        marker = marker.with_summary(MarkerText::new(raw_summary)?, args.approve_export);
    }

    let line = serde_json::to_string(&marker)?;
    if let Some(dest) = &args.append {
        append_bounded_marker_line(dest, &line)?;
    }
    writeln!(out, "{line}")?;
    Ok(marker)
}

fn append_bounded_marker_line(path: &Path, line: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut existing_len = 0_u64;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to append task marker through a symlink".into());
        }
        if meta.is_dir() {
            return Err("marker destination path points to a directory".into());
        }
        existing_len = meta.len();
    }
    let added = u64::try_from(line.len().saturating_add(1)).unwrap_or(u64::MAX);
    if existing_len.saturating_add(added) > MAX_MARKER_INPUT_BYTES as u64 {
        return Err(format!(
            "marker file exceeds maximum bounded size ({MAX_MARKER_INPUT_BYTES} bytes)"
        )
        .into());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    let _ = opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

struct CollectedReportInput {
    snapshots: Vec<SystemSnapshot>,
    source_kind: ReplaySourceKind,
    capacity_hint: usize,
    replay_hint: String,
}

fn collect_report_snapshots(
    args: &ReportExportArgs,
) -> Result<CollectedReportInput, Box<dyn std::error::Error>> {
    if args.demo {
        let frames = args.demo_frames.clamp(1, MAX_DEMO_REPORT_FRAMES);
        let mut sim = SimCollector::with_scenario(7, args.demo_scenario);
        let history = sim.preseed_history(frames);
        let scenario_flag = match args.demo_scenario {
            SimScenario::MlDataloader => "ml",
            SimScenario::AgentsMemory => "agents",
            SimScenario::GamingStutter => "gaming",
        };
        let hint = format!(
            "baro report export --demo --demo-scenario {scenario_flag} --frames {frames} --json"
        );
        return Ok(CollectedReportInput {
            snapshots: history,
            source_kind: ReplaySourceKind::DemoSimulation,
            capacity_hint: frames,
            replay_hint: hint,
        });
    }

    if let Some(target) = &args.host {
        let registry = load_host_registry(&default_hosts_registry_path())?;
        let (_, endpoints) = resolve_target_endpoints(target, &registry)?;
        let history = fetch_backfill_snapshots(&endpoints, None)?;
        let cap = history.len().max(900);
        return Ok(CollectedReportInput {
            snapshots: history,
            source_kind: ReplaySourceKind::LiveDaemon,
            capacity_hint: cap,
            replay_hint: String::from("baro report inspect <report-file.json>"),
        });
    }

    let local_endpoint = if let Some(sock) = &args.socket {
        Endpoint::Unix(sock.clone())
    } else if cfg!(unix) {
        Endpoint::Unix(default_socket_path())
    } else {
        Endpoint::parse(&format!("tcp://{}", default_tcp_addr()))?
    };

    if let Ok(history) = fetch_backfill_snapshots(&[local_endpoint], None)
        && !history.is_empty()
    {
        let cap = history.len().max(900);
        return Ok(CollectedReportInput {
            snapshots: history,
            source_kind: ReplaySourceKind::LiveDaemon,
            capacity_hint: cap,
            replay_hint: String::from("baro report inspect <report-file.json>"),
        });
    }

    if args.socket.is_some() {
        return Err("could not read retained history from requested local barod socket".into());
    }

    // Fallback when no local barod is running: capture two short live samples cleanly.
    let mut native = NativeCollector::new();
    let first = native.collect()?;
    std::thread::sleep(Duration::from_millis(80));
    let second = native.collect()?;
    Ok(CollectedReportInput {
        snapshots: vec![first, second],
        source_kind: ReplaySourceKind::LocalCollector,
        capacity_hint: 2,
        replay_hint: String::from("baro report inspect <report-file.json>"),
    })
}
