#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::history::HistoryStore;
use baro_core::markers::{
    MAX_MARKER_INPUT_BYTES, MAX_MARKER_LINE_BYTES, MAX_MARKERS_PER_PRODUCER_WINDOW,
    MAX_RETAINED_MARKERS, MarkerError, MarkerIngestStatus, MarkerKind, MarkerProducer, MarkerScope,
    MarkerText, TaskId, TaskMarker, TaskMarkerStore,
};
use baro_core::report::{
    BaselineStrategy, CoverageStatus, HostAlias, IncidentReport, MAX_REPORT_JSON_BYTES,
    REPORT_SCHEMA_ID, REPORT_SCHEMA_VERSION, RedactedFieldCategory, RedactionMode,
    ReplaySourceKind, ReportBuildOptions, ReportError, load_incident_report_file,
    save_incident_report_file, save_incident_report_unique_in_dir,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    Bytes, HostId, Lens, Millis, NonNegF32, Percent, Pid, ProcessSample, SystemSnapshot,
};

static CORE_TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct CoreTestDir(PathBuf);

impl Deref for CoreTestDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Path> for CoreTestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for CoreTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fresh_core_test_dir(tag: &str) -> std::io::Result<CoreTestDir> {
    let seq = CORE_TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "baro-core-report-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(CoreTestDir(dir))
}

fn build_adversarial_snapshots(count: usize) -> Result<Vec<SystemSnapshot>, String> {
    let mut sim = SimCollector::with_scenario(17, SimScenario::MlDataloader);
    let mut snaps = sim.preseed_history(count);
    let sensitive_host = HostId::new("secret-prod-10.20.30.40").map_err(|err| err.to_string())?;
    let pid1 = Pid::new(424_242).ok_or_else(|| String::from("invalid pid 1"))?;
    let pid2 = Pid::new(515_151).ok_or_else(|| String::from("invalid pid 2"))?;
    for snap in &mut snaps {
        snap.host.id = sensitive_host.clone();
        if let Some(first) = snap.processes.first_mut() {
            first.pid = pid1;
            first.ppid = 313_131;
            first.name = Arc::from("python3");
            first.cmdline = Arc::from(
                "python3 --api-key=sk-TOPSECRET-9911 /home/matt/private-client/train.py --user=alice@corp.example",
            );
            first.cwd = Some(Arc::from("/home/matt/private-client/secret-repo"));
            first.session_tag = Some(Arc::from("session-uuid-99887766"));
        }
        snap.processes.push(ProcessSample {
            pid: pid2,
            ppid: 414_141,
            name: Arc::from("agent-runner"),
            cmdline: Arc::from(
                "agent-runner --token=ghp_SUPERSECRET12345 C:\\Users\\matt\\PrivateVault\\run.ps1",
            ),
            cwd: Some(Arc::from("C:\\Users\\matt\\PrivateVault\\app")),
            cpu_pct: NonNegF32::new(42.0),
            rss: Bytes(512 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 4 * 1024 * 1024,
            session_tag: Some(Arc::from("private-agent-session-xyz")),
        });
    }
    Ok(snaps)
}

fn build_healthy_snap(ts_ms: u64, cpu: f32, mem: f32) -> SystemSnapshot {
    let mut sim = SimCollector::with_scenario(1, SimScenario::AgentsMemory);
    let mut snap = sim.preseed_history(1).remove(0);
    snap.host.hardware_summary = String::from("Apple M4 Max (16C / 40G)");
    snap.timestamp_ms = ts_ms;
    snap.cpu.total_pct = Percent::new(cpu);
    snap.cpu.run_queue_len = 1;
    snap.cpu.psi = None;
    snap.cpu.irq_psi = None;
    snap.memory.used_pct = Percent::new(mem);
    snap.memory.pressure_pct = Percent::new(5.0);
    snap.memory.psi = None;
    snap.storage.busy_pct = Percent::new(4.0);
    snap.storage.await_ms = Millis::new(0.5);
    snap.storage.psi = None;
    snap.network.drops_per_sec = 0;
    snap.network.errs_per_sec = 0;
    snap.frame = None;
    for gpu in &mut snap.gpus {
        gpu.busy_pct = Percent::new(8.0);
        gpu.throttled = false;
    }
    for proc_item in &mut snap.processes {
        proc_item.cpu_pct = NonNegF32::new(1.0);
        proc_item.io_bytes_per_sec = 0;
    }
    snap
}

fn assert_strict_redaction_invariants(report: &IncidentReport, json: &str, text: &str) {
    assert_eq!(report.schema, REPORT_SCHEMA_ID);
    assert_eq!(report.schema_version, REPORT_SCHEMA_VERSION);
    assert_eq!(report.host_alias.as_str(), "ml-box-1");
    assert_eq!(report.redaction.mode, RedactionMode::StrictDefault);
    assert!(!report.redaction.automatic_upload);
    assert!(report.redaction.omits(RedactedFieldCategory::CommandLines));
    assert!(report.redaction.omits(RedactedFieldCategory::AbsolutePaths));
    assert!(report.redaction.omits(RedactedFieldCategory::PrivateIds));
    assert!(
        report
            .redaction
            .omits(RedactedFieldCategory::UnapprovedTaskText)
    );
    assert!(report.redaction.redacted_items_count > 0);
    assert!(report.provenance.reproducible_offline);
    assert_ne!(report.deltas.len(), 0);
    assert_ne!(report.workloads.len(), 0);
    assert_ne!(report.timeline.len(), 0);

    for wl in &report.workloads {
        assert!(wl.workload_alias.starts_with("workload-"));
        assert!(wl.path_redacted);
        assert!(wl.private_id_redacted);
        assert!(!wl.application.contains('/'));
        assert!(!wl.application.contains('\\'));
    }

    let Some(m0) = report.task_markers.markers.first() else {
        return;
    };
    let Some(m1) = report.task_markers.markers.get(1) else {
        return;
    };
    let Some(m2) = report.task_markers.markers.get(2) else {
        return;
    };
    assert_eq!(m0.task_alias, m1.task_alias);
    assert_eq!(m1.task_alias, m2.task_alias);
    assert!(m0.task_alias.starts_with("task-"));
    assert!(m0.scope_redacted);
    assert!(m0.scope.starts_with("scope-"));
    assert_eq!(m0.approved_summary, None);
    assert!(m0.text_redacted);
    assert!(!m1.scope_redacted);
    assert_eq!(m1.scope, "eval-suite");
    assert_eq!(m1.approved_summary, None);
    assert!(m1.text_redacted);
    assert!(
        report
            .task_markers
            .markers
            .iter()
            .any(|m| m.approved_summary.as_deref() == Some("epoch 4 completed slowly"))
    );
    // Strict marker redaction covers producers, scopes, task IDs, and approved CLI flags.
    let m_win = report.task_markers.markers.get(3);
    assert!(m_win.is_some_and(|m| m.producer_redacted
        && m.producer.starts_with("producer-")
        && m.scope_redacted
        && m.scope.starts_with("scope-")
        && m.approved_summary.is_none()
        && m.text_redacted));

    assert!(json.len() <= MAX_REPORT_JSON_BYTES);
    let forbidden_secrets = [
        "secret-prod",
        "10.20.30.40",
        "sk-TOPSECRET-9911",
        "private-client",
        "secret-repo",
        "PrivateVault",
        "alice@corp.example",
        "ghp_SUPERSECRET12345",
        "session-uuid-99887766",
        "private-agent-session-xyz",
        "424242",
        "313131",
        "515151",
        "414141",
        "jira-SECRET-999",
        "/home/matt/secret/scope",
        "hunter2",
        "checkpoint.pt",
        "abc12345",
        "worker.exe",
        "pid=7625",
        "private-project",
        "--package",
    ];
    for secret in forbidden_secrets {
        assert!(
            !json.contains(secret),
            "JSON leaked forbidden secret `{secret}`"
        );
        assert!(
            !text.contains(secret),
            "Text summary leaked forbidden secret `{secret}`"
        );
    }
}

#[test]
fn strict_default_redaction_never_leaks_private_fields_and_round_trips_offline() {
    let snaps = build_adversarial_snapshots(120).expect("adversarial snaps");
    let first_ts = snaps.first().expect("first").timestamp_ms;
    let last_ts = snaps.last().expect("last").timestamp_ms;
    let mid_ts = first_ts + (last_ts - first_ts) / 2;

    let mut history = HistoryStore::default_fifteen_minutes();
    for snap in &snaps {
        history.push(snap.clone());
    }

    let mut markers = TaskMarkerStore::new();
    let start_marker = TaskMarker::new(
        MarkerProducer::new("ci-runner").expect("producer"),
        MarkerScope::new("/home/matt/secret/scope").expect("scope"),
        TaskId::new("jira-SECRET-999").expect("task id"),
        MarkerKind::Start,
        mid_ts.saturating_sub(5_000),
    )
    .with_summary(
        MarkerText::new("deploy prod db password=hunter2").expect("summary"),
        false,
    );
    let fail_marker = TaskMarker::new(
        MarkerProducer::new("ci-runner").expect("producer"),
        MarkerScope::new("eval-suite").expect("scope"),
        TaskId::new("jira-SECRET-999").expect("task id"),
        MarkerKind::Fail,
        mid_ts,
    )
    .with_summary(
        MarkerText::new("failed loading /home/matt/secret/checkpoint.pt token=abc12345")
            .expect("approved summary"),
        true,
    );
    let clean_approved = TaskMarker::new(
        MarkerProducer::new("ci-runner").expect("producer"),
        MarkerScope::new("eval-suite").expect("scope"),
        TaskId::new("jira-SECRET-999").expect("task id"),
        MarkerKind::Finish,
        mid_ts.saturating_add(1_000),
    )
    .with_summary(
        MarkerText::new("epoch 4 completed slowly").expect("clean approved summary"),
        true,
    );
    let win_producer_marker = TaskMarker::new(
        MarkerProducer::new("C:\\Users\\Example\\worker.exe").expect("win producer"),
        MarkerScope::new("pid=7625").expect("pid scope"),
        TaskId::new("jira-SECRET-999").expect("task id"),
        MarkerKind::Start,
        mid_ts.saturating_add(2_000),
    )
    .with_summary(
        MarkerText::new("cargo test --package private-project").expect("cli summary"),
        true,
    );
    assert_eq!(markers.ingest(start_marker), MarkerIngestStatus::Accepted);
    assert_eq!(markers.ingest(fail_marker), MarkerIngestStatus::Accepted);
    assert_eq!(markers.ingest(clean_approved), MarkerIngestStatus::Accepted);
    assert_eq!(
        markers.ingest(win_producer_marker),
        MarkerIngestStatus::Accepted
    );

    let report = IncidentReport::from_history(
        &history,
        Some(&markers),
        ReportBuildOptions {
            host_alias: HostAlias::new("ml-box-1").expect("alias"),
            requested_lens: Lens::MlCompute,
            source_kind: ReplaySourceKind::DemoSimulation,
            ..ReportBuildOptions::default()
        },
    )
    .expect("build report");

    let target = report
        .target_measurements
        .as_ref()
        .expect("target measurements");
    assert_eq!(target.cpu_total.unit, "%");
    assert_eq!(target.memory_used.unit, "%");
    assert_eq!(target.memory_available.unit, "MiB");
    assert_eq!(target.storage_await.unit, "ms");
    assert_eq!(report.task_markers.markers.len(), 4);

    let json = report.to_json_pretty().expect("pretty json");
    let text = report.render_text_summary();
    assert_strict_redaction_invariants(&report, &json, &text);

    let dir = fresh_core_test_dir("roundtrip").expect("test dir");
    let file_path = dir.join("incident.json");
    let written = save_incident_report_file(&file_path, &report).expect("save file");
    assert!(written > 100);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&file_path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "exported report must be owner-only 0o600");
    }

    let reopened = load_incident_report_file(&file_path).expect("reopen offline");
    assert_eq!(reopened, report);
    assert_eq!(reopened.to_json_pretty().expect("reopened json"), json);
}

#[test]
fn preserves_completely_expired_history_metadata() {
    let snaps: Vec<SystemSnapshot> = (0..15)
        .map(|i| build_healthy_snap(100_000 + i * 1_000, 15.0 + (i as f32), 30.0))
        .collect();
    let expired = IncidentReport::from_snapshots(
        &snaps,
        None,
        ReportBuildOptions {
            from_ms: Some(10_000),
            to_ms: Some(50_000),
            history_capacity_frames: 900,
            ..ReportBuildOptions::default()
        },
    )
    .expect("expired report");
    assert_eq!(expired.coverage.status, CoverageStatus::Expired);
    assert_eq!(expired.coverage.sample_count, 0);
    assert!(expired.coverage.expired_before_retention);
    assert_eq!(expired.baseline.strategy, BaselineStrategy::Unavailable);
    assert!(expired.target_measurements.is_none());
    assert!(
        expired
            .uncertainties
            .iter()
            .any(|u| u.code == "requested_window_outside_retention")
    );
    let expired_json = expired.to_json_pretty().expect("expired json");
    assert_eq!(
        IncidentReport::from_json_str(&expired_json).expect("reload expired"),
        expired
    );
}

