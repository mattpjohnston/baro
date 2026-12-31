// REASON(2026-12-31): Integration tests construct fixture snapshots and assert verdict hierarchy directly.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;

use baro_core::explain::{
    BottleneckKind, CulpritKind, EXPLAIN_SCHEMA_ID, ExplainReport, ExplainSourceKind, VerdictScope,
    banner_verdict, build_explain_report, explain_snapshot, explain_snapshot_with_thresholds,
    format_explain_report_text, sanitize_inline_text,
};
use baro_core::lens::evaluate;
use baro_core::profiles::{LensBook, LensConfig, Profile};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    Bytes, CgroupSample, HealthState, Lens, Millis, NonNegF32, Percent, Pid, ProcessSample,
    PsiMetric, SystemSnapshot,
};

fn healthy_linux_snapshot() -> SystemSnapshot {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut snap = sim.preseed_history(120).pop().expect("healthy tick 119");
    snap.host.os_name = String::from("Linux");
    snap.host.logical_cores = 8;
    snap.cpu.total_pct = Percent::new(22.0);
    snap.cpu.run_queue_len = 2;
    snap.cpu.psi = Some(PsiMetric::new(Percent::new(0.5), Percent::ZERO));
    snap.cpu.irq_psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.memory.pressure_pct = Percent::new(10.0);
    snap.memory.psi = Some(PsiMetric::new(Percent::new(0.5), Percent::ZERO));
    snap.memory.swap_total = Bytes(8 * 1_073_741_824);
    snap.memory.swap_used = Bytes(512 * 1_048_576);
    snap.memory.swap_out_pages_per_sec = Some(0);
    snap.memory.oom_kills_delta = Some(0);
    snap.storage.busy_pct = Percent::new(12.0);
    snap.storage.await_ms = Millis::new(0.5);
    snap.storage.queue_depth = Some(NonNegF32::new(0.3));
    snap.storage.psi = Some(PsiMetric::new(Percent::new(0.2), Percent::ZERO));
    snap.storage.read_bytes_per_sec = 4 * 1_048_576;
    snap.storage.write_bytes_per_sec = 2 * 1_048_576;
    for g in &mut snap.gpus {
        g.throttled = false;
        g.vram_total = Bytes(16 * 1_073_741_824);
        g.vram_used = Bytes(4 * 1_073_741_824);
    }
    snap.cgroups.clear();
    snap
}

fn leaf_cgroup(path: &str) -> CgroupSample {
    CgroupSample {
        path: Arc::from(path),
        cpu_pct: NonNegF32::new(5.0),
        cpu_throttled_pct: None,
        memory_current: Bytes(2 * 1_073_741_824),
        memory_peak: Some(Bytes(3 * 1_073_741_824)),
        memory_psi: Some(PsiMetric::new(Percent::ZERO, Percent::ZERO)),
        io_read_bytes_per_sec: 0,
        io_write_bytes_per_sec: 0,
        oom_kills_delta: 0,
        memory_high_events_delta: 0,
        memory_max_events_delta: 0,
        is_leaf: true,
    }
}

