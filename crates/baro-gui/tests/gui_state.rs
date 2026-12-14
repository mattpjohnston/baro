use baro_core::hosts::PeerStatus;
use baro_core::lens::evaluate;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::theme::parse_ghostty_theme_tokens;
use baro_core::types::{AttentionBucket, HealthState, HostId, Lens, Millis, Percent};
use baro_gui::actions::{GuiAction, WorkspaceKeyOutcome, map_workspace_key};
use baro_gui::ribbon::{build_ribbon, scrub_index_from_ratio};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiPalette, GuiThemeMode};
use baro_gui::view::{build_subsystem_rows, demo_multi_host_collectors, preseed_demo_multi};
use barod::client::PeerUpdate;

#[test]
fn multi_host_peer_updates_and_fast_host_switching_isolate_scrub_state() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 120);

    // Scrub host 0 back cleanly and open inspector + freeze hover.
    state.begin_scrubbing();
    assert!(state.is_scrubbing());
    assert!(state.scrub_to_ratio(0.5));
    assert!(!state.scrub_to_ratio(0.5));
    assert!(state.is_scrubbed());
    let host0_idx = state.active_index().expect("host0 scrubbed idx");
    state.toggle_inspector();
    assert!(state.inspector_open);
    state.set_hover_frozen(true);
    assert!(state.stabilizer.is_hover_frozen());

    // Switch to host 1: inspector_open stays false on unselected host, while shared pointer hover freezes host 1 cleanly.
    let started = std::time::Instant::now();
    state.select_host(1);
    assert!(!state.is_scrubbing());
    assert!(!state.inspector_open);
    assert!(state.stabilizer.is_hover_frozen());
    assert!(started.elapsed().as_millis() < 8);
    assert_eq!(state.active_host_index(), 1);
    assert!(state.active_view().is_live);

    // Moving pointer away releases host 1 AND keeps host 0 unfrozen when switched back; host 0 inspector reappears.
    state.set_hover_frozen(false);

    let extra = sims.get_mut(1).expect("sim 1").preseed_history(1).remove(0);
    assert!(state.apply_peer_updates([PeerUpdate::Tick {
        host_idx: 1,
        snapshot: Box::new(extra),
        status: PeerStatus::Connected {
            transport: String::from("ts"),
            rtt_ms: Some(4),
        },
    }]));
    assert_eq!(state.history().len(), 121);

    // Switching back to host 0 restores its exact scrubbed frame index, open inspector, and unfrozen state.
    state.select_host(0);
    assert!(state.is_scrubbed());
    assert!(state.inspector_open);
    assert!(!state.stabilizer.is_hover_frozen());
    assert_eq!(state.active_index(), Some(host0_idx));
}

#[test]
fn ribbon_builder_handles_empty_spike_coloring_and_ratio_clamping() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 1, GuiThemeMode::Dark, Density::Compact, None);
    let empty_ribbon = build_ribbon(
        state.history(),
        state.ribbon_frames(),
        state.active_index(),
        None,
        true,
    );
    assert_eq!(empty_ribbon.offset_label, "Live");
    assert_eq!(empty_ribbon.tracks[0].samples.len(), 0);

    assert_eq!(scrub_index_from_ratio(0, 0.5), None);
    assert_eq!(scrub_index_from_ratio(1, 0.5), Some(0));
    assert_eq!(scrub_index_from_ratio(10, -5.0), Some(0));
    assert_eq!(scrub_index_from_ratio(10, 5.0), Some(9));
    assert_eq!(scrub_index_from_ratio(10, f32::NAN), Some(9));

    preseed_demo_multi(&mut state, &mut sims, 120);
    // Live-edge drag (`ratio = 1.0`) keeps Dragging state alive so leftward motion still scrubs.
    state.begin_scrubbing();
    assert!(!state.scrub_to_ratio(1.0));
    assert!(state.is_scrubbing());
    assert!(state.scrub_to_ratio(0.4));
    assert!(state.is_scrubbed());
    assert!(state.is_scrubbing());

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

    // Palette query is capped at 64 characters without panicking on multi-byte UTF-8.
    state.set_palette_query("é".repeat(80));
    assert_eq!(state.palette_query.chars().count(), 64);
}

