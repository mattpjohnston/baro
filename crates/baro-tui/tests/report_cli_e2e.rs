#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::process::Output;

use baro_core::markers::{MAX_MARKERS_PER_PRODUCER_WINDOW, MarkerKind};
use baro_core::report::{
    CoverageStatus, IncidentReport, MAX_REPORT_JSON_BYTES, REPORT_SCHEMA_ID, REPORT_SCHEMA_VERSION,
    RedactedFieldCategory, ReplaySourceKind, SamplingGap,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::HealthState;
use barod::server::{DaemonConfig, DaemonServer};

fn run_baro(args: &[&str], hosts_path: Option<&Path>) -> std::io::Result<Output> {
    // REASON(2026-12-23): Integration E2E test executes the built `baro` CLI binary directly.
    #[allow(clippy::disallowed_types)]
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_baro"));
    if let Some(path) = hosts_path {
        let _ = cmd.env("BARO_HOSTS_PATH", path);
    }
    cmd.args(args).output()
}

fn seed_markers_and_flood(markers_file: &Path, mid_ts: u64) -> std::io::Result<()> {
    let start_ts = mid_ts.saturating_sub(4_000).to_string();
    let mid_str = mid_ts.to_string();
    let markers_str = markers_file.to_string_lossy().into_owned();

    let m1 = run_baro(
        &[
            "report",
            "marker",
            "--producer",
            "agent-cli",
            "--scope",
            "/home/matt/private-client/secret-job",
            "--task-id",
            "ticket-SECRET-777",
            "--kind",
            "start",
            "--timestamp-ms",
            &start_ts,
            "--summary",
            "secret password=hunter2",
            "--append",
            &markers_str,
        ],
        None,
    )?;
    if !m1.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&m1.stderr).into_owned(),
        ));
    }

    let m2 = run_baro(
        &[
            "report",
            "marker",
            "--producer",
            "agent-cli",
            "--scope",
            "eval-run",
            "--task-id",
            "ticket-SECRET-777",
            "--kind",
            "fail",
            "--timestamp-ms",
            &mid_str,
            "--summary",
            "dataloader timed out",
            "--approve-export",
            "--append",
            &markers_str,
        ],
        None,
    )?;
    if !m2.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&m2.stderr).into_owned(),
        ));
    }

    let mut file = OpenOptions::new().append(true).open(markers_file)?;
    writeln!(file, "broken-json-line")?;
    writeln!(
        file,
        "{{\"producer\":\"ci\",\"scope\":\"s\",\"task_id\":\"x\",\"kind\":\"start\",\"timestamp_ms\":{mid_ts},\"unexpected\":1}}"
    )?;
    for i in 0..45_u64 {
        let ts = mid_ts.saturating_sub(2_000) + i * 20;
        writeln!(
            file,
            "{{\"producer\":\"flood-bot\",\"scope\":\"loop\",\"task_id\":\"f-{i}\",\"kind\":\"start\",\"timestamp_ms\":{ts}}}"
        )?;
    }
    Ok(())
}