#[test]
fn preserves_partial_compacted_gaps_and_contradictory_evidence() {
    let mut partial_snaps = Vec::new();
    for i in 0..20_u64 {
        let ts = if i < 7 {
            100_000 + i * 1_000
        } else {
            100_000 + i * 1_000 + 12_000
        };
        let mut s = build_healthy_snap(ts, 12.0, 28.0);
        s.gpus.clear();
        s.cpu.temp_c = None;
        s.cpu.power_w = None;
        if i < 5 {
            s.compacted_omitted_procs = 24;
        }
        // Place CPU outlier (frame 10) and GPU outlier (frame 12) INSIDE the post-gap healthy candidate window!
        if i == 10 {
            s.cpu.total_pct = Percent::new(75.0);
        }
        if i == 18 {
            s.memory.pressure_pct = Percent::new(82.0);
            s.memory.used_pct = Percent::new(91.0);
        }
        partial_snaps.push(s);
    }

    let partial = IncidentReport::from_snapshots(
        &partial_snaps,
        None,
        ReportBuildOptions {
            from_ms: Some(60_000),
            to_ms: Some(140_000),
            history_capacity_frames: 900,
            ..ReportBuildOptions::default()
        },
    )
    .expect("partial report");
    assert_eq!(partial.coverage.status, CoverageStatus::PartiallyExpired);
    assert!(partial.coverage.expired_before_retention);
    assert_eq!(partial.coverage.compacted_frame_count, 5);
    assert_eq!(partial.coverage.total_omitted_processes, 120);
    assert_ne!(partial.coverage.sampling_gaps.len(), 0);
    assert!(
        partial
            .coverage
            .unavailable_sensors
            .iter()
            .any(|s| s.contains("gpu"))
    );
    assert_eq!(
        partial.baseline.strategy,
        BaselineStrategy::PrecedingContiguousHealthy
    );
    let base_cpu = partial
        .baseline_measurements
        .as_ref()
        .expect("baseline")
        .cpu_total
        .value;
    assert!(
        base_cpu < 20.0,
        "expected median baseline < 20, got {base_cpu}"
    );
    assert!(
        partial
            .contradictory_evidence
            .iter()
            .any(|c| c.code == "pressure_without_pressured_workload")
    );

    let compacted = IncidentReport::from_snapshots(
        &partial_snaps,
        None,
        ReportBuildOptions {
            history_capacity_frames: 900,
            ..ReportBuildOptions::default()
        },
    )
    .expect("compacted report");
    assert_eq!(compacted.coverage.status, CoverageStatus::PartialCompacted);
}

