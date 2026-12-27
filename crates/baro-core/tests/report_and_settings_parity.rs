#![forbid(unsafe_code)]

use std::sync::Arc;

use baro_core::comparison::peak_pair;
use baro_core::history::HistoryStore;
use baro_core::markers::{
    MarkerKind, MarkerProducer, MarkerScope, MarkerText, TaskId, TaskMarker, TaskMarkerStore,
};
use baro_core::report::{BaselineStrategy, HostAlias, IncidentReport, ReportBuildOptions};
use baro_core::settings::DaemonSettings;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, Lens, NonNegF32, Pid, ProcessSample};

#[test]
fn ml_demo_report_preserves_io_limited_diagnosis_maps_py_scripts_and_matches_peak_baseline()
-> Result<(), Box<dyn std::error::Error>> {
    for (scenario, expected_baseline_ms) in [
        (SimScenario::MlDataloader, 1_765_320_066_000_u64),
        (SimScenario::AgentsMemory, 1_765_320_072_000_u64),
    ] {
        let mut sim = SimCollector::with_scenario(7, scenario);
        let frames = sim.preseed_history(120);

        let mut history = HistoryStore::default_five_minutes();
        for frame in &frames {
            history.push(frame.clone());
        }
        let (expected_base, expected_peak) =
            peak_pair(&history).ok_or("expected peak pair for demo scenario")?;
        let expected_base_ts = history
            .get(expected_base.index)
            .ok_or("missing baseline snapshot")?
            .timestamp_ms;
        let expected_peak_ts = history
            .get(expected_peak)
            .ok_or("missing peak snapshot")?
            .timestamp_ms;
        assert_eq!(expected_base_ts, expected_baseline_ms);
        assert_eq!(expected_base.period.sample_count, 31);

        let report = IncidentReport::from_snapshots(&frames, None, ReportBuildOptions::default())?;
        assert_eq!(report.requested_range.requested_lens, Lens::General);
        let target = report
            .target_measurements
            .as_ref()
            .ok_or("missing target measurements")?;
        assert_eq!(target.effective_lens, Lens::General);
        assert_eq!(target.timestamp_ms, expected_peak_ts);

        assert_eq!(
            report.baseline.strategy,
            BaselineStrategy::PrecedingContiguousHealthy
        );
        assert_eq!(
            report.baseline.selected_timestamp_ms,
            Some(expected_base_ts)
        );
        assert_eq!(
            report.baseline.period_start_ms,
            Some(expected_base.period.first_ms)
        );
        assert_eq!(
            report.baseline.period_end_ms,
            Some(expected_base.period.last_ms)
        );
        assert_eq!(
            report.baseline.candidate_sample_count,
            expected_base.period.sample_count
        );

        let baseline_meas = report
            .baseline_measurements
            .as_ref()
            .ok_or("missing baseline measurements")?;
        assert_eq!(baseline_meas.memory_pressure.unit, "pts");
        assert_eq!(target.memory_pressure.unit, "pts");
        let mem_pressure_delta = report
            .deltas
            .iter()
            .find(|delta| delta.metric == "memory.pressure")
            .ok_or("missing memory.pressure delta")?;
        assert_eq!(mem_pressure_delta.unit, "pts");

        let json = report.to_json_pretty()?;
        let text = report.render_text_summary();
        assert_eq!(IncidentReport::from_json_str(&json)?, report);

        if scenario == SimScenario::MlDataloader {
            assert_eq!(
                target.anomaly_title.as_deref(),
                Some("Possible I/O-limited GPU workload")
            );
            assert!(
                text.contains("Primary diagnosis: Possible I/O-limited GPU workload"),
                "unexpected summary:\n{text}"
            );
            assert!(!text.contains("Primary diagnosis: redacted"));
            assert!(
                text.contains("memory.pressure: 8.0 -> 14.0 pts (+6.0 pts)"),
                "unexpected memory.pressure line:\n{text}"
            );
            let top = report.workloads.first().ok_or("missing top workload")?;
            assert_eq!(top.application, "python-script");
            assert!(!json.contains("train_eval.py"));
            assert!(!text.contains("train_eval.py"));
        }
    }
    Ok(())
}