#[test]
fn cli_report_marker_export_and_offline_inspect_enforce_redaction_and_flood_bounds() {
    let dir = std::env::temp_dir().join(format!("baro-cli-report-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create e2e dir");
    let markers_file = dir.join("markers.ndjson");
    let report_file = dir.join("incident-report.json");
    let fake_hosts = dir.join("nonexistent-hosts.json");

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let demo_frames = sim.preseed_history(90);
    let mid_ts = demo_frames.get(45).expect("mid frame").timestamp_ms;
    seed_markers_and_flood(&markers_file, mid_ts).expect("seed markers and flood");

    let export_out = run_baro(
        &[
            "report",
            "export",
            "--demo",
            "--demo-scenario",
            "ml",
            "--frames",
            "90",
            "--alias",
            "ml-box-e2e",
            "--markers",
            markers_file.to_str().expect("markers utf8"),
            "--output",
            report_file.to_str().expect("report utf8"),
            "--json",
        ],
        Some(&fake_hosts),
    )
    .expect("run export");
    assert!(
        export_out.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&export_out.stderr)
    );

    let exported_stdout = String::from_utf8(export_out.stdout).expect("utf8 stdout");
    assert!(exported_stdout.len() <= MAX_REPORT_JSON_BYTES);
    let report = IncidentReport::from_json_str(&exported_stdout).expect("parse exported report");
    assert_exported_demo_report(&report, &exported_stdout);

    let report_str = report_file.to_str().expect("report utf8");
    let inspect_json = run_baro(
        &["report", "inspect", report_str, "--json"],
        Some(&fake_hosts),
    )
    .expect("run inspect json");
    assert!(inspect_json.status.success());
    assert_eq!(
        String::from_utf8(inspect_json.stdout).expect("utf8 inspect"),
        exported_stdout
    );

    let inspect_text =
        run_baro(&["report", "inspect", report_str], Some(&fake_hosts)).expect("run inspect text");
    assert!(inspect_text.status.success());
    let text_out = String::from_utf8(inspect_text.stdout).expect("utf8 text");
    assert!(text_out.contains("Baro redacted incident report (v1, baro.incident_report.v1)"));
    assert!(text_out.contains("ml-box-e2e"));
    assert!(!text_out.contains("hunter2"));
    assert!(!text_out.contains("ticket-SECRET-777"));

    let bad_range = run_baro(
        &[
            "report",
            "export",
            "--demo",
            "--from-ms",
            "2000",
            "--to-ms",
            "1000",
        ],
        None,
    )
    .expect("run bad range");
    assert!(!bad_range.status.success());

    let _ = fs::remove_dir_all(&dir);
}

fn assert_exported_demo_report(report: &IncidentReport, exported_stdout: &str) {
    assert_eq!(report.schema, REPORT_SCHEMA_ID);
    assert_eq!(report.schema_version, REPORT_SCHEMA_VERSION);
    assert_eq!(report.host_alias.as_str(), "ml-box-e2e");
    assert!(!report.redaction.automatic_upload);
    assert!(report.redaction.omits(RedactedFieldCategory::CommandLines));
    assert!(report.redaction.omits(RedactedFieldCategory::AbsolutePaths));
    assert!(report.redaction.omits(RedactedFieldCategory::PrivateIds));
    assert!(
        report
            .redaction
            .omits(RedactedFieldCategory::UnapprovedTaskText)
    );
    assert_eq!(report.task_markers.rejected_malformed_count, 2);
    assert_eq!(
        report.task_markers.dropped_flood_count,
        45 - MAX_MARKERS_PER_PRODUCER_WINDOW
    );
    assert!(report.task_markers.markers.iter().any(|m| {
        m.kind == MarkerKind::Fail && m.approved_summary.as_deref() == Some("dataloader timed out")
    }));
    for secret in [
        "private-client",
        "secret-job",
        "ticket-SECRET-777",
        "hunter2",
        "/home/",
    ] {
        assert!(
            !exported_stdout.contains(secret),
            "CLI exported JSON leaked `{secret}`"
        );
    }
}

