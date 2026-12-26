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