#[test]
fn redactor_maps_private_script_filenames_to_safe_runtime_labels_and_blocks_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(6);
    let script_cases: [(&str, &str, u32); 12] = [
        ("secret_client_payroll.py", "python-script", 9101),
        ("payroll(1).py", "python-script", 9102),
        ("客户.py", "python-script", 9103),
        (
            "very_long_private_customer_name_exceeding_sixty_four_characters_total.py",
            "python-script",
            9104,
        ),
        ("/home/alice/private/deploy.sh", "shell-script", 9105),
        ("C:\\Users\\bob\\run_secret.ps1", "powershell-script", 9106),
        ("internal_job.bat", "batch-script", 9107),
        ("ops_job.cmd", "batch-script", 9108),
        (
            "very_long_private_customer_name_exceeding_sixty_four_characters_total.env",
            "unknown-app",
            9109,
        ),
        (".py", "unknown-app", 9110),
        ("--evil-flag.py", "unknown-app", 9111),
        ("https://evil.internal/payload.py", "unknown-app", 9112),
    ];
    for frame in &mut frames {
        frame.processes.clear();
        for (idx, &(name, _, raw_pid)) in script_cases.iter().enumerate() {
            let pid = Pid::new(raw_pid).ok_or("invalid pid")?;
            frame.processes.push(ProcessSample {
                pid,
                ppid: 1,
                name: Arc::from(name),
                cmdline: Arc::from(format!("{name} --secret=hunter2")),
                cwd: Some(Arc::from("/home/alice/private")),
                session_tag: None,
                cpu_pct: NonNegF32::new(80.0 - idx as f32 * 5.0),
                rss: Bytes(256 * 1024 * 1024),
                vram: Bytes(0),
                io_bytes_per_sec: 1024 * 1024,
            });
        }
    }

    let report = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("ml-redaction-check")?,
            ..ReportBuildOptions::default()
        },
    )?;

    let apps: Vec<&str> = report
        .workloads
        .iter()
        .map(|wl| wl.application.as_str())
        .collect();
    for &(_, expected_app, _) in &script_cases {
        assert!(
            apps.contains(&expected_app),
            "expected safe runtime label `{expected_app}` in {apps:?}"
        );
    }

    let json = report.to_json_pretty()?;
    let text = report.render_text_summary();
    for secret in [
        "secret_client_payroll.py",
        "payroll(1)",
        "客户",
        "very_long_private_customer_name",
        "deploy.sh",
        "run_secret.ps1",
        "internal_job.bat",
        "ops_job.cmd",
        "evil-flag.py",
        "evil.internal",
        "payload.py",
        "/home/alice",
        "C:\\Users\\bob",
        "hunter2",
    ] {
        assert!(!json.contains(secret), "JSON leaked `{secret}`");
        assert!(!text.contains(secret), "text leaked `{secret}`");
    }
    assert_eq!(IncidentReport::from_json_str(&json)?, report);

    for forbidden_app in [
        "train_eval.py",
        "secret.py",
        "payroll(1).py",
        "客户.py",
        ".py",
        "deploy.sh",
        "run.ps1",
    ] {
        let tampered = json.replace("\"python-script\"", &format!("\"{forbidden_app}\""));
        assert!(
            IncidentReport::from_json_str(&tampered).is_err(),
            "tampered reopen with workload application `{forbidden_app}` must fail"
        );
    }
    Ok(())
}

const ADVERSARIAL_MARKERS: &[&str] = &[
    "/I/O-limited",
    "I/O-limited/secret",
    "foo/I/O-limited",
    "I/O-limited.py",
    "I/O-limited(1).py",
    "I/O-limited(1)",
    "I/O(secret)",
    "(I/O-limited)",
    "payroll(1).py",
    "payroll(1).py: failed",
    "payroll(1).py(42): failed",
    "客户.py",
    "客户.py: failed",
    "客户.py：失败",
    "💰.env",
    "$.env",
    "⚙️.py",
    "(payroll(1).py).",
    "{\"file\":\"payroll(1).py\",\"ok\":1}",
    "{\"file\":\"payroll(1).py: failed\"}",
    "/etc/passwd",
    "--I/O-limited",
];

