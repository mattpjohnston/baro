use std::sync::Arc;
use std::time::Duration;

use baro_core::collector::Collector as _;
use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES};
use baro_core::hosts::PeerStatus;
use baro_core::lens::evaluate;
use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::theme::{BaroThemeTokens, Rgb, parse_ghostty_theme_tokens};
use baro_core::types::{
    AttentionBucket, Bytes, CgroupSample, FrameMetrics, HealthState, HostId, Lens, Millis,
    NonNegF32, Percent, Pid, ProcessSample, PsiMetric,
};
use baro_gui::actions::{GuiAction, WorkspaceKeyOutcome, map_workspace_key};
use baro_gui::hud::{
    FrameBound, HUD_HEIGHT_PX, HUD_MARGIN_PX, HUD_WIDTH_PX, HudCorner, HudOpenResolution,
    HudPeerState, OverlayBackendKind, OverlayClickThrough, OverlayDisplayServer,
    X11_OFFSCREEN_STAGE_PX, build_hud_readout, build_overlay_window_plan, detect_display_server,
    in_window_hud_rect, pick_containing_monitor, resolve_hud_open_outcome,
};
use baro_gui::quick_glance::{
    QUICK_GLANCE_MARGIN_PX, QUICK_GLANCE_WIDTH_PX, QuickGlanceTarget, build_quick_glance_model,
    build_quick_glance_window_plan, quick_glance_window_bounds, uses_native_panel_frame,
};
use baro_gui::ribbon::{build_ribbon, scrub_index_from_ratio};
use baro_gui::state::{COLLAPSED_IDLE_WORKLOAD_LIMIT, EXPANDED_IDLE_WORKLOAD_LIMIT, GuiState};
use baro_gui::theme::{
    Density, GuiPalette, GuiThemeMode, PlatformChrome, SystemAppearance, TargetOs, accent_text_rgb,
    main_window_titlebar_options, wcag_contrast_ratio,
};
use baro_gui::tray::{
    TrayAnchorPoint, TrayEvent, TrayEventQueue, TrayHealthBadge, TrayMenuCommand, TrayMenuItem,
    TrayReadoutMode, build_tray_menu, build_tray_snapshot, command_to_id, encode_rgba_png,
    id_to_command, render_tray_icon_rgba, render_tray_icon_rgba_outlined, rgba_to_argb32_be,
    rgba_to_bgra,
};
use baro_gui::view::{
    LIVE_ACTIVE_POLL_MS, LIVE_CONNECTING_POLL_MS, LIVE_INACTIVE_POLL_MS, LIVE_TRAY_ONLY_POLL_MS,
    LiveWindowVisibility, build_subsystem_rows, compute_demo_poll_delay, compute_live_poll_delay,
    demo_multi_host_collectors, preseed_demo_multi,
};
use barod::client::PeerUpdate;
use gpui::{
    Bounds, WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowKind, point, px, size,
};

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
    assert_eq!(empty_ribbon.offset_label, "Waiting");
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

    let mut state = GuiState::with_peers(
        slots,
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        Some(tokens),
    );
    let pal = state.resolved_palette();
    assert_ne!(pal.bg_canvas, pal.accent);
    preseed_demo_multi(&mut state, &mut sims, 10);

    state.open_palette();
    state.set_palette_query(String::from("gaming lens"));
    let filtered = state.filtered_palette_commands();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        filtered.first().expect("filtered command").action,
        GuiAction::SelectLens(4)
    );

    state.execute_selected_palette_command();
    assert!(!state.palette_open);
    assert_eq!(state.lens, 4);

    state.apply_action(GuiAction::ToggleDensity);
    assert_eq!(state.density, Density::Compact);
    assert!((state.density.metrics().row_height_px - 22.0).abs() < 0.01);

    state.apply_action(GuiAction::ToggleTheme);
    assert!(state.custom_tokens.is_none());
    assert_eq!(state.theme_mode, GuiThemeMode::Native);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Dark);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Daylight);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.custom_tokens, Some(tokens));
    assert_eq!(state.effective_theme_tag(), "Custom");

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
    snap.host.logical_cores = 16;
    snap.cpu.per_core_pct.clear();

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
    assert!(net_row.context.contains("3 errors/s"));

    let cpu_row = rows.iter().find(|r| r.label == "CPU").expect("CPU row");
    assert!(cpu_row.context.contains("16 logical cores"));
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

#[test]
fn hud_readout_extracts_frame_metrics_bound_anomalies_and_fallback() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 2, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 15);

    // Override active snapshot with CPU-bound frame stutter & anomaly.
    let mut cpu_bound = sims
        .get_mut(2)
        .expect("gaming sim")
        .preseed_history(1)
        .remove(0);
    cpu_bound.timestamp_ms += 5_000;
    cpu_bound.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(22.0),
        gpu_busy_ms: Millis::new(9.0),
        one_pct_low_fps: NonNegF32::new(41.0),
        target_name: String::from("eldenring.exe"),
    });
    if let Some(gpu) = cpu_bound.gpus.first_mut() {
        gpu.throttled = true;
    }
    state.push_local_snapshot(cpu_bound.clone());

    let readout = build_hud_readout(&state.active_view());
    assert!(readout.has_frame_stream);
    assert_eq!(readout.host_label, "win-gaming");
    assert_eq!(readout.frametime_text, "22.0ms");
    assert_eq!(readout.one_pct_low_text, "41 fps");
    assert_eq!(readout.gpu_busy_text, "9.0ms");
    assert_eq!(readout.frame_bound, Some(FrameBound::CpuBound));
    assert_eq!(readout.target_name.as_deref(), Some("eldenring.exe"));
    assert_eq!(
        readout.anomaly.as_ref().map(|a| a.state),
        Some(HealthState::Stalled)
    );

    // GPU-bound frame scenario without thermal throttle stays GPU-bound.
    let mut gpu_bound = cpu_bound.clone();
    gpu_bound.timestamp_ms += 1_000;
    gpu_bound.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(18.0),
        gpu_busy_ms: Millis::new(16.5),
        one_pct_low_fps: NonNegF32::new(50.0),
        target_name: String::from("cyberpunk.exe"),
    });
    for g in &mut gpu_bound.gpus {
        g.throttled = false;
    }
    state.push_local_snapshot(gpu_bound.clone());
    let gpu_readout = build_hud_readout(&state.active_view());
    assert!(gpu_readout.has_frame_stream);
    assert_eq!(gpu_readout.frame_bound, Some(FrameBound::GpuBound));

    // Active frame stream with empty target name still sets `has_frame_stream`.
    let mut unnamed_stream = gpu_bound.clone();
    unnamed_stream.timestamp_ms += 500;
    unnamed_stream.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(16.7),
        gpu_busy_ms: Millis::new(15.0),
        one_pct_low_fps: NonNegF32::new(55.0),
        target_name: String::new(),
    });
    state.push_local_snapshot(unnamed_stream);
    let unnamed_readout = build_hud_readout(&state.active_view());
    assert!(unnamed_readout.has_frame_stream);
    assert_eq!(unnamed_readout.target_name, None);
    assert_eq!(unnamed_readout.frame_bound, Some(FrameBound::GpuBound));

    // Without active frame stream, HUD falls back to GPU utilization percentage and '--' frametimes.
    let mut no_frame = gpu_bound;
    no_frame.timestamp_ms += 1_000;
    no_frame.frame = None;
    if let Some(gpu) = no_frame.gpus.first_mut() {
        gpu.busy_pct = Percent::new(55.0);
    }
    state.push_local_snapshot(no_frame);
    let fallback = build_hud_readout(&state.active_view());
    assert!(!fallback.has_frame_stream);
    assert_eq!(fallback.frametime_text, "--");
    assert_eq!(fallback.one_pct_low_text, "--");
    assert_eq!(fallback.gpu_busy_text, "55%");
    assert_eq!(fallback.frame_bound, None);
    assert_eq!(fallback.target_name, None);
}

#[test]
fn hud_readout_disambiguates_bounds_reconnecting_cache_and_unrelated_anomalies() {
    let mut state = GuiState::with_peers(
        vec![(
            HostId::new("win-gaming").expect("host id"),
            PeerStatus::Connected {
                transport: String::from("ts"),
                rtt_ms: Some(5),
            },
        )],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let mut base = SimCollector::with_scenario(9, SimScenario::GamingStutter)
        .preseed_history(1)
        .remove(0);
    for g in &mut base.gpus {
        g.throttled = false;
    }
    base.memory.pressure_pct = Percent::new(10.0);
    base.network.drops_per_sec = 0;

    // 30ms frametime with 27ms GPU busy has >= 85% GPU occupancy -> GPU-bound (not CPU-bound).
    let mut heavy_gpu = base.clone();
    heavy_gpu.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(30.0),
        gpu_busy_ms: Millis::new(27.0),
        one_pct_low_fps: NonNegF32::new(31.0),
        target_name: String::from("cyberpunk.exe"),
    });
    state.push_local_snapshot(heavy_gpu);
    let r1 = build_hud_readout(&state.active_view());
    assert_eq!(r1.frame_bound, Some(FrameBound::GpuBound));
    assert_eq!(r1.peer_state, HudPeerState::Live);

    // 20ms frametime / 15.5ms GPU busy sits in (0.70, 0.85) band -> balanced/unlabeled.
    let mut balanced = base.clone();
    balanced.timestamp_ms += 1_000;
    balanced.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(20.0),
        gpu_busy_ms: Millis::new(15.5),
        one_pct_low_fps: NonNegF32::new(45.0),
        target_name: String::from("game.exe"),
    });
    state.push_local_snapshot(balanced);
    assert_eq!(build_hud_readout(&state.active_view()).frame_bound, None);

    // Unrelated memory pressure anomaly leaves healthy GPU/frame cells neutral while keeping limiter info.
    let mut mem_anom = base.clone();
    mem_anom.timestamp_ms += 2_000;
    mem_anom.memory.pressure_pct = Percent::new(88.0);
    mem_anom.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(25.0),
        gpu_busy_ms: Millis::new(22.0),
        one_pct_low_fps: NonNegF32::new(38.0),
        target_name: String::from("game.exe"),
    });
    state.push_local_snapshot(mem_anom);
    let r_anom = build_hud_readout(&state.active_view());
    assert!(r_anom.anomaly.is_some());
    assert_eq!(r_anom.frame_bound, Some(FrameBound::GpuBound));
    assert_eq!(r_anom.frame_health, HealthState::Healthy);
    assert_eq!(r_anom.gpu_health, HealthState::Healthy);

    // Bidirectional health independence:
    // 1) CPU-bound stutter with healthy GPU flags `frame_health` ONLY (`gpu_health` stays Healthy).
    let mut cpu_stutter = base.clone();
    cpu_stutter.timestamp_ms += 3_000;
    cpu_stutter.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(24.0),
        gpu_busy_ms: Millis::new(9.0),
        one_pct_low_fps: NonNegF32::new(35.0),
        target_name: String::from("game.exe"),
    });
    state.push_local_snapshot(cpu_stutter);
    let r_cpu_stutter = build_hud_readout(&state.active_view());
    assert_eq!(r_cpu_stutter.frame_health, HealthState::Stalled);
    assert_eq!(r_cpu_stutter.gpu_health, HealthState::Healthy);

    // 2) Throttled GPU with smooth frame pacing flags `gpu_health` ONLY (`frame_health` stays Healthy).
    let mut gpu_throttle = base;
    gpu_throttle.timestamp_ms += 4_000;
    if let Some(gpu) = gpu_throttle.gpus.first_mut() {
        gpu.throttled = true;
    }
    gpu_throttle.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(10.0),
        gpu_busy_ms: Millis::new(9.0),
        one_pct_low_fps: NonNegF32::new(92.0),
        target_name: String::from("game.exe"),
    });
    state.push_local_snapshot(gpu_throttle);
    let r_gpu_throttle = build_hud_readout(&state.active_view());
    assert_eq!(r_gpu_throttle.gpu_health, HealthState::Stalled);
    assert_eq!(r_gpu_throttle.frame_health, HealthState::Healthy);

    // Disconnected peer retains cached snapshot cleanly but marks peer_state Reconnecting (distinct from scrubbed).
    state.apply_peer_updates(vec![PeerUpdate::Status {
        host_idx: 0,
        status: PeerStatus::Reconnecting {
            last_error: Some(String::from("timeout")),
        },
    }]);
    let r_stale = build_hud_readout(&state.active_view());
    assert_eq!(r_stale.peer_state, HudPeerState::Reconnecting);
    assert!(!r_stale.is_scrubbed);
}

