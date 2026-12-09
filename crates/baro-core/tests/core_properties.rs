use std::num::NonZeroUsize;

use baro_core::history::HistoryStore;
use baro_core::lens::evaluate;
use baro_core::sim::SimCollector;
use baro_core::types::{AttentionBucket, Bytes, HealthState, Lens, Percent, Pid, ProcessSample};
use baro_core::workloads::{WorkloadGroup, WorkloadStabilizer, group_workloads};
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
    fn history_store_maintains_capacity_and_monotonic_timestamps(
        cap in 1usize..40,
        timestamps in prop::collection::vec(0u64..10_000, 1..120),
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
            prop_assert!(pair[0] < pair[1], "timestamps must remain strictly monotonic");
        }
    }

    #[test]
    fn group_workloads_terminates_and_conserves_resources_even_with_cycles(
        entries in prop::collection::vec(
            (1u32..50, 0u32..50, 0.0f32..400.0, 0u64..10_000_000, prop::option::of("[a-z]{2,5}")),
            0..40,
        )
    ) {
        // Deduplicate PIDs so process table invariant matches real OS PIDs.
        let mut seen = std::collections::HashSet::new();
        let samples: Vec<ProcessSample> = entries
            .into_iter()
            .filter_map(|(pid_raw, ppid, cpu, rss, rex_block)| {
                if !seen.insert(pid_raw) {
                    return None;
                }
                Some(ProcessSample {
                    pid: Pid::new(pid_raw)?,
                    ppid,
                    name: format!("proc_{pid_raw}"),
                    cmdline: format!("proc_{pid_raw} --arg"),
                    cwd: Some(String::from("/tmp")),
                    rex_block,
                    cpu_pct: cpu,
                    rss: Bytes(rss),
                    vram: Bytes(rss / 2),
                    io_bytes_per_sec: rss,
                })
            })
            .collect();

        let total_procs = samples.len();
        let total_rss: u64 = samples.iter().map(|p| p.rss.as_u64()).sum();
        let total_vram: u64 = samples.iter().map(|p| p.vram.as_u64()).sum();
        let total_cpu: f32 = samples.iter().map(|p| p.cpu_pct).sum();

        let groups = group_workloads(&samples);
        let grouped_procs: usize = groups.iter().map(|g| g.proc_count).sum();
        let grouped_rss: u64 = groups.iter().map(|g| g.rss.as_u64()).sum();
        let grouped_vram: u64 = groups.iter().map(|g| g.vram.as_u64()).sum();
        let grouped_cpu: f32 = groups.iter().map(|g| g.cpu_pct).sum();

        prop_assert_eq!(grouped_procs, total_procs);
        prop_assert_eq!(grouped_rss, total_rss);
        prop_assert_eq!(grouped_vram, total_vram);
        prop_assert!((grouped_cpu - total_cpu).abs() < 0.05);
    }
}

#[test]
fn stabilizer_hysteresis_and_hover_freeze_behave_deterministically() {
    let make_group = |id: &str, cpu_pct: f32| WorkloadGroup {
        id: id.to_string(),
        label: id.to_string(),
        directory: String::from("~/work"),
        rex_block: None,
        proc_count: 1,
        cpu_pct,
        rss: Bytes(100 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        members: vec![],
    };

    let mut stab = WorkloadStabilizer::new();

    // Tick 1: alpha active (20%), beta idle (1%).
    let r1 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 1.0)],
        false,
    );
    assert_eq!(r1[0].group.id, "alpha");
    assert_eq!(r1[0].bucket, AttentionBucket::Active);
    assert_eq!(r1[1].group.id, "beta");
    assert_eq!(r1[1].bucket, AttentionBucket::Idle);

    // Tick 2: beta spikes for 1 tick -> hysteresis must NOT immediately promote beta.
    let r2 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        true,
    );
    let beta_r2 = r2
        .iter()
        .find(|w| w.group.id == "beta")
        .expect("beta present");
    assert_eq!(beta_r2.bucket, AttentionBucket::Idle);

    // Enable hover-freeze, then tick 3: beta transitions to Pressured after 2 ticks,
    // yet order stays ["alpha", "beta"] because hover_frozen is true!
    stab.set_hover_frozen(true);
    let r3 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        true,
    );
    assert_eq!(r3[0].group.id, "alpha");
    assert_eq!(r3[1].group.id, "beta");
    assert_eq!(r3[1].bucket, AttentionBucket::Pressured);

    // Unfreeze on tick 4: beta moves to the top under Pressured.
    stab.set_hover_frozen(false);
    let r4 = stab.update(
        vec![make_group("alpha", 20.0), make_group("beta", 200.0)],
        true,
    );
    assert_eq!(r4[0].group.id, "beta");
    assert_eq!(r4[0].bucket, AttentionBucket::Pressured);
}

#[test]
fn simulator_preseed_captures_dataloader_starvation_spike() {
    let mut sim = SimCollector::new(7);
    let frames = sim.preseed_history(120);
    let mut store = HistoryStore::default_five_minutes();
    for frame in frames {
        store.push(frame);
    }
    let peak_idx = store.find_peak_pressure_index().expect("non-empty history");
    assert!(
        (76..=84).contains(&peak_idx),
        "expected peak near tick 80, got {peak_idx}"
    );

    let peak = store.get(peak_idx).expect("peak exists");
    let eval = evaluate(peak, Lens::Auto);
    assert_eq!(eval.effective_lens, Lens::MlCompute);
    assert_eq!(eval.health, HealthState::Stalled);
    let anomaly = eval.anomaly.expect("stall anomaly expected");
    assert!(anomaly.title.contains("Dataloader I/O starvation"));
}