#[test]
fn redactor_allows_io_limited_while_blocking_path_variants()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(6);
    let mut markers = TaskMarkerStore::new();
    for (idx, bad_text) in ADVERSARIAL_MARKERS.iter().enumerate() {
        let _ = markers.ingest(
            TaskMarker::new(
                MarkerProducer::new("ci")?,
                MarkerScope::new(format!("path-{idx}"))?,
                TaskId::new(format!("path-id-{idx}"))?,
                MarkerKind::Start,
                1_765_320_001_000 + idx as u64 * 100,
            )
            .with_summary(MarkerText::new(*bad_text)?, true),
        );
    }
    let _ = markers.ingest(
        TaskMarker::new(
            MarkerProducer::new("ci")?,
            MarkerScope::new("ok-io")?,
            TaskId::new("ok-io-1")?,
            MarkerKind::Finish,
            1_765_320_005_000,
        )
        .with_summary(
            MarkerText::new(
                "I/O-limited stage observed: 6.0 pts foo.rss foo.pyz baro.incident_report.v1",
            )?,
            true,
        ),
    );

    let report = IncidentReport::from_snapshots(
        &frames,
        Some(&markers),
        ReportBuildOptions {
            host_alias: HostAlias::new("ml-io-path-check")?,
            ..ReportBuildOptions::default()
        },
    )?;

    for marker in report
        .task_markers
        .markers
        .iter()
        .take(ADVERSARIAL_MARKERS.len())
    {
        assert!(
            marker.approved_summary.is_none(),
            "adversarial path marker must be redacted: {marker:?}"
        );
    }
    assert_eq!(
        report
            .task_markers
            .markers
            .last()
            .and_then(|m| m.approved_summary.as_deref()),
        Some("I/O-limited stage observed: 6.0 pts foo.rss foo.pyz baro.incident_report.v1")
    );
    let json = report.to_json_pretty()?;
    assert_eq!(IncidentReport::from_json_str(&json)?, report);

    for &forbidden_path in ADVERSARIAL_MARKERS {
        let mut tampered_val: serde_json::Value = serde_json::from_str(&json)?;
        if let Some(last_marker) = tampered_val
            .pointer_mut("/task_markers/markers")
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|arr| arr.last_mut())
            && let Some(slot) = last_marker.get_mut("approved_summary")
        {
            *slot = serde_json::json!(forbidden_path);
        }
        match IncidentReport::from_json_str(&tampered_val.to_string()) {
            Ok(_) => {
                return Err(format!("tampered reopen with `{forbidden_path}` must fail").into());
            }
            Err(err) => assert!(
                matches!(err, baro_core::report::ReportError::InvalidData(_)),
                "expected InvalidData error for `{forbidden_path}`, got: {err}"
            ),
        }
    }
    Ok(())
}