#[test]
fn hud_corner_cycle_and_display_bounds_clamping() {
    let c0 = HudCorner::TopRight;
    let c1 = c0.cycle();
    let c2 = c1.cycle();
    let c3 = c2.cycle();
    let c4 = c3.cycle();
    assert_eq!(
        (c0, c1, c2, c3, c4),
        (
            HudCorner::TopRight,
            HudCorner::BottomRight,
            HudCorner::BottomLeft,
            HudCorner::TopLeft,
            HudCorner::TopRight,
        )
    );

    let display = Bounds::new(point(px(20.0), px(32.0)), size(px(1900.0), px(1048.0)));
    let hud_size = size(px(HUD_WIDTH_PX), px(HUD_HEIGHT_PX));
    let margin = px(HUD_MARGIN_PX);
    let tr = HudCorner::TopRight.window_bounds_for_display(display, hud_size, margin);
    let tl = HudCorner::TopLeft.window_bounds_for_display(display, hud_size, margin);
    let br = HudCorner::BottomRight.window_bounds_for_display(display, hud_size, margin);
    let bl = HudCorner::BottomLeft.window_bounds_for_display(display, hud_size, margin);
    assert!(tr.origin.x > tl.origin.x && br.origin.x == tr.origin.x);
    assert!(br.origin.y > tr.origin.y && bl.origin.y == br.origin.y);
    assert!(tl.origin.x == px(36.0) && tl.origin.y == px(48.0));

    // Tiny display clamps HUD size safely inside visible bounds.
    let tiny = Bounds::new(point(px(0.0), px(0.0)), size(px(300.0), px(40.0)));
    let clamped = HudCorner::BottomRight.window_bounds_for_display(tiny, hud_size, margin);
    assert_eq!(clamped.size, tiny.size);
    assert_eq!(clamped.origin, tiny.origin);

    // Staggered multi-monitor selection picks the containing/majority monitor rather than dead X-screen gaps.
    let monitors = [(0, 0, 1920, 1080, true), (1920, 400, 2560, 1440, false)];
    assert_eq!(
        pick_containing_monitor((2200, 700, 800, 600), &monitors),
        Some((1920, 400, 2560, 1440))
    );
    assert_eq!(
        pick_containing_monitor((1700, 500, 800, 600), &monitors),
        Some((1920, 400, 2560, 1440))
    );
    assert_eq!(
        pick_containing_monitor((10000, 10000, 400, 300), &monitors),
        Some((0, 0, 1920, 1080))
    );
}

#[test]
fn hud_overlay_window_plan_and_palette_commands() {
    let display = Bounds::new(point(px(20.0), px(32.0)), size(px(1900.0), px(1048.0)));
    assert_eq!(detect_display_server(None), OverlayDisplayServer::Headless);

    let wayland_plan = build_overlay_window_plan(
        OverlayDisplayServer::Wayland,
        HudCorner::TopRight,
        display,
        None,
    );
    #[cfg(target_os = "linux")]
    {
        let plan = wayland_plan.expect("linux wayland layer-shell plan");
        assert!(!plan.options.focus);
        assert!(plan.options.show);
        assert!(!plan.options.is_movable);
        assert_eq!(
            plan.options.window_background,
            WindowBackgroundAppearance::Transparent
        );
        assert!(plan.options.titlebar.is_none());
        assert!(matches!(plan.options.kind, WindowKind::LayerShell(_)));
        if let WindowKind::LayerShell(layer) = &plan.options.kind {
            assert_eq!(
                layer.margin,
                Some((px(HUD_MARGIN_PX), px(HUD_MARGIN_PX), px(0.0), px(0.0)))
            );
        }
        assert_eq!(plan.backend, OverlayBackendKind::WaylandLayerShell);
        assert!(plan.backend.requires_native_click_through());
    }
    #[cfg(not(target_os = "linux"))]
    assert!(wayland_plan.is_none());

    let expected_corner = HudCorner::BottomLeft.window_bounds_for_display(
        display,
        size(px(HUD_WIDTH_PX), px(HUD_HEIGHT_PX)),
        px(HUD_MARGIN_PX),
    );
    for (server, expected_backend, expected_show, expect_offscreen_stage) in [
        (
            OverlayDisplayServer::X11,
            OverlayBackendKind::X11PopUp,
            true,
            true,
        ),
        (
            OverlayDisplayServer::MacOs,
            OverlayBackendKind::MacOsPanel,
            false,
            false,
        ),
        (
            OverlayDisplayServer::Windows,
            OverlayBackendKind::WindowsPopUp,
            false,
            false,
        ),
        (
            OverlayDisplayServer::Headless,
            OverlayBackendKind::HeadlessPopUp,
            true,
            false,
        ),
    ] {
        let plan = build_overlay_window_plan(server, HudCorner::BottomLeft, display, None)
            .expect("detached popup plan");
        assert_eq!(plan.options.kind, WindowKind::PopUp);
        assert_eq!(plan.options.show, expected_show);
        assert_eq!(
            plan.options.window_background,
            WindowBackgroundAppearance::Transparent
        );
        assert_eq!(plan.target_bounds, expected_corner);
        if expect_offscreen_stage {
            assert_eq!(
                plan.options.window_bounds,
                Some(WindowBounds::Windowed(Bounds::new(
                    point(px(X11_OFFSCREEN_STAGE_PX), px(X11_OFFSCREEN_STAGE_PX)),
                    expected_corner.size,
                )))
            );
        } else {
            assert_eq!(
                plan.options.window_bounds,
                Some(WindowBounds::Windowed(expected_corner))
            );
        }
        assert_eq!(plan.backend, expected_backend);
        assert_eq!(
            plan.backend.requires_native_click_through(),
            expected_backend != OverlayBackendKind::HeadlessPopUp
        );
    }
}

#[test]
fn palette_commands_include_hud_actions() {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    assert!(
        state
            .palette_commands()
            .iter()
            .any(|c| c.action == GuiAction::ToggleHudOverlay)
    );
    assert!(
        state
            .palette_commands()
            .iter()
            .any(|c| c.action == GuiAction::CycleHudCorner)
    );
    state.apply_action(GuiAction::CycleHudCorner);
    assert_eq!(state.hud_corner, HudCorner::BottomRight);
}

#[cfg(target_os = "linux")]
#[test]
fn wayland_hud_margins_clamp_on_narrow_outputs() {
    let narrow_cases = [
        (
            Bounds::new(point(px(0.0), px(0.0)), size(px(480.0), px(70.0))),
            [
                (HudCorner::TopRight, (px(6.0), px(0.0), px(0.0), px(0.0))),
                (HudCorner::TopLeft, (px(6.0), px(0.0), px(0.0), px(0.0))),
                (HudCorner::BottomRight, (px(0.0), px(0.0), px(6.0), px(0.0))),
                (HudCorner::BottomLeft, (px(0.0), px(0.0), px(6.0), px(0.0))),
            ],
        ),
        (
            Bounds::new(point(px(0.0), px(0.0)), size(px(500.0), px(80.0))),
            [
                (HudCorner::TopRight, (px(16.0), px(12.0), px(0.0), px(0.0))),
                (HudCorner::TopLeft, (px(16.0), px(0.0), px(0.0), px(12.0))),
                (
                    HudCorner::BottomRight,
                    (px(0.0), px(12.0), px(16.0), px(0.0)),
                ),
                (
                    HudCorner::BottomLeft,
                    (px(0.0), px(0.0), px(16.0), px(12.0)),
                ),
            ],
        ),
    ];
    for (narrow_display, corners) in narrow_cases {
        for (corner, expected_margin) in corners {
            let narrow_plan = build_overlay_window_plan(
                OverlayDisplayServer::Wayland,
                corner,
                narrow_display,
                None,
            )
            .expect("narrow wayland layer-shell plan");
            assert!(matches!(
                narrow_plan.options.kind,
                WindowKind::LayerShell(_)
            ));
            if let WindowKind::LayerShell(layer) = narrow_plan.options.kind {
                let margin = layer.margin.expect("wayland layer-shell margin");
                assert_eq!(margin, expected_margin);
                let (top, right, bottom, left) = margin;
                let clamped_w = px(HUD_WIDTH_PX).min(narrow_display.size.width);
                let clamped_h = px(HUD_HEIGHT_PX).min(narrow_display.size.height);
                assert!(left + right + clamped_w <= narrow_display.size.width);
                assert!(top + bottom + clamped_h <= narrow_display.size.height);
            }
        }
    }
}

#[test]
fn in_window_hud_rect_clamps_narrow_viewports() {
    for viewport in [
        size(px(1280.0), px(820.0)),
        size(px(200.0), px(400.0)),
        size(px(160.0), px(80.0)),
    ] {
        let (hud_w, hud_h, margin) = in_window_hud_rect(viewport);
        assert!(hud_w + margin * 2.0 <= viewport.width);
        assert!(hud_h + margin * 2.0 <= viewport.height);
        assert!(hud_w > px(0.0));
        assert!(hud_h > px(0.0));
    }
}

#[test]
fn hud_open_outcome_transitions_cover_desktop_and_headless() {
    assert_eq!(
        resolve_hud_open_outcome(OverlayBackendKind::WaylandLayerShell, Err(true)),
        HudOpenResolution::FallbackInWindow {
            cache_layer_shell_unsupported: true
        }
    );
    assert_eq!(
        resolve_hud_open_outcome(OverlayBackendKind::X11PopUp, Err(false)),
        HudOpenResolution::FallbackInWindow {
            cache_layer_shell_unsupported: false
        }
    );
    assert_eq!(
        resolve_hud_open_outcome(
            OverlayBackendKind::MacOsPanel,
            Ok(OverlayClickThrough::Unsupported)
        ),
        HudOpenResolution::FallbackInWindow {
            cache_layer_shell_unsupported: false
        }
    );
    assert_eq!(
        resolve_hud_open_outcome(
            OverlayBackendKind::HeadlessPopUp,
            Ok(OverlayClickThrough::Unsupported)
        ),
        HudOpenResolution::OpenDetached {
            click_through: OverlayClickThrough::Unsupported
        }
    );
    assert_eq!(
        resolve_hud_open_outcome(OverlayBackendKind::HeadlessPopUp, Err(false)),
        HudOpenResolution::StayClosed
    );
}

