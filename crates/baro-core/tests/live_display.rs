use baro_core::history::HistoryStore;
use baro_core::presentation::{history_span, network_rate, power_label, short_directory};
use baro_core::profiles::{LensBook, SortBy};
use baro_core::sim::SimCollector;
use baro_core::types::{Bytes, NonNegF32, Watts};
use baro_core::workloads::{PressureContext, WorkloadGroup, WorkloadStabilizer};

#[test]
fn measurements_keep_their_units_and_scope() {
    let mut sample = SimCollector::new(1).preseed_history(1).remove(0);
    let mut history = HistoryStore::default_five_minutes();
    history.push(sample.clone());
    assert_eq!(history_span(&history), "1 sample");
    sample.timestamp_ms += 252_000;
    history.push(sample.clone());
    assert_eq!(history_span(&history), "4m 12s");
    sample.network.recv_bytes_per_sec = 15;
    sample.network.send_bytes_per_sec = 22;
    assert_eq!(network_rate(&sample), 37);

    let gpu = sample.gpus.first_mut().expect("demo GPU");
    gpu.power_w = Some(Watts::new(6.0));
    sample.cpu.power_w = None;
    assert_eq!(power_label(&sample), "GPU 6W");
    sample.cpu.power_w = Some(Watts::new(40.0));
    assert_eq!(power_label(&sample), "CPU+GPU 46W");
    sample.gpus.clear();
    assert_eq!(power_label(&sample), "CPU 40W");
    sample.cpu.power_w = None;
    assert_eq!(power_label(&sample), "");
}

#[test]
fn compact_directories_keep_the_distinguishing_end() {
    assert_eq!(short_directory("/home/me/code/baro", 6), "…/baro");
    assert_eq!(short_directory("C:\\code\\météo", 6), "…météo");
    assert_eq!(short_directory("~/baro", 6), "~/baro");
    assert_eq!(short_directory("/home", 1), "…");
    assert_eq!(short_directory("/home", 0), "");
}

#[test]
fn live_auto_ignores_a_transient_trigger_without_replaying_stale_readings() {
    let lenses = LensBook::default();
    let mut history = HistoryStore::default_five_minutes();
    let mut compute = SimCollector::new(1).preseed_history(1).remove(0);
    let mut quiet = compute.clone();
    quiet.gpus.clear();
    quiet.processes.clear();
    for _ in 0..3 {
        history.push(quiet.clone());
    }
    compute.cpu.power_w = Some(Watts::new(12.0));
    for _ in 0..2 {
        history.push(compute.clone());
        let view = lenses.evaluate_live(1, &history).expect("sample");
        assert_eq!(view.label, "Auto (Default)");
        assert!(lenses.auto_reason_live(&history).starts_with("Default"));
        assert_eq!(view.total_power_w, Some(Watts::new(224.0)));
    }
    history.push(compute);
    assert_eq!(
        lenses.evaluate_live(1, &history).expect("sample").label,
        "Auto (Compute)"
    );
    history.push(quiet);
    assert_eq!(
        lenses.evaluate_live(1, &history).expect("sample").label,
        "Auto (Compute)"
    );
    assert_eq!(
        lenses.evaluate_live(0, &history).expect("sample").label,
        "Default"
    );
}

#[test]
fn live_auto_holds_switch_while_inspecting_and_releases_at_boundary() {
    let lenses = LensBook::default();
    let mut history = HistoryStore::default_five_minutes();
    let mut compute = SimCollector::new(1).preseed_history(1).remove(0);
    let mut quiet = compute.clone();
    quiet.gpus.clear();
    quiet.processes.clear();
    for _ in 0..3 {
        history.push(quiet.clone());
    }
    let held = Some(lenses.resolved_live(1, &history));
    assert_eq!(held, Some(0));

    // Three Compute samples arrive while inspecting: lens stays held at Default,
    // health updates immediately from latest sample, and reason suggests Compute.
    if let Some(gpu) = compute.gpus.first_mut() {
        gpu.throttled = true;
    }
    for _ in 0..3 {
        history.push(compute.clone());
    }
    let held_view = lenses
        .evaluate_live_with_hold(1, &history, held)
        .expect("held view");
    assert_eq!(held_view.label, "Auto (Default)");
    assert_eq!(held_view.health, baro_core::types::HealthState::Stalled);
    assert_eq!(
        lenses.auto_reason_live_with_hold(&history, held),
        "Default · Auto suggests Compute (held while inspecting)"
    );

    // Once inspection ends (hold released), Auto switches cleanly to Compute.
    let released = lenses
        .evaluate_live_with_hold(1, &history, None)
        .expect("released view");
    assert_eq!(released.label, "Auto (Compute)");
}