#[test]
fn redactor_handles_whitespace_scripts_and_post_truncation_suffixes()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(6);
    let long_pyz = format!("{}.pyz", "x".repeat(61));
    let long_env2 = format!("{}.env2", "a".repeat(60));
    let cases: [(&str, &str, u32); 10] = [
        ("payroll (1).py", "python-script", 9201),
        (
            "/home/alice/my scripts/payroll (1).py",
            "python-script",
            9202,
        ),
        ("my secret.env", "unknown-app", 9203),
        (&long_pyz, "unknown-app", 9204),
        (&long_env2, "unknown-app", 9205),
        ("💰.env", "unknown-app", 9206),
        ("$.env", "unknown-app", 9207),
        ("⚙️.py", "python-script", 9208),
        ("foo.rss", "foo.rss", 9209),
        ("foo.pyz", "foo.pyz", 9210),
    ];
    for frame in &mut frames {
        frame.processes.clear();
        for (idx, &(name, _, raw_pid)) in cases.iter().enumerate() {
            let pid = Pid::new(raw_pid).ok_or("invalid pid")?;
            frame.processes.push(ProcessSample {
                pid,
                ppid: 1,
                name: Arc::from(name),
                cmdline: Arc::from(format!("{name} --secret=hunter2")),
                cwd: Some(Arc::from("/home/alice/my scripts")),
                session_tag: None,
                cpu_pct: NonNegF32::new(75.0 - idx as f32 * 5.0),
                rss: Bytes(256 * 1024 * 1024),
                vram: Bytes(0),
                io_bytes_per_sec: 1024 * 1024,
            });
        }
    }

    let report = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("ml-whitespace-trunc")?,
            ..ReportBuildOptions::default()
        },
    )?;
    for wl in &report.workloads {
        assert!(
            matches!(
                wl.application.as_str(),
                "python-script" | "unknown-app" | "foo.rss" | "foo.pyz"
            ),
            "unexpected leaked workload application: {}",
            wl.application
        );
    }
    let apps: Vec<&str> = report
        .workloads
        .iter()
        .map(|wl| wl.application.as_str())
        .collect();
    assert!(apps.contains(&"python-script"));
    assert!(apps.contains(&"unknown-app"));
    assert!(apps.contains(&"foo.rss"));
    assert!(apps.contains(&"foo.pyz"));
    let json = report.to_json_pretty()?;
    for forbidden in [
        "payroll",
        "my secret",
        "xxxxx",
        "aaaaa",
        "💰",
        "$",
        "⚙️",
        "hunter2",
    ] {
        assert!(!json.contains(forbidden), "JSON leaked `{forbidden}`");
    }
    assert_eq!(IncidentReport::from_json_str(&json)?, report);
    for forbidden_app in ["💰.env", "$.env", "⚙️.py"] {
        let tampered = json.replace("\"python-script\"", &format!("\"{forbidden_app}\""));
        assert!(
            matches!(
                IncidentReport::from_json_str(&tampered),
                Err(baro_core::report::ReportError::InvalidData(_))
            ),
            "tampered reopen with `{forbidden_app}` must fail validation"
        );
    }
    Ok(())
}

#[test]
fn post_stall_single_sample_baseline_uses_preceding_period_provenance()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(120);
    let post_stall = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            target_ms: Some(1_765_320_084_000),
            ..ReportBuildOptions::default()
        },
    )?;
    assert_eq!(
        post_stall.baseline.strategy,
        BaselineStrategy::PrecedingContiguousHealthy
    );
    assert_eq!(post_stall.baseline.candidate_sample_count, 1);
    assert_eq!(
        post_stall.baseline.selected_timestamp_ms,
        Some(1_765_320_083_000)
    );
    assert_eq!(
        post_stall.baseline.rationale,
        "Short baseline: selected the sole sample in the latest preceding healthy period at 1765320083000 ms (too short for a median representative)."
    );
    assert!(
        post_stall
            .uncertainties
            .iter()
            .any(|u| u.code == "short_baseline_window")
    );
    assert!(
        !post_stall
            .uncertainties
            .iter()
            .any(|u| u.code == "insufficient_baseline_history")
    );
    assert_eq!(
        IncidentReport::from_json_str(&post_stall.to_json_pretty()?)?,
        post_stall
    );

    // Genuine 2-frame short history with no earlier samples still uses ShortHistoryEarliest.
    let two_frames = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(2);
    let earliest =
        IncidentReport::from_snapshots(&two_frames, None, ReportBuildOptions::default())?;
    assert_eq!(
        earliest.baseline.strategy,
        BaselineStrategy::ShortHistoryEarliest
    );
    assert!(
        earliest
            .uncertainties
            .iter()
            .any(|u| u.code == "insufficient_baseline_history")
    );
    assert_eq!(
        IncidentReport::from_json_str(&earliest.to_json_pretty()?)?,
        earliest
    );
    Ok(())
}