#[test]
fn native_platform_contrast_holds_across_composited_surfaces() {
    let blend_pct = |bg: Rgb, fg: Rgb, num: u16| {
        let keep = 100_u16.saturating_sub(num);
        let mix = |a: u8, b: u8| -> u8 {
            let value = (u16::from(a) * keep + u16::from(b) * num + 50) / 100;
            u8::try_from(value.min(255)).unwrap_or(255)
        };
        Rgb::new(mix(bg.r, fg.r), mix(bg.g, fg.g), mix(bg.b, fg.b))
    };
    let worst_rail_bg = |tokens: &BaroThemeTokens, chrome: PlatformChrome| {
        if matches!(chrome.window_background, WindowBackgroundAppearance::Opaque)
            || chrome.rail_alpha >= 1.0
        {
            return tokens.bg_rail;
        }
        let target = ((1.0 - chrome.rail_alpha.clamp(0.0, 1.0)) * 100.0).round();
        let bleed = (0_u16..=100)
            .find(|&pct| f32::from(pct) >= target)
            .unwrap_or(100);
        let worst = if tokens.bg_rail.is_light() {
            Rgb::new(0x00, 0x00, 0x00)
        } else {
            Rgb::new(0xFF, 0xFF, 0xFF)
        };
        blend_pct(tokens.bg_rail, worst, bleed)
    };
    let assert_accent_contrast = |tokens: &BaroThemeTokens, chrome: PlatformChrome| {
        let text = accent_text_rgb(tokens, chrome);
        let comp_rail = worst_rail_bg(tokens, chrome);
        for surface in [
            tokens.bg_rail,
            tokens.bg_canvas,
            blend_pct(tokens.bg_rail, tokens.accent, 14),
            blend_pct(tokens.bg_canvas, tokens.accent, 14),
            comp_rail,
            blend_pct(comp_rail, tokens.accent, 14),
        ] {
            assert!(wcag_contrast_ratio(text, surface) >= 4.5);
        }
    };

    let mac_native = PlatformChrome::for_mode(TargetOs::MacOs, GuiThemeMode::Native, false, false);
    let win_mica = PlatformChrome::for_mode(TargetOs::Windows, GuiThemeMode::Native, false, true);
    let win_no_mica =
        PlatformChrome::for_mode(TargetOs::Windows, GuiThemeMode::Native, false, false);
    let linux_native = PlatformChrome::for_mode(TargetOs::Linux, GuiThemeMode::Native, false, true);
    let opaque_dark = PlatformChrome::for_mode(TargetOs::Linux, GuiThemeMode::Dark, false, false);
    let opaque_light =
        PlatformChrome::for_mode(TargetOs::Linux, GuiThemeMode::Daylight, false, false);

    for (os, chrome) in [
        (TargetOs::MacOs, mac_native),
        (TargetOs::Windows, win_mica),
        (TargetOs::Windows, win_no_mica),
        (TargetOs::Linux, linux_native),
    ] {
        let dark = GuiThemeMode::Native.tokens_for(os, SystemAppearance::Dark);
        let light = GuiThemeMode::Native.tokens_for(os, SystemAppearance::Light);
        assert_accent_contrast(&dark, chrome);
        assert_accent_contrast(&light, chrome);
        if os == TargetOs::MacOs {
            assert!(
                wcag_contrast_ratio(dark.text_secondary, worst_rail_bg(&dark, mac_native)) >= 4.5
            );
            assert!(
                wcag_contrast_ratio(light.text_secondary, worst_rail_bg(&light, mac_native)) >= 4.5
            );
        }
    }
    assert_accent_contrast(&BaroThemeTokens::DARK, opaque_dark);
    assert_accent_contrast(&BaroThemeTokens::DAYLIGHT, opaque_light);
}

#[test]
fn native_platform_themes_resolve_per_os_palettes_and_chrome() {
    assert_eq!(
        SystemAppearance::from_window_appearance(WindowAppearance::VibrantLight),
        SystemAppearance::Light
    );
    assert_eq!(
        SystemAppearance::from_window_appearance(WindowAppearance::VibrantDark),
        SystemAppearance::Dark
    );

    let mac_native = PlatformChrome::for_mode(TargetOs::MacOs, GuiThemeMode::Native, false, false);
    let win_mica = PlatformChrome::for_mode(TargetOs::Windows, GuiThemeMode::Native, false, true);
    let win_no_mica =
        PlatformChrome::for_mode(TargetOs::Windows, GuiThemeMode::Native, false, false);
    let linux_native = PlatformChrome::for_mode(TargetOs::Linux, GuiThemeMode::Native, false, true);

    let mut dark_accents = Vec::new();
    let mut light_accents = Vec::new();
    for os in [TargetOs::MacOs, TargetOs::Windows, TargetOs::Linux] {
        let dark = GuiThemeMode::Native.tokens_for(os, SystemAppearance::Dark);
        let light = GuiThemeMode::Native.tokens_for(os, SystemAppearance::Light);
        assert!(!dark.bg_canvas.is_light());
        assert!(light.bg_canvas.is_light());
        dark_accents.push(dark.accent);
        light_accents.push(light.accent);
        assert_eq!(
            GuiThemeMode::Dark.tokens_for(os, SystemAppearance::Light),
            BaroThemeTokens::DARK
        );
        assert_eq!(
            GuiThemeMode::Daylight.tokens_for(os, SystemAppearance::Dark),
            BaroThemeTokens::DAYLIGHT
        );
    }
    assert_ne!(dark_accents.first(), dark_accents.get(1));
    assert_ne!(dark_accents.get(1), dark_accents.get(2));
    assert_ne!(dark_accents.first(), dark_accents.get(2));
    assert_ne!(light_accents.first(), light_accents.get(1));
    assert_ne!(light_accents.get(1), light_accents.get(2));

    assert_eq!(
        mac_native.window_background,
        WindowBackgroundAppearance::Blurred
    );
    assert!(mac_native.unified_titlebar);
    assert!((mac_native.toolbar_leading_inset_px - 78.0).abs() < 0.01);
    assert!((mac_native.rail_alpha - 0.92).abs() < 0.01);
    assert!(!mac_native.fluent_active_indicator);

    assert_eq!(
        win_mica.window_background,
        WindowBackgroundAppearance::MicaBackdrop
    );
    assert!(!win_mica.unified_titlebar);
    assert!(win_mica.fluent_active_indicator);
    assert!((win_mica.rail_alpha - 0.85).abs() < 0.01);

    assert_eq!(
        win_no_mica.window_background,
        WindowBackgroundAppearance::Opaque
    );
    assert!(win_no_mica.fluent_active_indicator);
    assert!((win_no_mica.rail_alpha - 1.0).abs() < 0.01);

    assert_eq!(
        linux_native.window_background,
        WindowBackgroundAppearance::Opaque
    );
    assert!(!linux_native.fluent_active_indicator);

    let mac_dark = PlatformChrome::for_mode(TargetOs::MacOs, GuiThemeMode::Dark, false, false);
    assert_eq!(
        mac_dark.window_background,
        WindowBackgroundAppearance::Opaque
    );
    assert!(mac_dark.unified_titlebar);
    assert!((mac_dark.toolbar_leading_inset_px - 78.0).abs() < 0.01);
    let mac_custom = PlatformChrome::for_mode(TargetOs::MacOs, GuiThemeMode::Native, true, false);
    assert_eq!(
        mac_custom.window_background,
        WindowBackgroundAppearance::Opaque
    );

    let mac_tb = main_window_titlebar_options(TargetOs::MacOs);
    assert!(mac_tb.appears_transparent);
    assert!(mac_tb.traffic_light_position.is_some());
    for non_mac in [TargetOs::Windows, TargetOs::Linux] {
        let tb = main_window_titlebar_options(non_mac);
        assert!(!tb.appears_transparent);
        assert!(tb.traffic_light_position.is_none());
    }
}

#[test]
fn native_theme_state_cycles_desires_appearance_and_syncs_guard() {
    let mut state = GuiState::new(GuiThemeMode::Native, Density::Comfortable);
    assert_eq!(state.toolbar_theme_label(), "Native");
    assert_eq!(state.effective_theme_tag(), "Native-Dark");
    assert_eq!(state.desired_app_appearance(), None);

    assert!(state.sync_os_appearance(SystemAppearance::Light));
    assert_eq!(state.effective_theme_tag(), "Native-Light");
    assert_eq!(state.desired_app_appearance(), None);

    state.set_target_os(TargetOs::MacOs);
    let mac_pal = state.resolved_palette();
    assert_eq!(mac_pal.bg_window, gpui::transparent_black());
    assert!(mac_pal.bg_rail_surface.a < 0.99);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Dark);
    assert_eq!(state.desired_app_appearance(), Some(WindowAppearance::Dark));
    assert_eq!(state.effective_theme_tag(), "Dark");
    // Observer guard must ignore OS appearance flips while an explicit preset is active.
    assert!(!state.sync_os_appearance(SystemAppearance::Dark));
    assert_eq!(state.system_appearance, SystemAppearance::Light);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Daylight);
    assert_eq!(
        state.desired_app_appearance(),
        Some(WindowAppearance::Light)
    );
    assert!(!state.sync_os_appearance(SystemAppearance::Dark));

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Native);
    assert_eq!(state.desired_app_appearance(), None);
    assert!(state.sync_os_appearance(SystemAppearance::Dark));
    assert_eq!(state.effective_theme_tag(), "Native-Dark");

    state.apply_action(GuiAction::SetTheme(GuiThemeMode::Daylight));
    assert_eq!(state.theme_mode, GuiThemeMode::Daylight);
    state.apply_action(GuiAction::SetTheme(GuiThemeMode::Native));
    assert_eq!(state.theme_mode, GuiThemeMode::Native);
}

#[test]
fn custom_ghostty_theme_with_native_mode_cycles_cleanly() {
    let light_tokens = parse_ghostty_theme_tokens(
        "background = #f5f7fa\nforeground = #1d2026\npalette = 4 = #0969da\n",
    )
    .expect("light ghostty");
    let dark_tokens = parse_ghostty_theme_tokens(
        "background = #1a1b26\nforeground = #c0caf5\npalette = 4 = #7aa2f7\n",
    )
    .expect("dark ghostty");
    let slots = vec![(HostId::new("linux-ml").expect("id"), PeerStatus::Local)];

    let mut state = GuiState::with_peers(
        slots.clone(),
        0,
        GuiThemeMode::Native,
        Density::Comfortable,
        Some(light_tokens),
    );
    assert_eq!(state.toolbar_theme_label(), "Custom");
    assert_eq!(state.effective_theme_tag(), "Custom");
    assert_eq!(
        state.desired_app_appearance(),
        Some(WindowAppearance::Light)
    );
    assert!(!state.sync_os_appearance(SystemAppearance::Dark));

    // From `--theme native --theme-file`, pressing `t` steps Custom -> Native -> Dark -> Daylight -> Custom.
    state.apply_action(GuiAction::ToggleTheme);
    assert!(state.custom_tokens.is_none());
    assert_eq!(state.theme_mode, GuiThemeMode::Native);
    assert_eq!(state.desired_app_appearance(), None);
    assert!(state.sync_os_appearance(SystemAppearance::Light));

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Dark);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.theme_mode, GuiThemeMode::Daylight);

    state.apply_action(GuiAction::ToggleTheme);
    assert_eq!(state.custom_tokens, Some(light_tokens));
    assert_eq!(state.effective_theme_tag(), "Custom");

    let dark_state = GuiState::with_peers(
        slots,
        0,
        GuiThemeMode::Native,
        Density::Comfortable,
        Some(dark_tokens),
    );
    assert_eq!(
        dark_state.desired_app_appearance(),
        Some(WindowAppearance::Dark)
    );
}

