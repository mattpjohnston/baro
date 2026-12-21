use baro_core::sim::{SimCollector, SimScenario};
use baro_gui::actions::GuiAction;
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};

fn demo() -> GuiState {
    let mut state = GuiState::new(GuiThemeMode::Daylight, Density::Comfortable);
    for frame in SimCollector::with_scenario(4, SimScenario::GamingStutter).preseed_history(120) {
        state.push_local_snapshot(frame);
    }
    state
}

#[test]
fn explicit_comparison_keeps_both_sample_times_and_does_not_drift() {
    let mut state = demo();
    state.step_scrub(-5);
    let before = state.active_view().snapshot.unwrap().timestamp_ms;
    state.apply_action(GuiAction::PinSample);
    state.step_scrub(3);
    let after = state.active_view().snapshot.unwrap().timestamp_ms;
    state.apply_action(GuiAction::CompareSample);
    let changes = state.changes().unwrap();
    assert_eq!((changes.before_ms, changes.after_ms), (before, after));
    assert!(changes.baseline_period.is_none());
    state.apply_action(GuiAction::ReturnToLive);
    assert!(state.changes().is_none());
    assert!(state.pinned_time().is_none());
}

#[test]
fn peak_shortcut_finds_a_real_healthy_sample_and_undo_restores_the_lens() {
    let mut state = demo();
    state.apply_action(GuiAction::ComparePeak);
    let changes = state.changes().unwrap();
    assert_eq!(
        changes.before_health,
        baro_core::types::HealthState::Healthy
    );
    assert!(changes.before_ms < changes.after_ms);
    let period = changes.baseline_period.expect("automatic period");
    assert!(period.sample_count >= 3);
    assert!(period.first_ms <= changes.before_ms && changes.before_ms <= period.last_ms);
    assert!(period.last_ms < changes.after_ms);
    assert_eq!(
        state.active_view().snapshot.unwrap().timestamp_ms,
        changes.after_ms
    );
    let before = changes.before_ms;
    state.dismiss_panel();
    state.apply_action(GuiAction::CompareSample);
    let reopened = state.changes().expect("same comparison");
    assert_eq!(reopened.before_ms, before);
    assert_eq!(reopened.baseline_period, Some(period));
    state.apply_action(GuiAction::SelectLens(1));
    state.apply_action(GuiAction::UndoLens);
    assert_eq!(state.lens, 0);
    assert!(state.is_scrubbed());
}

#[test]
fn automatic_pin_keeps_its_period_only_when_the_whole_period_precedes_the_cursor() {
    let mut state = demo();
    state.apply_action(GuiAction::ComparePeak);
    let peak = state.changes().expect("peak comparison");
    let before = peak.before_ms;
    let after = peak.after_ms;
    let period = peak.baseline_period.expect("period");
    assert!(before < period.last_ms);

    let peak_index = state.active_index().expect("peak index");
    let period_end = state
        .history()
        .index_by_timestamp(period.last_ms)
        .expect("period end");
    let steps = isize::try_from(peak_index - period_end).expect("step count");
    state.dismiss_panel();
    state.step_scrub(-steps);
    state.apply_action(GuiAction::CompareSample);
    let earlier = state.changes().expect("exact pair within period");
    assert_eq!(
        (earlier.before_ms, earlier.after_ms),
        (before, period.last_ms)
    );
    assert!(earlier.baseline_period.is_none());

    state.dismiss_panel();
    state.step_scrub(steps);
    state.apply_action(GuiAction::CompareSample);
    let restored = state.changes().expect("restored peak comparison");
    assert_eq!((restored.before_ms, restored.after_ms), (before, after));
    assert_eq!(restored.baseline_period, Some(period));
}

#[test]
fn same_sample_is_never_compared_or_replaced_by_a_different_baseline() {
    let mut state = demo();
    state.apply_action(GuiAction::PinSample);
    let pin = state.pinned_time();
    state.apply_action(GuiAction::CompareSample);
    assert!(state.changes().is_none());
    assert_eq!(state.pinned_time(), pin);
    assert!(state.comparison_error().is_some());
}

#[test]
fn quick_glance_ends_at_the_cursor_and_does_not_leak_future_samples() {
    let mut state = demo();
    let model = baro_gui::quick_glance::build_quick_glance_model(&state, false);
    assert_eq!(model.vitals.first().unwrap().history.len(), 60);
    state.step_scrub(-115);
    let model = baro_gui::quick_glance::build_quick_glance_model(&state, false);
    let end = state.active_index().unwrap() + 1;
    assert_eq!(
        model.vitals.first().unwrap().history,
        state.active_view().ribbon.tracks[0]
            .samples
            .get(..end)
            .unwrap()
    );
    assert!(end < 60);
}

#[test]
fn cancelling_a_preview_restores_the_original_and_accepting_is_undoable() {
    let mut state = demo();
    state.apply_action(GuiAction::PreviewLenses);
    state.set_lens(1);
    state.dismiss_panel();
    assert_eq!(state.lens, 0);
    state.apply_action(GuiAction::PreviewLenses);
    state.set_lens(1);
    state.set_lens(2);
    state.keep_preview();
    assert_eq!(state.lens, 2);
    state.apply_action(GuiAction::UndoLens);
    assert_eq!(state.lens, 0);
}