#[test]
fn full_900_frame_ribbon_tracks_old_spikes_and_single_frame_scrub_pauses() {
    let mut state = GuiState::with_peers(
        vec![(HostId::new("linux-ml").expect("id"), PeerStatus::Local)],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let mut healthy = SimCollector::with_scenario(1, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    healthy.cpu.psi = None;
    healthy.cpu.irq_psi = None;
    healthy.memory.psi = None;
    healthy.memory.pressure_pct = Percent::new(10.0);
    healthy.storage.psi = None;
    healthy.storage.await_ms = Millis::new(1.0);
    for g in &mut healthy.gpus {
        g.throttled = false;
    }
    healthy.frame = None;
    healthy.network.drops_per_sec = 0;
    healthy.network.errs_per_sec = 0;

    // 1-frame buffer stepping backward pauses cleanly instead of returning to Live.
    state.push_local_snapshot(healthy.clone());
    assert!(!state.has_pressure_spike());
    assert!(
        state
            .palette_commands()
            .iter()
            .all(|c| c.action != GuiAction::JumpToPeakSpike)
    );
    state.step_scrub(-1);
    assert!(state.is_scrubbed());
    state.return_to_live();

    // Populate 900 frames with a stall spike at index 200 (~11 minutes old).
    for idx in 1..900_u64 {
        let mut frame = healthy.clone();
        frame.timestamp_ms = healthy.timestamp_ms + idx * 1_000;
        if idx == 200
            && let Some(gpu) = frame.gpus.first_mut()
        {
            gpu.throttled = true;
        }
        state.push_local_snapshot(frame);
    }
    assert_eq!(state.history().len(), 900);
    assert!(state.has_pressure_spike());
    state.jump_to_peak_spike();
    assert_eq!(state.active_index(), Some(200));

    let view = state.active_view();
    assert_eq!(view.ribbon.tracks[0].samples.len(), 300);
    assert!(
        view.ribbon.cursor_ratio > 0.20 && view.ribbon.cursor_ratio < 0.25,
        "unexpected cursor ratio {} for frame 200/899",
        view.ribbon.cursor_ratio
    );

    // Push past 900-frame capacity so the old frame-200 spike evicts cleanly while a new tail spike tracks live.
    state.return_to_live();
    for idx in 900..1150_u64 {
        let mut frame = healthy.clone();
        frame.timestamp_ms = healthy.timestamp_ms + idx * 1_000;
        state.push_local_snapshot(frame);
    }
    assert_eq!(state.history().len(), 900);
    assert_eq!(state.ribbon_frames().len(), 900);
    assert!(!state.has_pressure_spike());

    let mut latest_spike = healthy.clone();
    latest_spike.timestamp_ms = healthy.timestamp_ms + 1150 * 1_000;
    if let Some(gpu) = latest_spike.gpus.first_mut() {
        gpu.throttled = true;
    }
    state.push_local_snapshot(latest_spike);
    assert_eq!(state.history().len(), 900);
    assert_eq!(state.ribbon_frames().len(), 900);
    assert!(state.has_pressure_spike());
    assert_eq!(
        state.ribbon_frames().front().map(|f| f.subsystems.gpu),
        Some(HealthState::Healthy)
    );
    assert_eq!(
        state.ribbon_frames().back().map(|f| f.subsystems.gpu),
        Some(HealthState::Stalled)
    );
}

#[test]
fn empty_peers_preserve_custom_tokens_key_guards_work_and_multi_gpu_isolates_faults() {
    let tokens = parse_ghostty_theme_tokens("background = #1a1b26\npalette = 4 = #7aa2f7\n")
        .expect("tokens");
    let state = GuiState::with_peers(
        vec![],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        Some(tokens),
    );
    assert_eq!(state.custom_tokens, Some(tokens));

    assert_eq!(
        map_workspace_key("h", true, false),
        WorkspaceKeyOutcome::Ignore
    );
    assert_eq!(
        map_workspace_key("space", false, true),
        WorkspaceKeyOutcome::Ignore
    );
    assert_eq!(
        map_workspace_key("[", false, true),
        WorkspaceKeyOutcome::StepScrub(-1)
    );
    assert_eq!(
        map_workspace_key("b", false, false),
        WorkspaceKeyOutcome::Action(GuiAction::ToggleRail)
    );

    let mut snap = SimCollector::with_scenario(4, SimScenario::MlDataloader)
        .preseed_history(5)
        .remove(0);
    snap.storage.psi = None;
    snap.storage.await_ms = Millis::new(1.0);
    let mut gpu0 = snap.gpus.first().cloned().expect("gpu0");
    gpu0.index = 0;
    gpu0.throttled = true;
    let mut gpu1 = gpu0.clone();
    gpu1.index = 1;
    gpu1.throttled = false;
    snap.gpus = vec![gpu0, gpu1];
    snap.network.recv_bytes_per_sec = 0;
    snap.network.send_bytes_per_sec = 0;
    snap.network.drops_per_sec = 0;
    snap.network.errs_per_sec = 3;

    let ev = evaluate(&snap, Lens::Auto);
    let rows = build_subsystem_rows(&snap, &ev);
    let gpu0_row = rows.iter().find(|r| r.label == "GPU 0").expect("GPU 0 row");
    let gpu1_row = rows.iter().find(|r| r.label == "GPU 1").expect("GPU 1 row");
    assert_eq!(gpu0_row.state, HealthState::Stalled);
    assert_eq!(gpu1_row.state, HealthState::Healthy);

    let net_row = rows
        .iter()
        .find(|r| r.label == "Network")
        .expect("Network row");
    assert!(net_row.pct.abs() < 0.001);
    assert!(net_row.context.contains("3 errs"));

    let cpu_row = rows.iter().find(|r| r.label == "CPU").expect("CPU row");
    assert!(cpu_row.context.contains("cores"));
}

#[test]
fn empty_host_switch_resets_hover_freeze_and_auto_collapsed_rail_blocks_toggle() {
    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("local").expect("id"), PeerStatus::Local),
            (HostId::new("linux-ml").expect("id"), PeerStatus::Connecting),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let snap = SimCollector::with_scenario(1, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    state.push_local_snapshot(snap);

    state.set_hover_frozen(true);
    assert!(state.stabilizer.is_hover_frozen());
    // Switching to an empty host resets hover freeze instead of sticking after unmount.
    state.select_host(1);
    assert!(!state.stabilizer.is_hover_frozen());
    state.select_host(0);
    assert!(!state.stabilizer.is_hover_frozen());

    assert!(!state.rail_collapsed);
    state.set_rail_auto_collapsed(true);
    state.apply_action(GuiAction::ToggleRail);
    assert!(!state.rail_collapsed);
    assert!(
        state
            .palette_commands()
            .iter()
            .all(|cmd| cmd.action != GuiAction::ToggleRail)
    );

    state.set_rail_auto_collapsed(false);
    assert!(!state.rail_collapsed);
    assert!(
        state
            .palette_commands()
            .iter()
            .any(|cmd| cmd.action == GuiAction::ToggleRail)
    );
    state.apply_action(GuiAction::ToggleRail);
    assert!(state.rail_collapsed);

    // Medium 2: shrinking available palette commands clamps palette_selected on auto-collapse.
    state.open_palette();
    let initial_len = state.filtered_palette_commands().len();
    state.move_palette_selection(isize::MAX);
    assert_eq!(state.palette_selected, initial_len.saturating_sub(1));
    state.set_rail_auto_collapsed(true);
    let collapsed_cmds = state.filtered_palette_commands();
    assert_eq!(collapsed_cmds.len(), initial_len.saturating_sub(1));
    assert_eq!(
        state.palette_selected,
        collapsed_cmds.len().saturating_sub(1)
    );
    state.execute_selected_palette_command();
    assert_eq!(state.density, Density::Compact);
}

#[test]
fn palette_selection_clamps_when_final_spike_evicts_while_open() {
    let mut state = GuiState::with_peers(
        vec![(HostId::new("linux-ml").expect("id"), PeerStatus::Local)],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let mut healthy = SimCollector::with_scenario(1, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    healthy.cpu.psi = None;
    healthy.cpu.irq_psi = None;
    healthy.memory.psi = None;
    healthy.memory.pressure_pct = Percent::new(10.0);
    healthy.storage.psi = None;
    healthy.storage.await_ms = Millis::new(1.0);
    for g in &mut healthy.gpus {
        g.throttled = false;
    }
    healthy.frame = None;
    healthy.network.drops_per_sec = 0;
    healthy.network.errs_per_sec = 0;

    let mut spike = healthy.clone();
    if let Some(gpu) = spike.gpus.first_mut() {
        gpu.throttled = true;
    }
    state.push_local_snapshot(spike);
    for idx in 1..900_u64 {
        let mut frame = healthy.clone();
        frame.timestamp_ms = healthy.timestamp_ms + idx * 1_000;
        state.push_local_snapshot(frame);
    }
    assert!(state.has_pressure_spike());

    state.open_palette();
    let with_spike_len = state.filtered_palette_commands().len();
    state.move_palette_selection(isize::MAX);
    assert_eq!(state.palette_selected, with_spike_len.saturating_sub(1));

    // Evicting the sole spike shrinks available commands by 1 and clamps palette_selected cleanly.
    let mut evicting = healthy.clone();
    evicting.timestamp_ms = healthy.timestamp_ms + 900 * 1_000;
    state.push_local_snapshot(evicting);
    assert!(!state.has_pressure_spike());
    let without_spike = state.filtered_palette_commands();
    assert_eq!(without_spike.len(), with_spike_len.saturating_sub(1));
    assert_eq!(
        state.palette_selected,
        without_spike.len().saturating_sub(1)
    );
    state.execute_selected_palette_command();
    assert!(state.rail_collapsed);
}