fn test_crc32(chunk_type: [u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in chunk_type.iter().chain(data.iter()).copied() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn assert_tray_rasterizer_and_png() {
    let healthy_dark = render_tray_icon_rgba(TrayHealthBadge::Healthy, 32, true);
    let healthy_light = render_tray_icon_rgba(TrayHealthBadge::Healthy, 32, false);
    let pressured = render_tray_icon_rgba(TrayHealthBadge::Pressured, 32, true);
    let stalled = render_tray_icon_rgba(TrayHealthBadge::Stalled, 32, true);
    assert_eq!(healthy_dark.len(), 32 * 32 * 4);
    assert_eq!(healthy_light.len(), 32 * 32 * 4);
    assert_eq!(pressured.len(), 32 * 32 * 4);
    assert_eq!(stalled.len(), 32 * 32 * 4);

    for [r, g, b, a] in healthy_dark.as_chunks::<4>().0.iter().copied() {
        if a > 0 {
            assert_eq!((r, g, b), (0xF5, 0xF7, 0xFA));
        }
    }
    for [r, g, b, a] in healthy_light.as_chunks::<4>().0.iter().copied() {
        if a > 0 {
            assert_eq!((r, g, b), (0x1C, 0x1E, 0x22));
        }
    }

    let mut pressured_amber_pixels = 0_usize;
    let mut stalled_crimson_pixels = 0_usize;
    let h_chunks = healthy_dark.as_chunks::<4>().0;
    let p_chunks = pressured.as_chunks::<4>().0;
    let s_chunks = stalled.as_chunks::<4>().0;
    for row in 0..32_usize {
        for col in 0..32_usize {
            let idx = row * 32 + col;
            let h_px = h_chunks.get(idx).copied();
            let p_px = p_chunks.get(idx).copied();
            let s_px = s_chunks.get(idx).copied();
            if row < 14 && col < 14 {
                assert!(h_px.is_some());
                assert_eq!(p_px, h_px);
                assert_eq!(s_px, h_px);
            }
            if row >= 21
                && col >= 21
                && let (Some([pr, pg, pb, pa]), Some([sr, sg, sb, sa])) = (p_px, s_px)
            {
                if pa > 200 && pr > pb.saturating_add(40) && pg > pb.saturating_add(20) {
                    pressured_amber_pixels += 1;
                }
                if sa > 200 && sr > sg.saturating_add(40) && sr > sb.saturating_add(40) {
                    stalled_crimson_pixels += 1;
                }
            }
        }
    }
    assert!(pressured_amber_pixels >= 12);
    assert!(stalled_crimson_pixels >= 12);

    let png = encode_rgba_png(&stalled, 32, 32);
    assert_eq!(png.get(..8), Some(&[137, 80, 78, 71, 13, 10, 26, 10][..]));
    let mut cursor = 8_usize;
    let mut chunk_names = Vec::new();
    while cursor < png.len() {
        let len_opt: Option<[u8; 4]> = png.get(cursor..cursor + 4).and_then(|s| s.try_into().ok());
        assert!(len_opt.is_some());
        let len = len_opt.map_or(0, u32::from_be_bytes) as usize;
        let kind_opt: Option<[u8; 4]> = png
            .get(cursor + 4..cursor + 8)
            .and_then(|s| s.try_into().ok());
        assert!(kind_opt.is_some());
        let kind = kind_opt.unwrap_or([0; 4]);
        let data_opt = png.get(cursor + 8..cursor + 8 + len);
        assert!(data_opt.is_some());
        let data = data_opt.unwrap_or(&[]);
        let crc_opt: Option<[u8; 4]> = png
            .get(cursor + 8 + len..cursor + 12 + len)
            .and_then(|s| s.try_into().ok());
        assert_eq!(
            crc_opt.map(u32::from_be_bytes),
            Some(test_crc32(kind, data))
        );
        if &kind == b"IHDR" {
            assert_eq!(data.len(), 13);
            assert_eq!(data.get(..4), Some(&32_u32.to_be_bytes()[..]));
            assert_eq!(data.get(4..8), Some(&32_u32.to_be_bytes()[..]));
            assert_eq!(data.get(8..13), Some(&[8, 6, 0, 0, 0][..]));
        } else if &kind == b"IDAT" {
            assert_eq!(data.get(..2), Some(&[0x78, 0x01][..]));
        }
        chunk_names.push(kind);
        cursor += 12 + len;
    }
    assert_eq!(chunk_names, vec![*b"IHDR", *b"IDAT", *b"IEND"]);

    let sample_rgba = [0x11, 0x22, 0x33, 0xAA, 0x44, 0x55, 0x66, 0x00];
    assert_eq!(
        rgba_to_argb32_be(&sample_rgba),
        vec![0xAA, 0x11, 0x22, 0x33, 0x00, 0x44, 0x55, 0x66]
    );
    assert_eq!(
        rgba_to_bgra(&sample_rgba),
        vec![0x33, 0x22, 0x11, 0xAA, 0x66, 0x55, 0x44, 0x00]
    );
}

fn assert_outlined_tray_icon_contrast() {
    // Panel-agnostic outlined Linux SNI icons render bright bars framed by a dark contrasting halo.
    let outlined_healthy = render_tray_icon_rgba_outlined(TrayHealthBadge::Healthy, 22);
    assert_eq!(outlined_healthy.len(), 22 * 22 * 4);
    assert_eq!(outlined_healthy.get(..4), Some(&[0, 0, 0, 0][..]));
    let mut outlined_bright = 0_usize;
    let mut outlined_halo = 0_usize;
    for [r, g, b, a] in outlined_healthy.as_chunks::<4>().0.iter().copied() {
        if a == 255 && r >= 240 && g >= 240 && b >= 240 {
            outlined_bright += 1;
        } else if a >= 150 && r <= 30 && g <= 30 && b <= 30 {
            outlined_halo += 1;
        }
    }
    assert!(outlined_bright >= 24);
    assert!(outlined_halo >= 24);

    let outlined_stalled = render_tray_icon_rgba_outlined(TrayHealthBadge::Stalled, 32);
    assert_eq!(outlined_stalled.len(), 32 * 32 * 4);
    let outlined_crimson = outlined_stalled
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .filter(|[r, g, b, a]| *a > 200 && *r > g.saturating_add(40) && *r > b.saturating_add(40))
        .count();
    assert!(outlined_crimson >= 12);
}

#[test]
fn tray_snapshot_icon_rasterizer_png_and_menu_roundtrip() {
    assert_tray_rasterizer_and_png();
    assert_outlined_tray_icon_contrast();

    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    let mut power_missing = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    power_missing.set_tray_readout(TrayReadoutMode::PowerWatts);
    assert_eq!(
        build_tray_snapshot(&power_missing, false).menu_bar_title,
        "--"
    );

    preseed_demo_multi(&mut state, &mut sims, 10);
    assert_eq!(build_tray_snapshot(&state, false).menu_bar_title, "");

    state.apply_action(GuiAction::CycleTrayReadout);
    assert_eq!(state.tray_readout, TrayReadoutMode::CpuPercent);
    assert!(
        build_tray_snapshot(&state, false)
            .menu_bar_title
            .ends_with('%')
    );

    state.apply_action(GuiAction::CycleTrayReadout);
    assert_eq!(state.tray_readout, TrayReadoutMode::PowerWatts);
    let power_snap = build_tray_snapshot(&state, true);
    assert!(power_snap.menu_bar_title.ends_with('W') || power_snap.menu_bar_title == "--");

    let menu = build_tray_menu(&power_snap);
    let mut action_ids = Vec::new();
    let mut checked_power = false;
    let mut checked_active_host = false;
    for item in &menu {
        if let TrayMenuItem::Action { id, label, checked } = item {
            action_ids.push(*id);
            let cmd = id_to_command(*id).expect("roundtrip menu command");
            assert_eq!(command_to_id(cmd), *id);
            if cmd == TrayMenuCommand::SetReadoutMode(TrayReadoutMode::PowerWatts) {
                checked_power = *checked;
            }
            if cmd == TrayMenuCommand::SelectHost(0) {
                checked_active_host = *checked;
            }
            assert_ne!(label, "");
        }
    }
    assert!(checked_power);
    assert!(checked_active_host);
    assert!(action_ids.contains(&command_to_id(TrayMenuCommand::OpenMainWindow)));
    assert!(action_ids.contains(&command_to_id(TrayMenuCommand::ToggleQuickGlance)));
    assert!(action_ids.contains(&command_to_id(TrayMenuCommand::ToggleHudOverlay)));
    assert!(action_ids.contains(&command_to_id(TrayMenuCommand::Quit)));

    // Reconnecting escalates Healthy -> Pressured; Stalled dominates Pressured.
    state.apply_peer_updates(vec![PeerUpdate::Status {
        host_idx: 2,
        status: PeerStatus::Reconnecting {
            last_error: Some(String::from("timeout")),
        },
    }]);
    assert_eq!(
        TrayHealthBadge::from_peers(&state.peer_summaries()),
        TrayHealthBadge::Pressured
    );
    let mut throttled = sims
        .get_mut(1)
        .expect("linux sim")
        .preseed_history(1)
        .remove(0);
    throttled.timestamp_ms += 5_000;
    if let Some(gpu) = throttled.gpus.first_mut() {
        gpu.throttled = true;
    }
    state.push_peer_snapshot(1, throttled);
    assert_eq!(
        TrayHealthBadge::from_peers(&state.peer_summaries()),
        TrayHealthBadge::Stalled
    );

    for cmd in [
        TrayMenuCommand::OpenMainWindow,
        TrayMenuCommand::ToggleQuickGlance,
        TrayMenuCommand::ToggleHudOverlay,
        TrayMenuCommand::SetReadoutMode(TrayReadoutMode::Off),
        TrayMenuCommand::SetReadoutMode(TrayReadoutMode::CpuPercent),
        TrayMenuCommand::SetReadoutMode(TrayReadoutMode::PowerWatts),
        TrayMenuCommand::Quit,
    ] {
        let id = command_to_id(cmd);
        assert_ne!(id, 0);
        assert_eq!(id_to_command(id), Some(cmd));
    }
    for host_idx in 0..16 {
        let cmd = TrayMenuCommand::SelectHost(host_idx);
        let id = command_to_id(cmd);
        assert_eq!(id_to_command(id), Some(cmd));
    }
    assert_eq!(command_to_id(TrayMenuCommand::SelectHost(128)), 0);
    assert_eq!(id_to_command(0), None);
    assert_eq!(id_to_command(999), None);
}

#[test]
fn tray_event_queue_wakes_and_drains_in_order() {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::{Duration, Instant};

    struct CountWaker(Arc<AtomicUsize>);
    impl Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let queue = TrayEventQueue::new();
    let wake_count = Arc::new(AtomicUsize::new(0));
    let waker = Waker::from(Arc::new(CountWaker(Arc::clone(&wake_count))));
    let mut task_cx = Context::from_waker(&waker);

    let mut recv = queue.recv();
    assert!(matches!(
        Pin::new(&mut recv).poll(&mut task_cx),
        Poll::Pending
    ));
    assert_eq!(wake_count.load(Ordering::SeqCst), 0);

    let producer = queue.clone();
    let ev1 = TrayEvent::ToggleQuickGlance(Some(TrayAnchorPoint::new(120.0, 24.0)));
    let ev2 = TrayEvent::MenuAction(TrayMenuCommand::SelectHost(1));
    let ev1_send = ev1.clone();
    let ev2_send = ev2.clone();
    let handle = std::thread::spawn(move || {
        producer.push(ev1_send);
        producer.push(ev2_send);
    });
    handle.join().expect("producer join");

    let deadline = Instant::now() + Duration::from_secs(1);
    while wake_count.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(wake_count.load(Ordering::SeqCst) >= 1);

    assert_eq!(
        Pin::new(&mut recv).poll(&mut task_cx),
        Poll::Ready(Some(ev1.clone()))
    );
    assert_eq!(
        Pin::new(&mut recv).poll(&mut task_cx),
        Poll::Ready(Some(ev2))
    );
    assert!(matches!(
        Pin::new(&mut recv).poll(&mut task_cx),
        Poll::Pending
    ));

    let before_close = wake_count.load(Ordering::SeqCst);
    queue.close();
    assert!(wake_count.load(Ordering::SeqCst) > before_close);
    assert_eq!(Pin::new(&mut recv).poll(&mut task_cx), Poll::Ready(None));

    // Pushes after close are dropped silently.
    queue.push(ev1);
    assert!(queue.try_pop().is_none());
    assert_eq!(Pin::new(&mut recv).poll(&mut task_cx), Poll::Ready(None));
}

fn assert_quick_glance_window_plans(display: Bounds<gpui::Pixels>) {
    let mac_chrome = PlatformChrome::for_mode(TargetOs::MacOs, GuiThemeMode::Native, false, false);
    let mac_plan = build_quick_glance_window_plan(QuickGlanceTarget {
        server: OverlayDisplayServer::MacOs,
        anchor: Some(TrayAnchorPoint {
            x: 1400.0,
            y: 30.0,
            display_id: Some(42),
        }),
        display_bounds: display,
        display_id: None,
        peer_count: 3,
        target_os: TargetOs::MacOs,
        chrome: mac_chrome,
        wayland_layer_shell: false,
    });
    assert_eq!(mac_plan.options.kind, WindowKind::PopUp);
    assert_eq!(
        mac_plan.options.window_background,
        mac_chrome.window_background
    );

    let win_chrome = PlatformChrome::for_mode(TargetOs::Windows, GuiThemeMode::Native, false, true);
    let win_plan = build_quick_glance_window_plan(QuickGlanceTarget {
        server: OverlayDisplayServer::Windows,
        anchor: Some(TrayAnchorPoint::new(1850.0, 1060.0)),
        display_bounds: display,
        display_id: None,
        peer_count: 3,
        target_os: TargetOs::Windows,
        chrome: win_chrome,
        wayland_layer_shell: false,
    });
    assert_eq!(win_plan.options.kind, WindowKind::PopUp);
    assert_eq!(
        win_plan.options.window_background,
        win_chrome.window_background
    );

    let linux_chrome =
        PlatformChrome::for_mode(TargetOs::Linux, GuiThemeMode::Native, false, false);
    let wl_layer_plan = build_quick_glance_window_plan(QuickGlanceTarget {
        server: OverlayDisplayServer::Wayland,
        anchor: None,
        display_bounds: display,
        display_id: None,
        peer_count: 3,
        target_os: TargetOs::Linux,
        chrome: linux_chrome,
        wayland_layer_shell: true,
    });
    #[cfg(target_os = "linux")]
    assert!(matches!(
        wl_layer_plan.options.kind,
        WindowKind::LayerShell(_)
    ));
    #[cfg(not(target_os = "linux"))]
    assert_eq!(wl_layer_plan.options.kind, WindowKind::Floating);

    for server in [
        OverlayDisplayServer::Wayland,
        OverlayDisplayServer::X11,
        OverlayDisplayServer::Headless,
    ] {
        let plan = build_quick_glance_window_plan(QuickGlanceTarget {
            server,
            anchor: None,
            display_bounds: display,
            display_id: None,
            peer_count: 3,
            target_os: TargetOs::Linux,
            chrome: linux_chrome,
            wayland_layer_shell: false,
        });
        assert_eq!(plan.options.kind, WindowKind::Floating);
        assert_eq!(
            plan.options.window_background,
            WindowBackgroundAppearance::Opaque
        );
    }
}

#[test]
fn quick_glance_model_and_anchor_bounds_clamping() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state =
        GuiState::with_peers(slots, 2, GuiThemeMode::Native, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 15);
    state.apply_peer_updates(vec![PeerUpdate::Status {
        host_idx: 1,
        status: PeerStatus::Reconnecting {
            last_error: Some(String::from("dial refused")),
        },
    }]);

    let model = build_quick_glance_model(&state, true);
    assert_eq!(model.active_host_idx, 2);
    assert_eq!(model.active_host_label, "win-gaming");
    assert!(model.vitals.len() >= 2 && model.vitals.len() <= 4);
    assert_eq!(model.peers.len(), 3);
    assert!(model.peers.get(2).is_some_and(|p| p.is_active));
    assert_eq!(
        model.peers.get(1).map(|p| p.summary.as_str()),
        Some("Reconnecting")
    );
    assert!(model.hud_active);
    assert_eq!(model.theme_tag, state.effective_theme_tag());

    state.select_host(1);
    let reconn_model = build_quick_glance_model(&state, false);
    assert_eq!(reconn_model.headline, "dial refused");

    // Anchor placement opens below top tray bars, flips above bottom taskbars, and clamps inside tiny displays.
    let display = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0)));
    let top_win = quick_glance_window_bounds(
        Some(TrayAnchorPoint::new(1000.0, 28.0)),
        display,
        3,
        TargetOs::Linux,
    );
    assert_eq!(top_win.size.width, px(QUICK_GLANCE_WIDTH_PX));
    assert!(top_win.origin.y >= px(28.0));

    let bottom_win = quick_glance_window_bounds(
        Some(TrayAnchorPoint::new(1890.0, 1060.0)),
        display,
        3,
        TargetOs::Windows,
    );
    assert!(bottom_win.bottom() <= px(1060.0));
    assert!(bottom_win.right() <= px(1920.0 - QUICK_GLANCE_MARGIN_PX));

    let mac_anchor = quick_glance_window_bounds(
        Some(TrayAnchorPoint::new(1400.0, 30.0)),
        display,
        3,
        TargetOs::MacOs,
    );
    assert!(mac_anchor.origin.y > px(30.0));

    let tiny = Bounds::new(point(px(20.0), px(10.0)), size(px(220.0), px(240.0)));
    let clamped = quick_glance_window_bounds(None, tiny, 5, TargetOs::Linux);
    assert!(clamped.origin.x >= tiny.origin.x);
    assert!(clamped.origin.y >= tiny.origin.y);
    assert!(clamped.right() <= tiny.right());
    assert!(clamped.bottom() <= tiny.bottom());

    // Sub-216px and degenerate 0x0 displays never panic in `f32::clamp` with or without an anchor.
    for (sub, anchor) in [
        (
            Bounds::new(point(px(15.0), px(12.0)), size(px(210.0), px(210.0))),
            None,
        ),
        (
            Bounds::new(point(px(15.0), px(12.0)), size(px(210.0), px(210.0))),
            Some(TrayAnchorPoint::new(100.0, 20.0)),
        ),
        (
            Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0))),
            None,
        ),
        (
            Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0))),
            Some(TrayAnchorPoint::new(120.0, 40.0)),
        ),
    ] {
        let bounded = quick_glance_window_bounds(anchor, sub, 5, TargetOs::Linux);
        assert!(bounded.origin.x >= sub.origin.x);
        assert!(bounded.origin.y >= sub.origin.y);
        assert!(bounded.right() <= sub.right());
        assert!(bounded.bottom() <= sub.bottom());
    }

    assert!(uses_native_panel_frame(OverlayDisplayServer::MacOs));
    assert!(!uses_native_panel_frame(OverlayDisplayServer::Windows));
    assert!(!uses_native_panel_frame(OverlayDisplayServer::Wayland));
    assert!(!uses_native_panel_frame(OverlayDisplayServer::X11));
    assert!(!uses_native_panel_frame(OverlayDisplayServer::Headless));

    assert_quick_glance_window_plans(display);
}