#[test]
fn baseline_supports_fallback_lowest_pressure_and_explicit_pin() {
    let all_pressured: Vec<SystemSnapshot> = (0..10_u64)
        .map(|i| {
            let mut s = build_healthy_snap(200_000 + i * 1_000, 92.0, 90.0);
            s.memory.pressure_pct = Percent::new(75.0 + (i as f32));
            s
        })
        .collect();
    let fallback =
        IncidentReport::from_snapshots(&all_pressured, None, ReportBuildOptions::default())
            .expect("fallback baseline");
    assert_eq!(
        fallback.baseline.strategy,
        BaselineStrategy::FallbackLowestPressure
    );
    assert!(
        fallback
            .uncertainties
            .iter()
            .any(|u| u.code == "no_healthy_baseline")
    );

    let pinned = IncidentReport::from_snapshots(
        &all_pressured,
        None,
        ReportBuildOptions {
            baseline_ms: Some(202_000),
            target_ms: Some(208_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("pinned baseline");
    assert_eq!(pinned.baseline.strategy, BaselineStrategy::ExplicitPin);
    assert_eq!(pinned.baseline.selected_timestamp_ms, Some(202_000));
}

#[test]
fn task_markers_resist_malformed_inputs_and_event_floods_under_strict_bounds() {
    let mut store = TaskMarkerStore::new();

    let oversized_line = format!(
        "{{\"producer\":\"p\",\"scope\":\"s\",\"task_id\":\"t\",\"kind\":\"start\",\"timestamp_ms\":1000,\"summary\":\"{}\"}}",
        "a".repeat(MAX_MARKER_LINE_BYTES + 128)
    );
    let mut ndjson = String::new();
    ndjson.push_str("not valid json\n");
    ndjson.push_str(
        "{\"producer\":\"ci\",\"scope\":\"s\",\"task_id\":\"t1\",\"kind\":\"start\",\"timestamp_ms\":1000,\"extra\":true}\n",
    );
    ndjson.push_str(
        "{\"producer\":\"ci\",\"scope\":\"s\",\"task_id\":\"t2\",\"kind\":\"finish\",\"timestamp_ms\":2000,\"end_timestamp_ms\":1000}\n",
    );
    ndjson.push_str(
        "{\"producer\":\"bad\\u0007prod\",\"scope\":\"s\",\"task_id\":\"t3\",\"kind\":\"start\",\"timestamp_ms\":1000}\n",
    );
    ndjson.push_str(&oversized_line);
    ndjson.push('\n');
    ndjson.push_str(
        "{\"producer\":\"build-bot\",\"scope\":\"compile\",\"task_id\":\"job-1\",\"kind\":\"start\",\"timestamp_ms\":5000}\n",
    );
    ndjson.push_str(
        "{\"producer\":\"build-bot\",\"scope\":\"compile\",\"task_id\":\"job-1\",\"kind\":\"start\",\"timestamp_ms\":5000}\n",
    );

    for i in 0..50_u64 {
        let ts = 6_000 + i * 10;
        let _ = writeln!(
            ndjson,
            "{{\"producer\":\"noisy-flood\",\"scope\":\"loop\",\"task_id\":\"f-{i}\",\"kind\":\"start\",\"timestamp_ms\":{ts}}}"
        );
    }
    ndjson.push_str(
        "{\"producer\":\"eval-runner\",\"scope\":\"bench\",\"task_id\":\"e-1\",\"kind\":\"finish\",\"timestamp_ms\":6200}\n",
    );

    let summary = store.ingest_ndjson(&ndjson);
    assert_eq!(summary.rejected_malformed, 5);
    assert_eq!(summary.duplicate_ignored, 1);
    assert_eq!(summary.dropped_flood, 50 - MAX_MARKERS_PER_PRODUCER_WINDOW);
    assert_eq!(summary.accepted, 1 + MAX_MARKERS_PER_PRODUCER_WINDOW + 1);
    assert!(
        store
            .all_sorted()
            .iter()
            .any(|m| m.producer.as_str() == "eval-runner")
    );

    for p in 0..100_u64 {
        for k in 0..4_u64 {
            let marker = TaskMarker::new(
                MarkerProducer::new(format!("prod-{p}")).expect("prod"),
                MarkerScope::new("batch").expect("scope"),
                TaskId::new(format!("task-{p}-{k}")).expect("task"),
                MarkerKind::Start,
                50_000 + p * 5 + k,
            );
            let _ = store.ingest(marker);
        }
    }
    assert!(store.len() <= MAX_RETAINED_MARKERS);

    let dir = fresh_core_test_dir("huge-markers").expect("test dir");
    let huge_path = dir.join("huge.ndjson");
    fs::write(&huge_path, vec![b' '; MAX_MARKER_INPUT_BYTES + 16]).expect("write huge");
    let err = store
        .load_ndjson_file(&huge_path)
        .expect_err("oversized file must fail");
    assert!(matches!(err, MarkerError::InputTooLarge { .. }));
}

#[test]
fn reopen_rejects_oversized_wrong_schema_auto_upload_and_symlinks() {
    assert!(HostAlias::new("10.0.0.1").is_err());
    assert!(HostAlias::new("::1").is_err());
    assert!(HostAlias::new("/etc/hosts").is_err());
    assert!(HostAlias::new("user@prod-box").is_err());
    assert!(HostAlias::new("host\nline2").is_err());
    assert!(HostAlias::new("a".repeat(60)).is_err());
    assert!(HostAlias::new("ml-rig-01").is_ok());

    let range_err = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            from_ms: Some(2_000),
            to_ms: Some(1_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect_err("inverted range");
    assert!(matches!(range_err, ReportError::InvalidRange { .. }));

    let snaps = vec![build_healthy_snap(10_000, 10.0, 20.0)];
    let base = IncidentReport::from_snapshots(&snaps, None, ReportBuildOptions::default())
        .expect("base report");

    let mut bad_schema = base.clone();
    bad_schema.schema = String::from("baro.incident_report.v99");
    let bad_schema_json = serde_json::to_string(&bad_schema).expect("ser");
    assert!(matches!(
        IncidentReport::from_json_str(&bad_schema_json),
        Err(ReportError::UnsupportedSchema { .. })
    ));

    let mut bad_upload = base.clone();
    bad_upload.redaction.automatic_upload = true;
    let bad_upload_json = serde_json::to_string(&bad_upload).expect("ser");
    assert!(matches!(
        IncidentReport::from_json_str(&bad_upload_json),
        Err(ReportError::InvalidData(_))
    ));

    let dir = fresh_core_test_dir("reopen-sec").expect("test dir");
    let huge_report = dir.join("huge-report.json");
    fs::write(&huge_report, vec![b' '; MAX_REPORT_JSON_BYTES + 32]).expect("write huge report");
    assert!(matches!(
        load_incident_report_file(&huge_report),
        Err(ReportError::SizeLimitExceeded { .. })
    ));

    // Reject conservative alias violations and never echo untrusted schema strings in errors.
    assert!(HostAlias::new("runner 10.8.12.11").is_err());
    assert!(HostAlias::new("example.internal").is_err());
    let mut secret_schema = base.clone();
    secret_schema.schema = String::from("/home/example/private");
    let secret_schema_err = IncidentReport::from_json_str(
        &serde_json::to_string(&secret_schema).expect("ser secret schema"),
    )
    .expect_err("must reject bad schema");
    assert!(
        !secret_schema_err
            .to_string()
            .contains("/home/example/private")
    );
    assert!(!format!("{secret_schema_err:?}").contains("/home/example/private"));

    // Reject tampered offline reports that try to bypass redaction or smuggle unknown keys.
    let mut bad_hint = base.clone();
    bad_hint.provenance.replay_hint = String::from("inspect /home/example/private/secret.json");
    assert!(
        IncidentReport::from_json_str(&serde_json::to_string(&bad_hint).expect("ser")).is_err()
    );
    let mut empty_cats = base.clone();
    empty_cats.redaction.omitted_categories.clear();
    assert!(
        IncidentReport::from_json_str(&serde_json::to_string(&empty_cats).expect("ser")).is_err()
    );
    let mut bad_ctl = base.clone();
    bad_ctl.baseline.rationale = String::from("ok\u{0007}bell");
    assert!(IncidentReport::from_json_str(&serde_json::to_string(&bad_ctl).expect("ser")).is_err());

    #[cfg(unix)]
    {
        let target = dir.join("real.json");
        fs::write(&target, b"{}").expect("write real");
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(matches!(
            save_incident_report_file(&link, &base),
            Err(ReportError::Io(_))
        ));
    }
}

#[test]
fn codex_regressions_backdated_flood_and_timeline_endpoints() {
    let mut store = TaskMarkerStore::new();
    let leg = TaskMarker::new(
        MarkerProducer::new("legit-runner").expect("p"),
        MarkerScope::new("stage").expect("s"),
        TaskId::new("job-1").expect("id"),
        MarkerKind::Start,
        900_000,
    );
    assert_eq!(store.ingest(leg), MarkerIngestStatus::Accepted);
    let current = TaskMarker::new(
        MarkerProducer::new("backdate-bot").expect("p"),
        MarkerScope::new("loop").expect("s"),
        TaskId::new("job-1").expect("id"),
        MarkerKind::Start,
        1_000_000,
    );
    assert_eq!(store.ingest(current), MarkerIngestStatus::Accepted);
    for i in 0..99_u64 {
        let back = TaskMarker::new(
            MarkerProducer::new("backdate-bot").expect("p"),
            MarkerScope::new("loop").expect("s"),
            TaskId::new(format!("old-{i}")).expect("id"),
            MarkerKind::Start,
            500_000 + i,
        );
        let _ = store.ingest(back);
    }
    assert_eq!(store.dropped_flood_total(), 67);
    assert!(
        store
            .all_sorted()
            .iter()
            .any(|m| m.producer.as_str() == "legit-runner")
    );

    let mut mixed_bytes = Vec::new();
    mixed_bytes.extend_from_slice(b"{\"producer\":\"prod-a\",\"scope\":\"s\",\"task_id\":\"same-id\",\"kind\":\"start\",\"timestamp_ms\":1000}\n");
    mixed_bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    mixed_bytes.extend_from_slice(b"{\"producer\":\"prod-b\",\"scope\":\"s\",\"task_id\":\"same-id\",\"kind\":\"start\",\"timestamp_ms\":1001}\n");
    let mut utf8_store = TaskMarkerStore::new();
    let res = utf8_store.ingest_ndjson_bytes(&mixed_bytes);
    assert_eq!(res.accepted, 2);
    assert_eq!(res.rejected_malformed, 1);

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames_900 = sim.preseed_history(900);
    let r900 = IncidentReport::from_snapshots(
        &frames_900,
        Some(&utf8_store),
        ReportBuildOptions {
            from_ms: Some(1_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("900-frame report");
    assert_eq!(r900.coverage.sampling_gaps.len(), 0);
    assert_eq!(
        r900.timeline
            .iter()
            .filter(|p| p.gap_before_ms.is_some())
            .count(),
        0
    );
    assert_eq!(
        r900.timeline.first().map(|p| p.timestamp_ms),
        r900.observed_range.start_ms
    );
    assert_eq!(
        r900.timeline.last().map(|p| p.timestamp_ms),
        r900.observed_range.end_ms
    );
    let aliases: Vec<&str> = r900
        .task_markers
        .markers
        .iter()
        .map(|m| m.task_alias.as_str())
        .collect();
    assert_eq!(aliases.len(), 2);
    assert_ne!(aliases.first(), aliases.get(1));
}

#[test]
fn codex_regressions_gpu_outlier_irq_stall_partial_power_and_ranges() {
    use baro_core::types::{PsiMetric, Watts};

    let mut base_frames = Vec::new();
    for i in 0..9_u64 {
        let mut s = build_healthy_snap(50_000 + i * 1_000, 15.0, 30.0);
        if let Some(g0) = s.gpus.first().cloned() {
            let mut g1 = g0;
            g1.index = 1;
            g1.power_w = if i == 7 {
                None
            } else {
                Some(Watts::new(100.0))
            };
            s.gpus.push(g1);
        }
        if i == 3
            && let Some(g0) = s.gpus.first_mut()
        {
            g0.busy_pct = Percent::new(88.0);
        }
        if i == 7 {
            s.cpu.irq_psi = Some(PsiMetric {
                some_avg10: None,
                some_avg60: None,
                some_avg300: None,
                full_avg10: Percent::new(35.0),
                full_avg60: Percent::new(20.0),
                full_avg300: Percent::new(10.0),
            });
        }
        if i == 8 {
            s.memory.pressure_pct = Percent::new(72.0);
        }
        base_frames.push(s);
    }
    let irq_report =
        IncidentReport::from_snapshots(&base_frames, None, ReportBuildOptions::default())
            .expect("irq report");
    assert_eq!(
        irq_report
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms),
        Some(57_000)
    );
    assert_ne!(irq_report.baseline.selected_timestamp_ms, Some(53_000));
    let tgt = irq_report.target_measurements.as_ref().expect("target");
    assert!(tgt.cpu_irq_psi_full10.is_some());
    assert!(tgt.gpu_total_power.is_none());
    assert!(tgt.total_power.is_none());
    assert!(
        irq_report
            .coverage
            .unavailable_sensors
            .iter()
            .any(|s| s == "gpu.power_w_partial")
    );

    assert!(
        IncidentReport::from_snapshots(
            &base_frames,
            None,
            ReportBuildOptions {
                from_ms: Some(55_000),
                target_ms: Some(50_000),
                ..ReportBuildOptions::default()
            }
        )
        .is_err()
    );
    let to_only_expired = IncidentReport::from_snapshots(
        &base_frames,
        None,
        ReportBuildOptions {
            to_ms: Some(40_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("to_only_expired");
    assert_eq!(to_only_expired.coverage.status, CoverageStatus::Expired);

    let gapped = vec![
        build_healthy_snap(10_000, 10.0, 20.0),
        build_healthy_snap(90_000, 10.0, 20.0),
    ];
    let in_gap = IncidentReport::from_snapshots(
        &gapped,
        None,
        ReportBuildOptions {
            from_ms: Some(30_000),
            to_ms: Some(60_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("in_gap");
    assert_eq!(in_gap.coverage.status, CoverageStatus::Unavailable);
    assert!(!in_gap.coverage.expired_before_retention);
    assert!(
        in_gap
            .uncertainties
            .iter()
            .any(|u| u.code == "requested_window_in_sampling_gap")
    );
}

#[test]
fn marker_file_watcher_reloads_appends_without_double_counting_rejects() {
    let dir = fresh_core_test_dir("watcher").expect("tmp dir");
    let path = dir.join("markers.ndjson");
    let first = serde_json::to_string(&TaskMarker::new(
        MarkerProducer::new("ci").expect("producer"),
        MarkerScope::new("build").expect("scope"),
        TaskId::new("job-1").expect("task"),
        MarkerKind::Start,
        1_000,
    ))
    .expect("json");
    fs::write(&path, format!("{first}\n{{broken-json\n")).expect("write initial");

    let mut store = TaskMarkerStore::new();
    let summary = store.attach_file(path.clone()).expect("attach watcher");
    assert_eq!(summary.accepted, 1);
    assert_eq!(store.len(), 1);
    assert_eq!(store.rejected_malformed_total(), 1);
    assert!(
        !store.refresh_attached_file(),
        "unchanged file skips reload"
    );

    let second = serde_json::to_string(&TaskMarker::new(
        MarkerProducer::new("ci").expect("producer"),
        MarkerScope::new("build").expect("scope"),
        TaskId::new("job-1").expect("task"),
        MarkerKind::Finish,
        2_500,
    ))
    .expect("json");
    fs::write(&path, format!("{first}\n{{broken-json\n{second}\n")).expect("append marker");

    assert!(
        store.refresh_attached_file(),
        "updated file reloads cleanly"
    );
    assert_eq!(store.len(), 2);
    assert_eq!(
        store.rejected_malformed_total(),
        1,
        "reload must replace counters cleanly instead of double-counting prior malformed lines"
    );
}

#[test]
fn strict_redaction_blocks_uuids_prefixed_ids_hostnames_cross_marker_ids_and_tampered_reopen() {
    assert!(HostAlias::new("123e4567-e89b-12d3-a456-426614174000").is_err());
    assert!(HostAlias::new("pid424242").is_err());
    assert!(HostAlias::new("workstation-a").is_ok());

    let mut store = TaskMarkerStore::new();
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("pid424242").expect("prod"),
            MarkerScope::new("uid1000").expect("scope"),
            TaskId::new("secret-cross-9988").expect("id"),
            MarkerKind::Start,
            10_000,
        )
        .with_summary(
            MarkerText::new("Check gpu.prod.internal before retry").expect("summary"),
            true,
        ),
    );
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("prod"),
            MarkerScope::new("build").expect("scope"),
            TaskId::new("other-job-2").expect("id"),
            MarkerKind::Fail,
            11_000,
        )
        .with_summary(
            MarkerText::new("Blocked waiting on secret-cross-9988").expect("summary"),
            true,
        ),
    );
    let frames = vec![
        build_healthy_snap(9_000, 10.0, 20.0),
        build_healthy_snap(10_000, 15.0, 22.0),
        build_healthy_snap(11_000, 20.0, 24.0),
    ];
    let rep = IncidentReport::from_snapshots(&frames, Some(&store), ReportBuildOptions::default())
        .expect("report");
    let json = rep.to_json_pretty().expect("json");
    for secret in [
        "pid424242",
        "uid1000",
        "gpu.prod.internal",
        "secret-cross-9988",
    ] {
        assert!(!json.contains(secret), "leaked `{secret}` in report JSON");
    }

    // Tampered offline reports with non-canonical sensors/metrics, mismatched units, or
    // contradictory marker redaction flags MUST be rejected; unknown JSON keys MUST NOT echo.
    let mut val: serde_json::Value = serde_json::from_str(&json).expect("parse val");
    *val.pointer_mut("/coverage/unavailable_sensors")
        .expect("sensors") = serde_json::json!(["10.20.30.40"]);
    assert!(IncidentReport::from_json_str(&val.to_string()).is_err());

    let mut val2: serde_json::Value = serde_json::from_str(&json).expect("parse val2");
    *val2
        .pointer_mut("/target_measurements/cpu_total/unit")
        .expect("unit") = serde_json::json!("MiB");
    assert!(IncidentReport::from_json_str(&val2.to_string()).is_err());

    let mut val3: serde_json::Value = serde_json::from_str(&json).expect("parse val3");
    let mk0 = val3
        .pointer_mut("/task_markers/markers/0")
        .and_then(serde_json::Value::as_object_mut)
        .expect("marker 0 object");
    let _ = mk0.insert(String::from("text_redacted"), serde_json::json!(true));
    let _ = mk0.insert(
        String::from("approved_summary"),
        serde_json::json!("safe prose"),
    );
    assert!(IncidentReport::from_json_str(&val3.to_string()).is_err());

    let err = IncidentReport::from_json_str("{\"secret_unknown_field_xyz\": 1}")
        .expect_err("unknown field must fail");
    assert!(!err.to_string().contains("secret_unknown_field_xyz"));
    let mk_err = TaskMarker::parse_json_line("{\"secret_marker_key_abc\": 1}")
        .expect_err("unknown marker key must fail");
    assert!(!mk_err.to_string().contains("secret_marker_key_abc"));
}

#[test]
fn downsampling_preserves_near_edge_targets_gap_positions_and_subcadence_windows() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(900);
    let near_start_ts = frames.get(1).expect("idx 1").timestamp_ms;
    let near_end_ts = frames.get(898).expect("idx 898").timestamp_ms;

    for target_ts in [near_start_ts, near_end_ts] {
        let rep = IncidentReport::from_snapshots(
            &frames,
            None,
            ReportBuildOptions {
                target_ms: Some(target_ts),
                ..ReportBuildOptions::default()
            },
        )
        .expect("downsampled report");
        assert!(
            rep.timeline.iter().any(|p| p.timestamp_ms == target_ts),
            "target {target_ts} must remain in downsampled timeline"
        );
        assert_eq!(rep.timeline.first().expect("first").gap_before_ms, None);
    }

    // Sub-cadence empty window between normal 1s samples MUST NOT report a sampling outage.
    let sub_lo = frames.first().expect("f0").timestamp_ms + 200;
    let sub_hi = frames.first().expect("f0").timestamp_ms + 800;
    let between = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            from_ms: Some(sub_lo),
            to_ms: Some(sub_hi),
            ..ReportBuildOptions::default()
        },
    )
    .expect("subcadence");
    assert_eq!(between.coverage.sampling_gaps.len(), 0);
    assert!(
        between
            .uncertainties
            .iter()
            .any(|u| u.code == "requested_window_between_samples")
    );

    // Pinned baseline inside a 60s outage MUST return Unavailable instead of crossing the gap.
    let gapped = vec![
        build_healthy_snap(0, 10.0, 20.0),
        build_healthy_snap(1_000, 10.0, 20.0),
        build_healthy_snap(61_000, 80.0, 50.0),
        build_healthy_snap(62_000, 85.0, 55.0),
    ];
    let pinned_in_gap = IncidentReport::from_snapshots(
        &gapped,
        None,
        ReportBuildOptions {
            baseline_ms: Some(40_000),
            target_ms: Some(61_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("pinned gap");
    assert_eq!(
        pinned_in_gap.baseline.strategy,
        BaselineStrategy::Unavailable
    );
    assert!(pinned_in_gap.baseline_measurements.is_none());
}

#[test]
fn full_only_irq_psi_and_incomplete_power_avoid_fabricated_readings() {
    use baro_core::history::snapshot_pressure_score;
    use baro_core::types::{PsiMetric, Watts};

    let mut base = build_healthy_snap(10_000, 20.0, 25.0);
    base.cpu.power_w = None;
    if let Some(gpu) = base.gpus.first_mut() {
        gpu.power_w = Some(Watts::new(5.0));
    }
    let mut tgt = base.clone();
    tgt.timestamp_ms = 11_000;
    tgt.cpu.irq_psi = Some(PsiMetric {
        some_avg10: None,
        some_avg60: None,
        some_avg300: None,
        full_avg10: Percent::new(0.03),
        full_avg60: Percent::ZERO,
        full_avg300: Percent::ZERO,
    });
    let rep = IncidentReport::from_snapshots(
        &[base.clone(), tgt.clone()],
        None,
        ReportBuildOptions::default(),
    )
    .expect("irq/power report");
    let tm = rep.target_measurements.as_ref().expect("target meas");
    assert!(tm.cpu_irq_psi_some10.is_none());
    assert!(tm.cpu_irq_psi_full10.is_some());
    assert!(
        tm.total_power.is_none(),
        "GPU-only power must not be labeled total_power"
    );
    assert!(
        rep.coverage
            .unavailable_sensors
            .iter()
            .any(|s| s == "power.total_w_partial")
    );
    assert!(rep.deltas.iter().any(|d| d.metric == "power.gpu_total"));
    assert!(snapshot_pressure_score(&tgt) - snapshot_pressure_score(&base) < 0.08);
}

#[test]
fn backdated_marker_flood_priority_truncation_and_unique_export_hold() {
    let base = build_healthy_snap(10_000, 20.0, 25.0);
    let tgt = build_healthy_snap(11_000, 22.0, 26.0);

    // Backdated flood: 32 at T, 1 at T+10_001, then 31 more at T -> all 31 backdated MUST be dropped.
    let mut store = TaskMarkerStore::new();
    for i in 0..32_u32 {
        assert_eq!(
            store.ingest(TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("s").expect("s"),
                TaskId::new(format!("a-{i}")).expect("id"),
                MarkerKind::Start,
                100_000,
            )),
            MarkerIngestStatus::Accepted
        );
    }
    assert_eq!(
        store.ingest(TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("s").expect("s"),
            TaskId::new("jump").expect("id"),
            MarkerKind::Start,
            110_001,
        )),
        MarkerIngestStatus::Accepted
    );
    for i in 0..31_u32 {
        assert_eq!(
            store.ingest(TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("s").expect("s"),
                TaskId::new(format!("b-{i}")).expect("id"),
                MarkerKind::Start,
                100_000,
            )),
            MarkerIngestStatus::DroppedFloodLimit
        );
    }

    // Truncation past 64 markers preserves Fail marker and discloses truncation in text summary.
    let mut trunc_store = TaskMarkerStore::new();
    for p in 0..3_u32 {
        for i in 0..24_u32 {
            let _ = trunc_store.ingest(TaskMarker::new(
                MarkerProducer::new(format!("worker-{p}")).expect("p"),
                MarkerScope::new("run").expect("s"),
                TaskId::new(format!("st-{p}-{i}")).expect("id"),
                MarkerKind::Start,
                10_000 + u64::from(i) * 10,
            ));
        }
    }
    let _ = trunc_store.ingest(TaskMarker::new(
        MarkerProducer::new("watchdog").expect("p"),
        MarkerScope::new("run").expect("s"),
        TaskId::new("fatal-oom").expect("id"),
        MarkerKind::Fail,
        10_950,
    ));
    let trunc_rep = IncidentReport::from_snapshots(
        &[base, tgt],
        Some(&trunc_store),
        ReportBuildOptions::default(),
    )
    .expect("trunc rep");
    assert!(trunc_rep.task_markers.truncated_count > 0);
    assert!(
        trunc_rep
            .task_markers
            .markers
            .iter()
            .any(|m| m.kind == MarkerKind::Fail)
    );
    assert!(trunc_rep.render_text_summary().contains("truncated"));

    // Atomic unique export never overwrites existing file with identical timestamp.
    let dir = fresh_core_test_dir("unique-export").expect("tmp dir");
    let (p1, _) = save_incident_report_unique_in_dir(&dir, &trunc_rep).expect("save 1");
    let (p2, _) = save_incident_report_unique_in_dir(&dir, &trunc_rep).expect("save 2");
    assert_ne!(p1, p2);
    assert!(p1.is_file() && p2.is_file());
}

#[test]
fn round3_redaction_eviction_stale_source_and_unicode_apps_hold() {
    // Embedded UUIDs and opaque hex components in prefixed aliases are rejected.
    assert!(HostAlias::new("runner-550e8400-e29b-41d4-a716-446655440000").is_err());
    assert!(HostAlias::new("ci-0123456789abcdef0123456789abcdef").is_err());

    // Short punctuated IDs (`a-1`), IPv6 (`fd12:3456:789a::`), and host:port (`gpu.prod.internal:8443`) are redacted.
    let mut store = TaskMarkerStore::new();
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("build").expect("s"),
            TaskId::new("a-1").expect("id"),
            MarkerKind::Fail,
            10_000,
        )
        .with_summary(MarkerText::new("Build a-1 failed").expect("sum"), true),
    );
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("build").expect("s"),
            TaskId::new("net-2").expect("id"),
            MarkerKind::Start,
            10_500,
        )
        .with_summary(
            MarkerText::new("Saw fd12:3456:789a:: and gpu.prod.internal:8443").expect("sum"),
            true,
        ),
    );
    // Emit 70 more Start markers across spaced 10s windows so per-producer retention (64) evicts older Starts,
    // NEVER dropping the Fail marker, and disclosing eviction count in uncertainties.
    for batch in 1..=3_u64 {
        for i in 0..24_u64 {
            let _ = store.ingest(TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("build").expect("s"),
                TaskId::new(format!("st-{batch}-{i}")).expect("id"),
                MarkerKind::Start,
                10_000 + batch * 15_000 + i * 10,
            ));
        }
    }
    assert!(store.evicted_total() > 0);
    assert!(
        store
            .all_sorted()
            .iter()
            .any(|m| m.kind == MarkerKind::Fail)
    );

    // 22-char Unicode app name (> 64 UTF-8 bytes) exports and validates cleanly.
    let mut snap1 = build_healthy_snap(10_000, 15.0, 20.0);
    snap1.processes.push(ProcessSample {
        pid: Pid::new(4242).expect("pid"),
        ppid: 1,
        name: Arc::from("测试应用程序名称示例进程二十二个字符长度"),
        cmdline: Arc::from("/opt/secret/测试应用程序"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::new(12.0),
        rss: Bytes(64 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    });
    let mut snap2 = snap1.clone();
    snap2.timestamp_ms = 60_000;
    let rep = IncidentReport::from_snapshots(
        &[snap1, snap2],
        Some(&store),
        ReportBuildOptions {
            advertised_cadence_ms: Some(10_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("unicode + eviction report");
    let json = rep.to_json_pretty().expect("json");
    for secret in [
        "Build a-1 failed",
        "fd12:3456:789a::",
        "gpu.prod.internal:8443",
    ] {
        assert!(!json.contains(secret), "leaked `{secret}`");
    }
    assert!(rep.task_markers.evicted_count > 0);
    assert!(
        rep.uncertainties
            .iter()
            .any(|u| u.code == "task_markers_evicted")
    );
    assert!(rep.render_text_summary().contains("evicted"));

    // Tampered uncertainty code (`pid424242`) is rejected on offline reopen.
    let mut tampered: serde_json::Value = serde_json::from_str(&json).expect("val");
    *tampered
        .pointer_mut("/uncertainties/0/code")
        .expect("u0 code") = serde_json::json!("pid424242");
    assert!(IncidentReport::from_json_str(&tampered.to_string()).is_err());
}

#[test]
fn round3_stale_marker_file_refresh_is_disclosed_in_exported_report() {
    // Attached marker file disappearance marks store stale and discloses it in exported report.
    let dir = fresh_core_test_dir("stale-markers").expect("dir");
    let mf = dir.join("m.ndjson");
    fs::write(
        &mf,
        "{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"k1\",\"kind\":\"start\",\"timestamp_ms\":10000}\n",
    )
    .expect("write");
    let mut watched = TaskMarkerStore::new();
    let _ = watched.attach_file(mf.clone()).expect("attach");
    fs::remove_file(&mf).expect("remove");
    assert!(!watched.refresh_attached_file());
    assert!(watched.is_attached_file_stale());
    let stale_rep = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&watched),
        ReportBuildOptions::default(),
    )
    .expect("stale rep");
    assert!(stale_rep.task_markers.stale_source);
    assert!(
        stale_rep
            .uncertainties
            .iter()
            .any(|u| u.code == "task_markers_stale_source")
    );
}

#[test]
fn round3_boundary_gaps_tail_missing_slow_cadence_and_separate_source_capacity() {
    // Outage 10s..100s + requested 30s..110s MUST detect the boundary gap (not claim Complete).
    let mut frames = vec![build_healthy_snap(10_000, 10.0, 20.0)];
    for i in 0..=10_u64 {
        frames.push(build_healthy_snap(100_000 + i * 1_000, 12.0, 22.0));
    }
    let rep = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            from_ms: Some(30_000),
            to_ms: Some(110_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("boundary gap report");
    assert_ne!(rep.coverage.status, CoverageStatus::Complete);
    assert_ne!(rep.coverage.sampling_gaps.len(), 0);
    assert!(rep.coverage.expected_sample_count > rep.coverage.sample_count);

    // Requested tail past retained latest surfaces explicit uncertainty in both JSON and text summary.
    let tail_rep = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            from_ms: Some(100_000),
            to_ms: Some(160_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("tail missing report");
    assert!(tail_rep.coverage.missing_after_retention);
    assert!(
        tail_rep
            .uncertainties
            .iter()
            .any(|u| u.code == "partial_missing_after_retention")
    );
    assert!(tail_rep.render_text_summary().contains("160000"));

    // Slow advertised 10s cadence (2 samples 10s apart) produces ZERO false outages,
    // and separate source vs client capacity never fabricates `30.max(60) = 60`.
    let slow = vec![
        build_healthy_snap(10_000, 10.0, 20.0),
        build_healthy_snap(20_000, 12.0, 22.0),
    ];
    let slow_rep = IncidentReport::from_snapshots(
        &slow,
        None,
        ReportBuildOptions {
            history_capacity_frames: 900,
            source_history_capacity_frames: Some(30),
            advertised_cadence_ms: Some(10_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("slow cadence report");
    assert_eq!(slow_rep.coverage.sampling_gaps.len(), 0);
    assert_eq!(slow_rep.provenance.cadence_ms, Some(10_000));
    assert_eq!(slow_rep.provenance.history_capacity_frames, 900);
    assert_eq!(slow_rep.provenance.source_history_capacity_frames, Some(30));
    assert!(slow_rep.render_text_summary().contains("source_cap=30"));
}

#[test]
fn round4_opaque_aliases_hostports_evicted_ids_priority_and_requested_expected_coverage() {
    // Embedded hex runs and lowercase ULIDs in prefixed aliases are rejected.
    assert!(HostAlias::new("runner550e8400e29b41d4a716446655440000").is_err());
    assert!(HostAlias::new("ci-01arz3ndektsv4rrffq69g5fav").is_err());

    // Network identifiers (`fd12:3456:789a::`, `gpu.prod.internal:8443`, `build-node:8443`) survive
    // as retained markers while their approved summaries are strictly redacted.
    let mut net_store = TaskMarkerStore::new();
    for (idx, text) in [
        "Peer fd12:3456:789a:: stalled",
        "Target gpu.prod.internal:8443 timed out",
        "Connecting to build-node:8443 failed",
    ]
    .into_iter()
    .enumerate()
    {
        let _ = net_store.ingest(
            TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("net").expect("s"),
                TaskId::new(format!("net-{idx}")).expect("id"),
                MarkerKind::Fail,
                10_000 + idx as u64 * 100,
            )
            .with_summary(MarkerText::new(text).expect("sum"), true),
        );
    }
    let net_rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 10.0, 20.0),
            build_healthy_snap(11_000, 12.0, 22.0),
        ],
        Some(&net_store),
        ReportBuildOptions::default(),
    )
    .expect("net rep");
    assert_eq!(net_rep.task_markers.markers.len(), 3);
    assert!(
        net_rep
            .task_markers
            .markers
            .iter()
            .all(|m| m.text_redacted && m.approved_summary.is_none())
    );
}

#[test]
fn round4_evicted_ids_priority_and_requested_expected_coverage_hold() {
    // Evicted private task ID (`orchid-17`) still blocks later approved summary referencing it,
    // AND incoming Start cannot displace 64 retained Fail markers.
    let mut prio_store = TaskMarkerStore::new();
    let _ = prio_store.ingest(TaskMarker::new(
        MarkerProducer::new("ci").expect("p"),
        MarkerScope::new("run").expect("s"),
        TaskId::new("orchid-17").expect("id"),
        MarkerKind::Start,
        10_000,
    ));
    for batch in 1..=3_u64 {
        for i in 0..24_u64 {
            let _ = prio_store.ingest(TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("run").expect("s"),
                TaskId::new(format!("fail-{batch}-{i}")).expect("id"),
                MarkerKind::Fail,
                10_000 + batch * 15_000 + i * 10,
            ));
        }
    }
    assert_eq!(
        prio_store.ingest(TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("run").expect("s"),
            TaskId::new("late-start").expect("id"),
            MarkerKind::Start,
            80_000,
        )),
        MarkerIngestStatus::DroppedLowerPriority
    );
    let _ = prio_store.ingest(
        TaskMarker::new(
            MarkerProducer::new("other").expect("p"),
            MarkerScope::new("run").expect("s"),
            TaskId::new("check-1").expect("id"),
            MarkerKind::Fail,
            80_500,
        )
        .with_summary(
            MarkerText::new("Blocked behind orchid-17").expect("sum"),
            true,
        ),
    );
    let prio_rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 10.0, 20.0),
            build_healthy_snap(81_000, 15.0, 25.0),
        ],
        Some(&prio_store),
        ReportBuildOptions::default(),
    )
    .expect("prio rep");
    assert!(
        !prio_rep
            .to_json_pretty()
            .expect("json")
            .contains("orchid-17")
    );

    // Expected sample count covers full requested 0..=60s range (61 expected for 11 retained 1s demo frames),
    // and simulated snapshots ignore mismatched transport tick_ms (10_000 ms) in favor of 1s sim timestamps.
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let eleven = sim.preseed_history(11);
    let start_ts = eleven.first().expect("f0").timestamp_ms;
    let tail = IncidentReport::from_snapshots(
        &eleven,
        None,
        ReportBuildOptions {
            from_ms: Some(start_ts),
            to_ms: Some(start_ts + 60_000),
            advertised_cadence_ms: Some(10_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("tail rep");
    assert_eq!(tail.provenance.cadence_ms, Some(1_000));
    assert_eq!(tail.coverage.sample_count, 11);
    assert_eq!(tail.coverage.expected_sample_count, 61);
}

#[test]
fn round5_case_insensitive_opaque_digit_hosts_flood_tokens_overflow_and_empty_expected() {
    // Lowercase KSUID and digitless hex runs rejected across aliases, labels, and text.
    assert!(HostAlias::new("ci-3nrlkdvwtofvukkkjcnahgjegmu").is_err());
    assert!(HostAlias::new("runnerdeadbeefdeadbeef").is_err());

    // Digit-leading hostname with port (`3d-build:8443`) redacted while marker survives.
    let mut store = TaskMarkerStore::new();
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("build").expect("s"),
            TaskId::new("net-3d").expect("id"),
            MarkerKind::Fail,
            10_000,
        )
        .with_summary(
            MarkerText::new("Connecting to 3d-build:8443 failed").expect("sum"),
            true,
        ),
    );
    // Flood-dropped 33rd marker's task ID (`orchid-99`) still blocks another producer's summary.
    for i in 0..32_u32 {
        let _ = store.ingest(TaskMarker::new(
            MarkerProducer::new("flooder").expect("p"),
            MarkerScope::new("run").expect("s"),
            TaskId::new(format!("fl-{i}")).expect("id"),
            MarkerKind::Start,
            10_000,
        ));
    }
    assert_eq!(
        store.ingest(TaskMarker::new(
            MarkerProducer::new("flooder").expect("p"),
            MarkerScope::new("run").expect("s"),
            TaskId::new("orchid-99").expect("id"),
            MarkerKind::Start,
            10_000,
        )),
        MarkerIngestStatus::DroppedFloodLimit
    );
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("observer").expect("p"),
            MarkerScope::new("watch").expect("s"),
            TaskId::new("obs-1").expect("id"),
            MarkerKind::Fail,
            10_100,
        )
        .with_summary(
            MarkerText::new("Blocked behind orchid-99").expect("sum"),
            true,
        ),
    );

    let rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 10.0, 20.0),
            build_healthy_snap(11_000, 12.0, 22.0),
        ],
        Some(&store),
        ReportBuildOptions::default(),
    )
    .expect("round5 rep");
    let json = rep.to_json_pretty().expect("json");
    assert!(!json.contains("3d-build:8443"));
    assert!(!json.contains("orchid-99"));
    assert_eq!(
        rep.task_markers
            .markers
            .iter()
            .filter(|m| m.kind == MarkerKind::Fail)
            .count(),
        2
    );

    // Overflowing the 1,024-token private index fails closed for producer, scope, AND summary.
    let mut ovf = TaskMarkerStore::new();
    for i in 0..1_050_u64 {
        let _ = ovf.ingest(TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("build").expect("s"),
            TaskId::new(format!("ovf-tok-{i}")).expect("id"),
            MarkerKind::Start,
            10_000 + i * 500,
        ));
    }
    let ovf_rep = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&ovf),
        ReportBuildOptions {
            from_ms: Some(10_000),
            to_ms: Some(600_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("ovf rep");
    assert_ne!(ovf_rep.task_markers.markers.len(), 0);
    assert!(
        ovf_rep
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted)
    );
}

