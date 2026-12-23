#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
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
    save_incident_report_file,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    Bytes, HostId, Lens, Millis, NonNegF32, Percent, Pid, ProcessSample, SystemSnapshot,
};

static CORE_TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_core_test_dir(tag: &str) -> std::io::Result<PathBuf> {
    let seq = CORE_TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "baro-core-report-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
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
    assert_eq!(
        m2.approved_summary.as_deref(),
        Some("epoch 4 completed slowly")
    );
    assert!(!m2.text_redacted);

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
    assert_eq!(markers.ingest(start_marker), MarkerIngestStatus::Accepted);
    assert_eq!(markers.ingest(fail_marker), MarkerIngestStatus::Accepted);
    assert_eq!(markers.ingest(clean_approved), MarkerIngestStatus::Accepted);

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
    assert_eq!(report.task_markers.markers.len(), 3);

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
    let _ = fs::remove_dir_all(&dir);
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
        if i == 3 {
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
    let _ = fs::remove_dir_all(&dir);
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
    let _ = fs::remove_dir_all(&dir);
}