#[test]
fn idle_workloads_collapse_expand_keep_selection_and_isolate_per_host() {
    let mut sim = SimCollector::new(42);
    let mut snap = sim.collect().expect("base snapshot");
    snap.processes.clear();

    // 1 active workload + 100 distinct idle background daemons.
    snap.processes.push(ProcessSample {
        pid: Pid::new(100).expect("pid"),
        ppid: 1,
        name: Arc::from("rustc"),
        cmdline: Arc::from("rustc --crate-name baro"),
        cwd: Some(Arc::from("/home/matt/repos/baro")),
        cpu_pct: NonNegF32::new(42.0),
        rss: Bytes(256 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        session_tag: None,
    });
    for i in 0_u32..100 {
        snap.processes.push(ProcessSample {
            pid: Pid::new(1000 + i).expect("pid"),
            ppid: 1,
            name: Arc::from(format!("daemon-{i:03}")),
            cmdline: Arc::from(format!("/usr/libexec/daemon-{i:03}")),
            cwd: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes((10 + u64::from(i)) * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            session_tag: None,
        });
    }

    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("busy-host").expect("host"), PeerStatus::Local),
            (HostId::new("other-host").expect("host"), PeerStatus::Local),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    state.push_local_snapshot(snap);

    let collapsed = state.visible_workloads();
    assert_eq!(collapsed.active.len(), 1);
    assert_eq!(collapsed.idle.len(), COLLAPSED_IDLE_WORKLOAD_LIMIT);
    assert_eq!(collapsed.total_idle, 100);
    assert_eq!(collapsed.hidden_idle, 100 - COLLAPSED_IDLE_WORKLOAD_LIMIT);
    assert_eq!(
        collapsed.expandable_idle,
        EXPANDED_IDLE_WORKLOAD_LIMIT - COLLAPSED_IDLE_WORKLOAD_LIMIT
    );

    // Keyboard navigation stays bounded to visible rows while collapsed.
    for _ in 0..20 {
        state.move_workload_selection(1);
    }
    let last_collapsed_id = state.selected_workload_id.clone().expect("selected");
    assert_eq!(
        last_collapsed_id,
        state
            .visible_workloads()
            .idle
            .last()
            .expect("last visible idle")
            .group
            .id
    );

    // Expanding shows up to EXPANDED_IDLE_WORKLOAD_LIMIT (64) and reports remaining hidden daemons.
    state.apply_action(GuiAction::ToggleShowAllIdle);
    assert!(state.show_all_idle());
    let expanded = state.visible_workloads();
    assert_eq!(expanded.idle.len(), EXPANDED_IDLE_WORKLOAD_LIMIT);
    assert_eq!(expanded.hidden_idle, 100 - EXPANDED_IDLE_WORKLOAD_LIMIT);
    assert_eq!(expanded.expandable_idle, 0);

    // Selecting an idle workload past the collapsed limit stays visible after collapsing again.
    let deep_idle_id = expanded
        .idle
        .get(20)
        .expect("expanded idle 20")
        .group
        .id
        .clone();
    state.select_workload(deep_idle_id.clone(), true);
    state.apply_action(GuiAction::ToggleShowAllIdle);
    assert!(!state.show_all_idle());
    let collapsed_with_sel = state.visible_workloads();
    assert_eq!(
        collapsed_with_sel.idle.len(),
        COLLAPSED_IDLE_WORKLOAD_LIMIT + 1
    );
    assert!(
        collapsed_with_sel
            .idle
            .iter()
            .any(|w| w.group.id == deep_idle_id)
    );

    // Host switching isolates `show_all_idle` per host slot.
    state.apply_action(GuiAction::ToggleShowAllIdle);
    assert!(state.show_all_idle());
    state.select_host(1);
    assert!(!state.show_all_idle());
    state.select_host(0);
    assert!(state.show_all_idle());
}

#[test]
fn adaptive_poll_delays_and_gui_state_aged_compaction_bound_work_and_memory() {
    assert_eq!(
        compute_live_poll_delay(true, LiveWindowVisibility::Active, false),
        Duration::from_millis(LIVE_CONNECTING_POLL_MS)
    );
    assert_eq!(
        compute_live_poll_delay(true, LiveWindowVisibility::ClosedInTray, false),
        Duration::from_millis(LIVE_TRAY_ONLY_POLL_MS)
    );
    assert_eq!(
        compute_live_poll_delay(false, LiveWindowVisibility::Active, false),
        Duration::from_millis(LIVE_ACTIVE_POLL_MS)
    );
    assert_eq!(
        compute_live_poll_delay(false, LiveWindowVisibility::Inactive, false),
        Duration::from_millis(LIVE_INACTIVE_POLL_MS)
    );
    assert_eq!(
        compute_live_poll_delay(false, LiveWindowVisibility::ClosedInTray, false),
        Duration::from_millis(LIVE_TRAY_ONLY_POLL_MS)
    );
    assert_eq!(
        compute_live_poll_delay(false, LiveWindowVisibility::ClosedInTray, true),
        Duration::from_millis(LIVE_ACTIVE_POLL_MS)
    );

    assert_eq!(
        compute_demo_poll_delay(1_000, Duration::ZERO),
        Duration::from_millis(1_000)
    );
    assert_eq!(
        compute_demo_poll_delay(1_000, Duration::from_millis(980)),
        Duration::from_millis(50)
    );
    assert_eq!(
        compute_demo_poll_delay(10_000, Duration::ZERO),
        Duration::from_millis(5_000)
    );
    assert_eq!(
        compute_demo_poll_delay(10_000, Duration::from_secs(7)),
        Duration::from_secs(3)
    );

    // Keyboard shortcut `i` and Command Palette expose idle expansion without a mouse.
    assert_eq!(
        map_workspace_key("i", false, false),
        WorkspaceKeyOutcome::Action(GuiAction::ToggleShowAllIdle)
    );
    assert_eq!(
        map_workspace_key("i", false, true),
        WorkspaceKeyOutcome::Ignore
    );
    let state = GuiState::with_peers(
        vec![
            (HostId::new("h0").expect("h0"), PeerStatus::Local),
            (HostId::new("h1").expect("h1"), PeerStatus::Local),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    assert!(
        state
            .palette_commands()
            .iter()
            .any(|c| c.action == GuiAction::ToggleShowAllIdle)
    );
}

#[test]
fn paused_frame_skips_aged_compaction_until_released() {
    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("h0").expect("h0"), PeerStatus::Local),
            (HostId::new("h1").expect("h1"), PeerStatus::Local),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let mut sim = SimCollector::new(11);
    let mut base = sim.collect().expect("base");
    base.processes.clear();
    for i in 0_u32..120 {
        base.processes.push(ProcessSample {
            pid: Pid::new(3000 + i).expect("pid"),
            ppid: 1,
            name: Arc::from(format!("proc-{i:03}")),
            cmdline: Arc::from(format!("/bin/proc-{i:03}")),
            cwd: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes((2 + u64::from(i)) * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            session_tag: None,
        });
    }

    // Pause on frame 0 and select a low-RSS idle workload; streaming 39 more ticks must NOT compact
    // the pinned frame even across a lens switch or host switch until returned to live.
    let mut frame0 = base.clone();
    frame0.timestamp_ms = 2_000_000;
    state.push_local_snapshot(frame0);
    state.toggle_pause();
    let low_idle_id = state
        .active_view()
        .workloads
        .last()
        .expect("low rss idle workload")
        .group
        .id
        .clone();
    state.select_workload(low_idle_id.clone(), true);

    for tick in 1_u64..40 {
        let mut frame = base.clone();
        frame.timestamp_ms = 2_000_000 + tick * 1_000;
        state.push_local_snapshot(frame);
    }
    assert_eq!(state.history().len(), 40);
    assert_eq!(
        state
            .history()
            .get(0)
            .expect("pinned frame 0")
            .processes
            .len(),
        120
    );
    assert_eq!(
        state
            .history()
            .get(0)
            .expect("pinned frame 0")
            .compacted_omitted_procs,
        0
    );
    state.set_lens(2);
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some(low_idle_id.as_str())
    );
    assert!(state.inspector_open);

    // Other aged frames (1..10) were compacted while recent 30 stay full.
    for idx in 1..(40 - AGED_FULL_RECENT_FRAMES) {
        let f = state.history().get(idx).expect("aged");
        assert!(f.processes.len() <= AGED_COMPACT_MAX_PROCESSES);
        assert!(f.compacted_omitted_procs > 0);
    }
    assert_eq!(
        state.history().latest().expect("latest").processes.len(),
        120
    );

    // Returning to live releases the pin and compacts frame 0 immediately.
    state.return_to_live();
    assert!(
        state
            .history()
            .get(0)
            .expect("released frame 0")
            .processes
            .len()
            <= AGED_COMPACT_MAX_PROCESSES
    );
    assert!(
        state
            .history()
            .get(0)
            .expect("released frame 0")
            .compacted_omitted_procs
            > 0
    );

    // Switching hosts preserves full 900-frame capacity on lazy peer slots.
    state.select_host(1);
    assert_eq!(state.history().capacity(), 900);
    assert!(state.history().is_empty());
}

#[test]
fn lens_configuration_projects_workloads_and_preserves_per_host_selection() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    config.profiles.clear();
    let mut custom = Profile::preset(Lens::General);
    custom.name = String::from("Per-process memory");
    custom.metrics = vec![Metric::Memory];
    custom.ribbon = false;
    custom.grouping = Grouping::Process;
    custom.sort = SortBy::Memory;
    config.hosts.insert(
        slots.get(1).expect("peer").0.as_str().to_string(),
        custom.name.clone(),
    );
    config.profiles.push(custom);
    let book = LensBook::try_from(config).expect("valid book");
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None)
        .with_lenses(book);
    preseed_demo_multi(&mut state, &mut sims, 12);

    assert_eq!(state.lens_label(), "Default");
    state.select_host(1);
    assert_eq!(state.lens_label(), "Per-process memory");
    let view = state.active_view();
    assert_ne!(view.workloads, []);
    assert!(view.workloads.iter().all(|row| row.group.proc_count == 1));
    let ev = view.evaluated.expect("live evaluation");
    let rows = build_subsystem_rows(&view.snapshot.expect("live snapshot"), &ev);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.first().expect("visible metric").label, "Memory");

    state.set_lens(0);
    state.select_host(0);
    state.set_lens(1);
    state.select_host(1);
    assert_eq!(state.lens_label(), "Default");
    state.select_host(0);
    assert_eq!(state.lens_label(), "Per-process memory");
}