#[test]
fn report_reopen_keeps_v1_memory_pressure_percent_compatible_and_rejects_bad_units()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(120);
    let report = IncidentReport::from_snapshots(&frames, None, ReportBuildOptions::default())?;
    let json = report.to_json_pretty()?;

    let mut legacy_v1: serde_json::Value = serde_json::from_str(&json)?;
    if let Some(slot) = legacy_v1.pointer_mut("/baseline_measurements/memory_pressure/unit") {
        *slot = serde_json::json!("%");
    }
    if let Some(slot) = legacy_v1.pointer_mut("/target_measurements/memory_pressure/unit") {
        *slot = serde_json::json!("%");
    }
    if let Some(deltas) = legacy_v1
        .pointer_mut("/deltas")
        .and_then(serde_json::Value::as_array_mut)
    {
        for delta in deltas {
            if delta.pointer("/metric").and_then(serde_json::Value::as_str)
                == Some("memory.pressure")
                && let Some(unit) = delta.pointer_mut("/unit")
            {
                *unit = serde_json::json!("%");
            }
        }
    }
    let reopened_legacy = IncidentReport::from_json_str(&legacy_v1.to_string())?;
    assert_eq!(
        reopened_legacy
            .target_measurements
            .as_ref()
            .map(|m| m.memory_pressure.unit.as_str()),
        Some("%")
    );

    let mut bad_meas_unit: serde_json::Value = serde_json::from_str(&json)?;
    if let Some(slot) = bad_meas_unit.pointer_mut("/target_measurements/memory_pressure/unit") {
        *slot = serde_json::json!("MiB");
    }
    assert!(IncidentReport::from_json_str(&bad_meas_unit.to_string()).is_err());

    let mut bad_delta_unit: serde_json::Value = serde_json::from_str(&json)?;
    if let Some(deltas) = bad_delta_unit
        .pointer_mut("/deltas")
        .and_then(serde_json::Value::as_array_mut)
    {
        for delta in deltas {
            if delta.pointer("/metric").and_then(serde_json::Value::as_str)
                == Some("memory.pressure")
                && let Some(unit) = delta.pointer_mut("/unit")
            {
                *unit = serde_json::json!("MiB");
            }
        }
    }
    assert!(IncidentReport::from_json_str(&bad_delta_unit.to_string()).is_err());
    Ok(())
}

#[test]
fn short_history_and_unconstrained_notice_baselines_report_honest_provenance()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Short baseline (3 frames -> 2 preceding samples, short_history == true) uses latest
    //    sample rather than claiming a median representative.
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let three_frames = sim.preseed_history(3);
    let short_rep =
        IncidentReport::from_snapshots(&three_frames, None, ReportBuildOptions::default())?;
    assert_eq!(short_rep.baseline.candidate_sample_count, 2);
    assert_eq!(
        short_rep.baseline.selected_timestamp_ms,
        Some(three_frames.get(1).ok_or("frame 1")?.timestamp_ms)
    );
    assert!(
        short_rep.baseline.rationale.starts_with("Short baseline:"),
        "unexpected rationale: {}",
        short_rep.baseline.rationale
    );
    assert!(
        !short_rep
            .baseline
            .rationale
            .contains("Selected representative reading")
    );
    assert_eq!(
        baro_core::report::baseline_label(&short_rep.baseline),
        "Short preceding baseline"
    );
    assert_eq!(short_rep.baseline.label(), "Short preceding baseline");
    assert!(
        short_rep
            .render_text_summary()
            .contains("Short preceding baseline")
    );
    assert!(
        short_rep
            .uncertainties
            .iter()
            .any(|u| u.code == "short_baseline_window")
    );
    assert_eq!(
        IncidentReport::from_json_str(&short_rep.to_json_pretty()?)?,
        short_rep
    );

    // 2. Notice-bearing baseline period before a stall describes unconstrained samples rather
    //    than claiming contiguous healthy samples.
    let mut notice_frames =
        SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(6);
    for (idx, frame) in notice_frames.iter_mut().enumerate() {
        if idx == 3 || idx == 4 {
            frame.network.drops_per_sec = 12;
        }
        if idx == 5 {
            frame.memory.pressure_pct = baro_core::types::Percent::new(92.0);
        }
    }
    let notice_base_rep =
        IncidentReport::from_snapshots(&notice_frames, None, ReportBuildOptions::default())?;
    assert!(
        notice_base_rep.baseline.rationale.contains("unconstrained")
            && notice_base_rep.baseline.rationale.contains("Notice"),
        "expected unconstrained Notice rationale, got: {}",
        notice_base_rep.baseline.rationale
    );
    assert_eq!(
        baro_core::report::baseline_label(&notice_base_rep.baseline),
        "Preceding unconstrained period"
    );
    assert_eq!(
        notice_base_rep.baseline.label(),
        "Preceding unconstrained period"
    );
    assert!(
        notice_base_rep
            .render_text_summary()
            .contains("Preceding unconstrained period")
    );
    assert_eq!(
        IncidentReport::from_json_str(&notice_base_rep.to_json_pretty()?)?,
        notice_base_rep
    );
    Ok(())
}

