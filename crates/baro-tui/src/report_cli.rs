//! Bounded CLI subcommand handlers for `baro report` (`export`, `inspect`, `marker`).

use std::fs;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use baro_collectors::NativeCollector;
use baro_core::collector::Collector as _;
use baro_core::hosts::Endpoint;
use baro_core::markers::{
    MAX_MARKER_INPUT_BYTES, MAX_MARKER_INPUT_LINES, MarkerKind, MarkerProducer, MarkerScope,
    MarkerText, TaskId, TaskMarker, TaskMarkerStore, open_regular_file_for_append,
};
use baro_core::report::{
    HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions, load_incident_report_file,
    save_incident_report_file,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Lens, SystemSnapshot};
use barod::client::{
    default_hosts_registry_path, fetch_backfill_batch, load_host_registry, resolve_target_endpoints,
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
    pub custom_thresholds_active: bool,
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

    if let (Some(markers_path), Some(output_path)) = (&args.markers, &args.output)
        && paths_refer_to_same_file(markers_path, output_path)
    {
        return Err(
            "refusing to overwrite --markers input file with --output incident report".into(),
        );
    }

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
            source_history_capacity_frames: collected.source_capacity_hint,
            advertised_cadence_ms: collected.cadence_hint,
            replay_hint: None,
            custom_thresholds_active: args.custom_thresholds_active,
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
    let mut file = open_regular_file_for_append(path)
        .map_err(|_| "unable to open task marker destination safely")?;
    file.lock()
        .map_err(|_| "unable to lock task marker file for append")?;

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

    // Enforce 0600 permissions ONLY after all size and line bounds pass so rejected appends
    // never alter an existing file's permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = file
            .metadata()
            .map_err(|_| "unable to inspect task marker file permissions")?;
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(
                    |_| "refusing to append task marker: unable to enforce exact 0600 permissions",
                )?;
            let verified = file
                .metadata()
                .map_err(|_| "unable to verify hardened task marker permissions")?;
            if (verified.permissions().mode() & 0o777) != 0o600 {
                return Err(
                    "refusing to append task marker unless file permissions are exactly 0600"
                        .into(),
                );
            }
        }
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
    source_capacity_hint: Option<usize>,
    cadence_hint: Option<u64>,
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
            source_capacity_hint: None,
            cadence_hint: Some(1_000),
        });
    }

    if let Some(target) = &args.host {
        let registry = load_host_registry(&default_hosts_registry_path())
            .map_err(|_| "unable to load host registry")?;
        let (_, endpoints) = resolve_target_endpoints(target, &registry)
            .map_err(|_| "unable to resolve requested host target; verify --host or use --demo")?;
        let batch = fetch_backfill_batch(&endpoints, None)
            .map_err(|_| "unable to fetch retained history from requested host target")?;
        return Ok(CollectedReportInput {
            snapshots: batch.frames,
            source_kind: ReplaySourceKind::LiveDaemon,
            capacity_hint: batch.history_capacity,
            source_capacity_hint: Some(batch.history_capacity),
            cadence_hint: Some(batch.tick_ms),
        });
    }

    let local_endpoint = if let Some(sock) = &args.socket {
        Endpoint::Unix(sock.clone())
    } else if cfg!(unix) {
        Endpoint::Unix(default_socket_path())
    } else {
        Endpoint::parse(&format!("tcp://{}", default_tcp_addr()))?
    };

    if let Ok(batch) = fetch_backfill_batch(&[local_endpoint], None)
        && !batch.frames.is_empty()
    {
        return Ok(CollectedReportInput {
            snapshots: batch.frames,
            source_kind: ReplaySourceKind::LiveDaemon,
            capacity_hint: batch.history_capacity,
            source_capacity_hint: Some(batch.history_capacity),
            cadence_hint: Some(batch.tick_ms),
        });
    }

    if args.socket.is_some() {
        return Err("could not read retained history from requested local barod socket".into());
    }

    // Fallback when no local barod is running: discard the priming counter sample,
    // then collect two genuine post-priming delta samples so baseline is never a manufactured 0%.
    let mut native = NativeCollector::new();
    let _ = native.collect()?;
    std::thread::sleep(Duration::from_millis(120));
    let first = native.collect()?;
    std::thread::sleep(Duration::from_millis(120));
    let second = native.collect()?;
    Ok(CollectedReportInput {
        snapshots: vec![first, second],
        source_kind: ReplaySourceKind::LocalCollector,
        capacity_hint: 2,
        source_capacity_hint: None,
        cadence_hint: None,
    })
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b))
        && ca == cb
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b))
            && ma.dev() == mb.dev()
            && ma.ino() == mb.ino()
        {
            return true;
        }
    }
    if let (Some(fa), Some(fb)) = (a.file_name(), b.file_name())
        && fa == fb
    {
        let pa = a
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let pb = b
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let (Ok(cpa), Ok(cpb)) = (fs::canonicalize(pa), fs::canonicalize(pb))
            && cpa == cpb
        {
            return true;
        }
    }
    false
}