#[test]
fn custom_memory_warning_colors_history_and_controls_peak_navigation() {
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    config.profiles.clear();
    let mut profile = Profile::preset(Lens::General);
    profile.name = String::from("Early pressure warning");
    profile.memory_warning = 25;
    config.profiles.push(profile);
    let book = LensBook::try_from(config).expect("custom thresholds");
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book);
    let mut base = SimCollector::with_scenario(7, SimScenario::MlDataloader)
        .collect()
        .expect("simulated telemetry");
    base.frame = None;
    base.memory.psi = None;
    base.memory.pressure_pct = Percent::new(30.0);
    let mut next = base.clone();
    next.timestamp_ms = next.timestamp_ms.saturating_add(1000);
    next.memory.pressure_pct = Percent::new(10.0);
    state.push_local_snapshot(base);
    state.push_local_snapshot(next);
    assert!(!state.has_pressure_spike());
    state.set_lens(1);
    assert!(state.has_pressure_spike());
    let view = state.active_view();
    let memory_track = view
        .ribbon
        .tracks
        .iter()
        .find(|t| t.metric == Metric::Memory)
        .expect("memory track");
    assert_eq!(
        memory_track.samples.first().expect("custom warning").state,
        HealthState::Pressured
    );
    assert_eq!(
        memory_track.samples.last().expect("healthy").state,
        HealthState::Healthy
    );
    state.jump_to_peak_spike();
    assert_eq!(state.active_index(), Some(0));
    assert!(state.is_scrubbed());
}

#[test]
fn gaming_ribbon_leaves_gaps_where_frame_provider_has_no_sample() {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.set_lens(4);
    let mut snap = SimCollector::with_scenario(8, SimScenario::GamingStutter)
        .collect()
        .expect("simulated game");
    let frame = snap.frame.take().expect("frame pacing");
    state.push_local_snapshot(snap.clone());
    snap.timestamp_ms = snap.timestamp_ms.saturating_add(1_000);
    snap.frame = Some(frame);
    state.push_local_snapshot(snap);
    let view = state.active_view();
    let frame_track = view
        .ribbon
        .tracks
        .iter()
        .find(|t| t.metric == Metric::Frame)
        .expect("frame track");
    assert_eq!(frame_track.samples.len(), 2);
    assert_eq!(
        frame_track.samples.first().expect("missing frame").norm,
        None
    );
    assert!(
        frame_track
            .samples
            .last()
            .expect("present frame")
            .norm
            .is_some()
    );
}

#[test]
fn local_gaming_lens_keeps_stable_frames_healthy_during_gpu_throttling() {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    let mut snap = SimCollector::with_scenario(8, SimScenario::GamingStutter)
        .collect()
        .expect("game");
    snap.gpus.first_mut().expect("gpu").throttled = true;
    state.push_local_snapshot(snap);
    let mut config = LensConfig::default();
    config.hosts.insert("local".into(), "Gaming".into());
    let state = state.with_lenses(LensBook::try_from(config).expect("config"));
    let view = state.active_view();
    let ev = view.evaluated.as_ref().expect("evaluation");
    assert_eq!(ev.label, "Gaming");
    assert_eq!(ev.subsystems.gpu, HealthState::Stalled);
    let frame = view
        .ribbon
        .tracks
        .iter()
        .find(|t| t.metric == Metric::Frame)
        .expect("track");
    assert_eq!(frame.state, HealthState::Healthy);
    assert_eq!(
        frame.samples.first().expect("point").state,
        HealthState::Healthy
    );
    let rows = baro_gui::view::build_subsystem_rows(&view.snapshot.expect("snapshot"), ev);
    assert_eq!(
        rows.iter()
            .find(|r| r.metric == Metric::Frame)
            .expect("row")
            .state,
        HealthState::Healthy
    );
}

#[test]
fn auto_history_uses_the_lens_that_will_be_displayed_after_scrubbing() {
    let mut config = LensConfig::default();
    let compute = config
        .profiles
        .iter_mut()
        .find(|p| p.base == Lens::MlCompute)
        .expect("compute");
    compute.memory_warning = 25;
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable)
        .with_lenses(LensBook::try_from(config).expect("valid"));
    state.set_lens(1);
    let mut snap = SimCollector::new(7).collect().expect("sim");
    snap.memory.psi = None;
    snap.memory.pressure_pct = Percent::new(30.0);
    snap.processes.clear();
    let gpus = std::mem::take(&mut snap.gpus);
    state.push_local_snapshot(snap.clone());
    snap.gpus = gpus;
    snap.timestamp_ms += 1000;
    snap.memory.pressure_pct = Percent::new(10.0);
    state.push_local_snapshot(snap.clone());
    assert_eq!(state.lens_label(), "Auto (Default)");
    assert!(!state.has_pressure_spike());
    snap.timestamp_ms += 1000;
    snap.memory.pressure_pct = Percent::new(30.0);
    state.push_local_snapshot(snap.clone());
    assert_eq!(state.lens_label(), "Auto (Default)");
    assert!(state.has_pressure_spike());
    let live = state.active_view();
    let memory = live
        .ribbon
        .tracks
        .iter()
        .find(|t| t.metric == Metric::Memory)
        .expect("memory");
    assert_eq!(
        memory.samples.last().expect("latest").state,
        HealthState::Healthy
    );
    snap.gpus.clear();
    snap.timestamp_ms += 1000;
    state.push_local_snapshot(snap);
    assert_eq!(state.lens_label(), "Auto (Default)");
    assert!(state.has_pressure_spike());
    state.jump_to_peak_spike();
    assert_eq!(state.active_index(), Some(2));
    assert_eq!(state.lens_label(), "Auto (Compute)");
    assert_eq!(
        state.active_view().evaluated.expect("scrub").health,
        HealthState::Pressured
    );
}