#[test]
fn healthy_headroom_and_all_six_tiers_classify_deterministically() {
    let healthy = healthy_linux_snapshot();
    let v = explain_snapshot(&healthy);
    assert_eq!(v.kind, BottleneckKind::HealthyHeadroom);
    assert_eq!(v.scope, VerdictScope::Host);
    assert_eq!(v.state, HealthState::Healthy);
    assert!(v.one_line.starts_with("Healthy headroom · CPU 22%"));
    assert!(v.culprit.is_none());
    assert!(
        v.unknowns
            .contains(&String::from("cgroup v2 telemetry unavailable"))
    );

    // Tier 5: GPU VRAM >= 95% (Pressured) and >= 98% (Stalled) / throttled (Stalled).
    let mut gpu = healthy.clone();
    gpu.gpus[0].vram_used = Bytes((16_u64 * 1_073_741_824 * 95).div_ceil(100));
    let gv = explain_snapshot(&gpu);
    assert_eq!(gv.kind, BottleneckKind::GpuBottleneck);
    assert_eq!(gv.state, HealthState::Pressured);

    gpu.gpus[0].vram_used = Bytes((16_u64 * 1_073_741_824 * 98).div_ceil(100));
    assert_eq!(explain_snapshot(&gpu).state, HealthState::Stalled);

    let mut gpu_th = healthy.clone();
    gpu_th.gpus[0].throttled = true;
    let gtv = explain_snapshot(&gpu_th);
    assert_eq!(gtv.kind, BottleneckKind::GpuBottleneck);
    assert_eq!(gtv.state, HealthState::Stalled);
    assert!(gtv.detail.contains("throttling"));

    // Tier 4 beats tier 5: CPU PSI >= 20% wins over throttled GPU.
    let mut cpu = gpu_th.clone();
    cpu.cpu.psi = Some(PsiMetric::new(Percent::new(20.0), Percent::ZERO));
    let cv = explain_snapshot(&cpu);
    assert_eq!(cv.kind, BottleneckKind::CpuSaturation);
    assert_eq!(cv.state, HealthState::Pressured);
    assert!(cv.detail.contains("PSI 20.0% some"));

    // CPU runq > 2 * cores triggers even without PSI.
    let mut runq = healthy.clone();
    runq.cpu.psi = None;
    runq.cpu.run_queue_len = 16; // == 2 * 8 -> healthy
    assert_eq!(
        explain_snapshot(&runq).kind,
        BottleneckKind::HealthyHeadroom
    );
    runq.cpu.run_queue_len = 17; // > 2 * 8 -> Pressured
    runq.cpu.total_pct = Percent::new(85.0);
    assert_eq!(explain_snapshot(&runq).kind, BottleneckKind::CpuSaturation);
    assert_eq!(explain_snapshot(&runq).state, HealthState::Pressured);
    runq.cpu.total_pct = Percent::new(92.0);
    assert_eq!(explain_snapshot(&runq).state, HealthState::Stalled);

    // Tier 3 beats tier 4: storage saturation with write-heavy / read-heavy / mixed / idle mix.
    let mut st = cpu.clone();
    st.storage.busy_pct = Percent::new(90.0);
    st.storage.queue_depth = Some(NonNegF32::new(8.0));
    st.storage.read_bytes_per_sec = 10 * 1_048_576;
    st.storage.write_bytes_per_sec = 140 * 1_048_576;
    let sv = explain_snapshot(&st);
    assert_eq!(sv.kind, BottleneckKind::StorageSaturation);
    assert_eq!(sv.state, HealthState::Pressured);
    assert!(sv.detail.contains("write-heavy"), "got {}", sv.detail);

    st.storage.read_bytes_per_sec = 140 * 1_048_576;
    st.storage.write_bytes_per_sec = 10 * 1_048_576;
    assert!(explain_snapshot(&st).detail.contains("read-heavy"));

    st.storage.read_bytes_per_sec = 50 * 1_048_576;
    st.storage.write_bytes_per_sec = 50 * 1_048_576;
    assert!(explain_snapshot(&st).detail.contains("mixed R/W"));

    st.storage.read_bytes_per_sec = 0;
    st.storage.write_bytes_per_sec = 0;
    assert!(explain_snapshot(&st).detail.contains("idle I/O"));

    st.storage.psi = Some(PsiMetric::new(Percent::new(15.0), Percent::new(5.0)));
    assert_eq!(explain_snapshot(&st).state, HealthState::Stalled);

    // Tier 2 beats tier 3: swap >= 90% with swap_out > 0 (Pressured), memory PSI full >= 5% (Stalled).
    let mut mem = st.clone();
    mem.memory.swap_used = Bytes((8_u64 * 1_073_741_824 * 90).div_ceil(100));
    mem.memory.swap_out_pages_per_sec = Some(12);
    let mv_swap = explain_snapshot(&mem);
    assert_eq!(mv_swap.kind, BottleneckKind::MemoryPressure);
    assert_eq!(mv_swap.state, HealthState::Pressured);
    assert_eq!(mv_swap.headline, "RAM thrashing");

    mem.memory.psi = Some(PsiMetric::new(Percent::new(18.0), Percent::new(5.0)));
    let mv_psi = explain_snapshot(&mem);
    assert_eq!(mv_psi.kind, BottleneckKind::MemoryPressure);
    assert_eq!(mv_psi.state, HealthState::Stalled);
    assert_eq!(mv_psi.headline, "RAM exhaustion");

    // Tier 1 beats tier 2: OOM kill with leaf cgroup culprit.
    let mut oom = mem;
    oom.memory.oom_kills_delta = Some(1);
    let mut cg = leaf_cgroup("/user.slice/job-oom.scope");
    cg.oom_kills_delta = 1;
    oom.cgroups.push(cg);
    let ov = explain_snapshot(&oom);
    assert_eq!(ov.kind, BottleneckKind::OomKill);
    assert_eq!(ov.scope, VerdictScope::Host);
    assert_eq!(ov.state, HealthState::Stalled);
    assert!(ov.detail.contains("job-oom.scope"));
    assert_eq!(
        ov.culprit.as_ref().map(|c| c.kind),
        Some(CulpritKind::Cgroup)
    );

    // Host OOM with no cgroup marks largest RSS process without claiming it was killed.
    let mut oom_host = healthy;
    oom_host.memory.oom_kills_delta = Some(2);
    let ohv = explain_snapshot(&oom_host);
    assert_eq!(ohv.kind, BottleneckKind::OomKill);
    assert!(ohv.detail.contains("largest RSS"));
}

