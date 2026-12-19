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
    assert_eq!(
        state.active_view().snapshot.unwrap().timestamp_ms,
        changes.after_ms
    );
    state.apply_action(GuiAction::SelectLens(1));
    state.apply_action(GuiAction::UndoLens);
    assert_eq!(state.lens, 0);
    assert!(state.is_scrubbed());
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