fn workload(name: &str, cpu: f32, rss: u64) -> WorkloadGroup {
    WorkloadGroup {
        id: name.to_owned(),
        label: name.to_owned(),
        directory: String::new(),
        session_tag: None,
        proc_count: 1,
        cpu_pct: NonNegF32::new(cpu),
        rss: Bytes(rss),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        members: Vec::new(),
    }
}

#[test]
fn live_order_resists_jitter_and_short_spikes_but_follows_sustained_changes() {
    let mut live = WorkloadStabilizer::new();
    let ctx = PressureContext::default();
    let groups = |cpu| vec![workload("build", 32.0, 1024), workload("index", cpu, 256)];
    for cpu in [31.0, 33.0, 30.0, 33.0, 100.0, 31.0, 96.0] {
        let rows = live.update(groups(cpu), ctx);
        assert_eq!(rows.first().expect("build first").group.id, "build");
        assert_eq!(
            rows.last().expect("fresh CPU").group.cpu_pct,
            NonNegF32::new(cpu)
        );
    }
    for _ in 0..3 {
        let _ = live.update(groups(96.0), ctx);
    }
    let rows = live.update(groups(96.0), ctx);
    assert_eq!(rows.first().expect("index first").group.id, "index");
    let sorted = live.reproject(groups(96.0), ctx, SortBy::Memory);
    assert_eq!(sorted.first().expect("memory first").group.id, "build");
}

#[test]
fn a_flapping_signal_cannot_evict_a_confirmed_auto_choice() {
    let mut history = HistoryStore::default_five_minutes();
    let lenses = LensBook::default();
    let compute = SimCollector::new(1).preseed_history(1).remove(0);
    let mut quiet = compute.clone();
    quiet.gpus.clear();
    quiet.processes.clear();
    for _ in 0..3 {
        history.push(compute.clone());
    }
    for _ in 0..12 {
        history.push(quiet.clone());
        history.push(compute.clone());
        assert_eq!(
            lenses.evaluate_live(1, &history).expect("live").label,
            "Auto (Compute)"
        );
    }
    for _ in 0..3 {
        history.push(quiet.clone());
    }
    assert_eq!(
        lenses.evaluate_live(1, &history).expect("live").label,
        "Auto (Default)"
    );
}

fn workload_full(name: &str, cpu: f32, rss: u64, vram: u64, io: u64) -> WorkloadGroup {
    WorkloadGroup {
        id: name.to_owned(),
        label: name.to_owned(),
        directory: String::new(),
        session_tag: None,
        proc_count: 1,
        cpu_pct: NonNegF32::new(cpu),
        rss: Bytes(rss),
        vram: Bytes(vram),
        io_bytes_per_sec: io,
        members: Vec::new(),
    }
}

fn assert_fresh_near_tie_values(sort: SortBy, first: &WorkloadGroup, second: &WorkloadGroup) {
    match sort {
        SortBy::Cpu => {
            assert!((first.cpu_pct.value() - 49.0).abs() < 0.01);
            assert!((second.cpu_pct.value() - 51.0).abs() < 0.01);
        }
        SortBy::Memory => {
            assert_eq!(first.rss.as_u64(), 980_000);
            assert_eq!(second.rss.as_u64(), 1_020_000);
        }
        SortBy::Vram => {
            assert_eq!(first.vram.as_u64(), 3_900_000);
            assert_eq!(second.vram.as_u64(), 4_100_000);
        }
        SortBy::Io => {
            assert_eq!(first.io_bytes_per_sec, 9_800_000);
            assert_eq!(second.io_bytes_per_sec, 10_200_000);
        }
        SortBy::Name => {}
    }
}