#[test]
fn cgroup_only_memory_and_cpu_throttling_fire_on_healthy_host() {
    let mut mem_cg = healthy_linux_snapshot();
    let mut cg = leaf_cgroup("/user.slice/build-box.scope");
    cg.memory_high_events_delta = 4;
    mem_cg.cgroups.push(cg);
    let mv = explain_snapshot(&mem_cg);
    assert_eq!(mv.kind, BottleneckKind::MemoryPressure);
    assert_eq!(mv.scope, VerdictScope::Cgroup);
    assert_eq!(mv.state, HealthState::Pressured);
    assert_eq!(mv.headline, "Cgroup memory pressure");
    assert!(mv.detail.contains("build-box.scope"));

    mem_cg.cgroups[0].memory_max_events_delta = 1;
    assert_eq!(explain_snapshot(&mem_cg).state, HealthState::Stalled);

    let mut cpu_cg = healthy_linux_snapshot();
    let mut ccg = leaf_cgroup("/user.slice/worker.scope");
    ccg.cpu_pct = NonNegF32::new(45.0);
    ccg.cpu_throttled_pct = Some(NonNegF32::new(32.0));
    cpu_cg.cgroups.push(ccg);
    let cv = explain_snapshot(&cpu_cg);
    assert_eq!(cv.kind, BottleneckKind::CpuSaturation);
    assert_eq!(cv.scope, VerdictScope::Cgroup);
    assert_eq!(cv.state, HealthState::Pressured);
    assert_eq!(cv.headline, "Cgroup CPU throttling");
    assert!(cv.detail.contains("32% throttled"));
}

