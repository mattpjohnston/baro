use baro_core::hosts::PeerStatus;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::theme::parse_ghostty_theme_tokens;
use baro_core::types::{AttentionBucket, HealthState, HostId, Lens, Percent};
use baro_gui::actions::GuiAction;
use baro_gui::ribbon::{build_ribbon, scrub_index_from_ratio};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiPalette, GuiThemeMode};
use baro_gui::view::{demo_multi_host_collectors, preseed_demo_multi};
use barod::client::PeerUpdate;

#[test]
fn multi_host_peer_updates_and_fast_host_switching_isolate_scrub_state() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 120);

    // Scrub host 0 back cleanly.
    state.begin_scrubbing();
    assert!(state.is_scrubbing());
    state.scrub_to_ratio(0.5);
    assert!(state.is_scrubbed());
    let host0_idx = state.active_index().expect("host0 scrubbed idx");

    // Switch to host 1 and ingest PeerUpdate::Tick cleanly.
    let started = std::time::Instant::now();
    state.select_host(1);
    assert!(!state.is_scrubbing());
    assert!(started.elapsed().as_millis() < 8);
    assert_eq!(state.active_host_index(), 1);
    assert!(state.active_view().is_live);

    let extra = sims.get_mut(1).expect("sim 1").preseed_history(1).remove(0);
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: 1,
        snapshot: Box::new(extra),
        status: PeerStatus::Connected {
            transport: String::from("ts"),
            rtt_ms: Some(4),
        },
    });
    assert_eq!(state.history.len(), 121);

    // Switching back to host 0 restores its exact scrubbed frame index.
    state.select_host(0);
    assert!(state.is_scrubbed());
    assert_eq!(state.active_index(), Some(host0_idx));
}

#[test]
fn ribbon_builder_handles_empty_spike_coloring_and_ratio_clamping() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 1, GuiThemeMode::Dark, Density::Compact, None);
    let empty_ribbon = build_ribbon(&state.history, state.active_index(), Lens::Auto, true);
    assert_eq!(empty_ribbon.offset_label, "Live");
    assert_eq!(empty_ribbon.tracks[0].samples.len(), 0);

    assert_eq!(scrub_index_from_ratio(0, 0.5), None);
    assert_eq!(scrub_index_from_ratio(1, 0.5), Some(0));
    assert_eq!(scrub_index_from_ratio(10, -5.0), Some(0));
    assert_eq!(scrub_index_from_ratio(10, 5.0), Some(9));
    assert_eq!(scrub_index_from_ratio(10, f32::NAN), Some(9));

    preseed_demo_multi(&mut state, &mut sims, 120);
    state.begin_scrubbing();
    state.jump_to_peak_spike();
    assert!(state.is_scrubbed());
    let peak_view = state.active_view();
    assert!(peak_view.ribbon.offset_label.starts_with('-'));
    assert!(
        peak_view.ribbon.tracks[0].samples.len() == 120 && peak_view.ribbon.cursor_ratio < 0.99
    );

    state.return_to_live();
    assert!(!state.is_scrubbing());
    assert!(state.active_view().is_live);
}

#[test]
fn hover_freeze_locks_workload_order_and_buckets_across_live_ticks() {
    let mut sim = SimCollector::with_scenario(9, SimScenario::MlDataloader);
    let frames = sim.preseed_history(30);
    let mut state = GuiState::with_peers(
        vec![(HostId::new("linux-ml").expect("host"), PeerStatus::Local)],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    for frame in frames.iter().take(28) {
        state.push_local_snapshot(frame.clone());
    }

    state.set_hover_frozen(true);
    let before_ids: Vec<(String, AttentionBucket)> = state
        .active_view()
        .workloads
        .iter()
        .map(|w| (w.group.id.clone(), w.bucket))
        .collect();
    assert_ne!(before_ids.len(), 0);

    if let Some(mut mutated) = frames.get(29).cloned() {
        for p in &mut mutated.processes {
            p.cpu_pct = baro_core::types::NonNegF32::ZERO;
        }
        state.push_local_snapshot(mutated);
    }

    let after_ids: Vec<(String, AttentionBucket)> = state
        .active_view()
        .workloads
        .iter()
        .map(|w| (w.group.id.clone(), w.bucket))
        .collect();
    assert_eq!(before_ids, after_ids);
}

#[test]
fn inactive_window_dimming_wakes_immediately_on_background_peer_alert() {
    let label_a = HostId::new("mbp-m4").expect("host a");
    let label_b = HostId::new("linux-ml").expect("host b");
    let mut state = GuiState::with_peers(
        vec![
            (label_a, PeerStatus::Local),
            (
                label_b,
                PeerStatus::Connected {
                    transport: String::from("ts"),
                    rtt_ms: Some(4),
                },
            ),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );

    let mut healthy_sim = SimCollector::with_scenario(1, SimScenario::AgentsMemory);
    let healthy_frame = healthy_sim.preseed_history(5).remove(0);
    state.push_peer_snapshot(0, healthy_frame.clone());
    state.push_peer_snapshot(1, healthy_frame);

    state.set_window_active(false);
    assert_eq!(state.worst_peer_health(), HealthState::Healthy);
    assert!((state.effective_opacity() - 0.80).abs() < 0.001);

    // Inject memory/IO stall onto background peer 1: window wakes immediately to 1.0 opacity.
    let mut stalled = SimCollector::with_scenario(2, SimScenario::MlDataloader)
        .preseed_history(1)
        .remove(0);
    stalled.memory.pressure_pct = Percent::new(88.0);
    if let Some(gpu) = stalled.gpus.first_mut() {
        gpu.throttled = true;
    }
    state.push_peer_snapshot(1, stalled);

    assert_eq!(state.worst_peer_health(), HealthState::Stalled);
    assert!((state.effective_opacity() - 1.0).abs() < 0.001);
}

#[test]
fn command_palette_filtering_actions_and_ghostty_theme_tokens_work() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let ghostty = "\
        background = #1a1b26\n\
        foreground = #c0caf5\n\
        selection-background = #283457\n\
        palette = 4 = #7aa2f7\n\
    ";
    let tokens = parse_ghostty_theme_tokens(ghostty).expect("ghostty tokens");
    let pal = GuiPalette::from_tokens(&tokens);
    assert_ne!(pal.bg_canvas, pal.accent);

    let mut state = GuiState::with_peers(
        slots,
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        Some(tokens),
    );
    preseed_demo_multi(&mut state, &mut sims, 10);

    state.open_palette();
    state.set_palette_query(String::from("gaming lens"));
    let filtered = state.filtered_palette_commands();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered.first().expect("filtered command").action,
        GuiAction::SetLens(Lens::Gaming)
    );

    state.execute_selected_palette_command();
    assert!(!state.palette_open);
    assert_eq!(state.lens, Lens::Gaming);

    state.apply_action(GuiAction::ToggleDensity);
    assert_eq!(state.density, Density::Compact);
    assert!((state.density.metrics().row_height_px - 22.0).abs() < 0.01);

    state.apply_action(GuiAction::ToggleTheme);
    assert!(state.custom_tokens.is_none());
    assert_eq!(state.theme_mode, GuiThemeMode::Daylight);
}