#[test]
fn notice_only_report_peak_matches_history_peak_spike_index()
-> Result<(), Box<dyn std::error::Error>> {
    let mut notice_only =
        SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(5);
    if let Some(f2) = notice_only.get_mut(2) {
        f2.network.drops_per_sec = 500;
        f2.cpu.total_pct = baro_core::types::Percent::new(10.0);
    }
    if let Some(f4) = notice_only.get_mut(4) {
        f4.network.drops_per_sec = 5;
        f4.cpu.total_pct = baro_core::types::Percent::new(80.0);
    }
    let mut history = HistoryStore::default_five_minutes();
    for frame in &notice_only {
        history.push(frame.clone());
    }
    let expected_peak_idx = history
        .find_peak_spike_index()
        .ok_or("expected Notice peak")?;
    let expected_peak_ts = history
        .get(expected_peak_idx)
        .ok_or("missing peak frame")?
        .timestamp_ms;
    let notice_peak_rep =
        IncidentReport::from_snapshots(&notice_only, None, ReportBuildOptions::default())?;
    assert_eq!(
        notice_peak_rep
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms),
        Some(expected_peak_ts)
    );
    Ok(())
}

#[test]
fn daemon_settings_enforces_write_ceilings_while_allowing_legacy_deserialization()
-> Result<(), Box<dyn std::error::Error>> {
    let min = DaemonSettings::new_validated(DaemonSettings::MIN_TICK_MS, 1)?;
    assert_eq!(min.tick_ms(), DaemonSettings::MIN_TICK_MS);
    assert_eq!(min.history_frames(), 1);

    let max = DaemonSettings::new_validated(
        DaemonSettings::MAX_TICK_MS,
        DaemonSettings::MAX_HISTORY_FRAMES,
    )?;
    assert_eq!(max.tick_ms(), DaemonSettings::MAX_TICK_MS);
    assert_eq!(max.history_frames(), DaemonSettings::MAX_HISTORY_FRAMES);
    assert_eq!(DaemonSettings::MAX_HISTORY_FRAMES, 7_200);

    for (tick_ms, frames) in [
        (DaemonSettings::MIN_TICK_MS - 1, 1),
        (DaemonSettings::MAX_TICK_MS + 1, 1),
        (1_000, 0),
        (1_000, DaemonSettings::MAX_HISTORY_FRAMES + 1),
        (99_999_999, 99_999_999),
    ] {
        assert!(
            DaemonSettings::new_validated(tick_ms, frames).is_err(),
            "expected write ({tick_ms}, {frames}) to be rejected"
        );
    }

    // Previously valid legacy configs and older remote peers remain readable/deserializable
    // so show, reset, and corrective writes can recover, while validate_write rejects re-saving.
    for raw in [
        r#"{"tick_ms":120000,"history_frames":900}"#,
        r#"{"tick_ms":1000,"history_frames":100000}"#,
        r#"{"tick_ms":120000,"history_frames":100000}"#,
    ] {
        let parsed: DaemonSettings = serde_json::from_str(raw)?;
        assert!(
            parsed.validate_write().is_err(),
            "expected legacy `{raw}` to fail validate_write"
        );
    }

    // Invalid lower bounds and u64 retention overflow remain rejected on deserialization.
    for invalid_raw in [
        r#"{"tick_ms":49,"history_frames":900}"#,
        r#"{"tick_ms":1000,"history_frames":0}"#,
        r#"{"tick_ms":18446744073709551615,"history_frames":2}"#,
    ] {
        assert!(
            serde_json::from_str::<DaemonSettings>(invalid_raw).is_err(),
            "expected invalid JSON `{invalid_raw}` to be rejected"
        );
    }
    Ok(())
}