#[test]
fn near_tie_hysteresis_holds_across_sort_modes_and_bucket_boundaries() {
    type PairBuilder = fn(bool, bool) -> Vec<WorkloadGroup>;

    let ctx = PressureContext::default();

    // Near-tied CPU, memory, VRAM, and I/O workloads resist alternating jitter within 10% tolerance
    // while updating displayed values immediately and following sustained rises.
    let cases: &[(SortBy, PairBuilder)] = &[
        (SortBy::Cpu, |jitter_b_higher, sustained_b| {
            let (a, b) = if sustained_b {
                (45.0, 92.0)
            } else if jitter_b_higher {
                (49.0, 51.0)
            } else {
                (50.0, 49.5)
            };
            vec![
                workload_full("alpha", a, 512, 0, 0),
                workload_full("beta", b, 512, 0, 0),
            ]
        }),
        (SortBy::Memory, |jitter_b_higher, sustained_b| {
            let (a, b) = if sustained_b {
                (1_000_000, 2_200_000)
            } else if jitter_b_higher {
                (980_000, 1_020_000)
            } else {
                (1_000_000, 990_000)
            };
            vec![
                workload_full("alpha", 15.0, a, 0, 0),
                workload_full("beta", 15.0, b, 0, 0),
            ]
        }),
        (SortBy::Vram, |jitter_b_higher, sustained_b| {
            let (a, b) = if sustained_b {
                (4_000_000, 8_000_000)
            } else if jitter_b_higher {
                (3_900_000, 4_100_000)
            } else {
                (4_000_000, 3_950_000)
            };
            vec![
                workload_full("alpha", 15.0, 512, a, 0),
                workload_full("beta", 15.0, 512, b, 0),
            ]
        }),
        (SortBy::Io, |jitter_b_higher, sustained_b| {
            let (a, b) = if sustained_b {
                (10_000_000, 25_000_000)
            } else if jitter_b_higher {
                (9_800_000, 10_200_000)
            } else {
                (10_000_000, 9_900_000)
            };
            vec![
                workload_full("alpha", 15.0, 512, 0, a),
                workload_full("beta", 15.0, 512, 0, b),
            ]
        }),
    ];

    for &(sort, make_groups) in cases {
        let mut stabilizer = WorkloadStabilizer::new();
        let initial = stabilizer.update_sorted(make_groups(false, false), ctx, sort);
        assert_eq!(initial.first().expect("first").group.id, "alpha");

        // Hold reversed near-tie (within 10% tolerance) for 5 consecutive ticks (past the
        // 2-observation confirmation window): ordering MUST stay pinned while displayed readings
        // reflect the fresh values immediately.
        for tick in 0..5 {
            let rows = stabilizer.update_sorted(make_groups(true, false), ctx, sort);
            let first = rows.first().expect("stable alpha");
            let second = rows.get(1).expect("stable beta");
            assert_eq!(
                first.group.id, "alpha",
                "consecutive near-tie swapped on {sort:?} tick {tick}"
            );
            assert_eq!(second.group.id, "beta");
            assert_fresh_near_tie_values(sort, &first.group, &second.group);
        }

        // Alternating jitter also remains stable.
        for tick in 0..6 {
            let rows = stabilizer.update_sorted(make_groups(tick % 2 == 0, false), ctx, sort);
            assert_eq!(
                rows.first().expect("stable order").group.id,
                "alpha",
                "near-tie oscillated on {sort:?} tick {tick}"
            );
        }

        // Single-tick jump does not swap rows; sustained jump cleanly promotes beta.
        let spike = stabilizer.update_sorted(make_groups(false, true), ctx, sort);
        assert_eq!(spike.first().expect("single spike held").group.id, "alpha");
        let sustained = stabilizer.update_sorted(make_groups(false, true), ctx, sort);
        assert_eq!(sustained.first().expect("sustained swap").group.id, "beta");
    }
}