#[test]
fn dashboard_readouts_distinguish_usage_from_pressure_and_unavailable_gpu() {
    let mut snap = SimCollector::with_scenario(4, SimScenario::MlDataloader)
        .preseed_history(5)
        .remove(0);
    snap.memory.used_pct = Percent::new(55.0);
    snap.memory.pressure_pct = Percent::new(1.0);
    snap.gpus.clear();
    snap.network.recv_bytes_per_sec = 1000;
    snap.network.send_bytes_per_sec = 2000;
    snap.network.drops_per_sec = 5;
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    let mut earlier = snap.clone();
    earlier.memory.used_pct = Percent::new(81.0);
    earlier.network.drops_per_sec = 0;
    state.push_local_snapshot(earlier);
    snap.timestamp_ms += 1000;
    state.push_local_snapshot(snap);
    let view = state.active_view();
    let rows = build_subsystem_rows(
        &view.snapshot.expect("snapshot"),
        view.evaluated.as_ref().expect("evaluation"),
    );
    let mem = rows
        .iter()
        .find(|r| r.label == "Memory")
        .expect("memory row");
    assert_eq!(mem.primary, "55%");
    assert!((mem.pct - 55.0).abs() < f32::EPSILON);
    let gpu = view
        .ribbon
        .tracks
        .iter()
        .find(|t| t.metric == Metric::Gpu)
        .expect("GPU track");
    assert_eq!(gpu.peak, "--");
    let glance = build_quick_glance_model(&state, false);
    assert_eq!(
        glance.vitals.iter().map(|v| v.label).collect::<Vec<_>>(),
        ["CPU", "Mem", "Disk", "Net"]
    );
    assert_eq!(glance.vitals.last().expect("network").pct, None);
    assert!(gpu.samples.iter().all(|s| s.norm.is_none()));
    let net = view
        .ribbon
        .tracks
        .iter()
        .find(|t| t.metric == Metric::Network)
        .expect("network track");
    assert_eq!(net.peak, "5/s");
    assert_eq!(net.samples.first().and_then(|s| s.norm), Some(0.0));
    assert_eq!(net.samples.last().and_then(|s| s.norm), Some(1.0));
    assert_eq!(
        view.ribbon
            .tracks
            .iter()
            .find(|t| t.metric == Metric::Memory)
            .expect("memory")
            .peak,
        "81%"
    );
    let network_row = rows
        .iter()
        .find(|r| r.metric == Metric::Network)
        .expect("network row");
    assert_eq!(network_row.primary, baro_core::types::format_rate(3000));
    assert!(network_row.context.contains("5 drops/s"));
}

#[test]
fn network_notice_keeps_the_tray_quiet_and_identifies_the_observation() {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    let mut sample = SimCollector::new(7).preseed_history(1).remove(0);
    sample.network.drops_per_sec = 5;
    state.push_local_snapshot(sample);
    let tray = build_tray_snapshot(&state, false);
    assert!(tray.tooltip.contains("Notice"), "{}", tray.tooltip);
    assert_eq!(tray.badge, TrayHealthBadge::Healthy);
    assert_eq!(
        GuiPalette::inactive_opacity(false, HealthState::Healthy).to_bits(),
        GuiPalette::inactive_opacity(false, HealthState::Notice).to_bits()
    );
}

#[test]
fn peak_search_skips_a_warning_that_only_applies_to_the_live_lens() {
    let mut config = LensConfig::default();
    config
        .profiles
        .iter_mut()
        .find(|p| p.base == Lens::MlCompute)
        .expect("compute")
        .memory_warning = 25;
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable)
        .with_lenses(LensBook::try_from(config).expect("valid"));
    state.set_lens(1);
    let mut snap = SimCollector::new(7).collect().expect("sim");
    snap.memory.psi = None;
    snap.processes.clear();
    snap.memory.pressure_pct = Percent::new(10.0);
    for _ in 0..3 {
        state.push_local_snapshot(snap.clone());
        snap.timestamp_ms += 1000;
    }
    snap.gpus.clear();
    snap.memory.pressure_pct = Percent::new(30.0);
    state.push_local_snapshot(snap);
    assert_eq!(state.lens_label(), "Auto (Compute)");
    assert_eq!(
        state.active_view().evaluated.expect("live").health,
        HealthState::Pressured
    );
    assert!(!state.has_pressure_spike());
    state.jump_to_peak_spike();
    assert_eq!(state.lens_label(), "Auto (Compute)");
}

#[test]
fn paused_ribbon_geometry_and_pointer_mapping_stay_fixed_while_collecting() {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    let mut sample = SimCollector::new(7).collect().expect("sample");
    sample.processes.clear();
    for tick in 0..10 {
        sample.timestamp_ms = 100_000 + tick * 1_000;
        sample.cpu.total_pct = Percent::new(tick as f32 * 10.0);
        state.push_local_snapshot(sample.clone());
    }
    state.scrub_to_ratio(4.0 / 9.0);
    state.apply_action(GuiAction::PinSample);
    let before = state.active_view().ribbon;
    let selected = state.active_view().snapshot.expect("selected").timestamp_ms;
    for tick in 10..20 {
        sample.timestamp_ms = 100_000 + tick * 1_000;
        state.push_local_snapshot(sample.clone());
    }
    assert_eq!(state.history().len(), 20, "collection continues");
    assert_eq!(
        state.active_view().snapshot.expect("selected").timestamp_ms,
        selected
    );
    assert_eq!(state.active_view().ribbon, before);
    assert!(!state.scrub_to_ratio(before.cursor_ratio));
    state.scrub_to_ratio(6.0 / 9.0);
    assert_eq!(
        state.active_view().snapshot.expect("clicked").timestamp_ms,
        106_000
    );
    state.step_scrub(1);
    assert_eq!(
        state.active_view().snapshot.expect("stepped").timestamp_ms,
        107_000
    );
    state.scrub_to_ratio(1.0);
    assert_eq!(
        state
            .active_view()
            .snapshot
            .expect("viewport end")
            .timestamp_ms,
        109_000
    );
    assert!(state.is_scrubbed(), "comparison pin keeps endpoint paused");
    state.step_scrub(1);
    assert_eq!(
        state
            .active_view()
            .snapshot
            .expect("new sample")
            .timestamp_ms,
        110_000
    );
    assert_eq!(state.pinned_time(), Some(selected));
    state.apply_action(GuiAction::CompareSample);
    let report = state.changes().expect("exact comparison");
    assert_eq!(report.before_ms, selected);
    assert_eq!(report.after_ms, 110_000);
    let advanced = state.active_view().ribbon;
    sample.timestamp_ms = 120_000;
    state.push_local_snapshot(sample);
    assert_eq!(state.active_view().ribbon, advanced);
    state.step_scrub(1_000);
    assert_eq!(
        state
            .active_view()
            .snapshot
            .expect("latest pinned sample")
            .timestamp_ms,
        120_000
    );
    assert!(state.is_scrubbed());
    assert_eq!(state.active_view().ribbon.cursor_ratio, 1.0);
    assert!(!state.scrub_to_ratio(1.0));
    state.return_to_live();
    assert_eq!(
        state.active_view().snapshot.expect("live").timestamp_ms,
        120_000
    );
    assert_eq!(state.active_view().ribbon.cursor_ratio, 1.0);
    assert!(state.active_view().ribbon.is_live);
}

#[test]
fn paused_ribbon_is_per_host_and_recovers_when_selected_history_is_evicted() {
    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("h0").expect("host"), PeerStatus::Local),
            (HostId::new("h1").expect("host"), PeerStatus::Local),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let mut sample = SimCollector::new(7).collect().expect("sample");
    sample.processes.clear();
    for tick in 0..10 {
        sample.timestamp_ms = 100_000 + tick * 1_000;
        state.push_local_snapshot(sample.clone());
    }
    state.toggle_pause();
    let paused = state.active_view().ribbon;
    let paused_playback = state.playback;
    state.select_host(1);
    for tick in 10..20 {
        sample.timestamp_ms = 100_000 + tick * 1_000;
        state.push_peer_snapshot(0, sample.clone());
    }
    state.select_host(0);
    assert_eq!(state.active_view().ribbon, paused);
    state.apply_action(GuiAction::PinSample);
    for tick in 20..920 {
        sample.timestamp_ms = 100_000 + tick * 1_000;
        state.push_local_snapshot(sample.clone());
    }
    assert_eq!(state.history().len(), 900);
    let oldest = state.history().get(0).expect("oldest").timestamp_ms;
    assert!(state.active_view().snapshot.is_none());
    assert_eq!(state.active_view().ribbon.offset_label, "Expired");
    let ribbon = state.active_view().ribbon;
    assert!(ribbon.cursor_ratio >= 0.0 && ribbon.cursor_ratio <= 1.0);
    assert_eq!(
        state.playback, paused_playback,
        "eviction is not a user cursor move"
    );
    assert!(
        state.scrub_to_ratio(0.0),
        "explicitly select the oldest remaining sample"
    );
    assert_eq!(
        state
            .active_view()
            .snapshot
            .expect("clicked retained sample")
            .timestamp_ms,
        oldest
    );
    state.apply_action(GuiAction::CompareSample);
    assert!(
        state.comparison_error().is_some(),
        "evicted comparison pin is explicit"
    );
    state.return_to_live();
    state.scrub_to_ratio(0.5);
    state.scrub_to_ratio(1.0);
    assert!(
        state.active_view().is_live,
        "unpinning restores endpoint live shortcut"
    );
}

#[test]
fn frozen_ribbon_re_evaluates_lens_thresholds_without_changing_the_visible_span() {
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    config.profiles.clear();
    let mut profile = Profile::preset(Lens::General);
    profile.name = String::from("Early warning");
    profile.memory_warning = 25;
    config.profiles.push(profile);
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable)
        .with_lenses(LensBook::try_from(config).expect("lenses"));
    let mut sample = SimCollector::new(7).collect().expect("sample");
    sample.memory.psi = None;
    sample.memory.used_pct = Percent::new(55.0);
    sample.memory.pressure_pct = Percent::new(30.0);
    for tick in 0..3 {
        sample.timestamp_ms = 100_000 + tick * 1_000;
        state.push_local_snapshot(sample.clone());
    }
    state.scrub_to_ratio(0.5);
    let original = state.active_view().ribbon;
    sample.timestamp_ms = 103_000;
    sample.memory.used_pct = Percent::new(99.0);
    state.push_local_snapshot(sample);
    state.set_lens(1);
    let updated = state.active_view().ribbon;
    assert_eq!(updated.span_label, original.span_label);
    assert_eq!(updated.cursor_ratio, original.cursor_ratio);
    assert_eq!(updated.offset_label, original.offset_label);
    let memory = updated
        .tracks
        .iter()
        .find(|track| track.metric == Metric::Memory)
        .expect("memory");
    assert_eq!(memory.peak, "55%", "peak belongs to visible history");
    assert!(
        memory
            .samples
            .iter()
            .all(|sample| sample.state == HealthState::Pressured)
    );
    assert_eq!(
        state.active_view().snapshot.expect("selected").timestamp_ms,
        101_000
    );
}

