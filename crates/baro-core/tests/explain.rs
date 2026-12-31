// REASON(2026-12-31): Integration tests construct fixture snapshots and assert verdict hierarchy directly.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;

use baro_core::explain::{
    BottleneckKind, CulpritKind, EXPLAIN_SCHEMA_ID, ExplainReport, ExplainSourceKind, VerdictScope,
    banner_verdict, build_explain_report, explain_snapshot, format_explain_report_text,
    sanitize_inline_text,
};
use baro_core::lens::evaluate;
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

    // CPU PSI 24% surfaces in banner even though lens.rs CPU_PSI_WARNING is 35%.
    let mut cpu24 = healthy_linux_snapshot();
    cpu24.cpu.psi = Some(PsiMetric::new(Percent::new(24.0), Percent::ZERO));
    let cpu24_eval = evaluate(&cpu24, Lens::General);
    assert!(cpu24_eval.anomaly.is_none());
    assert_eq!(banner_verdict(&cpu24_eval).title, "CPU saturation");

    // Stale ExplainReport sets fresh=false and appends stale-sample note.
    let stale_report = build_explain_report(
        &cpu24,
        ExplainSourceKind::LiveDaemon,
        cpu24.timestamp_ms + 25_000,
    );
    assert_eq!(stale_report.schema, EXPLAIN_SCHEMA_ID);
    assert!(stale_report.read_only);
    assert!(!stale_report.fresh);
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
    assert!(text.starts_with(&stale_report.verdict.one_line));
    assert!(text.contains("stale"));
}

#[test]
fn multi_gpu_prefers_throttled_secondary_and_text_shows_non_bottleneck_notes() {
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

    // Non-bottleneck HealthyHeadroom report with lens-level warning still surfaces Note line.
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
    assert!(report.lens_anomaly.is_some());
    let rendered = format_explain_report_text(&report);
    assert!(rendered.contains("\nNote      "), "got:\n{rendered}");
}
