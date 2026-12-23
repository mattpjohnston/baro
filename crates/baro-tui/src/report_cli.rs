//! Bounded CLI subcommand handlers for `baro report` (`export`, `inspect`, `marker`).

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use baro_collectors::NativeCollector;
use baro_core::collector::Collector as _;
use baro_core::hosts::Endpoint;
use baro_core::markers::{
    MAX_MARKER_INPUT_BYTES, MAX_MARKER_INPUT_LINES, MarkerKind, MarkerProducer, MarkerScope,
    MarkerText, TaskId, TaskMarker, TaskMarkerStore,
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
/// Returns a sanitized error if options, host resolution, daemon fetch, marker file read, or file output fail.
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
            replay_hint: None,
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
                "Exported redacted incident report ({bytes} bytes) locally (no upload)"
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
/// Returns an error if the file cannot be read, exceeds size bounds, or fails strict schema validation.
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
/// Returns an error if validation fails, the destination is unsafe, or appending would exceed bounds.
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
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to append task marker through a symlink".into());
        }
        if !meta.file_type().is_file() {
            return Err("marker destination must be a regular file".into());
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    let mut opts = OpenOptions::new();
    let _ = opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|_| "unable to open task marker destination")?;

    // Verify opened handle is a regular file and serialize concurrent appends via an OS file lock.
    let open_meta = file
        .metadata()
        .map_err(|_| "unable to verify task marker destination")?;
    if !open_meta.file_type().is_file() {
        return Err("marker destination handle is not a regular file".into());
    }
    file.lock()
        .map_err(|_| "unable to lock task marker file for append")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = file
            .metadata()
            .map_or(0o600, |m| m.permissions().mode() & 0o777);
        if mode & 0o077 != 0 {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
    }

    let mut existing = Vec::new();
    let _ = file.seek(SeekFrom::Start(0))?;
    io::Read::by_ref(&mut file)
        .take((MAX_MARKER_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut existing)?;
    if existing.len() > MAX_MARKER_INPUT_BYTES {
        return Err(format!(
            "marker file exceeds maximum bounded size ({MAX_MARKER_INPUT_BYTES} bytes)"
        )
        .into());
    }

    let existing_non_empty_lines = existing
        .split(|&b| b == b'\n')
        .filter(|raw| raw.iter().any(|b| !b.is_ascii_whitespace()))
        .count();
    if existing_non_empty_lines >= MAX_MARKER_INPUT_LINES {
        return Err(format!(
            "marker file exceeds maximum bounded line count ({MAX_MARKER_INPUT_LINES} lines)"
        )
        .into());
    }

    let needs_leading_newline = !existing.is_empty() && existing.last() != Some(&b'\n');
    let mut payload = Vec::with_capacity(
        line.len()
            .saturating_add(1 + usize::from(needs_leading_newline)),
    );
    if needs_leading_newline {
        payload.push(b'\n');
    }
    payload.extend_from_slice(line.as_bytes());
    payload.push(b'\n');

    if existing.len().saturating_add(payload.len()) > MAX_MARKER_INPUT_BYTES {
        return Err(format!(
            "marker file would exceed maximum bounded size ({MAX_MARKER_INPUT_BYTES} bytes)"
        )
        .into());
    }

    let _ = file.seek(SeekFrom::End(0))?;
    file.write_all(&payload)?;
    file.sync_data()?;
    Ok(())
}

struct CollectedReportInput {
    snapshots: Vec<SystemSnapshot>,
    source_kind: ReplaySourceKind,
    capacity_hint: usize,
}

fn collect_report_snapshots(
    args: &ReportExportArgs,
) -> Result<CollectedReportInput, Box<dyn std::error::Error>> {
    if args.demo {
        let frames = args.demo_frames.clamp(1, MAX_DEMO_REPORT_FRAMES);
        let mut sim = SimCollector::with_scenario(7, args.demo_scenario);
        let history = sim.preseed_history(frames);
        return Ok(CollectedReportInput {
            snapshots: history,
            source_kind: ReplaySourceKind::DemoSimulation,
            capacity_hint: frames,
        });
    }

    if let Some(target) = &args.host {
        let registry = load_host_registry(&default_hosts_registry_path())
            .map_err(|_| "unable to load host registry")?;
        let (_, endpoints) = resolve_target_endpoints(target, &registry)
            .map_err(|_| "unable to resolve requested host target; verify --host or use --demo")?;
        let history = fetch_backfill_snapshots(&endpoints, None)
            .map_err(|_| "unable to fetch retained history from requested host target")?;
        let count = history.len();
        return Ok(CollectedReportInput {
            snapshots: history,
            source_kind: ReplaySourceKind::LiveDaemon,
            capacity_hint: count,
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
        let count = history.len();
        return Ok(CollectedReportInput {
            snapshots: history,
            source_kind: ReplaySourceKind::LiveDaemon,
            capacity_hint: count,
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
    })
}