#[test]
fn partially_evicted_ribbons_leave_gaps_and_reject_clicks_in_expired_history() {
    for original_len in [9_usize, 900] {
        let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        let mut sample = SimCollector::new(7).collect().expect("sample");
        sample.processes.clear();
        for tick in 0..original_len {
            sample.timestamp_ms = 100_000 + u64::try_from(tick).expect("tick") * 1_000;
            sample.cpu.total_pct = Percent::new(if tick == 0 { 99.0 } else { 20.0 });
            state.push_local_snapshot(sample.clone());
        }
        state.scrub_to_ratio(0.75);
        state.apply_action(GuiAction::PinSample);
        let playback = state.playback;
        let before = state.active_view().ribbon;
        let selected = state.active_view().snapshot.expect("selected").timestamp_ms;
        for tick in original_len..903 {
            sample.timestamp_ms = 100_000 + u64::try_from(tick).expect("tick") * 1_000;
            sample.cpu.total_pct = Percent::new(80.0);
            state.push_local_snapshot(sample.clone());
        }
        assert_eq!(
            state.history().get(0).expect("oldest").timestamp_ms,
            103_000
        );
        let after = state.active_view().ribbon;
        assert_eq!(state.playback, playback);
        assert_eq!(
            state.active_view().snapshot.expect("selected").timestamp_ms,
            selected
        );
        assert_eq!(after.cursor_ratio, before.cursor_ratio);
        assert_eq!(after.span_label, before.span_label);
        assert_eq!(after.offset_label, before.offset_label);
        let cpu = after
            .tracks
            .iter()
            .find(|track| track.metric == Metric::Cpu)
            .expect("CPU");
        assert_eq!(
            cpu.peak, "20%",
            "expired and newer hidden readings do not affect peaks"
        );
        let gaps = if original_len > 300 { 1 } else { 3 };
        assert!(after.tracks.iter().all(|track| {
            track
                .samples
                .iter()
                .take(gaps)
                .all(|point| point.norm.is_none())
        }));
        assert_eq!(
            cpu.samples.get(gaps).expect("first retained point").norm,
            Some(0.2)
        );
        assert!(
            !state.scrub_to_ratio(0.0),
            "expired history has no reading to select"
        );
        assert_eq!(state.playback, playback);
        assert!(!state.scrub_to_ratio(before.cursor_ratio));
        assert!(state.scrub_to_ratio(3.0 / (original_len - 1) as f32));
        assert_eq!(
            state
                .active_view()
                .snapshot
                .expect("oldest visible")
                .timestamp_ms,
            103_000
        );
        state.step_scrub(1_000);
        assert_eq!(
            state.active_view().snapshot.expect("latest").timestamp_ms,
            1_002_000
        );
        assert_eq!(state.active_view().ribbon.cursor_ratio, 1.0);
        assert_eq!(state.pinned_time(), Some(selected));
    }
}

#[test]
fn auto_holds_lens_while_inspecting_and_decouples_peer_ambient_health() {
    let mut config = LensConfig::default();
    let compute = config
        .profiles
        .iter_mut()
        .find(|p| p.base == Lens::MlCompute)
        .expect("compute");
    compute.memory_warning = 25;
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable)
        .with_lenses(LensBook::try_from(config).expect("valid"));
    state.set_lens(1);

    let mut compute_snap = SimCollector::new(7).collect().expect("sim");
    compute_snap.frame = None;
    compute_snap.memory.psi = None;
    compute_snap.memory.pressure_pct = Percent::new(30.0);
    let mut quiet = compute_snap.clone();
    quiet.gpus.clear();
    for proc in &mut quiet.processes {
        proc.vram = Bytes(0);
        proc.session_tag = None;
    }
    quiet.processes.clear();
    for i in 0..3 {
        let mut s = quiet.clone();
        s.timestamp_ms += i * 1000;
        state.push_local_snapshot(s);
    }
    assert_eq!(state.lens_label(), "Auto (Default)");

    // Begin inspecting: Auto must hold Default even when 3 Compute samples arrive.
    state.select_workload(String::from("inspect-target"), true);
    assert!(state.is_inspecting());
    for i in 3..6 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_local_snapshot(s);
    }
    assert_eq!(state.lens_label(), "Auto (Default)");
    assert_eq!(
        state
            .lenses
            .auto_reason_live_with_hold(state.history(), state.active_auto_hold()),
        "Default · Auto suggests Compute (held while inspecting)"
    );

    // End inspection via CloseInspector: Auto transitions immediately even while selection remains.
    state.apply_action(GuiAction::CloseInspector);
    assert!(!state.is_inspecting());
    assert!(state.selected_workload_id.is_some());
    assert_eq!(state.lens_label(), "Auto (Compute)");

    // Peer ambient health stays decoupled from Compute's custom 25% memory_warning threshold
    // (30% memory pressure is Healthy under host-level defaults).
    assert_eq!(
        state.peer_summaries().first().expect("local peer").health,
        HealthState::Healthy
    );

    // Unfocused window opacity still respects the active lens warning (stays opaque at 1.0).
    state.set_window_active(false);
    assert!((state.effective_opacity() - 1.0).abs() < f32::EPSILON);
}

#[test]
fn auto_hold_syncs_after_host_switch_backfill_and_pause_resume() {
    let mut config = LensConfig::default();
    let compute = config
        .profiles
        .iter_mut()
        .find(|p| p.base == Lens::MlCompute)
        .expect("compute");
    compute.filter = String::from("no-matching-compute-workload");
    let book = LensBook::try_from(config).expect("valid");

    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("host-a").expect("a"), PeerStatus::Local),
            (HostId::new("host-b").expect("b"), PeerStatus::Local),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_lenses(book);
    state.set_lens(1);

    let mut compute_snap = SimCollector::new(7).collect().expect("sim");
    compute_snap.frame = None;
    compute_snap.memory.psi = None;
    let mut quiet = compute_snap.clone();
    quiet.gpus.clear();
    for proc in &mut quiet.processes {
        proc.vram = Bytes(0);
        proc.session_tag = None;
    }
    for i in 0..3 {
        let mut s = quiet.clone();
        s.timestamp_ms += i * 1000;
        state.push_peer_snapshot(0, s);
    }
    assert_eq!(state.lens_label(), "Auto (Default)");

    // Switch to host B, let host A transition to Compute in background, switch back, open inspector.
    state.select_host(1);
    for i in 3..6 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_peer_snapshot(0, s);
    }
    state.select_host(0);
    assert_eq!(state.lens_label(), "Auto (Compute)");
    state.select_workload(String::from("inspect-target"), true);
    assert_eq!(state.lens_label(), "Auto (Compute)");

    // Backfill while not inspecting syncs held_auto_lens before next tick.
    state.apply_action(GuiAction::CloseInspector);
    let backfill: Vec<_> = (6..9)
        .map(|i| {
            let mut s = quiet.clone();
            s.timestamp_ms += i * 1000;
            s
        })
        .collect();
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: backfill,
        status: PeerStatus::Local,
    });
    assert_eq!(state.lens_label(), "Auto (Default)");
    assert!(state.visible_workloads().iter_all().next().is_some());
    state.select_workload(String::from("inspect-target"), true);
    assert_eq!(state.lens_label(), "Auto (Default)");

    // Hold switch to Compute, pause, close inspector, then return_to_live: rows reproject to Compute.
    for i in 9..12 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_peer_snapshot(0, s);
    }
    assert_eq!(state.lens_label(), "Auto (Default)");
    state.toggle_pause();
    state.apply_action(GuiAction::CloseInspector);
    state.return_to_live();
    assert_eq!(state.lens_label(), "Auto (Compute)");
    assert!(
        state.visible_workloads().iter_all().next().is_none(),
        "expected Compute filter to reproject live workloads immediately on return_to_live"
    );
}

#[test]
fn gui_pin_then_return_to_live_syncs_held_auto_lens_before_opening_inspector() {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.set_lens(1);

    let mut compute_snap = SimCollector::new(7).collect().expect("sim");
    compute_snap.frame = None;
    compute_snap.memory.psi = None;
    let mut quiet = compute_snap.clone();
    quiet.gpus.clear();
    for proc in &mut quiet.processes {
        proc.vram = Bytes(0);
        proc.session_tag = None;
    }

    for i in 0..3 {
        let mut s = quiet.clone();
        s.timestamp_ms += i * 1000;
        state.push_local_snapshot(s);
    }
    assert_eq!(state.lens_label(), "Auto (Default)");

    // Pin a sample (which pauses), let Auto's live target advance to Compute, then return_to_live.
    state.apply_action(GuiAction::PinSample);
    assert!(state.pinned_time().is_some());
    for i in 3..6 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_local_snapshot(s);
    }
    state.return_to_live();
    assert!(state.pinned_time().is_none());
    assert_eq!(state.lens_label(), "Auto (Compute)");

    // Opening inspector before the next tick must hold Compute, not stale Default.
    state.select_workload(String::from("inspect-target"), true);
    assert_eq!(state.lens_label(), "Auto (Compute)");
}

#[test]
fn quick_glance_headline_matches_banner_verdict_across_tiers() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut base = sim.preseed_history(120).pop().expect("healthy tick 119");
    base.cpu.psi = Some(PsiMetric::new(Percent::new(0.5), Percent::ZERO));
    base.memory.psi = Some(PsiMetric::new(Percent::new(0.5), Percent::ZERO));
    base.memory.oom_kills_delta = Some(0);
    base.cgroups.clear();

    let mut cases = Vec::new();
    // 1. Healthy headroom.
    cases.push((base.clone(), "Healthy headroom"));

    // 2. CPU PSI 24% (at >= 20% unified threshold).
    let mut cpu24 = base.clone();
    cpu24.cpu.psi = Some(PsiMetric::new(Percent::new(24.0), Percent::ZERO));
    cases.push((cpu24, "CPU saturation"));

    // 3. Leaf cgroup memory pressure on healthy host.
    let mut cg_mem = base.clone();
    cg_mem.cgroups = vec![CgroupSample {
        path: Arc::from("/user.slice/cargo-check.scope"),
        cpu_pct: NonNegF32::new(10.0),
        cpu_throttled_pct: None,
        memory_current: Bytes(3 * 1_073_741_824),
        memory_peak: Some(Bytes(4 * 1_073_741_824)),
        memory_psi: Some(PsiMetric::new(Percent::new(12.0), Percent::new(6.0))),
        io_read_bytes_per_sec: 0,
        io_write_bytes_per_sec: 0,
        oom_kills_delta: 0,
        memory_high_events_delta: 2,
        memory_max_events_delta: 0,
        is_leaf: true,
    }];
    cases.push((cg_mem, "Cgroup memory pressure"));

    // 4. OOM kill beats everything.
    let mut oom = base;
    oom.memory.oom_kills_delta = Some(1);
    cases.push((oom, "OOM kill"));

    for (snap, expected_title) in cases {
        let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        state.push_local_snapshot(snap.clone());
        let eval = evaluate(&snap, Lens::General);
        let banner = baro_core::explain::banner_verdict(&eval);
        assert_eq!(banner.title, expected_title);
        let model = build_quick_glance_model(&state, false);
        let expected_headline = format!("{} · {}", banner.title, banner.detail);
        assert_eq!(model.headline, expected_headline);
        assert_eq!(model.active_health, banner.state);
        let hud = build_hud_readout(&state.active_view());
        assert_eq!(hud.health, banner.state);
        if banner.state == HealthState::Healthy {
            assert!(hud.anomaly.is_none());
        } else {
            assert_eq!(
                hud.anomaly.as_ref().map(|a| (a.state, a.title.as_str())),
                Some((banner.state, banner.title))
            );
        }
    }
}