#[test]
fn round5_lower_priority_drop_empty_expected_and_sparse_sim_cadence_hold() {
    // Lower-priority drop tracked separately from eviction, empty history honors requested expected count,
    // and sparse simulated frames keep 1s simulated cadence (0s & 3s -> 4 expected, not 2).
    let mut fail_full = TaskMarkerStore::new();
    for batch in 0..4_u64 {
        for i in 0..16_u64 {
            let _ = fail_full.ingest(TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("run").expect("s"),
                TaskId::new(format!("f-{batch}-{i}")).expect("id"),
                MarkerKind::Fail,
                10_000 + batch * 15_000 + i * 10,
            ));
        }
    }
    assert_eq!(fail_full.evicted_total(), 0);
    assert_eq!(
        fail_full.ingest(TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("run").expect("s"),
            TaskId::new("low-start").expect("id"),
            MarkerKind::Start,
            90_000,
        )),
        MarkerIngestStatus::DroppedLowerPriority
    );
    assert_eq!(fail_full.evicted_total(), 0);
    assert_eq!(fail_full.dropped_lower_priority_total(), 1);

    let empty_rep = IncidentReport::from_snapshots(
        &[],
        Some(&fail_full),
        ReportBuildOptions {
            from_ms: Some(0),
            to_ms: Some(60_000),
            advertised_cadence_ms: Some(1_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("empty expected");
    assert_eq!(empty_rep.coverage.expected_sample_count, 61);
    assert_eq!(empty_rep.task_markers.evicted_count, 0);
    assert_eq!(empty_rep.task_markers.dropped_lower_priority_count, 1);
    assert!(
        empty_rep
            .render_text_summary()
            .contains("lower-priority dropped")
    );

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let four = sim.preseed_history(4);
    let sparse_sim = vec![
        four.first().expect("0").clone(),
        four.get(3).expect("3").clone(),
    ];
    let sparse_rep =
        IncidentReport::from_snapshots(&sparse_sim, None, ReportBuildOptions::default())
            .expect("sparse sim");
    assert_eq!(sparse_rep.provenance.cadence_ms, Some(1_000));
    assert_eq!(sparse_rep.coverage.sample_count, 2);
    assert_eq!(sparse_rep.coverage.expected_sample_count, 4);
}

#[test]
fn round6_nanoid_markdown_backticks_ndjson_truncation_sparse_sim_and_neutral_drop_wording() {
    // URL-safe NanoID with separators rejected.
    assert!(HostAlias::new("V1StGXR8_Z5jdHi6B-myT").is_err());

    // Markdown backtick-wrapped host:port redacted on build AND rejected on tampered offline reopen.
    let mut store = TaskMarkerStore::new();
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("build").expect("s"),
            TaskId::new("md-1").expect("id"),
            MarkerKind::Fail,
            10_000,
        )
        .with_summary(
            MarkerText::new("Connecting to `3d-build:8443` failed").expect("sum"),
            true,
        ),
    );
    let md_rep = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&store),
        ReportBuildOptions::default(),
    )
    .expect("md rep");
    let md_json = md_rep.to_json_pretty().expect("json");
    assert!(!md_json.contains("3d-build:8443"));
    let mut tampered: serde_json::Value = serde_json::from_str(&md_json).expect("val");
    let mk0 = tampered
        .pointer_mut("/task_markers/markers/0")
        .and_then(serde_json::Value::as_object_mut)
        .expect("mk0");
    let _ = mk0.insert(String::from("text_redacted"), serde_json::json!(false));
    let _ = mk0.insert(
        String::from("approved_summary"),
        serde_json::json!("Connecting to `3d-build:8443` failed"),
    );
    assert!(IncidentReport::from_json_str(&tampered.to_string()).is_err());

    // NDJSON truncation past 2,048 lines fails closed for producer, scope, and summary.
    let mut ndjson = String::new();
    for i in 0..1_024_u64 {
        let ts = 10_000 + i * 1_000;
        let _ = writeln!(
            ndjson,
            "{{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"job-{i}\",\"kind\":\"start\",\"timestamp_ms\":{ts}}}"
        );
        let summary_field = if i == 1_023 {
            ",\"summary\":\"Blocked behind orchid-extra\",\"approved_for_export\":true"
        } else {
            ""
        };
        let _ = writeln!(
            ndjson,
            "{{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"job-{i}\",\"kind\":\"finish\",\"timestamp_ms\":{}{summary_field}}}",
            ts + 500
        );
    }
    let _ = writeln!(
        ndjson,
        "{{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"orchid-extra\",\"kind\":\"start\",\"timestamp_ms\":2000000}}"
    );
    let mut trunc_store = TaskMarkerStore::new();
    let _ = trunc_store.ingest_ndjson(&ndjson);
    let trunc_rep = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&trunc_store),
        ReportBuildOptions {
            from_ms: Some(10_000),
            to_ms: Some(2_000_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("trunc ndjson rep");
    assert!(
        !trunc_rep
            .to_json_pretty()
            .expect("json")
            .contains("orchid-extra")
    );
    assert!(
        trunc_rep
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none())
    );
}

