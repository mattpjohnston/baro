use std::num::NonZeroUsize;
use std::sync::Arc;

use baro_core::history::HistoryStore;
use baro_core::lens::evaluate;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    AttentionBucket, Bytes, Celsius, HealthState, Lens, NonNegF32, Percent, Pid, ProcessSample,
    PsiMetric,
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
    let eval = evaluate(peak, Lens::Auto);
    assert_eq!(eval.effective_lens, Lens::MlCompute);
    assert_eq!(eval.health, HealthState::Stalled);
    let anomaly = eval.anomaly.expect("stall anomaly expected");
    assert!(anomaly.title.contains("Dataloader I/O starvation"));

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
            .contains("CPU-bound")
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