#[test]
fn bucket_boundary_jitter_requires_sustained_change() {
    let ctx = PressureContext::default();
    let mut boundary = WorkloadStabilizer::new();
    let initial = boundary.update(vec![workload("edge", 4.8, 512)], ctx);
    assert_eq!(
        initial.first().expect("edge").bucket,
        baro_core::types::AttentionBucket::Idle
    );
    for cpu in [5.2, 4.8, 5.3, 4.7, 5.1, 4.9] {
        let rows = boundary.update(vec![workload("edge", cpu, 512)], ctx);
        assert_eq!(
            rows.first().expect("held idle").bucket,
            baro_core::types::AttentionBucket::Idle
        );
    }
    let _ = boundary.update(vec![workload("edge", 5.5, 512)], ctx);
    let promoted = boundary.update(vec![workload("edge", 5.5, 512)], ctx);
    assert_eq!(
        promoted.first().expect("promoted active").bucket,
        baro_core::types::AttentionBucket::Active
    );
}

#[test]
fn multi_gpu_and_unavailable_gpu_preserve_peaks_and_throttled_identity() {
    use baro_core::lens::{evaluate, evaluate_gpu_health, evaluate_subsystems};
    use baro_core::presentation::HistoryPeaks;
    use baro_core::profiles::Metric;
    use baro_core::types::{HealthState, Lens};

    let mut unavailable = SimCollector::new(3).preseed_history(1).remove(0);
    unavailable.gpus.clear();
    let mut history = HistoryStore::default_five_minutes();
    history.push(unavailable.clone());
    assert_eq!(
        HistoryPeaks::from_history(&history).label(Metric::Gpu),
        "--"
    );
    assert_eq!(evaluate_subsystems(&unavailable).gpu, HealthState::Healthy);

    let mut multi = SimCollector::new(3).preseed_history(1).remove(0);
    let mut gpu_high = multi.gpus.first().cloned().expect("gpu_high");
    gpu_high.index = 3;
    gpu_high.name = String::from("RTX 4090");
    gpu_high.throttled = true;
    let mut gpu_low = gpu_high.clone();
    gpu_low.index = 1;
    gpu_low.throttled = false;
    // Sparse, non-zero, descending GPU indices (e.g. Linux NVML exposed devices 3 and 1).
    multi.gpus = vec![gpu_high, gpu_low];

    assert_eq!(
        evaluate_gpu_health(&multi, multi.gpus.first().expect("g3")),
        HealthState::Stalled
    );
    assert_eq!(
        evaluate_gpu_health(&multi, multi.gpus.get(1).expect("g1")),
        HealthState::Healthy
    );
    let ev = evaluate(&multi, Lens::General);
    let detail = ev.anomaly.expect("throttle anomaly").detail;
    assert!(
        detail.contains("GPU 3 (RTX 4090)"),
        "expected sparse GPU index 3 in multi-GPU anomaly detail, got: {detail}"
    );
}