#[test]
fn round6_sparse_sim_coverage_and_neutral_lower_priority_drop_wording() {
    // Sparse simulated frames at 0s, 3s, 6s (3 observed vs 7 expected) classify as Sparse (not Complete).
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let seven = sim.preseed_history(7);
    let sparse3 = vec![
        seven.first().expect("0").clone(),
        seven.get(3).expect("3").clone(),
        seven.get(6).expect("6").clone(),
    ];
    let sparse_rep = IncidentReport::from_snapshots(&sparse3, None, ReportBuildOptions::default())
        .expect("sparse3");
    assert_eq!(sparse_rep.coverage.sample_count, 3);
    assert_eq!(sparse_rep.coverage.expected_sample_count, 7);
    assert_eq!(sparse_rep.coverage.status, CoverageStatus::Sparse);

    // Lower-priority drop uncertainty when only Finish markers retained does NOT falsely claim failures.
    let mut finish_full = TaskMarkerStore::new();
    for batch in 0..4_u64 {
        for i in 0..16_u64 {
            let _ = finish_full.ingest(TaskMarker::new(
                MarkerProducer::new("ci").expect("p"),
                MarkerScope::new("run").expect("s"),
                TaskId::new(format!("fin-{batch}-{i}")).expect("id"),
                MarkerKind::Finish,
                10_000 + batch * 15_000 + i * 10,
            ));
        }
    }
    assert_eq!(
        finish_full.ingest(TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("run").expect("s"),
            TaskId::new("late-start").expect("id"),
            MarkerKind::Start,
            90_000,
        )),
        MarkerIngestStatus::DroppedLowerPriority
    );
    let fin_rep = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&finish_full),
        ReportBuildOptions::default(),
    )
    .expect("fin rep");
    let drop_note = fin_rep
        .uncertainties
        .iter()
        .find(|u| u.code == "task_markers_lower_priority_dropped")
        .expect("drop note");
    assert!(!drop_note.summary.to_ascii_lowercase().contains("failure"));
    assert!(!drop_note.detail.to_ascii_lowercase().contains("failure"));
}