#[test]
fn a_pin_cannot_slide_to_a_different_sample_when_history_rolls_over() {
    let mut state = demo();
    state.scrub_to_ratio(0.0);
    state.apply_action(GuiAction::PinSample);
    let mut next = state.history().latest().unwrap().clone();
    for _ in 0..state.history().capacity() {
        next.timestamp_ms += 1000;
        state.push_local_snapshot(next.clone());
    }
    state.scrub_to_ratio(1.0);
    state.apply_action(GuiAction::CompareSample);
    assert!(state.changes().is_none());
    assert_eq!(state.pinned_time(), None);
    assert!(state.comparison_error().unwrap().contains("left"));
}

#[test]
fn quick_glance_uses_the_last_sixty_raw_readings_even_after_ribbon_downsampling() {
    let mut state = GuiState::new(GuiThemeMode::Native, Density::Comfortable);
    for frame in SimCollector::with_scenario(4, SimScenario::GamingStutter).preseed_history(680) {
        state.push_local_snapshot(frame);
    }
    for delta in [0, -29, -500] {
        state.step_scrub(delta);
        let model = baro_gui::quick_glance::build_quick_glance_model(&state, false);
        let cpu = model.vitals.first().unwrap();
        assert_eq!(cpu.history.len(), 60);
        let end = state.active_index().unwrap() + 1;
        for (i, sample) in cpu.history.iter().enumerate() {
            let expected = state
                .history()
                .get(end - 60 + i)
                .unwrap()
                .cpu
                .total_pct
                .value()
                / 100.;
            assert_eq!(sample.norm, Some(expected));
        }
    }
}
#[test]
fn opening_and_dismissing_the_picker_preserves_a_prior_undo() {
    for cancel in [true, false] {
        let mut state = demo();
        state.set_lens(1);
        state.apply_action(GuiAction::PreviewLenses);
        state.set_lens(2);
        if cancel {
            state.dismiss_panel();
        } else {
            state.set_lens(1);
            state.keep_preview();
        }
        state.apply_action(GuiAction::UndoLens);
        assert_eq!(state.lens, 0);
    }
}

#[test]
fn training_investigation_survives_a_host_switch_and_disconnection() {
    use baro_core::collector::Collector as _;
    use baro_core::hosts::PeerStatus;
    use baro_gui::view::{demo_multi_host_collectors, preseed_demo_multi};
    use barod::client::PeerUpdate;

    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 1, GuiThemeMode::Native, Density::Compact, None);
    preseed_demo_multi(&mut state, &mut sims, 120);
    state.apply_action(GuiAction::ComparePeak);
    let report = state.changes().expect("training incident");
    let period = report.baseline_period.expect("automatic baseline");
    let workload = report
        .workloads
        .first()
        .expect("training workload")
        .id
        .clone();
    assert_eq!(workload, "tree:1010:train_eval.py");
    state.dismiss_panel();
    state.select_workload(workload.clone(), true);
    state.select_host(2);
    assert!(state.pinned_time().is_none());
    assert!(!state.inspector_open);
    state.apply_action(GuiAction::PinSample);
    state.apply_peer_update(PeerUpdate::Status {
        host_idx: 1,
        status: PeerStatus::Reconnecting { last_error: None },
    });
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: Vec::new(),
        status: PeerStatus::Local,
    });
    state.select_host(1);
    let view = state.active_view();
    assert_eq!(view.host_label, "linux-ml");
    assert_eq!(view.ribbon.offset_label, "Stale");
    assert_eq!(view.selected_workload.unwrap().group.id, workload);
    assert!(state.inspector_open);
    state.apply_action(GuiAction::CompareSample);
    let resumed = state.changes().expect("original comparison");
    assert_eq!(
        (resumed.before_ms, resumed.after_ms),
        (1_765_320_066_000, 1_765_320_080_000)
    );
    assert_eq!(resumed.baseline_period, Some(period));
    assert_eq!(
        resumed.workloads.first().expect("training workload").id,
        workload
    );
    state.dismiss_panel();
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: 1,
        snapshot: Box::new(sims.get_mut(1).unwrap().collect().unwrap()),
        status: PeerStatus::Local,
    });
    let fresh = state.active_view();
    assert_ne!(fresh.ribbon.offset_label, "Stale");
    assert_eq!(fresh.snapshot.unwrap().timestamp_ms, 1_765_320_080_000);
    assert_eq!(fresh.selected_workload.unwrap().group.id, workload);
}

#[test]
fn a_missing_inspected_workload_cannot_be_replaced_by_the_first_row() {
    let mut state = demo();
    state.toggle_inspector();
    let selected = state.selected_workload_id.clone().expect("selected");
    let mut next = state.history().latest().unwrap().clone();
    next.timestamp_ms += 1000;
    next.processes.clear();
    state.push_local_snapshot(next);
    assert!(state.inspector_open);
    assert!(state.active_view().selected_workload.is_none());
    assert_eq!(state.selected_workload_id.as_ref(), Some(&selected));
}