#[test]
fn non_psi_fallbacks_zero_denominators_and_ansi_sanitization_hold() {
    let mut mac = healthy_linux_snapshot();
    mac.host.os_name = String::from("macOS");
    mac.host.logical_cores = 0;
    mac.cpu.per_core_pct.clear();
    mac.cpu.psi = None;
    mac.memory.psi = None;
    mac.memory.swap_total = Bytes(0);
    mac.memory.swap_used = Bytes(0);
    mac.memory.oom_kills_delta = None;
    mac.storage.psi = None;
    mac.storage.queue_depth = None;
    mac.gpus.clear();
    let mv = explain_snapshot(&mac);
    assert_eq!(mv.kind, BottleneckKind::HealthyHeadroom);
    assert!(mv.unknowns.contains(&String::from("PSI unavailable")));
    assert!(
        mv.unknowns
            .contains(&String::from("OOM counter unavailable"))
    );
    assert!(
        mv.unknowns
            .contains(&String::from("storage queue depth unavailable"))
    );
    assert!(mv.unknowns.contains(&String::from("no GPU telemetry")));

    // Non-PSI macOS memory pressure >= 82 and Windows await >= 50ms.
    mac.memory.pressure_pct = Percent::new(82.0);
    assert_eq!(explain_snapshot(&mac).kind, BottleneckKind::MemoryPressure);
    mac.memory.pressure_pct = Percent::new(10.0);
    mac.storage.await_ms = Millis::new(55.0);
    assert_eq!(
        explain_snapshot(&mac).kind,
        BottleneckKind::StorageSaturation
    );

    // Control characters and ANSI escapes never survive in one_line.
    let mut dirty = healthy_linux_snapshot();
    dirty.memory.oom_kills_delta = Some(1);
    dirty.processes.push(ProcessSample {
        pid: Pid::new(9999).expect("pid"),
        ppid: 1,
        name: Arc::from("evil\x1b[31m\n\r\tproc"),
        cmdline: Arc::from("evil"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(999 * 1_073_741_824),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    });
    let dv = explain_snapshot(&dirty);
    assert!(!dv.one_line.contains('\x1b'));
    assert!(!dv.one_line.contains('\n'));
    assert!(!dv.one_line.contains('\r'));
    assert_eq!(sanitize_inline_text("a\x1b[2J\nb\tc"), "a b c");
    assert_eq!(
        sanitize_inline_text("safe\u{202E}name\u{2066}!"),
        "safename!"
    );
}

#[test]
fn banner_verdict_and_explain_report_round_trip() {
    // Specialized ML anomaly takes priority over storage saturation at equal Stall severity.
    let mut ml = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let ml_frames = ml.preseed_history(120);
    let ml_peak = evaluate(&ml_frames[80], Lens::General);
    assert_eq!(
        banner_verdict(&ml_peak).title,
        "Possible I/O-limited GPU workload"
    );

    // Gaming stutter spike keeps Frame pacing spike.
    let mut gm = SimCollector::with_scenario(7, SimScenario::GamingStutter);
    let gm_frames = gm.preseed_history(120);
    let gm_peak = evaluate(&gm_frames[80], Lens::Gaming);
    assert_eq!(banner_verdict(&gm_peak).title, "Frame pacing spike");

    // OOM kill always beats specialized anomalies.
    let mut oom_ml = ml_frames[80].clone();
    oom_ml.memory.oom_kills_delta = Some(1);
    let oom_eval = evaluate(&oom_ml, Lens::General);
    assert_eq!(banner_verdict(&oom_eval).title, "OOM kill");

    // CPU PSI 24% hits unified 20% threshold across subsystems.cpu, health, and banner_verdict.
    let mut cpu24 = healthy_linux_snapshot();
    cpu24.cpu.psi = Some(PsiMetric::new(Percent::new(24.0), Percent::ZERO));
    let cpu24_eval = evaluate(&cpu24, Lens::General);
    assert_eq!(cpu24_eval.subsystems.cpu, HealthState::Pressured);
    assert_eq!(cpu24_eval.health, HealthState::Pressured);
    assert_eq!(banner_verdict(&cpu24_eval).title, "CPU saturation");

    // Custom lens CPU threshold (80%) suppresses the 24% verdict end-to-end across LensBook.
    let quiet_custom = explain_snapshot_with_thresholds(&cpu24, 80.0);
    assert_eq!(quiet_custom.kind, BottleneckKind::HealthyHeadroom);
    assert_eq!(quiet_custom.state, HealthState::Healthy);
    let mut custom = Profile::preset(Lens::General);
    custom.name = String::from("RelaxedCPU");
    custom.cpu_psi_warning = 80;
    let mut cfg = LensConfig::default();
    cfg.profiles.insert(0, custom);
    let book = LensBook::try_from(cfg).expect("lens book");
    let custom_eval = book.evaluate(2, &cpu24);
    assert_eq!(custom_eval.label, "RelaxedCPU");
    assert_eq!(custom_eval.subsystems.cpu, HealthState::Healthy);
    assert_eq!(custom_eval.verdict.kind, BottleneckKind::HealthyHeadroom);
    assert_eq!(custom_eval.health, HealthState::Healthy);

    // Strictly higher-severity anomaly ("High memory pressure", Stalled) beats Pressured CPU saturation.
    let mut mem_stall_cpu_press = healthy_linux_snapshot();
    mem_stall_cpu_press.memory.total = Bytes(16 * 1_073_741_824);
    mem_stall_cpu_press.memory.available = Bytes(1_073_741_824); // < 8%
    mem_stall_cpu_press.memory.psi = Some(PsiMetric::new(Percent::new(6.0), Percent::new(1.0)));
    mem_stall_cpu_press.cpu.psi = Some(PsiMetric::new(Percent::new(22.0), Percent::ZERO));
    let ms_eval = evaluate(&mem_stall_cpu_press, Lens::General);
    assert_eq!(ms_eval.verdict.kind, BottleneckKind::CpuSaturation);
    assert_eq!(ms_eval.verdict.state, HealthState::Pressured);
    assert_eq!(ms_eval.health, HealthState::Stalled);
    assert_eq!(banner_verdict(&ms_eval).title, "High memory pressure");

    // Equal-severity GPU thermal/power throttling anomaly beats CPU saturation in banner.
    let mut gpu_tie = healthy_linux_snapshot();
    gpu_tie.gpus[0].throttled = true;
    gpu_tie.cpu.psi = Some(PsiMetric::new(Percent::new(50.0), Percent::new(15.0)));
    let gt_eval = evaluate(&gpu_tie, Lens::General);
    assert_eq!(gt_eval.verdict.state, HealthState::Stalled);
    assert_eq!(
        banner_verdict(&gt_eval).title,
        "GPU thermal or power throttling"
    );

    // Stale ExplainReport sets fresh=false, appends (stale) to one_line, and records unknown.
    let stale_report = build_explain_report(
        &cpu24,
        ExplainSourceKind::LiveDaemon,
        cpu24.timestamp_ms + 25_000,
    );
    assert_eq!(stale_report.schema, EXPLAIN_SCHEMA_ID);
    assert!(stale_report.read_only);
    assert!(!stale_report.fresh);
    assert_eq!(stale_report.health, HealthState::Pressured);
    assert!(stale_report.one_line.ends_with(" (stale)"));
    assert!(
        stale_report
            .verdict
            .unknowns
            .iter()
            .any(|u| u.contains("stale"))
    );
    let json = serde_json::to_string(&stale_report).expect("serialize");
    let back: ExplainReport = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, stale_report);
    let text = format_explain_report_text(&stale_report);
    assert!(text.starts_with(&stale_report.one_line));
    assert!(text.contains("stale"));
}