#[test]
fn same_timestamp_comparison_captures_network_pressure_and_disappearing_workloads() {
    use baro_core::comparison::{Change, compare};
    use baro_core::lens::evaluate;
    use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkTracker};
    use baro_core::presentation::HistoryPeaks;
    use baro_core::profiles::Metric;
    use baro_core::types::{HealthState, Lens, Pid, ProcessSample};
    use baro_core::workloads::PressureDomain;
    use std::sync::Arc;

    let mut before = SimCollector::new(7).preseed_history(1).remove(0);
    before.gpus.clear();
    before.network.drops_per_sec = 0;
    before.network.errs_per_sec = 0;
    before.network.evidence = None;
    before.processes = vec![ProcessSample {
        pid: Pid::new(500).expect("pid"),
        ppid: 1,
        name: Arc::from("gone-job"),
        cmdline: Arc::from("gone-job"),
        cwd: None,
        session_tag: Some(Arc::from("baro:gone")),
        cpu_pct: NonNegF32::new(40.0),
        rss: Bytes(256 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    }];

    let mut tracker = NetworkTracker::default();
    let interval = InterfaceInterval {
        interface: String::from("eth0"),
        kind: InterfaceKind::Ethernet,
        direction: Direction::Receive,
        packets: 200,
        drops: 8,
        errors: 2,
    };
    let mut after = before.clone();
    after.timestamp_ms += 3_000;
    after.network.drops_per_sec = 8;
    after.network.errs_per_sec = 2;
    for _ in 0..3 {
        after.network.evidence = tracker.observe([interval.clone()], 1_000);
    }
    after.processes = vec![ProcessSample {
        pid: Pid::new(501).expect("pid"),
        ppid: 1,
        name: Arc::from("new-job"),
        cmdline: Arc::from("new-job"),
        cwd: None,
        session_tag: Some(Arc::from("baro:new")),
        cpu_pct: NonNegF32::new(35.0),
        rss: Bytes(128 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    }];

    let ev = evaluate(&after, Lens::General);
    assert_eq!(ev.health, HealthState::Pressured);
    assert_eq!(ev.pressure_context.domain, PressureDomain::None);

    let mut history = HistoryStore::default_five_minutes();
    history.push(before.clone());
    history.push(after.clone());
    assert_eq!(
        HistoryPeaks::from_history(&history).label(Metric::Network),
        "8/s"
    );

    let cmp = compare(&before, &after).expect("same host comparison");
    assert_eq!(cmp.before_health, HealthState::Healthy);
    assert_eq!(cmp.after_health, HealthState::Pressured);
    assert_eq!(cmp.max_gpu_busy_delta_pp, None);
    assert_eq!(cmp.network_after.drops_per_sec, 8);
    assert_eq!(cmp.network_after.errs_per_sec, 2);
    assert!(
        cmp.workloads
            .iter()
            .any(|w| w.id == "session:baro:gone" && matches!(w.change, Change::BeforeOnly(_)))
    );
    assert!(
        cmp.workloads
            .iter()
            .any(|w| w.id == "session:baro:new" && matches!(w.change, Change::AfterOnly(_)))
    );
}

#[test]
fn format_event_count_stays_within_four_ascii_columns_across_boundaries() {
    use baro_core::types::format_event_count;

    let cases = [
        (0_u64, "0"),
        (8, "8"),
        (9_999, "9999"),
        (10_000, "10k"),
        (10_500, "11k"),
        (999_499, "999k"),
        (999_500, "1.0M"),
        (1_000_000, "1.0M"),
        (1_240_000, "1.2M"),
        (9_949_999, "9.9M"),
        (9_950_000, "10M"),
        (999_499_999, "999M"),
        (999_500_000, "1.0G"),
        (u64::MAX, "18E"),
    ];
    for (value, expected) in cases {
        let got = format_event_count(value);
        assert_eq!(got, expected, "value={value}");
        assert!(got.len() <= 4 && got.is_ascii(), "got={got:?}");
    }
}

#[test]
fn format_rate_stays_within_seven_ascii_columns_across_boundaries() {
    use baro_core::types::format_rate;

    let gib: u64 = 1 << 30;
    let tib: u64 = 1 << 40;
    let cases = [
        (0_u64, "0B/s"),
        (1_023, "1023B/s"),
        (1_024, "1K/s"),
        (3_000, "3K/s"),
        (1_048_575, "1M/s"),
        (1_023 * (1 << 20), "1023M/s"),
        (gib - 1, "1.0G/s"),
        (99 * gib + (9 * gib) / 10, "99.9G/s"),
        (99 * gib + (99 * gib) / 100, "100G/s"),
        (100 * gib, "100G/s"),
        (1_023 * gib + (4 * gib) / 10, "1023G/s"),
        (1_023 * gib + (96 * gib) / 100, "1.0T/s"),
        (tib, "1.0T/s"),
        (u64::MAX, "16.0E/s"),
    ];
    for (value, expected) in cases {
        let got = format_rate(value);
        assert_eq!(got, expected, "value={value}");
        assert!(got.len() <= 7 && got.is_ascii(), "got={got:?}");
    }
}
