use baro_core::comparison::{Change, compare, peak_pair, preceding_healthy};
use baro_core::history::HistoryStore;
use baro_core::sim::SimCollector;
use baro_core::types::{Bytes, HealthState, HostId, NonNegF32, Percent, Pid, SystemSnapshot};

fn sample() -> SystemSnapshot {
    SimCollector::new(7).preseed_history(1).remove(0)
}

#[test]
fn peak_needs_a_real_spike_and_an_earlier_healthy_sample_on_that_host() {
    let mut history = HistoryStore::default_five_minutes();
    assert_eq!(peak_pair(&history), None);
    let mut healthy = sample();
    history.push(healthy.clone());
    assert_eq!(peak_pair(&history), None);
    assert_eq!(preceding_healthy(&history, 0), None);
    assert_eq!(preceding_healthy(&history, usize::MAX), None);

    let mut spike = healthy.clone();
    spike.host.id = HostId::localhost();
    spike.memory.pressure_pct = Percent::new(99.0);
    history.push(spike.clone());
    assert_eq!(peak_pair(&history), None);

    healthy.host.id = spike.host.id.clone();
    history.push(healthy.clone());
    history.push(healthy);
    let mut pressure = spike.clone();
    pressure.memory.pressure_pct = Percent::new(80.0);
    history.push(pressure);
    history.push(spike);
    assert_eq!(preceding_healthy(&history, 3), Some(2));
    assert_eq!(peak_pair(&history), Some((3, 5)));
}

#[test]
fn rejects_different_hosts_and_non_increasing_times() {
    let before = sample();
    let mut after = before.clone();
    assert!(compare(&before, &after).is_none());
    after.timestamp_ms += 1;
    assert!(compare(&after, &before).is_none());
    let same = compare(&before, &after).expect("different times");
    assert!(same.workloads.is_empty());
    after.host.id = HostId::localhost();
    assert!(compare(&before, &after).is_none());
}

#[test]
fn shared_demo_peak_reports_grouped_changes_and_health() {
    let mut history = HistoryStore::default_five_minutes();
    for frame in SimCollector::new(7).preseed_history(120) {
        history.push(frame);
    }
    let (a, b) = peak_pair(&history).expect("seeded spike");
    assert_eq!((a, b), (77, 80));
    let result = compare(
        history.get(a).expect("baseline"),
        history.get(b).expect("peak"),
    )
    .expect("same host");
    assert!(!result.partial);
    assert_eq!(result.before_health, HealthState::Healthy);
    assert_eq!(result.after_health, HealthState::Stalled);
    assert!((result.memory_delta_pp - 2.8125).abs() < 0.001);
    assert!(result.cpu_delta_pp > 14.0);
    assert!(result.max_gpu_busy_delta_pp.is_some_and(|d| d < -35.0));
    assert!(result.storage_await_delta_ms > 2.0);
    assert_eq!(result.workloads.len(), 1);
    let group = result.workloads.first().expect("changed group");
    assert_eq!(group.label, "train_eval.py");
    assert!(
        matches!(group.change, Change::Both { cpu_delta_pp, io_delta_bytes_per_sec, .. } if (cpu_delta_pp - 180.0).abs() < 0.01 && io_delta_bytes_per_sec > 1_073_741_824)
    );
    let text = result.lines(1).join("\n");
    assert!(text.contains("Healthy -> Stalled"));
    assert!(text.contains("I/O"));
    assert!(text.contains("train_eval.py"));
    assert!(!result.lines(0).join("\n").contains("train_eval.py"));
}

#[test]
fn stable_ids_keep_same_named_sessions_apart_and_rank_by_change() {
    let mut before = sample();
    let mut first = before.processes.remove(0);
    first.name = "worker".into();
    first.session_tag = Some("one".into());
    first.cpu_pct = NonNegF32::new(500.0);
    let mut second = first.clone();
    second.pid = Pid::ONE;
    second.session_tag = Some("two".into());
    second.rss = Bytes(u64::MAX);
    before.processes = vec![first.clone(), second.clone()];
    let mut after = before.clone();
    after.timestamp_ms += 1;
    first.cpu_pct = NonNegF32::new(501.0);
    second.rss = Bytes(0);
    second.name = "renamed".into();
    after.processes = vec![second, first];
    let result = compare(&before, &after).expect("same host");
    let top = result.workloads.first().expect("changed group");
    assert_eq!(top.id, "session:two");
    assert!(
        matches!(top.change, Change::Both { rss_delta_bytes, .. } if rss_delta_bytes == -i128::from(u64::MAX))
    );
    assert_eq!(result.workloads.len(), 2);
    assert!(result.lines(1).last().expect("one row").contains("RSS -"));
    after.processes.reverse();
    let reordered = compare(&before, &after).expect("same samples");
    assert_eq!(result.lines(5), reordered.lines(5));
}