#[test]
fn round7_digitless_nanoid_k8s_endpoint_oversized_refresh_and_mid_interval_sim_window() {
    // Digitless mixed-case NanoID rejected.
    assert!(HostAlias::new("QmXrTaYp_ZkJdHiVB-wyT").is_err());

    // Two-label K8s service endpoint with port (`redis.default:6379`) redacted on build and rejected on reopen.
    let mut store = TaskMarkerStore::new();
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("build").expect("s"),
            TaskId::new("k8s-1").expect("id"),
            MarkerKind::Fail,
            10_000,
        )
        .with_summary(
            MarkerText::new("Timeout reaching `redis.default:6379`").expect("sum"),
            true,
        ),
    );
    let rep = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&store),
        ReportBuildOptions::default(),
    )
    .expect("k8s rep");
    let json = rep.to_json_pretty().expect("json");
    assert!(!json.contains("redis.default:6379"));
    let mut tampered: serde_json::Value = serde_json::from_str(&json).expect("val");
    let mk0 = tampered
        .pointer_mut("/task_markers/markers/0")
        .and_then(serde_json::Value::as_object_mut)
        .expect("mk0");
    let _ = mk0.insert(String::from("text_redacted"), serde_json::json!(false));
    let _ = mk0.insert(
        String::from("approved_summary"),
        serde_json::json!("Timeout reaching `redis.default:6379`"),
    );
    assert!(IncidentReport::from_json_str(&tampered.to_string()).is_err());

    // Oversized watched marker file refresh fails closed (producer/scope/summary all redacted) until restored.
    let dir = fresh_core_test_dir("oversized-refresh").expect("dir");
    let mf = dir.join("markers.ndjson");
    let valid_line = "{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"init-1\",\"kind\":\"start\",\"timestamp_ms\":10000,\"summary\":\"clean note\",\"approved_for_export\":true}\n";
    fs::write(&mf, valid_line).expect("write initial");
    let mut watched = TaskMarkerStore::new();
    let _ = watched.attach_file(mf.clone()).expect("attach");
    let mut huge = String::from(valid_line);
    huge.push_str(&" ".repeat(MAX_MARKER_INPUT_BYTES + 128));
    fs::write(&mf, huge).expect("write oversized");
    assert!(!watched.refresh_attached_file());
    let fail_closed = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 10.0, 20.0)],
        Some(&watched),
        ReportBuildOptions::default(),
    )
    .expect("fail closed rep");
    assert!(fail_closed.task_markers.stale_source);
    assert!(
        fail_closed
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none())
    );

    // Continuous mid-interval simulated window (`0.5s..=5.5s`) expects 5 scheduled ticks and stays Complete.
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let seven = sim.preseed_history(7);
    let t0 = seven.first().expect("0").timestamp_ms;
    let mid = IncidentReport::from_snapshots(
        &seven,
        None,
        ReportBuildOptions {
            from_ms: Some(t0 + 500),
            to_ms: Some(t0 + 5_500),
            ..ReportBuildOptions::default()
        },
    )
    .expect("mid sim window");
    assert_eq!(mid.coverage.sample_count, 5);
    assert_eq!(mid.coverage.expected_sample_count, 5);
    assert_eq!(mid.coverage.status, CoverageStatus::Complete);
}

#[test]
fn round8_nanoid_colon_prefix_and_empty_simulated_window_alignment() {
    // 1. Mixed-case NanoIDs with only 1-2 uppercase characters must still be rejected/redacted.
    for nanoid in ["Qmxrtayp_zkjdhiVb-wyt", "V1stgxr8_z5jdhi6B-myt"] {
        assert!(
            HostAlias::new(nanoid).is_err(),
            "mixed-case NanoID {nanoid} must be rejected as host alias"
        );
    }

    // 2. Colon-prefixed endpoints, IPv6, and opaque IDs must be redacted on build AND rejected on reopen,
    //    while benign colon tokens like `epoch:42` remain preserved.
    let mut store = TaskMarkerStore::new();
    for (idx, summary) in [
        "retry upstream:redis.default:6379",
        "track job:QmXrTaYp_ZkJdHiVB-wyT",
        "trace peer:2001:db8::1",
        "track id Qmxrtayp_zkjdhiVb-wyt",
        "benign phase:eval step 42",
    ]
    .into_iter()
    .enumerate()
    {
        let marker = TaskMarker::new(
            MarkerProducer::new("bench").expect("producer"),
            MarkerScope::new(format!("stage-{idx}")).expect("scope"),
            TaskId::new(format!("task-{idx}")).expect("task_id"),
            MarkerKind::Start,
            10_000 + u64::try_from(idx).unwrap_or(0) * 100,
        )
        .with_summary(MarkerText::new(summary).expect("summary"), true);
        let _ = store.ingest(marker);
    }
    let rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 15.0, 25.0),
            build_healthy_snap(10_500, 15.0, 25.0),
        ],
        Some(&store),
        ReportBuildOptions::default(),
    )
    .expect("build report");
    assert_eq!(rep.task_markers.markers.len(), 5);
    for m in rep.task_markers.markers.iter().take(4) {
        assert!(
            m.approved_summary.is_none(),
            "expected sensitive colon/NanoID summary redacted, got {:?}",
            m.approved_summary
        );
    }
    assert_eq!(
        rep.task_markers
            .markers
            .get(4)
            .and_then(|m| m.approved_summary.as_deref()),
        Some("benign phase:eval step 42")
    );
    let clean_json = rep.to_json_pretty().expect("json");
    for forbidden in [
        "upstream:redis.default:6379",
        "job:QmXrTaYp_ZkJdHiVB-wyT",
        "peer:2001:db8::1",
        "Qmxrtayp_zkjdhiVb-wyt",
        "V1stgxr8_z5jdhi6B-myt",
    ] {
        let tampered = clean_json.replace("benign phase:eval step 42", forbidden);
        assert!(
            IncidentReport::from_json_str(&tampered).is_err(),
            "tampered offline report with `{forbidden}` must fail reopen validation"
        );
    }

    // 3. Empty mid-interval simulated window (`--frames 1`, `t0+500..=t0+5500`) expects 5 scheduled ticks, not 6.
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let one = sim.preseed_history(1);
    let t0 = one.first().expect("frame 0").timestamp_ms;
    let empty_mid = IncidentReport::from_snapshots(
        &one,
        None,
        ReportBuildOptions {
            from_ms: Some(t0 + 500),
            to_ms: Some(t0 + 5_500),
            ..ReportBuildOptions::default()
        },
    )
    .expect("empty mid sim window");
    assert_eq!(empty_mid.coverage.sample_count, 0);
    assert_eq!(empty_mid.coverage.expected_sample_count, 5);
    assert_eq!(empty_mid.coverage.status, CoverageStatus::Unavailable);
}

#[test]
fn round9_punctuation_nested_colons_malformed_task_id_and_refresh_markers() {
    // 1. Punctuation-wrapped NanoIDs, nested host:port, nested credential keys, and wrapped IPv6.
    let mut store = TaskMarkerStore::new();
    let sensitive_cases = [
        "job #Qmxrtayp_zkjdhiVb-wyt failed",
        "\u{201c}V1stgxr8_z5jdhi6B-myt\u{201d}",
        "upstream:redis.default:6379:timeout",
        "db:password:samplevalue",
        "upstream:[2001:db8::1]:6379:timeout",
        "upstream:2001:db8::1:timeout",
    ];
    for (idx, summary) in sensitive_cases.iter().enumerate() {
        let marker = TaskMarker::new(
            MarkerProducer::new("bench").expect("prod"),
            MarkerScope::new(format!("case-{idx}")).expect("scope"),
            TaskId::new(format!("r9-{idx}")).expect("id"),
            MarkerKind::Start,
            10_000 + u64::try_from(idx).unwrap_or(0) * 100,
        )
        .with_summary(MarkerText::new(*summary).expect("sum"), true);
        let _ = store.ingest(marker);
    }
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("bench").expect("prod"),
            MarkerScope::new("benign").expect("scope"),
            TaskId::new("r9-ok").expect("id"),
            MarkerKind::Finish,
            10_700,
        )
        .with_summary(
            MarkerText::new("benign phase:eval 12:34:56").expect("ok"),
            true,
        ),
    );
    let rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 15.0, 25.0),
            build_healthy_snap(11_000, 18.0, 28.0),
        ],
        Some(&store),
        ReportBuildOptions::default(),
    )
    .expect("build r9 report");
    for m in rep.task_markers.markers.iter().take(sensitive_cases.len()) {
        assert!(
            m.approved_summary.is_none(),
            "expected sensitive summary redacted, got {:?}",
            m.approved_summary
        );
    }
    let clean_json = rep.to_json_pretty().expect("json");
    assert!(clean_json.contains("benign phase:eval 12:34:56"));
    for forbidden in sensitive_cases {
        let tampered = clean_json.replace("benign phase:eval 12:34:56", forbidden);
        assert!(
            IncidentReport::from_json_str(&tampered).is_err(),
            "tampered reopen with `{forbidden}` must fail"
        );
    }
}

#[test]
fn round9_malformed_marker_task_id_and_refresh_markers() {
    // 1. Malformed marker lines (e.g. 161-char summary or truncated JSON) still protect their private task_id.
    let mut malformed_store = TaskMarkerStore::new();
    let long_summary = "a".repeat(161);
    let ndjson = format!(
        "{{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"orchid-17\",\"kind\":\"start\",\"timestamp_ms\":10100,\"summary\":\"{long_summary}\",\"approved_for_export\":false}}\n\
         {{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"saffron-42\",\"summary\":\"unterminated\n\
         {{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"ok-1\",\"kind\":\"fail\",\"timestamp_ms\":10200,\"summary\":\"Blocked on orchid-17\",\"approved_for_export\":true}}\n\
         {{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"ok-2\",\"kind\":\"fail\",\"timestamp_ms\":10300,\"summary\":\"Waiting for saffron-42\",\"approved_for_export\":true}}\n"
    );
    let summary = malformed_store.ingest_ndjson(&ndjson);
    assert_eq!(summary.rejected_malformed, 2);
    assert_eq!(summary.accepted, 2);
    let mrep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 12.0, 20.0),
            build_healthy_snap(10_500, 14.0, 22.0),
        ],
        Some(&malformed_store),
        ReportBuildOptions::default(),
    )
    .expect("malformed token report");
    let mjson = mrep.to_json_pretty().expect("mjson");
    assert!(!mjson.contains("orchid-17"), "leaked orchid-17:\n{mjson}");
    assert!(!mjson.contains("saffron-42"), "leaked saffron-42:\n{mjson}");

    // 2. `refresh_markers` preserves frozen telemetry target timestamp while updating markers/uncertainties.
    let base_rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 15.0, 25.0),
            build_healthy_snap(11_000, 18.0, 28.0),
        ],
        None,
        ReportBuildOptions::default(),
    )
    .expect("base rep");
    let mut refreshed = base_rep.clone();
    let orig_ts = refreshed
        .target_measurements
        .as_ref()
        .map(|m| m.timestamp_ms);
    refreshed
        .refresh_markers(&malformed_store)
        .expect("refresh markers in place");
    assert_eq!(
        refreshed
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms),
        orig_ts
    );
    assert_eq!(refreshed.task_markers.rejected_malformed_count, 2);
    assert!(
        refreshed
            .uncertainties
            .iter()
            .any(|u| u.code == "task_marker_drops")
    );
}

#[test]
fn round10_dotted_nanoid_spaced_colon_secret_malformed_ids_and_one_sided_refresh() {
    // 1. Dotted opaque IDs and trailing-colon spaced/quoted secrets blocked on build & reopen.
    let cases = [
        "archive V1stgxr8_z5jdhi6B-myt.zip",
        "db:password: samplevalue",
        "db:password:\"samplevalue\"",
    ];
    let mut store = TaskMarkerStore::new();
    for (idx, sum) in cases.iter().enumerate() {
        let _ = store.ingest(
            TaskMarker::new(
                MarkerProducer::new("bench").expect("p"),
                MarkerScope::new(format!("r10-{idx}")).expect("s"),
                TaskId::new(format!("t10-{idx}")).expect("id"),
                MarkerKind::Start,
                10_000 + u64::try_from(idx).unwrap_or(0) * 100,
            )
            .with_summary(MarkerText::new(*sum).expect("sum"), true),
        );
    }
    let _ = store.ingest(
        TaskMarker::new(
            MarkerProducer::new("bench").expect("p"),
            MarkerScope::new("ok").expect("s"),
            TaskId::new("t10-ok").expect("id"),
            MarkerKind::Finish,
            10_400,
        )
        .with_summary(MarkerText::new("note: steady phase").expect("ok"), true),
    );
    let rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 12.0, 20.0),
            build_healthy_snap(10_500, 15.0, 22.0),
        ],
        Some(&store),
        ReportBuildOptions::default(),
    )
    .expect("r10 rep");
    for m in rep.task_markers.markers.iter().take(cases.len()) {
        assert!(m.approved_summary.is_none(), "expected redacted: {m:?}");
    }
    let json = rep.to_json_pretty().expect("json");
    assert!(json.contains("note: steady phase"));
    for forbidden in cases {
        let tampered = json.replace("note: steady phase", forbidden);
        assert!(
            IncidentReport::from_json_str(&tampered).is_err(),
            "tampered reopen with `{forbidden}` must fail"
        );
    }
}

