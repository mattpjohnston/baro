use std::collections::VecDeque;
use std::io::{self, Cursor, Read};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use baro_core::collector::{Collector, HostSource, LocalHostSource};
use baro_core::history::{
    AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore, compact_snapshot_processes,
};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::lens::{evaluate, evaluate_gpu_health};
use baro_core::protocol::{
    DeltaDecoder, DeltaEncoder, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError, ServerMessage,
    StreamFrame, check_protocol_version, chunk_backfill_frames, encode_message, read_frame,
    read_frame_bounded, write_frame,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::theme::{BaroThemeTokens, Rgb, load_ghostty_theme_file, parse_ghostty_theme_tokens};
use baro_core::types::{
    AttentionBucket, Bytes, Celsius, HealthState, HostId, Lens, Millis, NonNegF32, Percent, Pid,
    ProcessSample, PsiMetric,
};
use baro_core::workloads::{
    PressureContext, PressureDomain, WorkloadGroup, WorkloadStabilizer, classify_historical,
    group_workloads,
};
use proptest::prelude::*;

proptest! {
    #[test]
    fn percent_new_is_always_finite_and_bounded(raw in prop::num::f32::ANY) {
        let p = Percent::new(raw);
        let val = p.value();
        prop_assert!(val.is_finite());
        prop_assert!((0.0..=100.0).contains(&val));
    }

    #[test]
    fn percent_ratio_handles_zero_denominator_and_overflow(num in any::<u64>(), den in any::<u64>()) {
        let p = Percent::from_ratio(num, den);
        prop_assert!(p.value().is_finite());
        prop_assert!((0.0..=100.0).contains(&p.value()));
        if den == 0 {
            prop_assert!(p.value().abs() < f32::EPSILON);
        }
    }

    #[test]
    fn history_store_maintains_capacity_and_monotonic_timestamps_including_u64_max(
        cap in 1usize..40,
        timestamps in prop::collection::vec(any::<u64>(), 1..120),
    ) {
        let mut sim = SimCollector::new(42);
        let base = sim.preseed_history(1).remove(0);
        let nz = NonZeroUsize::new(cap).expect("non-zero range");
        let mut store = HistoryStore::new(nz);

        for ts in timestamps {
            let mut snap = base.clone();
            snap.timestamp_ms = ts;
            store.push(snap);
            prop_assert!(store.len() <= cap);
        }

        let collected: Vec<u64> = store.iter().map(|s| s.timestamp_ms).collect();
        for pair in collected.windows(2) {
            let [earlier, later] = pair else { continue };
            prop_assert!(earlier < later, "timestamps must remain strictly monotonic");
        }
    }

    #[test]
    fn group_workloads_terminates_and_conserves_resources_even_with_cycles(
        entries in prop::collection::vec(
            (1u32..50, 0u32..50, 0.0f32..400.0, 0u64..10_000_000, prop::option::of("[a-z]{2,5}")),
            0..40,
        )
    ) {
        let mut seen = std::collections::HashSet::new();
        let samples: Vec<ProcessSample> = entries
            .into_iter()
            .filter_map(|(pid_raw, ppid, cpu, rss, session_tag)| {
                if !seen.insert(pid_raw) {
                    return None;
                }
                Some(ProcessSample {
                    pid: Pid::new(pid_raw)?,
                    ppid,
                    name: Arc::from(format!("proc_{pid_raw}")),
                    cmdline: Arc::from(format!("proc_{pid_raw} --arg")),
                    cwd: Some(Arc::from("/tmp")),
                    session_tag: session_tag.map(Arc::from),
                    cpu_pct: NonNegF32::new(cpu),
                    rss: Bytes(rss),
                    vram: Bytes(rss / 2),
                    io_bytes_per_sec: rss,
                })
            })
            .collect();

        let total_procs = samples.len();
        let total_rss: u64 = samples.iter().map(|p| p.rss.as_u64()).sum();
        let total_vram: u64 = samples.iter().map(|p| p.vram.as_u64()).sum();
        let total_cpu: f32 = samples.iter().map(|p| p.cpu_pct.value()).sum();

        let groups = group_workloads(&samples);
        let grouped_procs: usize = groups.iter().map(|g| g.proc_count).sum();
        let grouped_rss: u64 = groups.iter().map(|g| g.rss.as_u64()).sum();
        let grouped_vram: u64 = groups.iter().map(|g| g.vram.as_u64()).sum();
        let grouped_cpu: f32 = groups.iter().map(|g| g.cpu_pct.value()).sum();

        prop_assert_eq!(grouped_procs, total_procs);
        prop_assert_eq!(grouped_rss, total_rss);
        prop_assert_eq!(grouped_vram, total_vram);
        prop_assert!((grouped_cpu - total_cpu).abs() < 0.05);
    }
}

#[test]
fn celsius_rejects_out_of_range_on_json_deserialize() {
    let err: Result<Celsius, _> = serde_json::from_str("999.0");
    assert!(err.is_err());
    let ok: Celsius = serde_json::from_str("64.5").expect("valid celsius");
    assert!((ok.value() - 64.5).abs() < 0.01);
}

#[test]
fn history_index_by_timestamp_survives_eviction() {
    let mut sim = SimCollector::new(7);
    let mut store = HistoryStore::new(NonZeroUsize::new(5).expect("non-zero"));
    for frame in sim.preseed_history(8) {
        store.push(frame);
    }
    let third = store.get(2).expect("frame 2").timestamp_ms;
    assert_eq!(store.index_by_timestamp(third), Some(2));
    // Evicted earlier timestamp resolves cleanly to oldest retained frame (0).
    assert_eq!(store.index_by_timestamp(1), Some(0));
}

#[test]
fn workload_grouping_respects_generic_boundaries_and_non_shell_labels() {
    let samples = vec![
        ProcessSample {
            pid: Pid::new(10).expect("pid"),
            ppid: 1,
            name: Arc::from("rex"),
            cmdline: Arc::from("rex server"),
            cwd: Some(Arc::from("/home/matt")),
            session_tag: None,
            cpu_pct: NonNegF32::new(1.0),
            rss: Bytes(40_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
        ProcessSample {
            pid: Pid::new(20).expect("pid"),
            ppid: 10,
            name: Arc::from("bash"),
            cmdline: Arc::from("bash"),
            cwd: Some(Arc::from("/home/matt")),
            session_tag: Some(Arc::from("block-1")),
            cpu_pct: NonNegF32::new(0.5),
            rss: Bytes(4_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
        ProcessSample {
            pid: Pid::new(30).expect("pid"),
            ppid: 20,
            name: Arc::from("claude"),
            cmdline: Arc::from("claude --print"),
            cwd: Some(Arc::from("/home/matt/repos/baro")),
            session_tag: Some(Arc::from("block-1")),
            cpu_pct: NonNegF32::new(42.0),
            rss: Bytes(320_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
    ];

    let groups = group_workloads(&samples);
    let block_group = groups
        .iter()
        .find(|g| g.session_tag.as_deref() == Some("block-1"))
        .expect("block-1 group present");
    assert_eq!(block_group.label, "claude");
    assert_eq!(block_group.directory, "/home/matt/repos/baro");
    assert_eq!(block_group.proc_count, 2);
}

#[test]
fn stabilizer_hysteresis_and_hover_freeze_lock_both_order_and_bucket() {
    let make_group = |id: &str, cpu_pct: f32| WorkloadGroup {
        id: id.to_string(),
        label: id.to_string(),
        directory: String::from("~/work"),
        session_tag: None,
        proc_count: 1,
        cpu_pct: NonNegF32::new(cpu_pct),
        rss: Bytes(100 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        members: vec![],
    };

    let io_ctx = PressureContext {
        domain: PressureDomain::Io,
        total_ram: Bytes(64 * 1024 * 1024 * 1024),
    };
    let mut stab = WorkloadStabilizer::new();

    let r1 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 1.0)],
        PressureContext::default(),
    );
    assert_eq!(r1.first().expect("r1[0]").group.id, "alpha");
    assert_eq!(r1.first().expect("r1[0]").bucket, AttentionBucket::Active);
    assert_eq!(r1.get(1).expect("r1[1]").group.id, "beta");
    assert_eq!(r1.get(1).expect("r1[1]").bucket, AttentionBucket::Idle);

    // Tick 2: beta spikes for 1 tick -> hysteresis keeps it Idle.
    let r2 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        io_ctx,
    );
    let beta_r2 = r2
        .iter()
        .find(|w| w.group.id == "beta")
        .expect("beta present");
    assert_eq!(beta_r2.bucket, AttentionBucket::Idle);

    // Freeze order + buckets, then tick 3: beta stays in frozen Idle slot without jumping.
    stab.set_hover_frozen(true);
    let r3 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        io_ctx,
    );
    assert_eq!(r3.first().expect("r3[0]").group.id, "alpha");
    assert_eq!(r3.get(1).expect("r3[1]").group.id, "beta");
    assert_eq!(r3.get(1).expect("r3[1]").bucket, AttentionBucket::Idle);

    // Unfreeze: beta immediately moves to top under Pressured.
    stab.set_hover_frozen(false);
    let r4 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        io_ctx,
    );
    assert_eq!(r4.first().expect("r4[0]").group.id, "beta");
    assert_eq!(
        r4.first().expect("r4[0]").bucket,
        AttentionBucket::Pressured
    );

    // Historical stateless classification does not mutate live trackers.
    let hist = classify_historical(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        io_ctx,
    );
    assert_eq!(
        hist.first().expect("hist[0]").bucket,
        AttentionBucket::Pressured
    );
}

#[test]
fn healthy_baseline_ticks_evaluate_healthy_and_spikes_detect_correctly() {
    let mut sim = SimCollector::new(7);
    let frames = sim.preseed_history(120);

    // Healthy tick (e.g., frame 0) must evaluate Healthy despite ~65% RAM occupancy!
    let healthy_eval = evaluate(frames.first().expect("frame 0"), Lens::Auto);
    assert_eq!(healthy_eval.health, HealthState::Healthy);

    let mut store = HistoryStore::default_five_minutes();
    for frame in frames {
        store.push(frame);
    }
    let peak_idx = store.find_peak_pressure_index().expect("non-empty history");
    assert!((76..=84).contains(&peak_idx));

    let peak = store.get(peak_idx).expect("peak exists");
    let eval = evaluate(&peak, Lens::Auto);
    assert_eq!(eval.effective_lens, Lens::MlCompute);
    assert_eq!(eval.health, HealthState::Stalled);
    let anomaly = eval.anomaly.expect("stall anomaly expected");
    assert!(anomaly.title.contains("Possible I/O-limited GPU workload"));

    // Periodic spike continues past tick 119 (L2 regression).
    let later = sim.preseed_history(90);
    assert!(
        later
            .iter()
            .any(|f| evaluate(f, Lens::Auto).health == HealthState::Stalled)
    );

    // Gaming stutter scenario detects CPU-bound frame pacing spike.
    let mut gaming = SimCollector::with_scenario(1, SimScenario::GamingStutter);
    let g_frames = gaming.preseed_history(100);
    let g_healthy = evaluate(g_frames.first().expect("g0"), Lens::Auto);
    assert_eq!(g_healthy.effective_lens, Lens::Gaming);
    assert_eq!(g_healthy.health, HealthState::Healthy);
    let g_spike = evaluate(g_frames.get(80).expect("g80"), Lens::Auto);
    assert_eq!(g_spike.health, HealthState::Stalled);
    assert!(
        g_spike
            .anomaly
            .expect("gaming anomaly")
            .title
            .contains("Frame pacing spike")
    );
}

#[test]
fn standalone_io_psi_and_gpu_throttle_and_memory_rss_actor_work() {
    let mut sim = SimCollector::new(3);
    let mut snap = sim.preseed_history(1).remove(0);
    // Remove GPU VRAM so standalone storage PSI triggers.
    snap.gpus.clear();
    snap.storage.psi = Some(PsiMetric::new(Percent::new(32.0), Percent::new(8.0)));
    let io_eval = evaluate(&snap, Lens::Auto);
    assert_eq!(io_eval.health, HealthState::Stalled);
    assert_eq!(io_eval.pressure_context.domain, PressureDomain::Io);

    // GPU throttling must escalate to Stalled.
    let mut throttled_snap = sim.preseed_history(1).remove(0);
    throttled_snap.gpus.first_mut().expect("gpu").throttled = true;
    let gpu_eval = evaluate(&throttled_snap, Lens::Auto);
    assert_eq!(gpu_eval.health, HealthState::Stalled);

    // Low-CPU high-RSS workload must enter Pressured under Memory domain (M6).
    let mem_hog = WorkloadGroup {
        id: String::from("hog"),
        label: String::from("leak"),
        directory: String::from("/tmp"),
        session_tag: None,
        proc_count: 1,
        cpu_pct: NonNegF32::new(4.0),
        rss: Bytes(20 * 1024 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        members: vec![],
    };
    let hist = classify_historical(
        vec![mem_hog],
        PressureContext {
            domain: PressureDomain::Memory,
            total_ram: Bytes(64 * 1024 * 1024 * 1024),
        },
    );
    assert_eq!(
        hist.first().expect("hog").bucket,
        AttentionBucket::Pressured
    );
}

#[test]
fn history_preserves_monotonicity_across_u64_max_and_nonneg_saturates() {
    let mut sim = SimCollector::new(3);
    let base = sim.preseed_history(1).remove(0);
    let mut store = HistoryStore::new(NonZeroUsize::new(4).expect("non-zero"));

    for ts in [100_u64, u64::MAX, 50_u64, 200_u64] {
        let mut s = base.clone();
        s.timestamp_ms = ts;
        store.push(s);
    }

    let timestamps: Vec<u64> = store.iter().map(|s| s.timestamp_ms).collect();
    assert_eq!(timestamps, vec![100, u64::MAX]);
    assert_eq!(store.index_by_timestamp(u64::MAX), Some(1));
    assert_eq!(store.index_by_timestamp(50), Some(0));

    let saturated = NonNegF32::new(f32::MAX).saturating_add(NonNegF32::new(f32::MAX));
    assert_eq!(saturated.value(), f32::MAX);
}

#[test]
fn lens_resolves_agents_without_desktop_vram_hijack_and_ranks_stalls_first() {
    let mut agents = SimCollector::with_scenario(4, SimScenario::AgentsMemory);
    let frames = agents.preseed_history(5);
    let eval = evaluate(frames.first().expect("agent frame"), Lens::Auto);
    assert_eq!(eval.effective_lens, Lens::Agents);

    // Idle 2 GiB desktop GPU + IO PSI must not trigger ML dataloader starvation.
    let mut desktop = SimCollector::new(2).preseed_history(1).remove(0);
    desktop.gpus.first_mut().expect("gpu").vram_used = Bytes(2 * 1_073_741_824);
    desktop.gpus.first_mut().expect("gpu").busy_pct = Percent::new(2.0);
    desktop.storage.psi = Some(PsiMetric::new(Percent::new(30.0), Percent::new(0.0)));
    desktop.processes.clear();
    let d_eval = evaluate(&desktop, Lens::Auto);
    assert_eq!(d_eval.effective_lens, Lens::General);
    assert_eq!(d_eval.health, HealthState::Pressured);

    // Pressured memory must not hide a Stalled storage subsystem.
    let mut mixed = desktop;
    mixed.gpus.clear();
    mixed.memory.psi = Some(PsiMetric::new(Percent::new(24.0), Percent::new(0.0)));
    mixed.storage.psi = Some(PsiMetric::new(Percent::new(30.0), Percent::new(12.0)));
    let m_eval = evaluate(&mixed, Lens::Auto);
    assert_eq!(m_eval.health, HealthState::Stalled);
    assert_eq!(m_eval.pressure_context.domain, PressureDomain::Io);
    assert!(
        m_eval
            .anomaly
            .expect("stall anomaly")
            .title
            .contains("Storage I/O stall")
    );
}

#[test]
fn grouping_inherits_session_keeps_shallow_label_and_freeze_avoids_duplicate_headers() {
    let samples = vec![
        ProcessSample {
            pid: Pid::new(10).expect("pid"),
            ppid: 1,
            name: Arc::from("Hyprland"),
            cmdline: Arc::from("Hyprland"),
            cwd: Some(Arc::from("/")),
            session_tag: None,
            cpu_pct: NonNegF32::new(2.0),
            rss: Bytes(100_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
        ProcessSample {
            pid: Pid::new(20).expect("pid"),
            ppid: 10,
            name: Arc::from("claude"),
            cmdline: Arc::from("claude"),
            cwd: Some(Arc::from("/home/matt/repos/baro")),
            session_tag: Some(Arc::from("baro:agent-1")),
            cpu_pct: NonNegF32::new(5.0),
            rss: Bytes(200_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
        ProcessSample {
            pid: Pid::new(30).expect("pid"),
            ppid: 20,
            name: Arc::from("rustc"),
            cmdline: Arc::from("rustc --crate-name baro"),
            cwd: Some(Arc::from("/tmp/rustc")),
            // Simulate EACCES on child /proc/<pid>/environ while parent is tagged.
            session_tag: None,
            cpu_pct: NonNegF32::new(320.0),
            rss: Bytes(900_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
    ];

    let groups = group_workloads(&samples);
    let agent = groups
        .iter()
        .find(|g| g.session_tag.as_deref() == Some("baro:agent-1"))
        .expect("agent group merged");
    assert_eq!(agent.proc_count, 2);
    assert_eq!(agent.label, "claude");
    assert_eq!(agent.directory, "/home/matt/repos/baro");

    // Hover-frozen mode with newly arrived workload keeps bucket sequence contiguous.
    let mk = |id: &str, cpu: f32| WorkloadGroup {
        id: id.to_string(),
        label: id.to_string(),
        directory: String::from("/tmp"),
        session_tag: None,
        proc_count: 1,
        cpu_pct: NonNegF32::new(cpu),
        rss: Bytes(100_000_000),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        members: vec![],
    };
    let mut stab = WorkloadStabilizer::new();
    let _ = stab.update(vec![mk("old", 1.0)], PressureContext::default());
    stab.set_hover_frozen(true);
    let out = stab.update(
        vec![mk("old", 1.0), mk("new_hot", 50.0)],
        PressureContext::default(),
    );
    assert_eq!(out.len(), 2);
    assert_eq!(out.first().expect("first").bucket, AttentionBucket::Idle);
    assert_eq!(out.get(1).expect("second").bucket, AttentionBucket::Idle);

    // When all frozen rows are Pressured, a newly spawned 0% workload stays Idle instead of Pressured.
    let mut pressured_stab = WorkloadStabilizer::new();
    let p_ctx = PressureContext {
        domain: PressureDomain::Cpu,
        total_ram: Bytes(64 * 1024 * 1024 * 1024),
    };
    let _ = pressured_stab.update(vec![mk("hot", 250.0)], p_ctx);
    let frozen_base = pressured_stab.update(vec![mk("hot", 250.0)], p_ctx);
    assert_eq!(
        frozen_base.first().expect("hot pressured").bucket,
        AttentionBucket::Pressured
    );
    pressured_stab.set_hover_frozen(true);
    let spawned = pressured_stab.update(vec![mk("hot", 250.0), mk("idle_new", 0.0)], p_ctx);
    assert_eq!(
        spawned
            .iter()
            .find(|w| w.group.id == "idle_new")
            .expect("idle_new")
            .bucket,
        AttentionBucket::Idle
    );

    // LocalHostSource updates its host_id dynamically from polled snapshots.
    let sim = SimCollector::new(1);
    let mut src = LocalHostSource::new(HostId::localhost(), sim);
    assert_eq!(src.host_id().as_str(), "localhost");
    let snap = src.poll().expect("local host poll");
    assert_eq!(src.host_id().as_str(), snap.host.id.as_str());
}

#[test]
fn single_session_stays_auto_and_irq_contention_titles_clean() {
    let mut base = SimCollector::new(1).preseed_history(1).remove(0);
    base.gpus.clear();
    base.processes = vec![
        ProcessSample {
            pid: Pid::new(100).expect("pid"),
            ppid: 1,
            name: Arc::from("bash"),
            cmdline: Arc::from("bash"),
            cwd: None,
            session_tag: Some(Arc::from("tmux:%1")),
            cpu_pct: NonNegF32::new(1.0),
            rss: Bytes(10_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
        ProcessSample {
            pid: Pid::new(101).expect("pid"),
            ppid: 100,
            name: Arc::from("vim"),
            cmdline: Arc::from("vim"),
            cwd: None,
            session_tag: Some(Arc::from("tmux:%1")),
            cpu_pct: NonNegF32::new(2.0),
            rss: Bytes(20_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
    ];
    let one_pane = evaluate(&base, Lens::Auto);
    assert_eq!(one_pane.effective_lens, Lens::General);

    // Distinct session tags engage Agents lens.
    if let Some(p1) = base.processes.get_mut(1) {
        p1.session_tag = Some(Arc::from("tmux:%2"));
    }
    let two_panes = evaluate(&base, Lens::Auto);
    assert_eq!(two_panes.effective_lens, Lens::Agents);

    // Realistic full-only IRQ PSI checks all three CPU/IRQ contention title branches.
    base.processes.clear();
    let mut irq_psi = PsiMetric::new(Percent::ZERO, Percent::new(5.0));
    irq_psi.some_avg10 = None;
    base.cpu.psi = Some(PsiMetric::new(Percent::new(4.0), Percent::new(0.0)));
    base.cpu.irq_psi = Some(irq_psi);
    let irq_eval = evaluate(&base, Lens::Auto);
    assert_eq!(irq_eval.health, HealthState::Pressured);
    assert_eq!(
        irq_eval.anomaly.expect("irq anomaly").title,
        "Hardware IRQ contention"
    );

    if let Some(irq) = &mut base.cpu.irq_psi {
        irq.full_avg10 = Percent::new(12.0);
    }
    let irq_stall = evaluate(&base, Lens::Auto);
    assert_eq!(irq_stall.health, HealthState::Stalled);
    assert_eq!(
        irq_stall.anomaly.expect("irq stall").title,
        "Hardware IRQ contention stall"
    );

    if let Some(irq) = &mut base.cpu.irq_psi {
        irq.full_avg10 = Percent::new(5.0);
    }
    base.cpu.psi = Some(PsiMetric::new(Percent::new(40.0), Percent::new(0.0)));
    let cpu_sat = evaluate(&base, Lens::Auto);
    assert_eq!(
        cpu_sat.anomaly.expect("cpu sat").title,
        "CPU run-queue saturation"
    );
}

#[test]
fn multi_gpu_health_isolates_faults_and_ignores_parked_idle_vram() {
    let mut multi = SimCollector::new(2).preseed_history(1).remove(0);
    let gpu0 = multi.gpus.first().expect("gpu0").clone();
    let mut gpu1 = gpu0.clone();
    let mut gpu2 = gpu0.clone();
    let mut gpu3_parked = gpu0.clone();
    let mut throttled = gpu0;
    throttled.throttled = true;
    gpu1.index = 1;
    gpu1.vram_used = Bytes(8 * 1_073_741_824);
    gpu1.busy_pct = Percent::new(15.0);
    gpu2.index = 2;
    gpu2.vram_used = Bytes(100_000_000);
    gpu2.busy_pct = Percent::new(0.0);
    gpu3_parked.index = 3;
    gpu3_parked.vram_used = Bytes(8 * 1_073_741_824);
    gpu3_parked.busy_pct = Percent::new(0.0);
    multi.storage.psi = Some(PsiMetric::new(Percent::new(35.0), Percent::new(0.0)));
    multi.gpus = vec![throttled, gpu1, gpu2, gpu3_parked];
    if let Some(proc0) = multi.processes.first_mut() {
        proc0.vram = Bytes(4 * 1_073_741_824);
    }

    assert_eq!(
        evaluate_gpu_health(&multi, multi.gpus.first().expect("gpu0")),
        HealthState::Stalled
    );
    assert_eq!(
        evaluate_gpu_health(&multi, multi.gpus.get(1).expect("gpu1")),
        HealthState::Notice
    );
    assert_eq!(
        evaluate_gpu_health(&multi, multi.gpus.get(2).expect("gpu2")),
        HealthState::Healthy
    );
    assert_eq!(
        evaluate_gpu_health(&multi, multi.gpus.get(3).expect("gpu3")),
        HealthState::Healthy
    );

    // Single-GPU hosts still catch dataloader starvation via compute process VRAM when busy hits 0%.
    let mut single = multi;
    if let Some(g) = single.gpus.get(3).cloned() {
        single.gpus = vec![g];
    }
    assert_eq!(
        evaluate_gpu_health(&single, single.gpus.first().expect("single gpu")),
        HealthState::Notice
    );
    single.processes.clear();
    assert_eq!(
        evaluate_gpu_health(&single, single.gpus.first().expect("single gpu")),
        HealthState::Healthy
    );
}

#[test]
fn protocol_delta_codec_preserves_snapshots_and_backfill_orders_cleanly() {
    let mut sim = SimCollector::new(11);
    let mut frames = sim.preseed_history(6);
    // Inject execve metadata change, spawned PID, and exited PID on later frames.
    if let Some(f3) = frames.get_mut(3)
        && let Some(p0) = f3.processes.first_mut()
    {
        p0.name = Arc::from("python3-worker");
        p0.cmdline = Arc::from("python3 -m train --step 2");
    }
    if let Some(f4) = frames.get_mut(4) {
        let _ = f4.processes.pop();
    }

    let mut tx_enc = DeltaEncoder::new();
    let mut rx_dec = DeltaDecoder::new();

    // First frame must encode as Full, while subsequent frames encode as smaller Deltas.
    let mut wire = Vec::new();
    let mut first_bytes = 0_usize;
    for (idx, snap) in frames.iter().enumerate() {
        let frame = tx_enc.encode(snap);
        let msg = ServerMessage::Tick(frame.clone());
        let packet = encode_message(&msg).expect("encode msg");
        if idx == 0 {
            assert!(matches!(frame, StreamFrame::Full(_)));
            first_bytes = packet.len();
        } else {
            assert!(matches!(frame, StreamFrame::Delta(_)));
            if idx != 3 {
                assert!(
                    packet.len() < first_bytes,
                    "expected delta < full {} bytes, got {}",
                    first_bytes,
                    packet.len()
                );
            }
        }
        write_frame(&mut wire, &msg).expect("write framed msg");

        let mut expected = snap.clone();
        expected.processes.sort_by_key(|p| p.pid.get());
        let restored = rx_dec.decode(frame).expect("decode msg");
        assert_eq!(restored, expected);
    }

    // Framed reader decodes all messages in order and returns Ok(None) cleanly at EOF.
    let mut cursor = Cursor::new(wire);
    let mut read_count = 0_usize;
    while let Some(msg) = read_frame::<_, ServerMessage>(&mut cursor).expect("read framed") {
        assert!(matches!(msg, ServerMessage::Tick(_)));
        read_count += 1;
    }
    assert_eq!(read_count, frames.len());
}

#[test]
fn protocol_delta_shrinks_idle_snapshots_guards_framing_and_orders_backfill() {
    let mut sim = SimCollector::new(11);
    let frames = sim.preseed_history(6);

    // With 150 mostly-idle processes (realistic OS snapshot), steady-state deltas shrink > 4x.
    let mut big_0 = frames.first().expect("f0").clone();
    big_0.processes = (10_u32..160_u32)
        .map(|raw| ProcessSample {
            pid: Pid::new(raw).expect("pid"),
            ppid: 1,
            name: Arc::from("idle-worker-daemon"),
            cmdline: Arc::from("/usr/bin/idle-worker --config /etc/baro/worker.toml --daemon"),
            cwd: Some(Arc::from("/var/lib/idle-worker")),
            session_tag: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes(12_000_000),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        })
        .collect();
    let mut big_1 = big_0.clone();
    big_1.timestamp_ms += 1_000;
    big_1.host.uptime_secs += 1;
    if let Some(active) = big_1.processes.first_mut() {
        active.cpu_pct = NonNegF32::new(42.5);
    }
    let mut big_enc = DeltaEncoder::new();
    let full_bytes = encode_message(&ServerMessage::Tick(big_enc.encode(&big_0)))
        .expect("full")
        .len();
    let delta_bytes = encode_message(&ServerMessage::Tick(big_enc.encode(&big_1)))
        .expect("delta")
        .len();
    assert!(
        delta_bytes * 4 < full_bytes,
        "expected >4x shrinkage on 150-proc delta: full={full_bytes}, delta={delta_bytes}"
    );

    // Reject delta before baseline and oversized frame headers before allocation.
    let mut fresh_dec = DeltaDecoder::new();
    let second_delta = {
        let mut enc2 = DeltaEncoder::new();
        let _ = enc2.encode(frames.first().expect("f0"));
        enc2.encode(frames.get(1).expect("f1"))
    };
    assert_eq!(
        fresh_dec.decode(second_delta),
        Err(ProtocolError::DeltaWithoutBaseline)
    );
    let oversized = u32::try_from(MAX_FRAME_BYTES + 1)
        .expect("u32 max check")
        .to_be_bytes();
    let mut bad_cur = Cursor::new(oversized.as_slice());
    assert!(matches!(
        read_frame::<_, ServerMessage>(&mut bad_cur),
        Err(ProtocolError::FrameTooLarge(_))
    ));
    assert_eq!(PROTOCOL_VERSION, 4);

    // HistoryStore backfill returns strictly newer chronological frames.
    let mut store = HistoryStore::default_fifteen_minutes();
    for snap in &frames {
        store.push(snap.clone());
    }
    let cutoff = frames.get(2).expect("f2").timestamp_ms;
    let tail = store.backfill_since(Some(cutoff));
    assert_eq!(tail.len(), 3);
    assert_eq!(
        tail.first().expect("t0").timestamp_ms,
        frames.get(3).expect("f3").timestamp_ms
    );
}

#[test]
fn endpoint_parser_validates_schemes_blocks_ssh_injection_and_persists_registry() {
    assert!(matches!(
        Endpoint::parse("unix:///tmp/barod.sock").expect("unix"),
        Endpoint::Unix(_)
    ));
    assert!(matches!(
        Endpoint::parse("tcp://127.0.0.1:47621").expect("tcp"),
        Endpoint::Tcp { port: 47621, .. }
    ));
    let ssh = Endpoint::parse("ssh://matt@linux-ml:2222?bin=/usr/local/bin/barod").expect("ssh");
    assert_eq!(
        ssh.to_string(),
        "ssh://matt@linux-ml:2222?bin=/usr/local/bin/barod"
    );

    // Block missing schemes, SSH option injection, spaces, control chars, and shell metachars.
    for bad in [
        "",
        "linux-ml",
        "http://example.com",
        "ssh://-oProxyCommand=id",
        "ssh://user@-badhost",
        "ssh://host;whoami",
        "ssh://host with spaces",
        "tcp://127.0.0.1:0",
    ] {
        assert!(Endpoint::parse(bad).is_err(), "expected error for `{bad}`");
    }

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("linux-ml").expect("host id"),
        endpoints: vec![Endpoint::parse("unix:///tmp/ml.sock").expect("unix"), ssh],
        icon: Some(String::from("gpu")),
    });
    assert_eq!(reg.list().len(), 1);
    let json = serde_json::to_string(&reg).expect("serialize registry");
    let decoded: HostRegistry = serde_json::from_str(&json).expect("deserialize registry");
    assert_eq!(decoded, reg);
    assert!(reg.remove("linux-ml"));
    assert_eq!(reg.list(), []);
}

struct ScriptedReader {
    steps: VecDeque<io::Result<Vec<u8>>>,
}

impl Read for ScriptedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(step) = self.steps.pop_front() else {
            return Ok(0);
        };
        let bytes = step?;
        let n = bytes.len().min(buf.len());
        if let (Some(dst), Some(src)) = (buf.get_mut(..n), bytes.get(..n)) {
            dst.copy_from_slice(src);
        }
        if bytes.len() > n
            && let Some(rest) = bytes.get(n..)
        {
            self.steps.push_front(Ok(rest.to_vec()));
        }
        Ok(n)
    }
}

#[test]
fn host_id_and_endpoint_deserialization_reject_injection_and_malformed_ipv6() {
    // L1: Reject control chars and ANSI escape sequences in HostId API and serde boundary.
    assert!(HostId::new("good-host-01").is_ok());
    for bad_id in ["bad\nhost", "evil\x1b[31mred", "null\0byte", "   "] {
        assert!(
            HostId::new(bad_id).is_err(),
            "expected error for {bad_id:?}"
        );
        let bad_json = serde_json::to_string(bad_id).expect("json str");
        assert!(serde_json::from_str::<HostId>(&bad_json).is_err());
    }

    // C2: Malicious hosts.json payloads must fail Endpoint::Deserialize validation.
    for malicious_json in [
        r#"{"Unix":""}"#,
        r#"{"Tcp":{"host":"127.0.0.1","port":0}}"#,
        r#"{"Ssh":{"target":"-oProxyCommand=id","port":null,"remote_bin":null}}"#,
        r#"{"Ssh":{"target":"matt@linux-ml","port":22,"remote_bin":"barod; touch /tmp/pwn #"}}"#,
        r#"{"Ssh":{"target":"matt@linux-ml","port":22,"remote_bin":"--help"}}"#,
    ] {
        assert!(
            serde_json::from_str::<Endpoint>(malicious_json).is_err(),
            "expected deserialize rejection for {malicious_json}"
        );
    }

    // L4: SSH IPv6 bracket handling unbrackets target while keeping bracketed Display round-trip.
    let v6 = Endpoint::parse("ssh://[::1]:2222").expect("ipv6 ssh");
    assert_eq!(
        v6,
        Endpoint::Ssh {
            target: String::from("::1"),
            port: Some(2222),
            remote_bin: None
        }
    );
    assert_eq!(v6.to_string(), "ssh://[::1]:2222");
    assert_eq!(Endpoint::parse(&v6.to_string()).expect("roundtrip"), v6);

    let v6_user = Endpoint::parse("ssh://ops@[2001:db8::1]").expect("user ipv6");
    assert_eq!(
        v6_user,
        Endpoint::Ssh {
            target: String::from("ops@2001:db8::1"),
            port: None,
            remote_bin: None
        }
    );
    assert_eq!(v6_user.to_string(), "ssh://ops@[2001:db8::1]");
    assert_eq!(
        Endpoint::parse(&v6_user.to_string()).expect("roundtrip user v6"),
        v6_user
    );
    for bad_ssh in ["ssh://a:b:c", "ssh://[::1]extra", "ssh://user:pass@host"] {
        assert!(
            Endpoint::parse(bad_ssh).is_err(),
            "expected error for {bad_ssh}"
        );
    }
}

#[test]
fn protocol_bounded_frame_reads_handle_timeouts_and_stalls() {
    // H1: Boundary timeout returns TimedOut immediately, while mid-header / mid-body recover or abort cleanly.
    let mut boundary_reader = ScriptedReader {
        steps: VecDeque::from([Err(io::Error::new(io::ErrorKind::TimedOut, "idle"))]),
    };
    assert_eq!(
        read_frame_bounded::<_, ServerMessage>(
            &mut boundary_reader,
            Duration::from_millis(50),
            None
        ),
        Err(ProtocolError::TimedOut)
    );

    let mut partial_eof = ScriptedReader {
        steps: VecDeque::from([Ok(vec![0, 0])]),
    };
    assert_eq!(
        read_frame_bounded::<_, ServerMessage>(&mut partial_eof, Duration::from_millis(50), None),
        Err(ProtocolError::UnexpectedEof)
    );

    // Partial header stall hits deadline instead of looping forever.
    let mut header_stall = ScriptedReader {
        steps: VecDeque::from(vec![
            Ok(vec![0, 0]),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stalled")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stalled")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stalled")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stalled")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stalled")),
        ]),
    };
    assert!(matches!(
        read_frame_bounded::<_, ServerMessage>(&mut header_stall, Duration::from_millis(12), None),
        Err(ProtocolError::Io(_))
    ));

    // Partial header + shutdown signal exits promptly with TimedOut.
    let stop = AtomicBool::new(true);
    let mut header_shutdown = ScriptedReader {
        steps: VecDeque::from([
            Ok(vec![0, 0]),
            Err(io::Error::new(io::ErrorKind::WouldBlock, "wait")),
        ]),
    };
    assert_eq!(
        read_frame_bounded::<_, ServerMessage>(
            &mut header_shutdown,
            Duration::from_secs(5),
            Some(&stop)
        ),
        Err(ProtocolError::TimedOut)
    );

    // Fragmented frame with transient TimedOut across header and body reassembles cleanly.
    let ping = ServerMessage::Pong {
        nonce: 42,
        server_ts_ms: 99,
    };
    let mut wire = Vec::new();
    write_frame(&mut wire, &ping).expect("write ping");
    let first_two = wire.get(..2).expect("len").to_vec();
    let mid_three = wire.get(2..5).expect("mid").to_vec();
    let tail = wire.get(5..).expect("tail").to_vec();
    let mut slow_ok = ScriptedReader {
        steps: VecDeque::from([
            Ok(first_two),
            Err(io::Error::new(io::ErrorKind::TimedOut, "pause1")),
            Ok(mid_three),
            Err(io::Error::new(io::ErrorKind::WouldBlock, "pause2")),
            Ok(tail),
        ]),
    };
    assert_eq!(
        read_frame_bounded::<_, ServerMessage>(&mut slow_ok, Duration::from_millis(500), None),
        Ok(Some(ping))
    );
}

#[test]
fn protocol_edge_errors_and_chunked_backfill() {
    let sim_frames = SimCollector::new(3).preseed_history(8);
    let mut enc = DeltaEncoder::new();
    let mut dec = DeltaDecoder::new();
    let f0 = enc.encode(sim_frames.first().expect("f0"));
    let _ = dec.decode(f0).expect("decode f0");
    let f1 = enc.encode(sim_frames.get(1).expect("f1"));
    assert!(matches!(f1, StreamFrame::Delta(_)));
    if let StreamFrame::Delta(mut bad_pid_delta) = f1 {
        bad_pid_delta
            .metric_updates
            .push(baro_core::protocol::ProcessMetricsDelta {
                pid: Pid::new(999_999).expect("pid"),
                cpu_pct: NonNegF32::ZERO,
                rss: Bytes(10),
                vram: Bytes(0),
                io_bytes_per_sec: 0,
            });
        assert_eq!(
            dec.decode(StreamFrame::Delta(bad_pid_delta)),
            Err(ProtocolError::UnknownDeltaPid(999_999))
        );
    }
    assert!(matches!(
        check_protocol_version(PROTOCOL_VERSION + 1),
        Err(ProtocolError::VersionMismatch { .. })
    ));

    let mut changed_host = sim_frames.get(2).expect("f2").clone();
    changed_host.host.id = HostId::new("renamed-host").expect("renamed");
    assert!(matches!(enc.encode(&changed_host), StreamFrame::Full(_)));

    // H2: chunk_backfill_frames splits large batches into multiple frames while preserving order.
    let mut batch_enc = DeltaEncoder::new();
    let encoded_batch = sim_frames
        .iter()
        .map(|snap| batch_enc.encode(snap))
        .collect();
    let empty_chunks = chunk_backfill_frames(Vec::new(), 1024).expect("empty chunk");
    assert_eq!(empty_chunks.len(), 1);
    let multi_chunks = chunk_backfill_frames(encoded_batch, 1024).expect("split chunks");
    assert!(multi_chunks.len() >= 2, "expected multiple chunks");
    let mut bf_dec = DeltaDecoder::new();
    let mut decoded_count = 0_usize;
    for chunk in multi_chunks {
        for sf in chunk {
            let _ = bf_dec.decode(sf).expect("decode chunked");
            decoded_count += 1;
        }
    }
    assert_eq!(decoded_count, sim_frames.len());
}

#[test]
fn protocol_mid_body_timeouts_and_oversized_chunk_rejection() {
    // Complete 4-byte header arrives, then body stalls past deadline (read_exact_bounded).
    let sample = ServerMessage::Pong {
        nonce: 7,
        server_ts_ms: 8,
    };
    let mut wire = Vec::new();
    write_frame(&mut wire, &sample).expect("write");
    let hdr = wire.get(..4).expect("hdr").to_vec();
    let partial_body = wire.get(4..5).expect("b0").to_vec();

    let mut body_stall = ScriptedReader {
        steps: VecDeque::from([
            Ok(hdr.clone()),
            Ok(partial_body.clone()),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stall1")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stall2")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stall3")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "stall4")),
        ]),
    };
    assert!(matches!(
        read_frame_bounded::<_, ServerMessage>(&mut body_stall, Duration::from_millis(12), None),
        Err(ProtocolError::Io(_))
    ));

    // Mid-body WouldBlock exits immediately with TimedOut when shutdown flag is set.
    let stop = AtomicBool::new(true);
    let mut body_shutdown = ScriptedReader {
        steps: VecDeque::from([
            Ok(hdr),
            Ok(partial_body),
            Err(io::Error::new(io::ErrorKind::WouldBlock, "wait")),
        ]),
    };
    assert_eq!(
        read_frame_bounded::<_, ServerMessage>(
            &mut body_shutdown,
            Duration::from_secs(5),
            Some(&stop),
        ),
        Err(ProtocolError::TimedOut)
    );

    // Single StreamFrame larger than MAX_FRAME_BYTES is rejected with FrameTooLarge.
    let mut huge_snap = SimCollector::new(1).preseed_history(1).remove(0);
    let long_cmd: Arc<str> = Arc::from("x".repeat(512));
    huge_snap.processes = (1_u32..=9_000_u32)
        .map(|raw| ProcessSample {
            pid: Pid::new(raw).expect("pid"),
            ppid: 1,
            name: Arc::from("worker"),
            cmdline: Arc::clone(&long_cmd),
            cwd: None,
            session_tag: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes(1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        })
        .collect();
    assert!(matches!(
        chunk_backfill_frames(vec![StreamFrame::Full(Box::new(huge_snap))], 512 * 1024),
        Err(ProtocolError::FrameTooLarge(_))
    ));
}

#[test]
fn theme_tokens_and_ghostty_parser_share_exact_constants_and_reject_invalid_input() {
    assert_eq!(BaroThemeTokens::DARK.bg_canvas.to_u32(), 0x0012_1417);
    assert_eq!(BaroThemeTokens::DAYLIGHT.bg_canvas.to_u32(), 0x00F5_F6F8);
    assert_eq!(BaroThemeTokens::DARK.accent, Rgb::new(0x6E, 0x9E, 0xF2));

    let ghostty = "\
        background = #1a1b26\n\
        foreground = #c0caf5\n\
        selection-background = #283457\n\
        palette = 1 = #f7768e\n\
        palette = 2 = #9ece6a\n\
        palette = 3 = #e0af68\n\
        palette = 4 = #7aa2f7\n\
    ";
    let parsed = parse_ghostty_theme_tokens(ghostty).expect("valid ghostty tokens");
    assert_eq!(parsed.bg_canvas, Rgb::new(0x1A, 0x1B, 0x26));
    assert_eq!(parsed.text_primary, Rgb::new(0xC0, 0xCA, 0xF5));
    assert_eq!(parsed.bg_hover, Rgb::new(0x28, 0x34, 0x57));
    assert_eq!(parsed.stall, Rgb::new(0xF7, 0x76, 0x8E));
    assert_eq!(parsed.healthy, Rgb::new(0x9E, 0xCE, 0x6A));
    assert_eq!(parsed.pressure, Rgb::new(0xE0, 0xAF, 0x68));
    assert_eq!(parsed.accent, Rgb::new(0x7A, 0xA2, 0xF7));

    assert!(parse_ghostty_theme_tokens("background = #123\n").is_err());
    assert!(parse_ghostty_theme_tokens("background = #+1+2+3\n").is_err());
    assert!(parse_ghostty_theme_tokens("# only comments\n").is_err());

    // Dark theme with bright palette = 7: text_muted moves closer to bg_canvas than text_secondary.
    let dark_bright_p7 = parse_ghostty_theme_tokens(
        "background = #1a1b26\nforeground = #c0caf5\npalette = 7 = #c0caf5\n",
    )
    .expect("dark bright p7");
    assert!(dark_bright_p7.text_muted.r < dark_bright_p7.text_secondary.r);
    assert!(dark_bright_p7.text_muted.r > dark_bright_p7.bg_canvas.r);

    // Light theme omitting selection-background and foreground inherits Daylight defaults.
    let light_minimal = parse_ghostty_theme_tokens("background = #ffffff\npalette = 7 = #4a5568\n")
        .expect("light minimal");
    assert_eq!(
        light_minimal.text_primary,
        BaroThemeTokens::DAYLIGHT.text_primary
    );
    assert!(light_minimal.bg_hover.is_light());
    assert!(light_minimal.text_muted.r > light_minimal.text_secondary.r);
    assert!(light_minimal.text_muted.r < light_minimal.bg_canvas.r);

    // Bounded theme file loader rejects files > 64 KiB cleanly.
    let tmp_path =
        std::env::temp_dir().join(format!("baro-oversized-theme-{}.conf", std::process::id()));
    let mut big = String::from("background = #1a1b26\n# ");
    big.extend(std::iter::repeat_n('a', 66 * 1024));
    std::fs::write(&tmp_path, big).expect("write oversized theme");
    let oversized_err = load_ghostty_theme_file(&tmp_path);
    let _ = std::fs::remove_file(&tmp_path);
    assert!(oversized_err.is_err());
}

#[test]
fn history_find_peak_spike_index_returns_none_on_healthy_history() {
    let mut healthy_sim = SimCollector::with_scenario(4, SimScenario::AgentsMemory);
    let frames = healthy_sim.preseed_history(5);
    let mut store = HistoryStore::new(NonZeroUsize::new(16).expect("cap"));
    for mut f in frames {
        f.cpu.psi = None;
        f.cpu.irq_psi = None;
        f.memory.psi = None;
        f.memory.pressure_pct = Percent::new(10.0);
        f.memory.available = Bytes(8 * 1024 * 1024 * 1024);
        f.memory.total = Bytes(16 * 1024 * 1024 * 1024);
        f.storage.psi = None;
        f.storage.await_ms = Millis::new(1.0);
        for g in &mut f.gpus {
            g.throttled = false;
        }
        f.frame = None;
        f.network.drops_per_sec = 0;
        f.network.errs_per_sec = 0;
        store.push(f);
    }
    assert!(store.find_peak_pressure_index().is_some());
    assert_eq!(store.find_peak_spike_index(), None);

    let mut ml_sim = SimCollector::with_scenario(4, SimScenario::MlDataloader);
    let spike_frame = ml_sim.preseed_history(85).remove(80);
    store.push(spike_frame);
    assert_eq!(store.find_peak_spike_index(), Some(5));
}

fn make_many_proc_snapshot() -> baro_core::types::SystemSnapshot {
    let mut sim = SimCollector::with_scenario(9, SimScenario::AgentsMemory);
    let mut base = sim.preseed_history(1).remove(0);
    // Clear GPU activity so auto-lens relies purely on processes.
    for g in &mut base.gpus {
        g.busy_pct = Percent::ZERO;
        g.vram_used = Bytes(0);
    }
    base.processes.clear();

    // Ancestor chain: 10 (0% CPU, 1 MiB) -> 11 (0% CPU, 1 MiB) -> 12 (85% CPU active worker).
    for (pid, ppid, name, cmd, cpu, rss_mb) in [
        (
            10_u32,
            1_u32,
            "supervisor",
            "supervisor --serve",
            0.0_f32,
            1_u64,
        ),
        (11, 10, "bash", "bash -c run", 0.0, 1),
        (12, 11, "worker", "worker --threads 8", 85.0, 512),
    ] {
        base.processes.push(ProcessSample {
            pid: Pid::new(pid).unwrap_or(Pid::ONE),
            ppid,
            name: Arc::from(name),
            cmdline: Arc::from(cmd),
            cwd: Some(Arc::from("/srv/app")),
            session_tag: None,
            cpu_pct: NonNegF32::new(cpu),
            rss: Bytes(rss_mb * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }

    // Two distinct low-CPU session_tag processes so auto-lens resolves to Agents.
    for (pid, tag) in [(20_u32, "agents/a"), (21_u32, "agents/b")] {
        base.processes.push(ProcessSample {
            pid: Pid::new(pid).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::from("agent-idle"),
            cmdline: Arc::from("agent-idle"),
            cwd: None,
            session_tag: Some(Arc::from(tag)),
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes(2 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }

    // 400 idle background daemons with larger RSS than the ancestor/session procs.
    for i in 0_u32..400 {
        base.processes.push(ProcessSample {
            pid: Pid::new(1000 + i).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::from(format!("bg-{i:03}")),
            cmdline: Arc::from(format!("/usr/libexec/bg-{i:03}")),
            cwd: None,
            session_tag: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes((50 + u64::from(i)) * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }
    base
}

#[test]
fn backfill_preserves_the_requested_samples_during_compaction_and_rollover() {
    let mut store = HistoryStore::new(NonZeroUsize::new(2).expect("capacity"));
    let mut first = make_many_proc_snapshot();
    first.timestamp_ms = 1;
    store.push(first.clone());
    let mut second = first.clone();
    second.timestamp_ms = 2;
    store.push(second.clone());
    let pending = store.backfill_since(None);

    store.compact_aged_processes(1, AGED_COMPACT_MAX_PROCESSES, None);
    assert!(store.get(0).expect("aged").compacted_omitted_procs > 0);
    let mut last = second.clone();
    last.timestamp_ms = u64::MAX;
    store.push(last.clone());
    let tail = store.backfill_since(Some(second.timestamp_ms));

    let mut replacement = last.clone();
    replacement.processes.clear();
    store.push(replacement.clone());

    assert_eq!(store.latest(), Some(&replacement));
    assert_eq!(store.get(0).as_deref(), Some(&second));
    assert_eq!(pending.len(), 2);
    assert_eq!(**pending.first().expect("first sample"), first);
    assert_eq!(**pending.last().expect("second sample"), second);
    assert_eq!(tail.len(), 1);
    assert_eq!(**tail.first().expect("original last sample"), last);
}

#[test]
fn compact_history_keeps_process_details_in_source_order_and_counts_each_omission_once() {
    let mut snapshot = make_many_proc_snapshot();
    snapshot.processes.reverse();
    snapshot.compacted_omitted_procs = 7;
    let original = snapshot.processes.clone();

    compact_snapshot_processes(&mut snapshot, AGED_COMPACT_MAX_PROCESSES);

    let kept = &snapshot.processes;
    assert!(!kept.is_empty() && kept.len() < original.len());
    let mut source = original.iter();
    for process in kept {
        assert_eq!(source.find(|row| row.pid == process.pid), Some(process));
    }
    assert_eq!(
        snapshot.compacted_omitted_procs as usize,
        7 + original.len() - kept.len()
    );
    let once = snapshot.clone();
    compact_snapshot_processes(&mut snapshot, AGED_COMPACT_MAX_PROCESSES);
    assert_eq!(snapshot, once);
}

#[test]
fn aged_history_compaction_bounds_memory_while_preserving_lens_and_ancestors() {
    let base = make_many_proc_snapshot();

    assert_eq!(evaluate(&base, Lens::Auto).effective_lens, Lens::Agents);
    let mut compacted = base.clone();
    compact_snapshot_processes(&mut compacted, AGED_COMPACT_MAX_PROCESSES);

    // Bounded size + shrunk backing allocation + lens and ancestor chain intact.
    assert!(compacted.processes.len() <= AGED_COMPACT_MAX_PROCESSES + 4);
    assert!(compacted.processes.capacity() <= compacted.processes.len().saturating_mul(2));
    assert_eq!(
        evaluate(&compacted, Lens::Auto).effective_lens,
        Lens::Agents
    );
    assert!(compacted.processes.iter().any(|p| p.pid.get() == 10));
    assert!(compacted.processes.iter().any(|p| p.pid.get() == 11));
    assert!(compacted.processes.iter().any(|p| p.pid.get() == 12));
    let groups = group_workloads(&compacted.processes);
    assert!(
        groups
            .iter()
            .any(|g| g.label == "supervisor" && g.proc_count == 3)
    );

    // Also verify high-VRAM process keeps MlCompute auto-lens invariant.
    let mut vram_snap = base.clone();
    vram_snap.processes.push(ProcessSample {
        pid: Pid::new(30).expect("pid"),
        ppid: 1,
        name: Arc::from("vllm"),
        cmdline: Arc::from("vllm serve"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(1024 * 1024),
        vram: Bytes(5 * 1_073_741_824),
        io_bytes_per_sec: 0,
    });
    assert_eq!(
        evaluate(&vram_snap, Lens::Auto).effective_lens,
        Lens::MlCompute
    );
    compact_snapshot_processes(&mut vram_snap, AGED_COMPACT_MAX_PROCESSES);
    assert_eq!(
        evaluate(&vram_snap, Lens::Auto).effective_lens,
        Lens::MlCompute
    );

    // HistoryStore::compact_aged_processes compacts aged frames while keeping newest 30 full.
    let mut store = HistoryStore::new_empty_lazy(NonZeroUsize::new(900).expect("cap"));
    for tick in 0_u64..45 {
        let mut snap = base.clone();
        snap.timestamp_ms = 1_000_000 + tick * 1_000;
        store.push(snap);
        store.compact_aged_processes(AGED_FULL_RECENT_FRAMES, AGED_COMPACT_MAX_PROCESSES, None);
    }
    assert_eq!(store.len(), 45);
    for idx in 0..15 {
        let len = store.get(idx).expect("aged frame").processes.len();
        assert!(
            len <= AGED_COMPACT_MAX_PROCESSES + 4,
            "aged frame {idx} had {len} procs"
        );
    }
    for idx in 15..45 {
        assert_eq!(
            store.get(idx).expect("recent frame").processes.len(),
            base.processes.len()
        );
    }
}

#[test]
fn sim_collector_reuses_interned_arc_strings_across_ticks() {
    let mut sim = SimCollector::with_scenario(1, SimScenario::MlDataloader);
    let a = sim.collect().expect("tick 0");
    let b = sim.collect().expect("tick 1");
    let pa = a.processes.first().expect("proc a");
    let pb = b.processes.first().expect("proc b");
    assert!(Arc::ptr_eq(&pa.name, &pb.name));
    assert!(Arc::ptr_eq(&pa.cmdline, &pb.cmdline));
    assert!(Arc::ptr_eq(
        pa.cwd.as_ref().expect("cwd a"),
        pb.cwd.as_ref().expect("cwd b")
    ));
}

#[test]
fn compaction_preserves_multi_domain_culprits_records_omitted_and_handles_u64_max() {
    let mut sim = SimCollector::new(5);
    let mut snap = sim.collect().expect("snap");
    snap.processes.clear();

    // 40 CPU-active processes (5% CPU each, small RSS/IO/VRAM).
    for i in 0_u32..40 {
        snap.processes.push(ProcessSample {
            pid: Pid::new(100 + i).expect("pid"),
            ppid: 1,
            name: Arc::from(format!("cpu-{i:02}")),
            cmdline: Arc::from(format!("cpu-{i:02}")),
            cwd: None,
            session_tag: None,
            cpu_pct: NonNegF32::new(5.0 + (i as f32) * 0.2),
            rss: Bytes(16 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }
    // 0%-CPU 40 GiB memory leak, 0%-CPU 500 MB/s disk I/O culprit, and 0%-CPU 1.5 GiB VRAM culprit.
    snap.processes.push(ProcessSample {
        pid: Pid::new(9001).expect("pid"),
        ppid: 1,
        name: Arc::from("mem-leak"),
        cmdline: Arc::from("mem-leak"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(40 * 1_073_741_824),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    });
    snap.processes.push(ProcessSample {
        pid: Pid::new(9002).expect("pid"),
        ppid: 1,
        name: Arc::from("disk-hog"),
        cmdline: Arc::from("disk-hog"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(4 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 500 * 1024 * 1024,
    });
    snap.processes.push(ProcessSample {
        pid: Pid::new(9003).expect("pid"),
        ppid: 1,
        name: Arc::from("vram-hog"),
        cmdline: Arc::from("vram-hog"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(4 * 1024 * 1024),
        vram: Bytes(1_500 * 1024 * 1024),
        io_bytes_per_sec: 0,
    });

    let orig_len = snap.processes.len();
    compact_snapshot_processes(&mut snap, AGED_COMPACT_MAX_PROCESSES);
    assert_eq!(snap.processes.len(), AGED_COMPACT_MAX_PROCESSES);
    assert_eq!(
        usize::try_from(snap.compacted_omitted_procs).expect("u32 fits"),
        orig_len - snap.processes.len()
    );
    assert!(snap.processes.iter().any(|p| p.pid.get() == 9001));
    assert!(snap.processes.iter().any(|p| p.pid.get() == 9002));
    assert!(snap.processes.iter().any(|p| p.pid.get() == 9003));

    // Memory culprit still classifies as Pressured under Memory pressure context.
    let groups = group_workloads(&snap.processes);
    let classified = classify_historical(
        groups,
        PressureContext {
            domain: PressureDomain::Memory,
            total_ram: Bytes(64 * 1_073_741_824),
        },
    );
    let mem_row = classified
        .iter()
        .find(|w| w.group.label == "mem-leak")
        .expect("mem-leak group");
    assert_eq!(mem_row.bucket, AttentionBucket::Pressured);

    // u64::MAX back-overwrite resets compaction watermark cleanly when keep_full_recent == 0.
    let mut store = HistoryStore::new_empty_lazy(NonZeroUsize::new(8).expect("cap"));
    let mut full = make_many_proc_snapshot();
    full.timestamp_ms = u64::MAX;
    store.push(full.clone());
    store.compact_aged_processes(0, AGED_COMPACT_MAX_PROCESSES, None);
    assert!(store.latest().expect("max 1").compacted_omitted_procs > 0);
    store.push(full);
    assert_eq!(
        store.latest().expect("overwritten").compacted_omitted_procs,
        0
    );
    store.compact_aged_processes(0, AGED_COMPACT_MAX_PROCESSES, None);
    assert!(
        store
            .latest()
            .expect("re-compacted")
            .compacted_omitted_procs
            > 0
    );
}

#[test]
fn non_psi_cpu_queue_storage_await_and_frame_cap_health_behave_accurately() {
    let mut sim = SimCollector::new(42);

    // Non-PSI Linux/macOS fully occupied machine (8 executing tasks on 8 cores, 0 waiting) stays Healthy (M8).
    let mut unix_full = sim.collect().expect("unix snap");
    unix_full.host.os_name = String::from("macOS 15.3");
    unix_full.host.logical_cores = 8;
    unix_full.cpu.psi = None;
    unix_full.cpu.irq_psi = None;
    unix_full.memory.psi = None;
    unix_full.storage.psi = None;
    unix_full.storage.await_ms = Millis::new(1.0);
    unix_full.cpu.per_core_pct = vec![Percent::new(96.0); 8];
    unix_full.cpu.total_pct = Percent::new(96.0);
    unix_full.cpu.run_queue_len = 8;
    assert_eq!(
        evaluate(&unix_full, Lens::Auto).subsystems.cpu,
        HealthState::Healthy
    );

    // 16 runnable tasks on 8 cores => 8 waiting => Pressured; 24 runnable => 16 waiting => Stalled.
    unix_full.cpu.run_queue_len = 16;
    assert_eq!(
        evaluate(&unix_full, Lens::Auto).subsystems.cpu,
        HealthState::Pressured
    );
    unix_full.cpu.run_queue_len = 24;
    assert_eq!(
        evaluate(&unix_full, Lens::Auto).subsystems.cpu,
        HealthState::Stalled
    );

    // Windows PDH Processor Queue Length reports waiting threads directly.
    let mut win = unix_full.clone();
    win.host.os_name = String::from("Windows 11 (26100)");
    win.cpu.run_queue_len = 2;
    assert_eq!(
        evaluate(&win, Lens::Auto).subsystems.cpu,
        HealthState::Healthy
    );
    win.cpu.run_queue_len = 8;
    let pressured = evaluate(&win, Lens::Auto);
    assert_eq!(pressured.subsystems.cpu, HealthState::Pressured);
    assert_eq!(pressured.pressure_context.domain, PressureDomain::Cpu);
    win.cpu.run_queue_len = 16;
    let stalled = evaluate(&win, Lens::Auto);
    assert_eq!(stalled.subsystems.cpu, HealthState::Stalled);
    assert!(
        stalled
            .anomaly
            .as_ref()
            .is_some_and(|a| a.detail.contains("Run queue 16")),
        "expected non-PSI run queue anomaly detail"
    );

    // Aggregate-only Windows fallback (`per_core_pct` empty) still detects saturation using `host.logical_cores` (M8).
    let mut win_agg = win.clone();
    win_agg.cpu.per_core_pct.clear();
    win_agg.host.logical_cores = 8;
    assert_eq!(
        evaluate(&win_agg, Lens::Auto).subsystems.cpu,
        HealthState::Stalled
    );
}

#[test]
fn non_psi_storage_await_requires_disk_evidence_without_overriding_psi() {
    let mut sim = SimCollector::new(42);
    // Healthy Linux PSI must NOT be overridden by storage await into false dataloader starvation (M7).
    let mut linux_psi = sim.collect().expect("linux psi snap");
    linux_psi.storage.psi = Some(PsiMetric {
        some_avg10: Some(Percent::new(2.0)),
        some_avg60: Some(Percent::new(1.0)),
        some_avg300: Some(Percent::new(1.0)),
        full_avg10: Percent::ZERO,
        full_avg60: Percent::ZERO,
        full_avg300: Percent::ZERO,
    });
    linux_psi.storage.await_ms = Millis::new(80.0);
    linux_psi.storage.read_bytes_per_sec = 50 * 1_048_576;
    linux_psi.gpus = vec![baro_core::types::GpuMetrics {
        index: 0,
        name: String::from("RTX 4090"),
        busy_pct: Percent::new(18.0),
        vram_used: Bytes(12 * 1_073_741_824),
        vram_total: Bytes(24 * 1_073_741_824),
        power_w: None,
        temp_c: None,
        junction_temp_c: None,
        fan_rpm: None,
        throttled: false,
    }];
    let linux_eval = evaluate(&linux_psi, Lens::MlCompute);
    assert_eq!(linux_eval.subsystems.gpu, HealthState::Healthy);
    assert_eq!(linux_eval.subsystems.storage, HealthState::Healthy);

    // Non-PSI host with idle slow disk (0 read/write, 0% busy) stays Healthy across storage, GPU, and overall (M9).
    let mut dl = linux_psi;
    dl.cpu.psi = None;
    dl.cpu.irq_psi = None;
    dl.cpu.run_queue_len = 1;
    dl.memory.psi = None;
    dl.storage.psi = None;
    dl.storage.await_ms = Millis::new(62.0);
    dl.storage.read_bytes_per_sec = 0;
    dl.storage.write_bytes_per_sec = 0;
    dl.storage.busy_pct = Percent::ZERO;
    dl.processes.clear();
    let idle_eval = evaluate(&dl, Lens::MlCompute);
    assert_eq!(idle_eval.subsystems.gpu, HealthState::Healthy);
    assert_eq!(idle_eval.subsystems.storage, HealthState::Healthy);
    assert_eq!(idle_eval.health, HealthState::Healthy);

    // Non-disk process I/O (e.g. network socket traffic counted in Windows process I/O) with 0 disk read stays Healthy.
    dl.processes.push(ProcessSample {
        pid: Pid::new(4242).expect("pid"),
        ppid: 1,
        name: Arc::from("net-worker"),
        cmdline: Arc::from("net-worker"),
        cwd: None,
        session_tag: None,
        cpu_pct: NonNegF32::new(20.0),
        rss: Bytes(100 * 1024 * 1024),
        vram: Bytes(4 * 1_073_741_824),
        io_bytes_per_sec: 200 * 1_048_576,
    });
    assert_eq!(
        evaluate(&dl, Lens::MlCompute).subsystems.gpu,
        HealthState::Healthy
    );

    dl.storage.read_bytes_per_sec = 120 * 1_048_576;
    let dl_eval = evaluate(&dl, Lens::MlCompute);
    assert_eq!(dl_eval.subsystems.gpu, HealthState::Notice);
    assert_eq!(dl_eval.subsystems.storage, HealthState::Stalled);
    assert_eq!(dl_eval.pressure_context.domain, PressureDomain::Io);
    assert!(
        dl_eval
            .anomaly
            .as_ref()
            .is_some_and(|a| a.title.contains("Possible I/O-limited GPU workload")
                && a.detail.contains("62.0ms")),
        "expected storage-await dataloader anomaly"
    );

    // Non-PSI standalone storage and memory alerts must never fabricate `0% some / 0% full` PSI text.
    let mut storage_only = dl.clone();
    storage_only.gpus.clear();
    let st_eval = evaluate(&storage_only, Lens::Auto);
    assert_eq!(st_eval.subsystems.storage, HealthState::Stalled);
    assert!(
        st_eval
            .anomaly
            .as_ref()
            .is_some_and(|a| !a.detail.contains("PSI") && a.detail.contains("62.0ms")),
        "unexpected non-PSI storage anomaly detail: {:?}",
        st_eval.anomaly
    );

    let mut mem_only = storage_only;
    mem_only.storage.read_bytes_per_sec = 0;
    mem_only.storage.await_ms = Millis::new(0.0);
    mem_only.memory.pressure_pct = Percent::new(88.0);
    let mem_eval = evaluate(&mem_only, Lens::Auto);
    assert_eq!(mem_eval.subsystems.memory, HealthState::Stalled);
    assert!(
        mem_eval
            .anomaly
            .as_ref()
            .is_some_and(|a| !a.detail.contains("PSI") && a.detail.contains("88/100")),
        "unexpected non-PSI memory anomaly detail: {:?}",
        mem_eval.anomaly
    );
}

#[test]
fn steady_capped_gameplay_stays_healthy_while_tail_drop_stalls() {
    let mut sim = SimCollector::new(42);
    // Steady 60 FPS capped gameplay stays Healthy; real CPU-bound stutter with tail drop stalls (M9).
    let mut gaming = sim.collect().expect("gaming snap");
    gaming.frame = Some(baro_core::types::FrameMetrics {
        frametime_ms: Millis::new(16.67),
        gpu_busy_ms: Millis::new(6.0),
        one_pct_low_fps: NonNegF32::new(59.0),
        target_name: String::from("eldenring.exe"),
    });
    assert_eq!(
        evaluate(&gaming, Lens::Gaming).subsystems.gpu,
        HealthState::Healthy
    );
    gaming.frame = Some(baro_core::types::FrameMetrics {
        frametime_ms: Millis::new(18.5),
        gpu_busy_ms: Millis::new(6.5),
        one_pct_low_fps: NonNegF32::new(36.0),
        target_name: String::from("eldenring.exe"),
    });
    assert_eq!(
        evaluate(&gaming, Lens::Gaming).subsystems.gpu,
        HealthState::Stalled
    );
}

fn dense_synthetic_snapshot(
    base: &baro_core::types::SystemSnapshot,
    timestamp_ms: u64,
    proc_count: u32,
    pid_offset: u32,
) -> baro_core::types::SystemSnapshot {
    let mut snap = base.clone();
    snap.timestamp_ms = timestamp_ms;
    snap.processes = (0..proc_count)
        .map(|i| {
            let pid_raw = pid_offset + i + 1;
            ProcessSample {
                pid: Pid::new(pid_raw).unwrap_or(Pid::ONE),
                ppid: 1,
                name: Arc::from(format!("worker-service-{}", i % 16)),
                cmdline: Arc::from(format!(
                    "/usr/lib/baro-test/worker-service-{} --config /etc/baro-test/service-{}.toml --role compute --threads 8 --region us-west-2 --slot {}",
                    i % 16,
                    i % 32,
                    i % 8
                )),
                cwd: Some(Arc::from(format!("/srv/baro/workspaces/project-{}", i % 12))),
                session_tag: (i % 5 == 0).then(|| Arc::from("session-alpha")),
                cpu_pct: NonNegF32::new(f32::from(u16::try_from(i % 40).unwrap_or(0)) * 0.5),
                rss: Bytes(u64::from(i + 1) * 4 * 1_048_576),
                vram: Bytes(if i % 10 == 0 { 512 * 1_048_576 } else { 0 }),
                io_bytes_per_sec: u64::from(i % 7) * 65_536,
            }
        })
        .collect();
    snap
}

#[test]
fn compact_process_row_is_32_bytes_and_interns_with_zero_leaks() {
    use baro_core::history::CompactProcessRow;

    assert_eq!(std::mem::size_of::<CompactProcessRow>(), 32);

    let mut sim = SimCollector::new(11);
    let base = sim.collect().expect("base snap");
    let cap = NonZeroUsize::new(300).expect("cap");
    let mut store = HistoryStore::new(cap);

    // 300 frames of 50 identical persistent processes deduplicate to 50 process metas and 1 host meta.
    for tick in 0_u64..300 {
        let snap = dense_synthetic_snapshot(&base, 1_000_000 + tick * 1_000, 50, 100);
        store.push(snap);
    }
    assert_eq!(store.len(), 300);
    assert_eq!(store.interned_process_meta_count(), 50);
    assert_eq!(store.interned_host_meta_count(), 1);

    // Roundtrip check on materialized snapshot metadata, metrics, and cached diagnostics.
    let expected_subsystems = baro_core::lens::evaluate_subsystems(store.latest().expect("latest"));
    let frame0 = store.frame(0).expect("frame0");
    assert_eq!(frame0.default_subsystems(), expected_subsystems);
    let mat0 = store.get(0).expect("get 0");
    assert_eq!(mat0.processes.len(), 50);
    assert_eq!(mat0.processes.first().expect("p0").pid.get(), 101);
    assert_eq!(
        mat0.processes.first().expect("p0").cmdline.as_ref(),
        "/usr/lib/baro-test/worker-service-0 --config /etc/baro-test/service-0.toml --role compute --threads 8 --region us-west-2 --slot 0"
    );
    let backfilled = store.backfill_since(Some(1_000_000 + 298 * 1_000));
    assert_eq!(backfilled.len(), 1);
    assert_eq!(
        backfilled.first().expect("bf").timestamp_ms,
        1_000_000 + 299 * 1_000
    );

    // Compacting down with keep_full_recent == 0 refreshes latest() and drops unused metas.
    let mut short_lived_store = HistoryStore::new(NonZeroUsize::new(4).expect("cap"));
    let mut s_unique = dense_synthetic_snapshot(&base, 2_000, 60, 500);
    s_unique.processes.push(ProcessSample {
        pid: Pid::new(9_999).expect("pid"),
        ppid: 1,
        name: Arc::from("ephemeral-job"),
        cmdline: Arc::from("ephemeral-job --once"),
        cwd: Some(Arc::from("/tmp/job")),
        session_tag: None,
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    });
    short_lived_store.push(s_unique);
    assert_eq!(short_lived_store.interned_process_meta_count(), 61);
    short_lived_store.compact_aged_processes(0, 16, None);
    let latest_after = short_lived_store.latest().expect("latest after compact");
    assert!(latest_after.compacted_omitted_procs > 0);
    assert!(latest_after.processes.len() < 61);
    assert_eq!(
        short_lived_store.interned_process_meta_count(),
        latest_after.processes.len()
    );

    // Ring eviction releases short-lived PIDs completely.
    let mut evict_store = HistoryStore::new(NonZeroUsize::new(2).expect("cap"));
    evict_store.push(dense_synthetic_snapshot(&base, 1_000, 5, 1000));
    evict_store.push(dense_synthetic_snapshot(&base, 2_000, 5, 2000));
    assert_eq!(evict_store.interned_process_meta_count(), 10);
    evict_store.push(dense_synthetic_snapshot(&base, 3_000, 5, 3000));
    assert_eq!(evict_store.interned_process_meta_count(), 10);
    evict_store.push(dense_synthetic_snapshot(&base, 4_000, 5, 3000));
    assert_eq!(evict_store.interned_process_meta_count(), 5);

    // u64::MAX back-overwrite releases replaced metadata cleanly.
    let mut max_ts_store = HistoryStore::new(NonZeroUsize::new(2).expect("cap"));
    max_ts_store.push(dense_synthetic_snapshot(&base, u64::MAX, 5, 4000));
    assert_eq!(max_ts_store.interned_process_meta_count(), 5);
    max_ts_store.push(dense_synthetic_snapshot(&base, u64::MAX, 3, 5000));
    assert_eq!(max_ts_store.interned_process_meta_count(), 3);
    assert_eq!(max_ts_store.latest().expect("latest").processes.len(), 3);
    assert_eq!(max_ts_store.interned_host_meta_count(), 1);

    // 500 distinct short-lived PIDs sharing identical name/cmdline/cwd deduplicate to 3 strings
    // and release cleanly when evicted by a replacement frame.
    let mut churn_store = HistoryStore::new(NonZeroUsize::new(1).expect("cap"));
    let mut shared_snap = base;
    shared_snap.timestamp_ms = 10_000;
    let shared_name: Arc<str> = Arc::from("bash");
    let shared_cmd: Arc<str> = Arc::from("bash part.sh sweep");
    let shared_dir: Arc<str> = Arc::from("/srv/work");
    shared_snap.processes = (0_u32..500)
        .map(|i| ProcessSample {
            pid: Pid::new(10_000 + i).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::from(shared_name.as_ref()),
            cmdline: Arc::from(shared_cmd.as_ref()),
            cwd: Some(Arc::from(shared_dir.as_ref())),
            session_tag: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes(4096),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        })
        .collect();
    churn_store.push(shared_snap.clone());
    assert_eq!(churn_store.interned_process_meta_count(), 500);
    assert_eq!(churn_store.interned_string_count(), 3);
    shared_snap.timestamp_ms = 11_000;
    shared_snap.processes.clear();
    churn_store.push(shared_snap);
    assert_eq!(churn_store.interned_process_meta_count(), 0);
    assert_eq!(churn_store.interned_string_count(), 0);
}

#[test]
fn wire_compression_roundtrips_guards_zip_bombs_and_preserves_v3_discriminants() {
    use baro_core::protocol::{
        COMPRESS_MIN_BYTES, compress_wire_bytes, decode_backfill_frames, decompress_wire_bytes,
        encode_backfill_message,
    };

    // Below threshold returns None.
    assert!(compress_wire_bytes(&vec![b'a'; COMPRESS_MIN_BYTES - 1]).is_none());

    // Roundtrip above threshold shrinks strictly.
    let sample = vec![b'A'; COMPRESS_MIN_BYTES * 4];
    let compressed = compress_wire_bytes(&sample).expect("compressible payload");
    assert!(compressed.len() < sample.len());
    assert_eq!(decompress_wire_bytes(&compressed).expect("inflate"), sample);

    // Zip-bomb expanding strictly beyond MAX_FRAME_BYTES fails with FrameTooLarge.
    let bomb_raw = vec![0_u8; MAX_FRAME_BYTES + 1024];
    let bomb = compress_wire_bytes(&bomb_raw).expect("compress bomb");
    assert!(matches!(
        decompress_wire_bytes(&bomb),
        Err(ProtocolError::FrameTooLarge(_))
    ));

    // Dense 300-process snapshot compresses >= 3.5x via both DeltaEncoder and encode_backfill_message.
    let mut sim = SimCollector::new(23);
    let base = sim.collect().expect("base");
    let dense = dense_synthetic_snapshot(&base, 1_765_500_000_000, 300, 100);
    let mut plain_enc = DeltaEncoder::with_compacted_metadata();
    let plain_frame = plain_enc.encode(&dense);
    let plain_bytes = encode_message(&plain_frame).expect("encode plain");

    let mut comp_enc = DeltaEncoder::with_compacted_metadata();
    comp_enc.set_compress_full(true);
    let comp_frame = comp_enc.encode(&dense);
    assert!(matches!(comp_frame, StreamFrame::CompressedFull(_)));
    let comp_bytes = encode_message(&comp_frame).expect("encode compressed");
    let ratio = (plain_bytes.len() as f64) / (comp_bytes.len() as f64);
    assert!(
        ratio >= 3.5,
        "expected >= 3.5x full-frame compression, got {ratio:.2}x ({} -> {} B)",
        plain_bytes.len(),
        comp_bytes.len()
    );
    let mut dec = DeltaDecoder::new();
    let decoded = dec.decode(comp_frame).expect("decode compressed full");
    assert_eq!(decoded, dense);

    // CompactedFull inside CompressedFull preserves compacted_omitted_procs.
    let mut compacted = dense.clone();
    compacted.compacted_omitted_procs = 42;
    comp_enc = DeltaEncoder::with_compacted_metadata();
    comp_enc.set_compress_full(true);
    let comp_compact_frame = comp_enc.encode(&compacted);
    assert_eq!(
        DeltaDecoder::new()
            .decode(comp_compact_frame)
            .expect("decode compacted full")
            .compacted_omitted_procs,
        42
    );

    // encode_backfill_message shrinks dense backfill >= 3.5x.
    let bf_plain = encode_message(&ServerMessage::Backfill {
        frames: vec![plain_frame.clone()],
        done: true,
    })
    .expect("plain backfill");
    let bf_comp_msg =
        encode_backfill_message(vec![plain_frame.clone()], true, true).expect("comp backfill");
    let (payload, done) = match &bf_comp_msg {
        ServerMessage::CompressedBackfill { payload, done } => (payload.as_slice(), *done),
        other => {
            assert!(
                matches!(other, ServerMessage::CompressedBackfill { .. }),
                "expected CompressedBackfill, got {other:?}"
            );
            return;
        }
    };
    assert!(done);
    let bf_comp = encode_message(&bf_comp_msg).expect("encode comp backfill");
    let bf_ratio = (bf_plain.len() as f64) / (bf_comp.len() as f64);
    assert!(
        bf_ratio >= 3.5,
        "expected >= 3.5x backfill compression, got {bf_ratio:.2}x ({} -> {} B)",
        bf_plain.len(),
        bf_comp.len()
    );
    assert_eq!(
        decode_backfill_frames(payload).expect("decode backfill"),
        vec![plain_frame]
    );
}

#[test]
fn wire_compression_rejects_non_full_inner_and_preserves_v3_discriminants() {
    use baro_core::protocol::{ClientRequest, HistoryQuery, decode_message};

    let mut sim = SimCollector::new(23);
    let base = sim.collect().expect("base");
    let dense = dense_synthetic_snapshot(&base, 1_765_500_000_000, 300, 100);
    let mut plain_enc = DeltaEncoder::with_compacted_metadata();
    let plain_frame = plain_enc.encode(&dense);
    let mut compacted = dense.clone();
    compacted.compacted_omitted_procs = 42;

    // DeltaDecoder (even when primed with a baseline) rejects CompressedFull wrapping
    // nested CompressedFull, Delta, or CompactedDelta strictly via its inner-variant guard.
    let assert_rejects_inner = |raw: &[u8], label: &str| {
        let mut primed = DeltaDecoder::new();
        let _ = primed.decode(plain_frame.clone()).expect("prime baseline");
        let payload = miniz_oxide::deflate::compress_to_vec(raw, 1);
        let err = primed
            .decode(StreamFrame::CompressedFull(payload))
            .expect_err(label);
        assert!(
            matches!(
                err,
                ProtocolError::Codec(ref msg)
                    if msg.contains("CompressedFull must wrap Full or CompactedFull")
            ),
            "{label}: expected inner-variant Codec error, got {err:?}"
        );
    };

    let nested = encode_message(&StreamFrame::CompressedFull(vec![1, 2, 3])).expect("nested");
    assert_rejects_inner(&nested, "nested CompressedFull");

    let mut delta_enc = DeltaEncoder::new();
    let _ = delta_enc.encode(&dense);
    let mut next_dense = dense.clone();
    next_dense.timestamp_ms += 1_000;
    let delta_frame = delta_enc.encode(&next_dense);
    assert!(matches!(delta_frame, StreamFrame::Delta(_)));
    let delta_bytes = encode_message(&delta_frame).expect("delta bytes");
    assert_rejects_inner(&delta_bytes, "compressed Delta");

    let mut cdelta_enc = DeltaEncoder::with_compacted_metadata();
    let _ = cdelta_enc.encode(&compacted);
    let mut next_compacted = compacted;
    next_compacted.timestamp_ms += 1_000;
    let cdelta_frame = cdelta_enc.encode(&next_compacted);
    assert!(matches!(cdelta_frame, StreamFrame::CompactedDelta { .. }));
    let cdelta_bytes = encode_message(&cdelta_frame).expect("cdelta bytes");
    assert_rejects_inner(&cdelta_bytes, "compressed CompactedDelta");

    // Appended v3 wire discriminants must never shift existing variant tags.
    assert_eq!(
        encode_message(&StreamFrame::CompressedFull(Vec::new()))
            .expect("sf")
            .first(),
        Some(&4)
    );
    assert_eq!(
        encode_message(&HistoryQuery::WindowCompressed {
            from_ms: None,
            to_ms: None,
            max_frames: None,
        })
        .expect("hq")
        .first(),
        Some(&5)
    );
    assert_eq!(
        encode_message(&ServerMessage::CompressedBackfill {
            payload: Vec::new(),
            done: true,
        })
        .expect("cb")
        .first(),
        Some(&10)
    );
    let sub_comp = encode_message(&ClientRequest::SubscribeSessionCompressed {
        protocol_version: PROTOCOL_VERSION,
        since_ts_ms: None,
        expected_instance_id: None,
    })
    .expect("sub comp");
    assert_eq!(sub_comp.first(), Some(&12));
    assert_eq!(
        decode_message::<ClientRequest>(&sub_comp).expect("roundtrip"),
        ClientRequest::SubscribeSessionCompressed {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
            expected_instance_id: None,
        }
    );
}

#[test]
fn history_store_and_compact_snapshot_retain_identical_pids() {
    let mut sim = SimCollector::new(19);
    let mut base = sim.collect().expect("base");
    let gib = 1_073_741_824_u64;
    let mib = 1_048_576_u64;
    base.processes.clear();

    let mk_proc =
        |pid: u32, ppid: u32, cpu: f32, rss: u64, vram: u64, io: u64, session_tag: Option<&str>| {
            ProcessSample {
                pid: Pid::new(pid).unwrap_or(Pid::ONE),
                ppid,
                name: Arc::from(format!("p-{pid}")),
                cmdline: Arc::from(format!("cmd-{pid}")),
                cwd: None,
                session_tag: session_tag.map(Arc::from),
                cpu_pct: NonNegF32::new(cpu),
                rss: Bytes(rss),
                vram: Bytes(vram),
                io_bytes_per_sec: io,
            }
        };

    // 40-hop ancestor chain rooted at PID 100 ending at high-CPU leaf PID 139.
    base.processes.push(mk_proc(100, 1, 0.0, mib, 0, 0, None));
    for pid in 101..140 {
        let cpu = if pid == 139 { 95.0 } else { 0.0 };
        base.processes
            .push(mk_proc(pid, pid - 1, cpu, mib, 0, 0, None));
    }
    // 0%-CPU RSS leaks, I/O culprits, 2 GiB + 4 GiB VRAM culprits, and 3 distinct session tags.
    for i in 0..8_u32 {
        base.processes.push(mk_proc(
            200 + i,
            1,
            0.0,
            (20 - u64::from(i)) * gib,
            0,
            0,
            None,
        ));
        base.processes.push(mk_proc(
            300 + i,
            1,
            0.0,
            mib,
            0,
            (100 - u64::from(i)) * mib,
            None,
        ));
        base.processes.push(mk_proc(
            400 + i,
            1,
            1.0,
            mib,
            (6 - u64::from(i).min(5)) * gib,
            0,
            None,
        ));
    }
    base.processes
        .push(mk_proc(500, 1, 50.0, mib, 0, 0, Some("sess-a")));
    base.processes
        .push(mk_proc(501, 1, 49.0, mib, 0, 0, Some("sess-b")));
    base.processes
        .push(mk_proc(502, 1, 48.0, mib, 0, 0, Some("sess-c")));
    // Low-priority noise processes ensuring truncation beyond max_procs.
    for i in 0..40_u32 {
        base.processes
            .push(mk_proc(600 + i, 1, 0.1, mib, 0, 0, None));
    }

    let mut direct = base.clone();
    compact_snapshot_processes(&mut direct, 24);

    let mut store = HistoryStore::new(NonZeroUsize::new(4).expect("cap"));
    store.push(base);
    store.compact_aged_processes(0, 24, None);
    let stored = store.get(0).expect("stored");

    let direct_pids: Vec<u32> = direct.processes.iter().map(|p| p.pid.get()).collect();
    let stored_pids: Vec<u32> = stored.processes.iter().map(|p| p.pid.get()).collect();
    assert_eq!(stored_pids, direct_pids);
    assert_eq!(
        stored.compacted_omitted_procs,
        direct.compacted_omitted_procs
    );
    assert!(stored_pids.contains(&139));
    assert!(stored_pids.contains(&500));
    assert!(stored_pids.contains(&501));
    // Verify 32-hop ancestor walk from PID 139 reaches PID 107 (139 - 32) and stops before 106.
    assert!(stored_pids.contains(&107));
    assert!(!stored_pids.contains(&106));
}

#[test]
fn vmstat_queue_depth_cgroups_roundtrip_intern_and_evaluate_anomalies() {
    use baro_core::types::{CgroupSample, MemoryMetrics, StorageMetrics, SystemSnapshot};

    let mut sim = SimCollector::new(31);
    let mut base = sim.collect().expect("base");
    base.memory.swap_in_pages_per_sec = Some(12);
    base.memory.swap_out_pages_per_sec = Some(48);
    base.memory.major_faults_per_sec = Some(17);
    base.memory.oom_kills_delta = Some(0);
    base.storage.queue_depth = Some(NonNegF32::new(10.5));
    base.cgroups = vec![
        CgroupSample {
            path: Arc::from("/user.slice/user-1000.slice/job-a.scope"),
            cpu_pct: NonNegF32::new(125.0),
            cpu_throttled_pct: Some(NonNegF32::new(4.0)),
            memory_current: Bytes(8 * 1_073_741_824),
            memory_peak: Some(Bytes(10 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(Percent::new(2.0), Percent::ZERO)),
            io_read_bytes_per_sec: 50 * 1_048_576,
            io_write_bytes_per_sec: 10 * 1_048_576,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        },
        CgroupSample {
            path: Arc::from("/user.slice/user-1000.slice"),
            cpu_pct: NonNegF32::new(140.0),
            cpu_throttled_pct: None,
            memory_current: Bytes(12 * 1_073_741_824),
            memory_peak: None,
            memory_psi: None,
            io_read_bytes_per_sec: 60 * 1_048_576,
            io_write_bytes_per_sec: 12 * 1_048_576,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: false,
        },
    ];

    // DeltaEncoder -> DeltaDecoder preserves vmstat, queue_depth, and cgroups.
    let mut enc = DeltaEncoder::new();
    let mut dec = DeltaDecoder::new();
    let first = dec.decode(enc.encode(&base)).expect("decode full");
    assert_eq!(first.cgroups, base.cgroups);
    let mut next = base.clone();
    next.timestamp_ms += 1_000;
    next.memory.oom_kills_delta = Some(2);
    if let Some(leaf) = next.cgroups.first_mut() {
        leaf.oom_kills_delta = 2;
    }
    let second = dec.decode(enc.encode(&next)).expect("decode delta");
    assert_eq!(second.memory.oom_kills_delta, Some(2));
    assert_eq!(second.storage.queue_depth, Some(NonNegF32::new(10.5)));
    assert_eq!(second.cgroups, next.cgroups);

    // HistoryStore interns cgroup paths and drops count to 0 when evicted.
    let mut store = HistoryStore::new(NonZeroUsize::new(2).expect("cap"));
    store.push(base.clone());
    assert_eq!(store.interned_cgroup_path_count(), 2);
    store.push(next.clone());
    assert_eq!(store.interned_cgroup_path_count(), 2);
    let mut empty_cg = base.clone();
    empty_cg.timestamp_ms += 5_000;
    empty_cg.cgroups.clear();
    store.push(empty_cg.clone());
    empty_cg.timestamp_ms += 1_000;
    store.push(empty_cg);
    assert_eq!(store.interned_cgroup_path_count(), 0);

    // Legacy v3 JSON omitting new fields deserializes with None / empty Vec.
    let legacy_mem: MemoryMetrics = serde_json::from_str(
        r#"{"total":1024,"available":512,"used_pct":50.0,"active_anon":256,"cache":128,"swap_total":0,"swap_used":0,"compressed":null,"pageouts_per_sec":null,"pressure_pct":0.0,"psi":null}"#,
    )
    .expect("legacy memory json");
    assert!(legacy_mem.swap_in_pages_per_sec.is_none());
    assert!(legacy_mem.oom_kills_delta.is_none());
    let legacy_st: StorageMetrics = serde_json::from_str(
        r#"{"read_bytes_per_sec":0,"write_bytes_per_sec":0,"busy_pct":0.0,"await_ms":0.0,"psi":null}"#,
    )
    .expect("legacy storage json");
    assert!(legacy_st.queue_depth.is_none());
    let mut snap_val = serde_json::to_value(&base).expect("snap value");
    if let Some(obj) = snap_val.as_object_mut() {
        let _ = obj.remove("cgroups");
    }
    let legacy_snap: SystemSnapshot = serde_json::from_value(snap_val).expect("legacy snap");
    assert_eq!(legacy_snap.cgroups, []);
}

#[test]
fn vmstat_queue_depth_and_cgroup_oom_trigger_expected_anomalies() {
    use baro_core::types::CgroupSample;

    let mut sim = SimCollector::new(31);
    let mut next = sim.collect().expect("base");
    next.memory.oom_kills_delta = Some(2);
    next.cgroups = vec![CgroupSample {
        path: Arc::from("/user.slice/user-1000.slice/job-a.scope"),
        cpu_pct: NonNegF32::new(125.0),
        cpu_throttled_pct: Some(NonNegF32::new(4.0)),
        memory_current: Bytes(8 * 1_073_741_824),
        memory_peak: Some(Bytes(10 * 1_073_741_824)),
        memory_psi: Some(PsiMetric::new(Percent::new(2.0), Percent::ZERO)),
        io_read_bytes_per_sec: 50 * 1_048_576,
        io_write_bytes_per_sec: 10 * 1_048_576,
        oom_kills_delta: 2,
        memory_high_events_delta: 0,
        memory_max_events_delta: 0,
        is_leaf: true,
    }];

    let oom_eval = evaluate(&next, Lens::General);
    assert_eq!(oom_eval.subsystems.memory, HealthState::Stalled);
    let oom_alert = oom_eval.anomaly.expect("oom anomaly");
    assert_eq!(oom_alert.title, "OOM killer triggered");
    assert!(oom_alert.detail.contains("job-a.scope"));

    // Multi-cgroup OOM kills must not attribute all host kills to one leaf cgroup.
    if let Some(first_cg) = next.cgroups.first_mut() {
        first_cg.oom_kills_delta = 1;
    }
    let partial_oom_alert = evaluate(&next, Lens::General)
        .anomaly
        .expect("partial oom anomaly");
    assert_eq!(
        partial_oom_alert.detail,
        "2 OOM kill(s) (1 in cgroup job-a.scope)"
    );

    let mut qd_snap = sim.collect().expect("qd base");
    qd_snap.storage.busy_pct = Percent::new(95.0);
    qd_snap.storage.queue_depth = Some(NonNegF32::new(12.0));
    qd_snap.storage.await_ms = Millis::new(8.0);
    let qd_eval = evaluate(&qd_snap, Lens::General);
    assert!(qd_eval.subsystems.storage >= HealthState::Pressured);
    assert!(
        qd_eval
            .anomaly
            .expect("qd anomaly")
            .detail
            .contains("qdepth 12.0")
    );

    // Swap >= 90% full with active swap-out pages raises memory to Pressured.
    let mut swap_snap = sim.collect().expect("swap base");
    swap_snap.memory.psi = None;
    swap_snap.memory.pressure_pct = Percent::new(10.0);
    swap_snap.memory.swap_total = Bytes(1000);
    swap_snap.memory.swap_used = Bytes(950);
    swap_snap.memory.swap_out_pages_per_sec = Some(5);
    assert_eq!(
        evaluate(&swap_snap, Lens::General).subsystems.memory,
        HealthState::Pressured
    );
}