#[test]
fn one_sided_observations_have_no_invented_zero_baseline() {
    let mut before = sample();
    before.processes.truncate(1);
    let mut after = before.clone();
    after.timestamp_ms += 1;
    after.processes.first_mut().expect("process").pid = Pid::ONE;
    let result = compare(&before, &after).expect("same host");
    let json = serde_json::to_value(&result).expect("serializable observations");
    assert_eq!(result.workloads.len(), 2);
    assert!(
        result
            .workloads
            .iter()
            .any(|g| matches!(g.change, Change::BeforeOnly(_)))
    );
    assert!(
        result
            .workloads
            .iter()
            .any(|g| matches!(g.change, Change::AfterOnly(_)))
    );
    assert!(json.pointer("/workloads/0/cpu_delta_pp").is_none());
    assert!(json.pointer("/workloads/0/cpu_pct").is_some());
}

#[test]
fn missing_processes_or_compaction_cannot_create_a_workload_drop() {
    let before = sample();
    let mut after = before.clone();
    after.timestamp_ms += 1;
    after.compacted_omitted_procs = 3;
    after.processes.truncate(1);
    after.gpus.clear();
    let partial = compare(&before, &after).expect("partial history");
    assert!(partial.partial);
    assert_eq!(partial.max_gpu_busy_delta_pp, None);
    assert!(partial.lines(0).join("\n").contains("Partial"));
    assert!(partial.workloads.is_empty());
    after.processes.clear();
    after.compacted_omitted_procs = 0;
    let missing = compare(&before, &after).expect("missing process list");
    assert!(missing.partial);
    assert!(missing.workloads.is_empty());
}

#[test]
fn compact_summary_bounds_untrusted_labels_and_extreme_values() {
    let mut before = sample();
    before.processes.truncate(1);
    before.processes.first_mut().expect("process").name =
        "\n\r\t\u{1b}界界界界界界界界界界界界".into();
    let mut after = before.clone();
    after.timestamp_ms = u64::MAX;
    after.processes.first_mut().expect("process").cpu_pct = NonNegF32::new(f32::MAX);
    let result = compare(&before, &after).expect("same host");
    for line in result.lines(usize::MAX) {
        assert!(!line.chars().any(char::is_control));
        assert!(
            line.chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum::<usize>()
                <= 54
        );
    }
}

#[test]
fn frame_time_needs_two_readings_for_the_same_game() {
    let mut frames = SimCollector::with_scenario(7, baro_core::sim::SimScenario::GamingStutter)
        .preseed_history(81);
    let before = frames.remove(0);
    let mut after = frames.pop().expect("spike");
    let report = compare(&before, &after).expect("same host");
    assert!(report.frame_time_delta_ms.is_some_and(|delta| delta > 12.0));
    assert!(report.lines(0).join("\n").contains("Frame time +"));
    after.frame.as_mut().expect("game").target_name = "other".to_owned();
    assert!(
        compare(&before, &after)
            .expect("same host")
            .frame_time_delta_ms
            .is_none()
    );
}

#[test]
fn partial_summary_keeps_a_complete_group_and_its_largest_change() {
    let mut before = sample();
    before.compacted_omitted_procs = 20;
    let mut after = before.clone();
    after.timestamp_ms += 1;
    let process = after.processes.first_mut().expect("training process");
    process.cpu_pct = NonNegF32::new(144.0);
    process.io_bytes_per_sec = 4 * 1_073_741_824;
    process.rss = Bytes(0);
    process.vram = Bytes(0);
    let report = compare(&before, &after).expect("same host");
    assert!(report.partial);
    let lines = report.lines(1);
    let row = lines.last().expect("matched group");
    assert!(row.contains("train_eval.py  I/O +"));
    assert!(row.contains("G/s"));
}