#[test]
fn round10_numeric_or_truncated_task_id_and_one_sided_expired_refresh() {
    // 1. Numeric task_id on malformed JSON protects sibling approved summaries; truncated task_id fails closed.
    let mut num_store = TaskMarkerStore::new();
    let _ = num_store.ingest_ndjson(
        "{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":424242,\"kind\":\"start\",\"timestamp_ms\":10100}\n\
         {\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"ok-1\",\"kind\":\"fail\",\"timestamp_ms\":10200,\"summary\":\"Blocked on 424242\",\"approved_for_export\":true}\n",
    );
    let num_rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 12.0, 20.0),
            build_healthy_snap(10_500, 14.0, 22.0),
        ],
        Some(&num_store),
        ReportBuildOptions::default(),
    )
    .expect("num rep");
    assert!(!num_rep.to_json_pretty().expect("j").contains("424242"));

    let mut trunc_store = TaskMarkerStore::new();
    let _ = trunc_store.ingest_ndjson(
        "{\"task_id\":\"orchid-17\n\
         {\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"ok-2\",\"kind\":\"fail\",\"timestamp_ms\":10200,\"summary\":\"Blocked on orchid-17\",\"approved_for_export\":true}\n",
    );
    let trunc_rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 12.0, 20.0),
            build_healthy_snap(10_500, 14.0, 22.0),
        ],
        Some(&trunc_store),
        ReportBuildOptions::default(),
    )
    .expect("trunc rep");
    assert!(
        trunc_rep
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none())
    );

    // 3. One-sided expired window (`to_ms = 5_000` before retained `10_000`) selects identical markers on build and refresh.
    let mut range_store = TaskMarkerStore::new();
    let _ = range_store.ingest(TaskMarker::new(
        MarkerProducer::new("ci").expect("p"),
        MarkerScope::new("early").expect("s"),
        TaskId::new("early-1").expect("id"),
        MarkerKind::Start,
        2_000,
    ));
    let _ = range_store.ingest(TaskMarker::new(
        MarkerProducer::new("ci").expect("p"),
        MarkerScope::new("gap").expect("s"),
        TaskId::new("gap-1").expect("id"),
        MarkerKind::Fail,
        7_000,
    ));
    let mut expired = IncidentReport::from_snapshots(
        &[build_healthy_snap(10_000, 12.0, 20.0)],
        Some(&range_store),
        ReportBuildOptions {
            to_ms: Some(5_000),
            ..ReportBuildOptions::default()
        },
    )
    .expect("one-sided expired");
    let initial_ts: Vec<u64> = expired
        .task_markers
        .markers
        .iter()
        .map(|m| m.timestamp_ms)
        .collect();
    assert_eq!(initial_ts, vec![2_000]);
    expired
        .refresh_markers(&range_store)
        .expect("refresh one-sided expired");
    let refreshed_ts: Vec<u64> = expired
        .task_markers
        .markers
        .iter()
        .map(|m| m.timestamp_ms)
        .collect();
    assert_eq!(refreshed_ts, vec![2_000]);
}

#[test]
fn round11_duplicate_concat_malformed_ids_common_creds_and_deterministic_flood() {
    // 1. Concatenated, truncated-second, mid-quote concatenated, nested-object, and duplicate-key JSON lines all protect `orchid-17`.
    for malformed in [
        "{\"task_id\":\"a\"}{\"task_id\":\"orchid-17\"}",
        "{\"task_id\":\"a\"}{\"task_id\":\"orchid-17",
        "{\"task_id\":\"a{\"task_id\":\"orchid-17\"}",
        "{\"marker\":{\"task_id\":\"orchid-17\"}}",
        "{\"task_id\":\"orchid-17\",\"task_id\":\"b\"}",
        "{\"producer\":\"ci\",\"scope\":\"s\",\"task_id\":\"orchid-17\",\"task_id\":\"b\",\"kind\":\"start\",\"timestamp_ms\":10100}",
    ] {
        let mut s = TaskMarkerStore::new();
        let input = format!(
            "{malformed}\n\
             {{\"producer\":\"ci\",\"scope\":\"orchid-17\",\"task_id\":\"v1\",\"kind\":\"start\",\"timestamp_ms\":10200,\"summary\":\"ref orchid-17\",\"approved_for_export\":true}}\n"
        );
        let _ = s.ingest_ndjson(&input);
        let rep = IncidentReport::from_snapshots(
            &[
                build_healthy_snap(10_000, 10.0, 20.0),
                build_healthy_snap(10_500, 12.0, 22.0),
            ],
            Some(&s),
            ReportBuildOptions::default(),
        )
        .expect("dup/concat rep");
        assert!(
            !rep.to_json_pretty().expect("json").contains("orchid-17"),
            "leaked orchid-17 for malformed input `{malformed}`"
        );
    }
}

#[test]
fn round13_bad_utf8_and_spaced_or_camel_credentials() {
    // Invalid UTF-8 inside a JSON-like marker line must fail closed rather than lossily corrupting task_id.
    let mut utf8_bytes = Vec::new();
    utf8_bytes.extend_from_slice(b"{\"task_id\":\"orchid-17");
    utf8_bytes.push(0xff);
    utf8_bytes.extend_from_slice(b"\"}\n");
    utf8_bytes.extend_from_slice(
        b"{\"producer\":\"ci\",\"scope\":\"build\",\"task_id\":\"v2\",\"kind\":\"start\",\"timestamp_ms\":10200,\"summary\":\"ref orchid-17\",\"approved_for_export\":true}\n",
    );
    let mut bad_utf8_store = TaskMarkerStore::new();
    let _ = bad_utf8_store.ingest_ndjson_bytes(&utf8_bytes);
    let bad_utf8_rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 10.0, 20.0),
            build_healthy_snap(10_500, 12.0, 22.0),
        ],
        Some(&bad_utf8_store),
        ReportBuildOptions::default(),
    )
    .expect("bad utf8 rep");
    assert!(
        !bad_utf8_rep
            .to_json_pretty()
            .expect("json")
            .contains("orchid-17"),
        "invalid UTF-8 JSON line must fail closed and never leak orchid-17"
    );
}

const ROUND15_CRED_CASES: &[&str] = &[
    "{\"password\":\"samplevalue\"}",
    "{\"PassWord\":\"samplevalue\"}",
    "{\"DBPassword\":\"samplevalue\"}",
    "{\"DBPassWord\":\"samplevalue\"}",
    "{\"APISecret\":\"samplevalue\"}",
    "{\"clientSecret\":\"samplevalue\"}",
    "{\"signingKey\":\"samplevalue\"}",
    "{\"signing_key\":\"samplevalue\"}",
    "X-Auth-Key: samplevalue",
    "secretkey: samplevalue",
    "accesskey: samplevalue",
    "sessionkey: samplevalue",
    "clientkey: samplevalue",
    "credentials: samplevalue",
    "Password (prod): samplevalue",
    "**Password (prod)**: samplevalue",
    "Password (prod (EU)): samplevalue",
    "**Production (API key)**: samplevalue",
    "{\"Production (API key)\":\"samplevalue\"}",
    "{\"API key (prod)\":\"samplevalue\"}",
    "API key (prod): samplevalue",
    "API keys: [samplevalue, anothervalue]",
    "Access keys: samplevalue",
    "API key value: samplevalue",
    "Secret value: samplevalue",
    "Password value: samplevalue",
    "X-API-Key header: samplevalue",
    "X-API-Key header value: samplevalue",
    "`X-API-Key` header: samplevalue",
    "{\"X-API-Key header\":\"samplevalue\"}",
    "Authorization header: Basic dXNlcjpwYXNz",
    "Authorization header value: Basic dXNlcjpwYXNz",
    "Cookie header: samplevalue",
    "Password confirmation: samplevalue",
    "User name: alice",
    "Account number: 123456789012",
    "{\"API Key\":\"samplevalue\"}",
    "API key: demo-1234",
    "**Password**: samplevalue",
    "**db.password**: samplevalue",
    "`auth.token`: samplevalue",
    "{\"auth.token\":\"samplevalue\"}",
    "db.password : samplevalue",
    "access_token: samplevalue",
    "X-API-Key: samplevalue",
    "X-API-Key : samplevalue",
    "password : samplevalue",
    "{\"api-key\":\"samplevalue\"}",
    "can't log in: {\"password\":\"samplevalue\"}",
    "mysql -psamplevalue",
    "curl -I",
];