#[test]
fn cli_report_reopens_the_selected_slowdown_and_sampling_gap_after_daemon_shutdown() {
    let baseline_ms = 1_765_320_067_000_u64;
    let target_ms = 1_765_320_081_000_u64;
    let dir = std::env::temp_dir().join(format!("baro-cli-daemon-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create daemon test dir");
    let fake_hosts = dir.join("hosts.json");
    let report_file = dir.join("daemon-report.json");

    let mut sim = SimCollector::new(7);
    let mut preseed = sim.preseed_history(92);
    // Keep both chosen readings but omit five samples between them.
    drop(preseed.drain(70..75));
    let daemon = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 60_000,
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn daemon");
    let (addr, server_handle) = daemon.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let host_uri = format!("tcp://{addr}");
    let report_str = report_file.to_str().expect("report path");
    let out = run_baro(
        &[
            "report",
            "export",
            "--host",
            &host_uri,
            "--from-ms",
            "1765320060000",
            "--to-ms",
            "1765320090000",
            "--baseline-ms",
            &baseline_ms.to_string(),
            "--at-ms",
            &target_ms.to_string(),
            "--alias",
            "tcp-peer-1",
            "--output",
            report_str,
            "--json",
        ],
        Some(&fake_hosts),
    )
    .expect("run tcp export");

    daemon.shutdown();
    let _ = server_handle.join();

    assert!(
        out.status.success(),
        "live tcp export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8");
    let inspect = run_baro(
        &["report", "inspect", report_str, "--json"],
        Some(&fake_hosts),
    )
    .expect("offline inspect after daemon shutdown");
    assert!(
        inspect.status.success(),
        "offline inspect failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let reopened = String::from_utf8(inspect.stdout).expect("utf8 offline report");
    assert_eq!(reopened, stdout);
    let report = IncidentReport::from_json_str(&reopened).expect("valid offline report");
    assert_eq!(report.host_alias.as_str(), "tcp-peer-1");
    assert_eq!(
        report.provenance.source_kind,
        ReplaySourceKind::DemoSimulation,
        "barod backed by SimCollector must disclose simulated provenance rather than live OS telemetry"
    );
    assert_eq!(
        report.provenance.history_capacity_frames,
        DaemonConfig::default().history_capacity.get(),
        "CLI daemon export must report daemon handshake capacity rather than retrieved sample count"
    );
    assert_eq!(report.baseline.selected_timestamp_ms, Some(baseline_ms));
    assert_eq!(report.baseline.selected_health, Some(HealthState::Healthy));
    let target = report
        .target_measurements
        .expect("selected incident reading");
    assert_eq!(target.timestamp_ms, target_ms);
    assert_eq!(target.health, HealthState::Stalled);
    assert_eq!(report.coverage.status, CoverageStatus::Sparse);
    assert_eq!(report.coverage.sample_count, 26);
    assert_eq!(
        report.coverage.sampling_gaps,
        [SamplingGap {
            from_ms: 1_765_320_069_000,
            to_ms: 1_765_320_075_000,
            gap_ms: 6_000,
        }]
    );
    assert!(!report.redaction.automatic_upload);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_report_rejects_misplaced_flags_sanitizes_host_errors_and_preserves_newlines() {
    let dir = std::env::temp_dir().join(format!("baro-cli-guard-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create guard test dir");
    let fake_hosts = dir.join("hosts.json");

    // Misplaced top-level `--demo` before subcommand MUST fail instead of silently exporting local host.
    let misplaced = run_baro(&["--demo", "report", "export", "--json"], Some(&fake_hosts))
        .expect("misplaced demo");
    assert!(!misplaced.status.success());

    // Unknown host diagnostic MUST NOT echo private hostname.
    let unknown_host = run_baro(
        &["report", "export", "--host", "example.internal", "--json"],
        Some(&fake_hosts),
    )
    .expect("unknown host");
    assert!(!unknown_host.status.success());
    let err_txt = String::from_utf8_lossy(&unknown_host.stderr);
    assert!(!err_txt.contains("example.internal"));

    // Appending to a marker file lacking a trailing newline preserves NDJSON line separation.
    let no_nl = dir.join("no-newline.ndjson");
    fs::write(
        &no_nl,
        "{\"producer\":\"ci\",\"scope\":\"s\",\"task_id\":\"a\",\"kind\":\"start\",\"timestamp_ms\":1000}",
    )
    .expect("write no nl");
    let append_out = run_baro(
        &[
            "report",
            "marker",
            "--producer",
            "ci",
            "--scope",
            "s",
            "--task-id",
            "b",
            "--kind",
            "finish",
            "--timestamp-ms",
            "2000",
            "--append",
            no_nl.to_str().expect("utf8"),
        ],
        None,
    )
    .expect("append marker");
    assert!(append_out.status.success());
    let mut verify_store = baro_core::markers::TaskMarkerStore::new();
    let loaded = verify_store.load_ndjson_file(&no_nl).expect("reload");
    assert_eq!(loaded.accepted, 2);
    assert_eq!(loaded.rejected_malformed, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_report_rejects_private_aliases_misplaced_demo_scenario_self_overwrite_and_error_echo() {
    let dir = std::env::temp_dir().join(format!("baro-cli-guard2-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create guard2 dir");
    let fake_hosts = dir.join("hosts.json");
    let markers_file = dir.join("markers.ndjson");
    fs::write(
        &markers_file,
        "{\"producer\":\"ci\",\"scope\":\"s\",\"task_id\":\"a\",\"kind\":\"start\",\"timestamp_ms\":1000}\n",
    )
    .expect("write markers");

    for bad_alias in [
        "123e4567-e89b-12d3-a456-426614174000",
        "runner-550e8400-e29b-41d4-a716-446655440000",
        "ci-0123456789abcdef0123456789abcdef",
        "pid424242",
    ] {
        let out = run_baro(
            &["report", "export", "--demo", "--alias", bad_alias, "--json"],
            Some(&fake_hosts),
        )
        .expect("bad alias");
        assert!(
            !out.status.success(),
            "alias `{bad_alias}` must be rejected"
        );
    }

    let early_scenario = run_baro(
        &[
            "--host",
            "example.internal",
            "--once",
            "--demo-scenario",
            "gaming",
            "--json",
        ],
        Some(&fake_hosts),
    )
    .expect("early scenario reject");
    assert!(!early_scenario.status.success());
    assert!(
        String::from_utf8_lossy(&early_scenario.stderr).contains("--demo-scenario requires --demo")
    );

    let misplaced_scenario = run_baro(
        &[
            "--demo-scenario",
            "gaming",
            "report",
            "export",
            "--demo",
            "--json",
        ],
        Some(&fake_hosts),
    )
    .expect("misplaced scenario");
    assert!(!misplaced_scenario.status.success());

    let scenario_without_demo = run_baro(
        &["report", "export", "--demo-scenario", "gaming", "--json"],
        Some(&fake_hosts),
    )
    .expect("scenario without demo");
    assert!(!scenario_without_demo.status.success());

    let markers_str = markers_file.to_str().expect("utf8");
    let same_io = run_baro(
        &[
            "report",
            "export",
            "--demo",
            "--markers",
            markers_str,
            "--output",
            markers_str,
        ],
        Some(&fake_hosts),
    )
    .expect("same markers/output");
    assert!(!same_io.status.success());
    let preserved = fs::read_to_string(&markers_file).expect("markers preserved");
    assert!(preserved.contains("\"producer\":\"ci\""));

    let bad_report = dir.join("bad-report.json");
    fs::write(&bad_report, "{\"secret_leak_field_999\": 1}").expect("write bad report");
    let inspect_err = run_baro(
        &["report", "inspect", bad_report.to_str().expect("utf8")],
        Some(&fake_hosts),
    )
    .expect("inspect bad");
    assert!(!inspect_err.status.success());
    assert!(
        !String::from_utf8_lossy(&inspect_err.stderr).contains("secret_leak_field_999"),
        "report inspect stderr echoed untrusted JSON key"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_report_marker_rejected_append_preserves_existing_file_permissions() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dir =
            std::env::temp_dir().join(format!("baro-cli-perm-guard-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create perm dir");
        let fake_hosts = dir.join("hosts.json");
        let oversized = dir.join("oversized-0644.ndjson");
        fs::write(
            &oversized,
            "x".repeat(baro_core::markers::MAX_MARKER_INPUT_BYTES + 64),
        )
        .expect("write oversized");
        fs::set_permissions(&oversized, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let rejected = run_baro(
            &[
                "report",
                "marker",
                "--producer",
                "ci",
                "--scope",
                "s",
                "--task-id",
                "t1",
                "--kind",
                "start",
                "--timestamp-ms",
                "1000",
                "--append",
                oversized.to_str().expect("utf8"),
            ],
            Some(&fake_hosts),
        )
        .expect("rejected append");
        assert!(!rejected.status.success());
        let mode_after = fs::metadata(&oversized).expect("meta").permissions().mode() & 0o777;
        assert_eq!(
            mode_after, 0o644,
            "rejected append must not modify permissions of an existing file"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