#[test]
fn multi_gpu_macos_swap_unit_and_agents_one_line_parity() {
    let mut multi_gpu = healthy_linux_snapshot();
    multi_gpu.gpus[0].vram_used = Bytes((16_u64 * 1_073_741_824 * 95).div_ceil(100));
    multi_gpu.gpus[0].throttled = false;
    let mut secondary = multi_gpu.gpus[0].clone();
    secondary.index = 1;
    secondary.name = String::from("Secondary GPU");
    secondary.vram_used = Bytes(1_073_741_824);
    secondary.throttled = true;
    multi_gpu.gpus.push(secondary);
    let mgv = explain_snapshot(&multi_gpu);
    assert_eq!(mgv.kind, BottleneckKind::GpuBottleneck);
    assert_eq!(mgv.state, HealthState::Stalled);
    assert!(
        mgv.detail.contains("GPU 1 (Secondary GPU)"),
        "got {}",
        mgv.detail
    );

    // macOS pageouts_per_sec is bytes/sec, never pages/sec; must not trigger RAM thrashing.
    let mut mac_swap = healthy_linux_snapshot();
    mac_swap.host.os_name = String::from("macOS");
    mac_swap.cpu.psi = None;
    mac_swap.memory.psi = None;
    mac_swap.memory.pressure_pct = Percent::new(20.0);
    mac_swap.memory.swap_total = Bytes(16 * 1_073_741_824);
    mac_swap.memory.swap_used = Bytes(15 * 1_073_741_824);
    mac_swap.memory.swap_out_pages_per_sec = None;
    mac_swap.memory.pageouts_per_sec = Some(50_331_648);
    assert_eq!(
        explain_snapshot(&mac_swap).kind,
        BottleneckKind::HealthyHeadroom
    );

    // AgentsMemory peak (72/100 pressure) aligns report.one_line and health with TUI/GUI banner.
    let mut agents = SimCollector::with_scenario(7, SimScenario::AgentsMemory);
    let peak_agents = agents
        .preseed_history(120)
        .get(80)
        .cloned()
        .expect("tick 80");
    let report = build_explain_report(
        &peak_agents,
        ExplainSourceKind::DemoSimulation,
        peak_agents.timestamp_ms,
    );
    assert!(!report.verdict.is_bottleneck());
    assert_eq!(report.health, HealthState::Pressured);
    assert!(
        report.one_line.starts_with("High memory pressure"),
        "got {}",
        report.one_line
    );
    let rendered = format_explain_report_text(&report);
    assert!(
        rendered.starts_with("High memory pressure"),
        "got:\n{rendered}"
    );
    assert!(
        !rendered.contains("\nNote      "),
        "must not duplicate line 1:\n{rendered}"
    );
}