#[test]
fn round15_credential_label_variants_blocked_on_build_and_reopen() {
    let creds = ROUND15_CRED_CASES;
    let mut cred_store = TaskMarkerStore::new();
    for (idx, sum) in creds.iter().enumerate() {
        let _ = cred_store.ingest(
            TaskMarker::new(
                MarkerProducer::new(format!("bench-{}", idx / 16)).expect("p"),
                MarkerScope::new(format!("c-{idx}")).expect("s"),
                TaskId::new(format!("cid-{idx}")).expect("id"),
                MarkerKind::Start,
                10_000 + u64::try_from(idx).unwrap_or(0) * 100,
            )
            .with_summary(MarkerText::new(*sum).expect("sum"), true),
        );
    }
    let benign_ml = [
        "clean stage -3% delta",
        "tokenizer: ready",
        "tokenization: done",
        "tokens: 1024",
        "Token count: 1024",
        "User CPU: 30%",
        "Session duration: 20s",
        "Note (v2): steady phase",
        "cache key: warm",
        "user reported slow phase: ok",
    ];
    for (idx, ok_sum) in benign_ml.iter().enumerate() {
        let _ = cred_store.ingest(
            TaskMarker::new(
                MarkerProducer::new("bench-ok").expect("p"),
                MarkerScope::new(format!("ok-{idx}")).expect("s"),
                TaskId::new(format!("cid-ok-{idx}")).expect("id"),
                MarkerKind::Finish,
                16_000 + u64::try_from(idx).unwrap_or(0) * 100,
            )
            .with_summary(MarkerText::new(*ok_sum).expect("ok"), true),
        );
    }
    assert_eq!(cred_store.dropped_flood_total(), 0);
    let crep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 10.0, 20.0),
            build_healthy_snap(18_000, 12.0, 22.0),
        ],
        Some(&cred_store),
        ReportBuildOptions {
            host_alias: HostAlias::new("tokenizer-1").expect("benign ML host alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("cred rep");
    for m in crep.task_markers.markers.iter().take(creds.len()) {
        assert!(m.approved_summary.is_none(), "expected redacted: {m:?}");
    }
    let cjson = crep.to_json_pretty().expect("cjson");
    for ok_sum in benign_ml {
        assert!(cjson.contains(ok_sum), "benign ML summary `{ok_sum}` lost");
    }
    // Clean report with benign ML host alias & summaries must round-trip offline cleanly.
    let reopened_ok = IncidentReport::from_json_str(&cjson).expect("benign ML report must reopen");
    assert_eq!(reopened_ok.host_alias.as_str(), "tokenizer-1");
    for forbidden in creds {
        let mut tampered: serde_json::Value = serde_json::from_str(&cjson).expect("valid json");
        let last_idx = crep.task_markers.markers.len().saturating_sub(1);
        let target_marker = tampered
            .pointer_mut(&format!("/task_markers/markers/{last_idx}"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("ok marker obj");
        let _ = target_marker.insert(
            String::from("approved_summary"),
            serde_json::Value::String(String::from(*forbidden)),
        );
        let tampered_str = serde_json::to_string(&tampered).expect("serialize tampered");
        let err = IncidentReport::from_json_str(&tampered_str)
            .expect_err("tampered reopen must fail redaction validation");
        assert!(
            !matches!(err, baro_core::report::ReportError::Codec(_)),
            "tampered reopen for `{forbidden}` must fail redaction validation, not JSON syntax: {err}"
        );
    }
}

const QUOTED_QUALIFIER_CRED_CASES: &[&str] = &[
    "\"X-API-Key\" header: samplevalue",
    "\"Authorization\" header: Basic dXNlcjpwYXNz",
    "'X-API-Key' header: samplevalue",
    "\"API_KEY\" value: secret-123",
    "\"API key\" value: secret-123",
    "'API key' header: secret-123",
    "\"X-API-Key\" header value: samplevalue",
    "\"X-API-Key\" (prod) header: samplevalue",
    "\"X-API-Key\" header (prod): samplevalue",
    "\"Password (prod)\" header: samplevalue",
    "\"API key (prod)\" value: samplevalue",
    "\"Password\" confirmation: samplevalue",
    "\"User\" name: alice",
    "\"Account\" number: 123456789012",
    "\"User\" id: 12345",
    "\"X-API-Key\" \"header\": samplevalue",
    "\"X-API-Key\" \"header value\": samplevalue",
    "'X-API-Key' 'header value': samplevalue",
    "`X-API-Key` `header value`: samplevalue",
    "`API` key: samplevalue",
    "\u{201c}X-API-Key\u{201d} header: samplevalue",
    "\u{201c}X-API-Key\u{201d} `header (prod)`: samplevalue",
    "\"X-API-Key\" \"header (prod)\": samplevalue",
    "\"X-API-Key\" \"header (prod) value\": samplevalue",
    "\u{2018}API key\u{2019} value: secret-123",
    "can't parse \"X-API-Key\" header: samplevalue",
    "(\"X-API-Key\") header: samplevalue",
    "Password (prod) value: samplevalue",
];

const QUOTED_QUALIFIER_BENIGN_CASES: &[&str] = &[
    "\"Token count\" header: 1024",
    "'Token count' header: 1024",
    "`Token count` header: 1024",
    "\"Token count (v2)\" header: 1024",
    "\u{201c}Token count\u{201d} `header (prod)`: 1024",
    "\"Token count\" \"header (prod)\": 1024",
    "\"User CPU\" metric: 30%",
    "\"User CPU\" header: 30%",
    "\"User CPU (v2)\" value: 30%",
    "\"Session duration\" value: 20s",
    "\"cache key\" value: warm",
    "\"Note (v2)\" header: steady phase",
    "\"Task\" id: 42",
    "user \"metric name\": total",
    "user reported \"field name\": total",
    "{\"note\": \"user\", \"header\": \"ok\"}",
    "{\"note\": \"user\", \"field name\": \"total\"}",
    "can't parse \"Token count\" header: 1024",
    "user's value: 10",
    "Note (v2) value: steady phase",
];

#[test]
fn quoted_qualifier_credential_labels_blocked_and_benign_quoted_preserved() {
    let mut store = TaskMarkerStore::new();
    for (idx, sum) in QUOTED_QUALIFIER_CRED_CASES.iter().enumerate() {
        let _ = store.ingest(
            TaskMarker::new(
                MarkerProducer::new(format!("qcred-{}", idx / 16)).expect("p"),
                MarkerScope::new(format!("qc-{idx}")).expect("s"),
                TaskId::new(format!("qcid-{idx}")).expect("id"),
                MarkerKind::Start,
                10_000 + u64::try_from(idx).unwrap_or(0) * 100,
            )
            .with_summary(MarkerText::new(*sum).expect("sum"), true),
        );
    }
    for (idx, ok_sum) in QUOTED_QUALIFIER_BENIGN_CASES.iter().enumerate() {
        let _ = store.ingest(
            TaskMarker::new(
                MarkerProducer::new(format!("qbenign-{}", idx / 16)).expect("p"),
                MarkerScope::new(format!("qok-{idx}")).expect("s"),
                TaskId::new(format!("qokid-{idx}")).expect("id"),
                MarkerKind::Finish,
                14_000 + u64::try_from(idx).unwrap_or(0) * 100,
            )
            .with_summary(MarkerText::new(*ok_sum).expect("ok"), true),
        );
    }
    assert_eq!(store.dropped_flood_total(), 0);
    let rep = IncidentReport::from_snapshots(
        &[
            build_healthy_snap(10_000, 10.0, 20.0),
            build_healthy_snap(17_000, 12.0, 22.0),
        ],
        Some(&store),
        ReportBuildOptions {
            host_alias: HostAlias::new("tokenizer-1").expect("benign ML host alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("quoted qualifier report");
    assert_eq!(
        rep.task_markers.markers.len(),
        QUOTED_QUALIFIER_CRED_CASES.len() + QUOTED_QUALIFIER_BENIGN_CASES.len()
    );
    for m in rep
        .task_markers
        .markers
        .iter()
        .take(QUOTED_QUALIFIER_CRED_CASES.len())
    {
        assert!(
            m.approved_summary.is_none(),
            "expected quoted credential label redacted: {m:?}"
        );
    }
    for (m, expected) in rep
        .task_markers
        .markers
        .iter()
        .skip(QUOTED_QUALIFIER_CRED_CASES.len())
        .zip(QUOTED_QUALIFIER_BENIGN_CASES.iter())
    {
        assert_eq!(
            m.approved_summary.as_deref(),
            Some(*expected),
            "benign quoted label `{expected}` should be preserved"
        );
    }

    let json = rep.to_json_pretty().expect("quoted qualifier json");
    let reopened = IncidentReport::from_json_str(&json).expect("benign quoted report must reopen");
    assert_eq!(reopened, rep);
    for forbidden in QUOTED_QUALIFIER_CRED_CASES {
        let mut tampered: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let last_idx = rep.task_markers.markers.len().saturating_sub(1);
        let target_marker = tampered
            .pointer_mut(&format!("/task_markers/markers/{last_idx}"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("ok marker obj");
        let _ = target_marker.insert(
            String::from("approved_summary"),
            serde_json::Value::String(String::from(*forbidden)),
        );
        let tampered_str = serde_json::to_string(&tampered).expect("serialize tampered");
        let err = IncidentReport::from_json_str(&tampered_str)
            .expect_err("tampered reopen must fail redaction validation");
        assert!(
            !matches!(err, baro_core::report::ReportError::Codec(_)),
            "tampered reopen for `{forbidden}` must fail redaction validation, not JSON syntax: {err}"
        );
    }
}

#[test]
fn round11_producer_flood_eviction_tie_breaker_is_deterministic() {
    // Equal-timestamp producer eviction under MAX_TRACKED_PRODUCERS is deterministic across runs.
    let mut observed_results = Vec::new();
    for _ in 0..8 {
        let mut flood = TaskMarkerStore::new();
        for idx in 0..64_usize {
            let _ = flood.ingest(TaskMarker::new(
                MarkerProducer::new(format!("prod-{idx:02}")).expect("p"),
                MarkerScope::new("s").expect("s"),
                TaskId::new(format!("t-{idx}")).expect("id"),
                MarkerKind::Start,
                10_000,
            ));
        }
        // Advance strictly past MARKER_FLOOD_WINDOW_MS (10_000 ms -> 20_001 ms) so the tie-breaker
        // deterministically evicts `prod-00`, then fill all 64 slots at 20_001 ms so a backdated
        // `prod-00` marker is dropped while an active `prod-63` marker is still tracked.
        let _ = flood.ingest(TaskMarker::new(
            MarkerProducer::new("prod-64").expect("p"),
            MarkerScope::new("s").expect("s"),
            TaskId::new("t-64").expect("id"),
            MarkerKind::Start,
            20_001,
        ));
        let st00 = flood.ingest(TaskMarker::new(
            MarkerProducer::new("prod-00").expect("p"),
            MarkerScope::new("s").expect("s"),
            TaskId::new("t-00-late").expect("id"),
            MarkerKind::Fail,
            10_500,
        ));
        let st63 = flood.ingest(TaskMarker::new(
            MarkerProducer::new("prod-63").expect("p"),
            MarkerScope::new("s").expect("s"),
            TaskId::new("t-63-late").expect("id"),
            MarkerKind::Fail,
            10_500,
        ));
        observed_results.push((st00, st63, flood.dropped_flood_total()));
    }
    assert!(
        observed_results.windows(2).all(|w| w.first() == w.get(1)),
        "equal-timestamp producer flood eviction must be deterministic: {observed_results:?}"
    );
    assert_eq!(
        observed_results.first().copied(),
        Some((
            MarkerIngestStatus::DroppedFloodLimit,
            MarkerIngestStatus::Accepted,
            1
        )),
        "expected deterministic eviction of prod-00 leaving prod-63 tracked"
    );
}

#[test]
fn prerelease_baro_versions_validate_while_tampered_headers_fail_closed() {
    let history = HistoryStore::new(std::num::NonZeroUsize::new(16).expect("nonzero"));
    let base = IncidentReport::from_history(&history, None, ReportBuildOptions::default())
        .expect("build report with prerelease package version");

    for valid in ["0.1.0", "0.1.0-alpha.4", "1.2.3-rc.1", "0.2.0-beta"] {
        let mut mutated = base.clone();
        mutated.exported_by = format!("baro {valid}");
        mutated.provenance.baro_version = String::from(valid);
        let serialized = serde_json::to_string(&mutated).expect("serialize");
        assert!(
            IncidentReport::from_json_str(&serialized).is_ok(),
            "expected valid baro version {valid} to pass offline reopen"
        );
    }

    for invalid in [
        "0.1.0-prod.internal",
        "0.1.0-alpha.4.extra",
        "0.1.0-secretkey1234",
        "0.1.0+build.1",
        "v0.1.0",
        "",
    ] {
        let mut bad_header = base.clone();
        bad_header.exported_by = format!("baro {invalid}");
        let serialized_header = serde_json::to_string(&bad_header).expect("serialize");
        assert!(
            IncidentReport::from_json_str(&serialized_header).is_err(),
            "expected tampered exported_by version {invalid:?} to fail closed"
        );

        let mut bad_prov = base.clone();
        bad_prov.provenance.baro_version = String::from(invalid);
        let serialized_prov = serde_json::to_string(&bad_prov).expect("serialize");
        assert!(
            IncidentReport::from_json_str(&serialized_prov).is_err(),
            "expected tampered provenance.baro_version {invalid:?} to fail closed"
        );
    }
}

#[test]
fn network_incident_report_redacts_mac_derived_interface_names_and_rejects_non_preceding_pins() {
    use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkEvidence};
    use baro_core::report::BaselineStrategy;
    use baro_core::types::{HealthState, Millis};

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(12);
    let last = frames.last_mut().expect("last frame");
    let target_ts = last.timestamp_ms;
    last.network.drops_per_sec = 42;
    last.network.errs_per_sec = 5;
    last.network.evidence = Some(NetworkEvidence {
        interval: InterfaceInterval {
            interface: String::from("enx001122aabbcc"),
            kind: InterfaceKind::Ethernet,
            direction: Direction::Receive,
            drops: 42,
            errors: 5,
            packets: 400,
        },
        interval_ms: 1_000,
        age_ms: 0,
        sustained_ms: 5_000,
        health: HealthState::Pressured,
        recovering: false,
    });
    // Force network anomaly to win over other subsystems.
    last.cpu.total_pct = Percent::new(10.0);
    last.cpu.psi = None;
    last.cpu.irq_psi = None;
    last.memory.used_pct = Percent::new(25.0);
    last.memory.pressure_pct = Percent::new(5.0);
    last.memory.psi = None;
    last.storage.busy_pct = Percent::new(5.0);
    last.storage.await_ms = Millis::new(1.0);
    last.storage.psi = None;
    last.gpus.clear();

    let report = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            target_ms: Some(target_ts),
            ..ReportBuildOptions::default()
        },
    )
    .expect("network report");
    let json = report.to_json_pretty().expect("json");
    let summary = report.render_text_summary();
    assert!(
        !json.contains("enx001122aabbcc"),
        "MAC-derived interface name leaked into JSON:\n{json}"
    );
    assert!(
        !summary.contains("enx001122aabbcc"),
        "MAC-derived interface name leaked into summary:\n{summary}"
    );
    assert!(
        report
            .target_measurements
            .as_ref()
            .and_then(|m| m.anomaly_detail.as_deref())
            .is_some_and(|d| d.starts_with("Network Rx")),
        "expected redacted network diagnostic detail: {:?}",
        report.target_measurements
    );
    assert_eq!(
        IncidentReport::from_json_str(&json).expect("reopen network report"),
        report
    );

    // Non-preceding explicit pins (pin > target and pin == target) must yield Unavailable + no deltas.
    let earlier_ts = frames.get(5).expect("earlier").timestamp_ms;
    let later_ts = frames.get(9).expect("later").timestamp_ms;
    for (pin_ts, tgt_ts) in [(later_ts, earlier_ts), (earlier_ts, earlier_ts)] {
        let non_preceding = IncidentReport::from_snapshots(
            &frames,
            None,
            ReportBuildOptions {
                baseline_ms: Some(pin_ts),
                target_ms: Some(tgt_ts),
                ..ReportBuildOptions::default()
            },
        )
        .expect("non-preceding pin report");
        assert_eq!(
            non_preceding.baseline.strategy,
            BaselineStrategy::Unavailable
        );
        assert_eq!(non_preceding.baseline.selected_timestamp_ms, None);
        assert!(non_preceding.baseline_measurements.is_none());
        assert!(
            non_preceding
                .deltas
                .iter()
                .all(|d| d.baseline.is_none() && d.delta.is_none())
        );
    }
}