#[test]
fn cgroup_only_stall_flows_through_fleet_comparison_and_redacted_report() {
    use baro_core::comparison::compare;
    use baro_core::fleet::{
        FleetConnection, FleetConnectionKind, FleetHostRow, FleetPressureDomain, FleetRowInput,
        FleetState,
    };
    use baro_core::report::{HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions};
    use baro_core::types::HostId;

    let before = healthy_linux_snapshot();
    let mut after = before.clone();
    after.timestamp_ms += 1_000;
    let mut cg = leaf_cgroup("/user.slice/job-token=secret123.scope");
    cg.memory_psi = Some(PsiMetric::new(Percent::new(12.0), Percent::new(6.0)));
    cg.memory_max_events_delta = 1;
    after.cgroups.push(cg);

    let row = FleetHostRow::from_observation(FleetRowInput {
        origin_key: String::from("local"),
        label: HostId::new("linux-ml").expect("host id"),
        endpoint_fingerprint: None,
        connection: FleetConnection {
            kind: FleetConnectionKind::Local,
            transport: None,
            rtt_ms: None,
            detail: None,
        },
        snapshot: Some(&after),
        sample_age_ms: Some(0),
        stale_after_ms: 10_000,
        history_frames: Some(2),
        openable: true,
    });
    assert_eq!(row.state, FleetState::Stalled);
    assert_eq!(row.health, Some(HealthState::Stalled));
    assert_eq!(row.pressure.domain, FleetPressureDomain::Memory);
    assert_eq!(row.pressure.title, "Cgroup memory pressure");
    assert_eq!(row.pressure.compact, "Cgroup memory pressure");

    let cmp = compare(&before, &after).expect("comparison");
    assert_eq!(cmp.before_health, HealthState::Healthy);
    assert_eq!(cmp.after_health, HealthState::Stalled);
    assert_eq!(cmp.before_reason, None);
    assert_eq!(cmp.after_reason.as_deref(), Some("Cgroup memory pressure"));

    let report = IncidentReport::from_snapshots(
        &[before, after.clone()],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("ml-box-1").expect("alias"),
            requested_lens: Lens::General,
            source_kind: ReplaySourceKind::DemoSimulation,
            target_ms: Some(after.timestamp_ms),
            ..ReportBuildOptions::default()
        },
    )
    .expect("redacted incident report");
    let target = report
        .target_measurements
        .as_ref()
        .expect("target measurements");
    assert_eq!(target.health, HealthState::Stalled);
    assert_eq!(
        target.anomaly_title.as_deref(),
        Some("Cgroup memory pressure")
    );
    let detail = target.anomaly_detail.as_deref().unwrap_or_default();
    assert!(
        !detail.contains("secret123"),
        "private token must be redacted in report detail: {detail}"
    );
}

#[test]
fn fleet_domain_and_compact_match_winning_banner_in_mixed_states() {
    use baro_core::fleet::{
        FleetConnection, FleetConnectionKind, FleetHostRow, FleetPressureDomain, FleetRowInput,
    };
    use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkEvidence};
    use baro_core::types::HostId;

    let observe = |snap: &SystemSnapshot| {
        FleetHostRow::from_observation(FleetRowInput {
            origin_key: String::from("local"),
            label: HostId::new("linux-ml").expect("host id"),
            endpoint_fingerprint: None,
            connection: FleetConnection {
                kind: FleetConnectionKind::Local,
                transport: None,
                rtt_ms: None,
                detail: None,
            },
            snapshot: Some(snap),
            sample_age_ms: Some(0),
            stale_after_ms: 10_000,
            history_frames: Some(2),
            openable: true,
        })
    };

    let pressured_net = || NetworkEvidence {
        interval: InterfaceInterval {
            interface: String::from("eth0"),
            kind: InterfaceKind::Ethernet,
            direction: Direction::Receive,
            packets: 1_000,
            drops: 50,
            errors: 0,
        },
        interval_ms: 1_000,
        age_ms: 0,
        sustained_ms: 3_000,
        health: HealthState::Pressured,
        recovering: false,
    };

    // 1. Network pressured + leaf cgroup CPU throttled -> Network wins, not Cpu.
    let mut net_plus_cg_cpu = healthy_linux_snapshot();
    net_plus_cg_cpu.network.drops_per_sec = 50;
    net_plus_cg_cpu.network.evidence = Some(pressured_net());
    let mut throttled_cg = leaf_cgroup("/user.slice/worker.scope");
    throttled_cg.cpu_pct = NonNegF32::new(20.0);
    throttled_cg.cpu_throttled_pct = Some(NonNegF32::new(40.0));
    net_plus_cg_cpu.cgroups.push(throttled_cg);
    let r1 = observe(&net_plus_cg_cpu);
    assert_eq!(r1.pressure.domain, FleetPressureDomain::Network);
    assert_eq!(r1.pressure.title, "Network pressure");

    // 2. Network pressured + GPU VRAM 96% -> Network wins, not Gpu / "GPU I/O wait".
    let mut net_plus_vram = healthy_linux_snapshot();
    net_plus_vram.network.drops_per_sec = 50;
    net_plus_vram.network.evidence = Some(pressured_net());
    net_plus_vram.gpus[0].vram_used = Bytes((16_u64 * 1_073_741_824 * 96).div_ceil(100));
    net_plus_vram.gpus[0].throttled = false;
    let r2 = observe(&net_plus_vram);
    assert_eq!(r2.pressure.domain, FleetPressureDomain::Network);
    assert_eq!(r2.pressure.title, "Network pressure");

    // 3. Host CPU PSI 25% + leaf cgroup memory stall -> Memory verdict wins cleanly.
    let mut cpu_plus_cg_mem = healthy_linux_snapshot();
    cpu_plus_cg_mem.cpu.psi = Some(PsiMetric::new(Percent::new(25.0), Percent::ZERO));
    let mut mem_cg = leaf_cgroup("/user.slice/oom-risk.scope");
    mem_cg.memory_psi = Some(PsiMetric::new(Percent::new(12.0), Percent::new(6.0)));
    mem_cg.memory_max_events_delta = 1;
    cpu_plus_cg_mem.cgroups.push(mem_cg);
    let r3 = observe(&cpu_plus_cg_mem);
    assert_eq!(r3.pressure.domain, FleetPressureDomain::Memory);
    assert_eq!(r3.pressure.title, "Cgroup memory pressure");
    assert_eq!(r3.pressure.compact, "Cgroup memory pressure");

    // 4. GPU VRAM 96% without throttling -> GPU verdict shows VRAM%, never "GPU I/O wait".
    let mut vram_only = healthy_linux_snapshot();
    vram_only.gpus[0].vram_used = Bytes((16_u64 * 1_073_741_824 * 96).div_ceil(100));
    vram_only.gpus[0].throttled = false;
    let r4 = observe(&vram_only);
    assert_eq!(r4.pressure.domain, FleetPressureDomain::Gpu);
    assert_eq!(r4.pressure.compact, "GPU VRAM 96%");
}
