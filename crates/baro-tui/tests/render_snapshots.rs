mod common;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;

use baro_core::history::HistoryStore;
use baro_core::hosts::PeerStatus;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{AttentionBucket, HealthState, HostId, Lens, Percent};
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::theme::{ThemeKind, ThemePalette, parse_ghostty_theme};
use baro_tui::ui;
use barod::client::PeerUpdate;
use common::{assert_no_box_corners, buffer_row_text, render_to_string};

fn key_press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn tui_renders_healthy_spikes_and_breakpoints_without_clipping() {
    let mut sim = SimCollector::new(11);
    let frames = sim.preseed_history(120);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));

    // 1. Live tick (frame 119) must render Healthy (C1 regression).
    let full_live = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_live);
    assert!(full_live.contains("baro"));
    assert!(full_live.contains("Healthy"));
    assert!(full_live.contains("Pressure ribbon"));
    assert!(full_live.contains("Workload"));
    assert!(full_live.contains("[q] Quit"));

    // 2. Full terminal scrubbed to dataloader I/O spike + Inspector open (110w inline bottom).
    state.jump_to_peak_spike();
    state.inspector_open = true;
    let full_spike = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_spike);
    assert!(full_spike.contains("Possible I/O-limited GPU workload"));
    assert!(full_spike.contains("Inspector:"));
    assert!(full_spike.contains("Process tree"));
    assert!(full_spike.contains("(scrubbed)"));

    // 3. Compact terminal (80x24) shows storage and network separately and unclipped Quit hint + inline Inspector.
    let compact = render_to_string(&state, 80, 24);
    assert_no_box_corners(&compact);
    assert!(compact.contains("Storage"));
    assert!(compact.contains("Network"));
    assert!(compact.contains("Inspector:"));
    assert!(compact.contains("[q] Quit"));

    // 4. Narrow split pane (68x26) shows Inspector too when toggled!
    let split = render_to_string(&state, 68, 26);
    assert_no_box_corners(&split);
    assert!(split.contains("Workload"));
    assert!(split.contains("Inspector:"));
    assert!(split.contains("[q] Quit"));

    // 5. Minimum Full (100x26) and Compact (80x16) breakpoints with anomaly + scrub + Inspector must still keep Footer visible.
    state.inspector_open = true;
    let min_full = render_to_string(&state, 100, 26);
    assert!(min_full.contains("[q] Quit"));
    let min_compact = render_to_string(&state, 80, 16);
    assert!(min_compact.contains("[q] Quit"));

    // 6. Tiny terminal (40x12) must not panic or fail.
    state.inspector_open = false;
    let tiny = render_to_string(&state, 40, 12);
    assert_no_box_corners(&tiny);
    assert!(tiny.contains("baro"));
}

#[test]
fn tui_renders_gaming_lens_and_all_themes() {
    let mut gaming = SimCollector::with_scenario(5, SimScenario::GamingStutter);
    let frames = gaming.preseed_history(90);

    for kind in [ThemeKind::Inherit, ThemeKind::Dark, ThemeKind::Daylight] {
        let mut state = AppState::with_history(frames.clone(), ThemePalette::from_kind(kind));
        state.set_scrub_index(Some(80));
        let default = render_to_string(&state, 110, 32);
        assert!(default.contains("Default"));
        assert!(!default.lines().any(|line| line.starts_with(" Frametime")));
        state.set_lens(1);
        let rendered = render_to_string(&state, 110, 32);
        assert!(rendered.contains("Frametime"));
        assert!(rendered.contains("GPU busy"));
        assert!(rendered.contains("Frame pacing spike"));
        let frm_ribbon = rendered
            .lines()
            .find(|line| line.starts_with(" Frm "))
            .expect("Gaming Frm ribbon row");
        assert!(frm_ribbon.contains("ms"), "ribbon line was: {frm_ribbon}");
    }

    // Overriding Gaming lens manually switches the ribbon row consistently to GPU % instead of mixing "GPU " with "ms".
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.set_scrub_index(Some(80));
    state.set_lens(3);
    let ml_override = render_to_string(&state, 110, 32);
    let gpu_ribbon = ml_override
        .lines()
        .find(|line| line.starts_with(" GPU "))
        .expect("Overridden GPU ribbon row");
    assert!(gpu_ribbon.contains('%'), "ribbon line was: {gpu_ribbon}");
    assert!(!gpu_ribbon.contains("ms"), "ribbon line was: {gpu_ribbon}");

    // Forcing Lens::Gaming after game exits (active frame has frame: None while history has Some(_))
    // must match Lens::MlCompute verbatim on the GPU ribbon row, locking down sparkline glyphs too.
    let mut exited = state.history.latest().expect("latest gaming").clone();
    exited.timestamp_ms += 1_000;
    exited.frame = None;
    state.set_scrub_index(None);
    state.push_snapshot(exited);

    state.set_lens(4);
    let post_exit = render_to_string(&state, 110, 32);
    assert!(post_exit.contains("Waiting for active frame stream"));
    let post_exit_ribbon = post_exit
        .lines()
        .find(|line| line.starts_with(" GPU "))
        .expect("Post-exit GPU ribbon row");
    assert!(
        post_exit_ribbon.contains('%'),
        "ribbon line was: {post_exit_ribbon}"
    );
    assert!(
        !post_exit_ribbon.contains("ms"),
        "ribbon line was: {post_exit_ribbon}"
    );

    state.set_lens(3);
    let ml_post_exit = render_to_string(&state, 110, 32);
    let ml_post_exit_ribbon = ml_post_exit
        .lines()
        .find(|line| line.starts_with(" GPU "))
        .expect("ML post-exit GPU ribbon row");
    assert_eq!(post_exit_ribbon, ml_post_exit_ribbon);

    // Agents Lens displays Anon working set instead of "Comp --" when compressed RAM is absent (Linux/Windows).
    let mut linux_agents = SimCollector::with_scenario(2, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    linux_agents.memory.compressed = None;
    let mut agent_state =
        AppState::with_history(vec![linux_agents], ThemePalette::from_kind(ThemeKind::Dark));
    agent_state.set_lens(2);
    let agents_view = render_to_string(&agent_state, 110, 32);
    assert!(agents_view.contains("Anon "));
    assert!(!agents_view.contains("Comp --"));
}

#[test]
fn handle_key_guards_repeats_modifiers_scrub_and_hover_freeze_selection() {
    let mut sim = SimCollector::new(7);
    let frames = sim.preseed_history(120);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit));

    // Release event returns LoopAction::Ignore so TUI skips redundant redraws (M7).
    let mut release_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    release_q.kind = KeyEventKind::Release;
    assert_eq!(state.handle_key(release_q), LoopAction::Ignore);

    // Ctrl+Q must NOT quit and returns Ignore.
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        LoopAction::Ignore
    );

    // Repeat with Ctrl modifier must NOT move selection (M4).
    let initial_sel = state.selected_display_index();
    let mut repeat_ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
    repeat_ctrl_j.kind = KeyEventKind::Repeat;
    assert_eq!(state.handle_key(repeat_ctrl_j), LoopAction::Ignore);
    assert_eq!(state.selected_display_index(), initial_sel);

    // Filter mode ignores Alt+x and Ctrl+U clears filter.
    state.handle_key(key_press(KeyCode::Char('/')));
    assert_eq!(state.input_mode, InputMode::Filtering);
    state.handle_key(key_press(KeyCode::Char('t')));
    state.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
    assert_eq!(state.filter_text, "t");
    state.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(state.filter_text, "");
    state.handle_key(key_press(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);

    // Move selection, freeze order, verify selected_workload matches displayed order (C5).
    state.handle_key(key_press(KeyCode::Char('j')));
    let picked = state.selected_workload().expect("row 1").group.id.clone();
    state.handle_key(key_press(KeyCode::Char('f')));
    assert!(state.stabilizer.is_hover_frozen());
    let next_snap = sim.preseed_history(1).remove(0);
    state.push_snapshot(next_snap);
    assert_eq!(
        state.selected_workload().expect("still pinned").group.id,
        picked
    );
    // All workloads in frozen state retain valid buckets and canonical display alignment.
    assert!(state.display_workloads().iter().all(|w| matches!(
        w.bucket,
        AttentionBucket::Pressured | AttentionBucket::Active | AttentionBucket::Idle
    )));

    // Jump to spike (`s`), step forward (`]`), resume live (`Space`), switch lens (`3`), quit (`q`).
    state.handle_key(key_press(KeyCode::Char('s')));
    assert!(state.is_scrubbed());
    assert!(state.scrub_timestamp_ms().is_some());
    state.handle_key(key_press(KeyCode::Char('[')));
    state.handle_key(key_press(KeyCode::Char(']')));
    state.handle_key(key_press(KeyCode::Char(' ')));
    assert!(!state.is_scrubbed());
    assert!(state.scrub_timestamp_ms().is_none());

    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('3'))),
        LoopAction::Redraw
    );
    assert_eq!(state.lenses.label(state.lens), "Development");

    // Switching lenses must NOT advance live hysteresis when a peak stall frame arrives (M4).
    let mut stall_sim = SimCollector::new(7);
    let stalled_snap = stall_sim.preseed_history(81).pop().expect("peak frame");
    state.push_snapshot(stalled_snap);
    let after_one_tick = state.display_workloads().first().expect("first").bucket;
    state.handle_key(key_press(KeyCode::Char('2')));
    state.handle_key(key_press(KeyCode::Char('1')));
    assert_eq!(
        state
            .display_workloads()
            .first()
            .expect("still same bucket")
            .bucket,
        after_one_tick
    );

    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('q'))),
        LoopAction::Quit
    );
}

#[test]
fn ghostty_theme_importer_parses_hex_and_ansi_slots() {
    let theme_txt = "\
        # Comment\n\
        background =  #1a1b26  # inline comment\n\
        foreground =\t#c0caf5 # tail comment\n\
        selection-background = #283457\n\
        palette = 1 = #f7768e # red\n\
        palette = 2=#9ece6a\n\
        palette = 3=#e0af68\n\
        palette = 4=#7aa2f7\n\
    ";
    let pal = parse_ghostty_theme(theme_txt).expect("valid ghostty theme");
    assert_eq!(pal.bg, Color::Rgb(0x1a, 0x1b, 0x26));
    assert_eq!(pal.text_primary, Color::Rgb(0xc0, 0xca, 0xf5));
    assert_eq!(pal.accent, Color::Rgb(0x7a, 0xa2, 0xf7));
    assert_eq!(pal.pressure, Color::Rgb(0xe0, 0xaf, 0x68));
    assert_eq!(pal.stall, Color::Rgb(0xf7, 0x76, 0x8e));
}

#[test]
fn wide_unicode_cjk_names_keep_columns_aligned_and_multi_gpu_renders_indexed_labels() {
    use baro_core::collector::Collector;

    let mut sim = SimCollector::new(3);
    let mut frames = sim.preseed_history(81);
    let stall_last = frames.last_mut().expect("stall frame");
    if let Some(gpu0) = stall_last.gpus.first().cloned() {
        let mut gpu1 = gpu0;
        gpu1.index = 1;
        gpu1.busy_pct = baro_core::types::Percent::new(12.0);
        stall_last.gpus.push(gpu1);
    }
    if let Some(proc0) = stall_last.processes.first_mut() {
        proc0.name = std::sync::Arc::from("训练任务_worker_alpha");
        proc0.cwd = Some(std::sync::Arc::from("/home/工作/vision"));
        proc0.session_tag = Some(std::sync::Arc::from("baro:train"));
    }

    let palette = ThemePalette::from_kind(ThemeKind::Dark);
    let mut state = AppState::with_history(frames, palette);
    state.inspector_open = true;

    let rendered = render_to_string(&state, 120, 34);
    assert!(rendered.contains("GPU 0"));
    assert!(rendered.contains("GPU 1"));
    assert!(rendered.contains("训练"));
    assert!(rendered.contains("Session: Declared · baro:train"));
    assert!(rendered.contains("1010"));

    // Confirm CJK workload row `%` sits at the exact same terminal cell x as ASCII workload row.
    let backend = TestBackend::new(120, 34);
    let mut terminal = Terminal::new(backend).expect("test backend");
    terminal
        .draw(|frame| ui::render(frame, &state))
        .expect("draw succeeds");
    let buf = terminal.backend().buffer();
    let find_row = |needle: &str| -> u16 {
        (0..34_u16)
            .find(|&y| buffer_row_text(buf, y, 78).contains(needle))
            .expect("row found")
    };
    let cjk_y = find_row("训练");
    let ascii_y = find_row("Claude Code");
    let pct_x = |y: u16| -> u16 {
        (0..78_u16)
            .find(|&x| buf.cell((x, y)).is_some_and(|c| c.symbol() == "%"))
            .expect("pct cell")
    };
    assert_eq!(pct_x(cjk_y), pct_x(ascii_y));

    // Hover-freeze Pressured row then push a genuinely Healthy snap with the same workload:
    // Pressured row must NOT render in green (`palette.healthy`)!
    state.stabilizer.set_hover_frozen(true);
    let mut healthy_snap = SimCollector::new(3).collect().expect("healthy tick 0");
    healthy_snap.timestamp_ms += 200_000;
    if let Some(proc0) = healthy_snap.processes.first_mut() {
        proc0.session_tag = Some(std::sync::Arc::from("baro:train"));
    }
    assert_eq!(
        baro_core::lens::evaluate(&healthy_snap, Lens::Auto).health,
        baro_core::types::HealthState::Healthy
    );
    state.push_snapshot(healthy_snap);
    let mut t2 = Terminal::new(TestBackend::new(120, 34)).expect("t2");
    t2.draw(|frame| ui::render(frame, &state)).expect("draw t2");
    let buf2 = t2.backend().buffer();
    let pressured_y = (0..34_u16)
        .find(|&y| buffer_row_text(buf2, y, 78).contains(" Pressured"))
        .expect("Pressured bucket still frozen");
    let hdr_fg = buf2.cell((1, pressured_y)).expect("cell").fg;
    assert_ne!(hdr_fg, palette.healthy);
    assert_eq!(hdr_fg, palette.pressure);
}

#[test]
fn footer_keeps_poll_err_with_cjk_filter_and_multi_gpu_shows_busiest_and_more() {
    use baro_core::collector::Collector;
    use baro_core::types::Percent;

    let mut sim = SimCollector::new(5);
    let mut snap = sim.collect().expect("snap");
    let base_gpu = snap.gpus.first().expect("gpu0").clone();
    let mut gpu0 = base_gpu.clone();
    gpu0.index = 0;
    gpu0.busy_pct = Percent::new(10.0);
    gpu0.throttled = true;
    let mut gpu1 = base_gpu.clone();
    gpu1.index = 1;
    gpu1.busy_pct = Percent::new(88.0);
    let mut gpu2 = base_gpu.clone();
    gpu2.index = 2;
    gpu2.busy_pct = Percent::new(5.0);
    let mut gpu3 = base_gpu;
    gpu3.index = 3;
    gpu3.busy_pct = Percent::new(2.0);
    snap.gpus = vec![gpu0, gpu1, gpu2, gpu3];

    let mut state = AppState::with_history(vec![snap], ThemePalette::from_kind(ThemeKind::Dark));
    state.filter_text = String::from("训练任务");
    state.last_poll_error = Some(String::from("transient"));

    let wide = render_to_string(&state, 140, 36);
    let gpu_ribbon = wide
        .lines()
        .find(|line| line.starts_with(" GPU "))
        .expect("GPU ribbon row");
    assert!(gpu_ribbon.contains(" 88%"), "ribbon line was: {gpu_ribbon}");
    assert!(wide.contains("(+1 more)"));
    assert!(wide.contains("Poll err"));

    // Compact mode also shows busiest GPU (`88%`) with `4 GPUs` prefix.
    let compact = render_to_string(&state, 90, 26);
    assert!(compact.contains("4 GPUs"));
    assert!(compact.contains("   88%"));

    // At width 68, NARROW_HINT (38) + CJK filter (20 cols, 24 UTF-8 bytes) + Poll err (10) == 68
    // so display-width accounting fits both Filter and Poll err without dropping either.
    let tight68 = render_to_string(&state, 68, 28);
    assert!(tight68.contains("Filter: \"训练任务\""));
    assert!(tight68.contains("Poll err"));

    // At width 38 (MIN_HINT 9 + 20 + 10 = 39 > 38), Filter yields cleanly while Poll err stays.
    let tiny = render_to_string(&state, 38, 28);
    assert!(!tiny.contains("Filter:"));
    assert!(tiny.contains("Poll err"));

    // Active ASCII filter must remain visible on standard Full (110) and Compact (80) widths.
    state.filter_text = String::from("claude");
    state.last_poll_error = None;
    let full110 = render_to_string(&state, 110, 28);
    assert!(full110.contains("Filter: \"claude\""));
    let compact80 = render_to_string(&state, 80, 26);
    assert!(compact80.contains("Filter: \"claude\""));

    // Keep the inspector split when the filter changes, preserving the position of the workload columns.
    state.set_lens(3); // Compute uses VRAM as its trailing column.
    state.inspector_open = true;
    state.filter_text.clear();
    let split_wide = render_to_string(&state, 120, 32);
    assert!(split_wide.contains("Inspector:"));
    let split_hdr = split_wide
        .lines()
        .find(|line| line.contains("Workload") && line.contains("Directory"))
        .expect("split workload header row");
    let split_vram_col = split_hdr.find("VRAM").expect("split VRAM col");
    assert!(
        split_vram_col < 78,
        "expected VRAM inside 78-col left pane when split, got {split_vram_col}: {split_hdr}"
    );

    state.filter_text = String::from("no_such_workload_xyz");
    let no_match_wide = render_to_string(&state, 120, 32);
    assert!(no_match_wide.contains("Inspector: No matching workload"));
    let wl_hdr = no_match_wide
        .lines()
        .find(|line| line.contains("Workload") && line.contains("Directory"))
        .expect("workload header row");
    let unsplit_vram_col = wl_hdr.find("VRAM").expect("unsplit VRAM col");
    assert_eq!(unsplit_vram_col, split_vram_col);
}

fn seed_labeled_peer_frames(
    seed: u64,
    scenario: SimScenario,
    label: &str,
    count: usize,
) -> Vec<baro_core::types::SystemSnapshot> {
    let mut sim = SimCollector::with_scenario(seed, scenario);
    let mut frames = sim.preseed_history(count);
    let id = HostId::new(label).unwrap_or_else(|_| HostId::localhost());
    for snap in &mut frames {
        snap.host.id = id.clone();
    }
    frames
}

#[test]
fn narrow_header_keeps_daemon_warning_visible_on_long_hostnames() {
    let frames = seed_labeled_peer_frames(
        11,
        SimScenario::MlDataloader,
        "build-machine-12345678-1234-5678-9012-123456789012",
        1,
    );
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.set_peer_status(
        0,
        PeerStatus::LocalFallback {
            reason: "invalid daemon.json".into(),
        },
    );
    let screen = render_to_string(&state, 58, 22);
    assert!(screen.contains("build-machine"));
    assert!(screen.contains("invalid daemon.json"), "{screen}");
}

#[test]
fn multi_host_switcher_and_tab_cycle_preserve_buffers() {
    let hosts = vec![
        (HostId::new("ml-rig-01").expect("h0"), PeerStatus::Local),
        (
            HostId::new("mac-studio").expect("h1"),
            PeerStatus::Connecting,
        ),
        (
            HostId::new("gaming-pc").expect("h2"),
            PeerStatus::Connecting,
        ),
    ];
    let mut state = AppState::with_peers(hosts, 0, ThemePalette::from_kind(ThemeKind::Dark));

    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: seed_labeled_peer_frames(11, SimScenario::MlDataloader, "ml-rig-01", 30),
        status: PeerStatus::Local,
    });

    // Seed peer 1 with a pressured background latest frame so ambient alert lights up on host 0.
    let mut frames1 = seed_labeled_peer_frames(19, SimScenario::AgentsMemory, "mac-studio", 20);
    if let Some(last) = frames1.last_mut() {
        last.memory.pressure_pct = Percent::new(82.0);
        last.memory.swap_used = last.memory.swap_total;
    }
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: frames1,
        status: PeerStatus::Connected {
            rtt_ms: Some(4),
            transport: String::from("tcp"),
        },
    });

    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 2,
        frames: seed_labeled_peer_frames(31, SimScenario::GamingStutter, "gaming-pc", 15),
        status: PeerStatus::Reconnecting {
            last_error: Some(String::from("timeout")),
        },
    });

    assert!(
        matches!(
            state.any_background_peer_alert(),
            Some(HealthState::Pressured | HealthState::Stalled)
        ),
        "expected Pressured or Stalled background alert"
    );

    let normal_view = render_to_string(&state, 110, 32);
    assert_no_box_corners(&normal_view);
    assert!(normal_view.contains("ml-rig-01 (1/3) !"));
    assert!(normal_view.contains("[h] Hosts"));

    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('h'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::HostSwitcher);

    let full_switcher = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_switcher);
    assert!(full_switcher.contains("mac-studio"));
    assert!(full_switcher.contains("tcp 4ms"));
    assert!(full_switcher.contains("reconnecting"));
    assert!(full_switcher.contains("[j/k] Select"));

    let narrow_switcher = render_to_string(&state, 60, 20);
    assert_no_box_corners(&narrow_switcher);
    assert!(narrow_switcher.contains("ml-rig-01"));
    assert!(narrow_switcher.contains("gaming-pc"));

    // Move to `mac-studio` (`j`) and press `Enter` -> pre-warmed ring buffer immediately ready.
    state.handle_key(key_press(KeyCode::Char('j')));
    state.handle_key(key_press(KeyCode::Enter));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.history.len(), 20);
    assert!(render_to_string(&state, 110, 32).contains("mac-studio (2/3)"));

    // Cycle with `Tab` across remaining peers while keeping each peer's ring buffer intact.
    assert_eq!(
        state.handle_key(key_press(KeyCode::Tab)),
        LoopAction::Redraw
    );
    assert_eq!(state.active_host_index(), 2);
    assert_eq!(state.history.len(), 15);
    assert!(render_to_string(&state, 110, 32).contains("gaming-pc (3/3)"));

    state.handle_key(key_press(KeyCode::Tab));
    assert_eq!(state.active_host_index(), 0);
    assert_eq!(state.history.len(), 30);
    let _ = HistoryStore::default_fifteen_minutes();
}

#[test]
fn empty_connecting_peer_allows_host_switcher_escape() {
    let mut state = AppState::with_peers(
        vec![
            (
                HostId::new("offline-node").expect("off"),
                PeerStatus::Connecting,
            ),
            (HostId::new("local").expect("loc"), PeerStatus::Local),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: seed_labeled_peer_frames(5, SimScenario::MlDataloader, "local", 5),
        status: PeerStatus::Local,
    });

    let connecting = render_to_string(&state, 80, 24);
    assert!(connecting.contains("offline-node"));
    assert!(connecting.contains("[h] Hosts"));

    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('h'))),
        LoopAction::Redraw
    );
    let switcher = render_to_string(&state, 80, 24);
    assert_no_box_corners(&switcher);
    assert!(switcher.contains("offline-node"));
    assert!(switcher.contains("local"));

    state.handle_key(key_press(KeyCode::Char('j')));
    state.handle_key(key_press(KeyCode::Enter));
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.history.len(), 5);
    assert!(render_to_string(&state, 80, 24).contains("local (2/2)"));
}

#[test]
fn host_switcher_avoids_clipping_at_70_cols_and_header_matches_aliased_label() {
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("alias-gpu").expect("a0"), PeerStatus::Local),
            (
                HostId::new("storage-nas").expect("a1"),
                PeerStatus::Connected {
                    rtt_ms: Some(9),
                    transport: String::from("ssh"),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    // Underlying OS hostname differs from the user-configured registry alias.
    let frames = seed_labeled_peer_frames(7, SimScenario::MlDataloader, "real-os-name", 30);
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames,
        status: PeerStatus::Local,
    });

    let normal_header = render_to_string(&state, 90, 26);
    assert!(normal_header.contains("alias-gpu (1/2)"));

    state.handle_key(key_press(KeyCode::Char('h')));
    // M5: At width 70, narrow host switcher renders without Buf column clipping.
    let compact70 = render_to_string(&state, 70, 24);
    assert_no_box_corners(&compact70);
    assert!(compact70.contains("alias-gpu"));
    assert!(compact70.contains("storage-nas"));
    assert!(!compact70.contains("Power"));

    // At width 75, full columns including Buf (`30f`) fit without clipping.
    let wide75 = render_to_string(&state, 75, 24);
    assert_no_box_corners(&wide75);
    assert!(wide75.contains("Buf"));
    assert!(wide75.contains("30f"));
}

#[test]
fn empty_reconnecting_peer_ignores_filter_shows_error_and_ignores_h_repeat() {
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("remote-a").expect("r0"), PeerStatus::Connecting),
            (HostId::new("local").expect("r1"), PeerStatus::Local),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.apply_peer_update(PeerUpdate::Status {
        host_idx: 0,
        status: PeerStatus::Reconnecting {
            last_error: Some(String::from("ssh permission denied")),
        },
    });

    // M6: Error string displays on connecting view and `/` does not trap input in Filtering.
    let rendered = render_to_string(&state, 80, 24);
    assert!(rendered.contains("reconnecting"));
    assert!(rendered.contains("ssh permission denied"));
    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('/'))),
        LoopAction::Ignore
    );
    assert_eq!(state.input_mode, InputMode::Normal);

    // L4(c): Single-host empty state also surfaces last_poll_error cleanly.
    let mut single_empty = AppState::new(ThemeKind::Dark);
    single_empty.last_poll_error = Some(String::from("collector startup timeout"));
    let single_rendered = render_to_string(&single_empty, 80, 24);
    assert!(single_rendered.contains("Collecting initial telemetry"));
    assert!(single_rendered.contains("collector startup timeout"));

    // L2: Initial `h` Press opens HostSwitcher; held `h` Repeat must not close it cleanly.
    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('h'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::HostSwitcher);
    let repeat_h = KeyEvent {
        code: KeyCode::Char('h'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Repeat,
        state: crossterm::event::KeyEventState::NONE,
    };
    assert_eq!(state.handle_key(repeat_h), LoopAction::Ignore);
    assert_eq!(state.input_mode, InputMode::HostSwitcher);
}

#[test]
fn backfill_and_rapid_host_switching_isolate_scrub_and_hysteresis() {
    use std::sync::Arc;

    let mut state = AppState::with_peers(
        vec![
            (HostId::new("peer-0").expect("p0"), PeerStatus::Local),
            (HostId::new("peer-1").expect("p1"), PeerStatus::Local),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );

    // Build a realistic baseline frame with one idle worker process so initial bucket is Idle.
    let mut base = seed_labeled_peer_frames(11, SimScenario::MlDataloader, "peer-0", 1).remove(0);
    base.timestamp_ms = 1_000;
    base.cpu.psi = None;
    base.cpu.irq_psi = None;
    base.cpu.total_pct = Percent::new(10.0);
    base.memory.psi = None;
    base.storage.psi = None;
    base.processes = vec![baro_core::types::ProcessSample {
        pid: baro_core::types::Pid::new(42).expect("pid"),
        ppid: 1,
        name: Arc::from("trainer"),
        cmdline: Arc::from("trainer --step"),
        cwd: Some(Arc::from("/tmp")),
        session_tag: None,
        cpu_pct: baro_core::types::NonNegF32::ZERO,
        rss: baro_core::types::Bytes(64_000_000),
        vram: baro_core::types::Bytes(0),
        io_bytes_per_sec: 0,
    }];
    state.push_peer_snapshot(0, base.clone());
    assert_eq!(
        state.display_workloads().first().expect("wl").bucket,
        AttentionBucket::Idle
    );

    // Seed peer-1 with separate frames.
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: seed_labeled_peer_frames(29, SimScenario::AgentsMemory, "peer-1", 10),
        status: PeerStatus::Local,
    });

    // Push 1 pressured tick -> enters pending Pressured (count = 1), NOT yet promoted!
    let mut spike1 = base.clone();
    spike1.timestamp_ms = 2_000;
    spike1.cpu.psi = Some(baro_core::types::PsiMetric::new(
        Percent::new(35.0),
        Percent::ZERO,
    ));
    spike1.cpu.total_pct = Percent::new(98.0);
    if let Some(p0) = spike1.processes.first_mut() {
        p0.cpu_pct = baro_core::types::NonNegF32::new(260.0);
    }
    state.push_peer_snapshot(0, spike1.clone());
    assert_ne!(
        state.display_workloads().first().expect("wl1").bucket,
        AttentionBucket::Pressured,
        "1 pressured tick must stay pending behind hysteresis"
    );

    // Scrub peer 1 back and leave peer 0 live; rapid Tab cycles + scrub->live on peer 0 must NOT promote!
    state.handle_key(key_press(KeyCode::Tab));
    assert_eq!(state.active_host_index(), 1);
    state.handle_key(key_press(KeyCode::Char('[')));
    assert!(state.is_scrubbed());

    for _ in 0..6 {
        state.handle_key(key_press(KeyCode::Tab));
        assert_eq!(state.active_host_index(), 0);
        assert!(!state.is_scrubbed());
        assert_ne!(
            state
                .display_workloads()
                .first()
                .expect("still pending")
                .bucket,
            AttentionBucket::Pressured
        );
        state.handle_key(key_press(KeyCode::Tab));
        assert_eq!(state.active_host_index(), 1);
        assert!(state.is_scrubbed());
    }

    // L1: Scrubbing back and returning to live on peer 0 without a new snapshot also must NOT step hysteresis!
    state.handle_key(key_press(KeyCode::Tab));
    state.handle_key(key_press(KeyCode::Char('[')));
    assert!(state.is_scrubbed());
    state.handle_key(key_press(KeyCode::Char('l')));
    assert!(!state.is_scrubbed());
    assert_ne!(
        state
            .display_workloads()
            .first()
            .expect("after scrub return")
            .bucket,
        AttentionBucket::Pressured
    );

    // One genuinely new pressured tick now fulfills 2-tick hysteresis and promotes to Pressured.
    let mut spike2 = spike1;
    spike2.timestamp_ms = 3_000;
    state.push_peer_snapshot(0, spike2);
    assert_eq!(
        state.display_workloads().first().expect("promoted").bucket,
        AttentionBucket::Pressured
    );
}

#[test]
fn tui_compacts_aged_live_frames_consistently_and_labels_partial_scrubbed_frames() {
    use std::sync::Arc;

    use baro_core::collector::Collector as _;
    use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES};
    use baro_core::types::{Bytes, NonNegF32, Pid, ProcessSample};

    let mut sim = SimCollector::new(23);
    let mut base = sim.collect().expect("base");
    base.processes.clear();
    for i in 0_u32..100 {
        base.processes.push(ProcessSample {
            pid: Pid::new(6000 + i).expect("pid"),
            ppid: 1,
            name: Arc::from(format!("svc-{i:02}")),
            cmdline: Arc::from(format!("/bin/svc-{i:02}")),
            cwd: None,
            session_tag: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes((4 + u64::from(i)) * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }

    let mut state = AppState::new(ThemeKind::Dark);
    for tick in 0_u64..40 {
        let mut frame = base.clone();
        frame.timestamp_ms = 5_000_000 + tick * 1_000;
        state.push_snapshot(frame);
    }
    assert!(state.history.get(0).expect("aged 0").processes.len() <= AGED_COMPACT_MAX_PROCESSES);
    assert!(
        state
            .history
            .get(0)
            .expect("aged 0")
            .compacted_omitted_procs
            > 0
    );
    assert_eq!(
        state
            .history
            .get(40 - AGED_FULL_RECENT_FRAMES)
            .expect("recent")
            .processes
            .len(),
        100
    );

    // Scrubbing to compacted aged frame 0 displays the partial-frame indicator across full,
    // compact (80 cols), and narrow (44 cols) breakpoints without right-edge clipping.
    state.set_scrub_index(Some(0));
    let rendered_full = render_to_string(&state, 120, 32);
    assert!(
        rendered_full.contains("aged: top") && rendered_full.contains("omitted"),
        "expected aged partial-frame indicator in full TUI:\n{rendered_full}"
    );
    let rendered_compact = render_to_string(&state, 80, 24);
    assert!(
        rendered_compact.contains("aged: top") && rendered_compact.contains("omitted"),
        "expected aged partial-frame indicator in 80-col compact TUI:\n{rendered_compact}"
    );
    let rendered_narrow = render_to_string(&state, 44, 18);
    assert!(
        rendered_narrow.contains("aged: top") && rendered_narrow.contains("(-"),
        "expected aged partial-frame indicator in narrow TUI:\n{rendered_narrow}"
    );
}

#[test]
fn custom_lens_controls_metrics_workloads_and_host_selection() {
    use baro_core::lens::ExtraWorkloadColumn;
    use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy};

    // Hide every shipped preset and Auto. The first ten visible profiles are custom.
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    for profile in &mut config.profiles {
        profile.hidden = true;
    }
    for n in 0..10 {
        let mut profile = Profile::preset(Lens::General);
        profile.name = format!("Custom {n}");
        profile.ribbon = false;
        profile.metrics = vec![Metric::Network];
        profile.column = ExtraWorkloadColumn::Vram;
        profile.filter = String::from("baro-fixture");
        profile.grouping = Grouping::Process;
        profile.sort = SortBy::Memory;
        config.profiles.push(profile);
    }
    config.hosts.insert("workstation".into(), "Custom 9".into());
    let book = LensBook::try_from(config).expect("valid custom lenses");
    let hosts = ["workstation", "server"]
        .into_iter()
        .map(|label| (HostId::new(label).expect("host label"), PeerStatus::Local))
        .collect();
    let mut state =
        AppState::with_peers(hosts, 0, ThemePalette::from_kind(ThemeKind::Dark)).with_lenses(book);

    let mut snap = SimCollector::new(9)
        .preseed_history(1)
        .pop()
        .expect("sample");
    let mut first = snap.processes.first().expect("process").clone();
    first.name = "baro-fixture-a".into();
    first.rss = baro_core::types::Bytes(256);
    let mut second = snap.processes.get(1).expect("process").clone();
    second.name = "baro-fixture-b".into();
    second.rss = baro_core::types::Bytes(1024);
    // Both rows remain active, so the selected memory sort is observable within one attention bucket.
    first.cpu_pct = baro_core::types::NonNegF32::new(20.0);
    second.cpu_pct = baro_core::types::NonNegF32::new(20.0);
    let unrelated = snap.processes.get(2).expect("unrelated process").clone();
    snap.processes = vec![first, second, unrelated];
    state.push_peer_snapshot(0, snap);
    let rendered = render_to_string(&state, 110, 30);
    assert!(rendered.contains("Custom 9"));
    assert!(rendered.contains("Network"));
    assert!(rendered.contains("VRAM"));
    assert!(!rendered.contains("Pressure ribbon"));
    assert!(!rendered.contains("Frametime"));
    assert!(!rendered.contains("Storage"));
    let rows = state.display_workloads();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.first().expect("first workload").group.label,
        "baro-fixture-b"
    );
    assert!(rows.iter().all(|row| row.group.proc_count == 1));

    state.handle_key(key_press(KeyCode::Char('v')));
    assert_eq!(state.input_mode, InputMode::LensSwitcher);
    let picker = render_to_string(&state, 55, 16);
    assert!(picker.contains("Custom 9"));
    assert!(!picker.contains("Gaming"));
    assert!(!picker.contains("Auto"));
    state.handle_key(key_press(KeyCode::Char('k')));
    state.handle_key(key_press(KeyCode::Enter));
    assert_eq!(state.lenses.label(state.lens), "Custom 8");

    state.switch_host(1);
    assert_eq!(state.lenses.label(state.lens), "Default");
    state.switch_host(0);
    assert_eq!(state.lenses.label(state.lens), "Custom 8");
    state.handle_key(key_press(KeyCode::Char('V')));
    assert_eq!(state.lenses.label(state.lens), "Custom 9");
    state.handle_key(key_press(KeyCode::Char('V')));
    assert_eq!(state.lenses.label(state.lens), "Default");
}

#[test]
fn frame_history_ribbon_leaves_a_gap_when_no_frame_sample_exists() {
    let mut frames = SimCollector::with_scenario(5, SimScenario::GamingStutter).preseed_history(2);
    let previous = frames.first_mut().expect("previous frame");
    previous.frame = None;
    previous.gpus.first_mut().expect("previous GPU").busy_pct = Percent::new(99.0);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.set_lens(4);
    let rendered = render_to_string(&state, 110, 32);
    let ribbon = rendered
        .lines()
        .find(|line| line.starts_with(" Frm "))
        .expect("frametime ribbon");
    let mut glyphs = ribbon.chars().skip(" Frm ".chars().count());
    assert_eq!(glyphs.next(), Some(' '), "missing sample in {ribbon}");
    assert!(
        glyphs.next().is_some_and(|glyph| "⣀⠤⠒⠉".contains(glyph)),
        "active frame sample in {ribbon}"
    );
}

#[test]
fn local_lens_reclassifies_the_same_sample_and_finds_only_matching_spikes() {
    use baro_core::profiles::{LensBook, LensConfig, Profile};
    use baro_core::types::{Bytes, PsiMetric};

    let mut config = LensConfig::default();
    let mut early = Profile::preset(Lens::General);
    early.name = "Early".into();
    early.memory_warning = 41;
    config.hosts.insert("local".into(), early.name.clone());
    config.profiles.insert(0, early);
    let mut sample = SimCollector::new(9).preseed_history(1).remove(0);
    sample.memory.pressure_pct = Percent::new(45.0);
    sample.memory.psi = None;
    sample.processes.first_mut().expect("actor").rss = Bytes(sample.memory.total.as_u64() / 4);
    let mut state = AppState::with_history(
        vec![sample.clone()],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(LensBook::try_from(config).expect("config"));
    assert_eq!(state.lenses.label(state.lens), "Early");
    state.set_lens(0);
    assert_ne!(
        state.display_workloads().first().expect("group").bucket,
        AttentionBucket::Pressured
    );
    state.set_lens(2);
    assert_eq!(
        state.display_workloads().first().expect("group").bucket,
        AttentionBucket::Pressured
    );
    sample.timestamp_ms += 1000;
    sample.memory.pressure_pct = Percent::new(40.0);
    sample.cpu.psi = Some(PsiMetric::new(Percent::new(32.0), Percent::ZERO));
    state.push_snapshot(sample);
    assert_eq!(
        state.evaluated().expect("latest").health,
        HealthState::Healthy
    );
    assert_eq!(state.history.find_peak_pressure_index(), Some(1));
    state.handle_key(key_press(KeyCode::Char('s')));
    assert_eq!(state.active_index(), Some(0));
}

#[test]
fn live_dashboard_keeps_utilization_fields_and_geometry_stable_under_alerts() {
    use baro_core::collector::Collector;
    use baro_core::types::Percent;

    let mut sample = SimCollector::new(19).collect().expect("sample");
    sample.memory.used_pct = Percent::new(55.0);
    sample.memory.pressure_pct = Percent::new(1.0);
    sample.network.drops_per_sec = 0;
    sample.network.errs_per_sec = 0;
    let mut next = sample.clone();
    next.timestamp_ms += 1_000;
    next.memory.used_pct = Percent::new(67.0);
    next.network.drops_per_sec = 5;
    next.cpu.power_w = None;

    let mut recovered = sample.clone();
    recovered.timestamp_ms += 2000;

    for width in [45, 58, 82, 100, 116, 148] {
        let mut state = AppState::with_history(
            vec![sample.clone()],
            ThemePalette::from_kind(ThemeKind::Dark),
        );
        let before = render_to_string(&state, width, 32);
        state.push_snapshot(next.clone());
        let after = render_to_string(&state, width, 32);
        let memory = |screen: &str, expected: &str| {
            let (y, line) = screen
                .lines()
                .enumerate()
                .find(|(_, line)| line.starts_with(" Memory"))
                .expect("memory row");
            assert!(
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|reading| reading == expected),
                "{screen}"
            );
            y
        };
        assert_eq!(memory(&before, "55%"), memory(&after, "67%"));
        let workload_y = |screen: &str| {
            screen
                .lines()
                .position(|line| line.contains("Workload"))
                .expect("workload header")
        };
        assert_eq!(workload_y(&before), workload_y(&after));
        state.push_snapshot(recovered.clone());
        let stable = render_to_string(&state, width, 32);
        assert_eq!(memory(&before, "55%"), memory(&stable, "55%"));
        assert_eq!(workload_y(&before), workload_y(&stable));
        if width >= 100 {
            let trend = stable
                .lines()
                .find(|line| line.starts_with(" Mem "))
                .expect("memory trace");
            assert!(
                trend.contains("Peak") && trend.contains("67%") && !trend.contains("55%"),
                "{trend}"
            );
            let network_trace = after
                .lines()
                .find(|line| line.starts_with(" Net "))
                .expect("network trace");
            assert!(
                network_trace.contains('•') && !network_trace.contains('!'),
                "{network_trace}"
            );
            assert!(after.contains("5/s drops"));
            assert!(after.contains("Pressure ribbon (1s)"));
            assert!(!after.contains("Used 67%"));
        }
    }
}

#[test]
fn open_inspector_does_not_jump_to_another_workload_when_selected_workload_disappears() {
    use baro_core::collector::Collector;
    let sample = SimCollector::new(91).collect().expect("sample");
    let mut state = AppState::with_history(
        vec![sample.clone()],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    assert!(state.selected_workload().is_some());
    state.inspector_open = true;
    let selected = state
        .selected_workload()
        .expect("selection")
        .group
        .label
        .clone();
    state.filter_text = String::from("does_not_match_any_workload");
    let absent = render_to_string(&state, 116, 32);
    assert!(absent.contains("Inspector: No matching workload"));
    assert!(state.selected_workload().is_none());
    let mut next = sample;
    next.timestamp_ms += 1_000;
    state.push_snapshot(next);
    state.filter_text.clear();
    assert_eq!(
        state
            .selected_workload()
            .expect("restored selection")
            .group
            .label,
        selected
    );
}

#[test]
fn wide_terminal_keeps_inline_trends_when_the_lens_hides_the_ribbon() {
    use baro_core::profiles::{LensBook, LensConfig, Profile};
    let mut config = LensConfig::default();
    let mut quiet = Profile::preset(Lens::General);
    quiet.name = "Quiet".into();
    quiet.ribbon = false;
    config.hosts.insert("local".into(), quiet.name.clone());
    config.profiles.insert(0, quiet);
    let state = AppState::with_history(
        SimCollector::new(9).preseed_history(8),
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(LensBook::try_from(config).expect("config"));
    let screen = render_to_string(&state, 116, 32);
    assert!(!screen.contains("Pressure ribbon"));
    let memory = screen
        .lines()
        .find(|row| row.starts_with(" Memory"))
        .expect("memory");
    let trend = memory
        .split_once(']')
        .expect("gauge")
        .1
        .split_whitespace()
        .next()
        .expect("trend");
    assert_eq!(trend.chars().count(), 8, "{memory}");
    assert!(trend.chars().all(|c| "▁▂▃▄▅▆▇█".contains(c)));
}

#[test]
fn workload_names_expose_friendly_project_context_at_wide_and_narrow_widths() {
    use baro_core::collector::Collector;
    use baro_core::types::{NonNegF32, Pid};
    use std::sync::Arc;
    let mut sample = SimCollector::new(5).collect().expect("sample");
    let mut root = sample.processes.first().expect("process").clone();
    root.pid = Pid::new(10).expect("pid");
    root.ppid = 1;
    root.name = Arc::from("codex");
    root.cwd = Some(Arc::from("/home/matt/repos/baro/crates/baro-core"));
    root.session_tag = Some(Arc::from("rex:block:one"));
    root.cpu_pct = NonNegF32::new(110.0);
    let mut vm = root.clone();
    vm.pid = Pid::new(20).expect("pid");
    vm.name = Arc::from("qemu-system-x86");
    vm.cwd = Some(Arc::from("/"));
    vm.session_tag = Some(Arc::from("baro:Windows verification"));
    vm.cpu_pct = NonNegF32::new(40.0);
    sample.processes = vec![root, vm];
    let mut state = AppState::with_history(vec![sample], ThemePalette::from_kind(ThemeKind::Dark));
    let wide = render_to_string(&state, 116, 32);
    assert!(
        wide.lines()
            .any(|line| line.contains("Codex") && line.contains("Baro")),
        "{wide}"
    );
    assert!(
        wide.lines()
            .any(|line| line.contains("QEMU") && line.contains("Windows verification")),
        "{wide}"
    );
    let narrow = render_to_string(&state, 58, 32);
    assert!(narrow.contains("Codex · Baro"), "{narrow}");
    assert!(narrow.contains("QEMU · Windows verification"), "{narrow}");
    state.filter_text = "codex · baro".into();
    assert_eq!(state.display_workloads().len(), 1);
    assert_eq!(
        state
            .display_workloads()
            .first()
            .expect("workload")
            .group
            .label,
        "codex"
    );
}

#[test]
fn help_keeps_recovery_reachable_when_resizing_and_restores_the_first_page() {
    let mut state = AppState::new(ThemeKind::Inherit);
    for (width, height) in [(38, 8), (58, 12), (82, 18), (116, 40)] {
        state.handle_key(key_press(KeyCode::Char('?')));
        let first = render_to_string(&state, width, height);
        assert!(first.contains(env!("CARGO_PKG_VERSION")), "{first}");
        assert!(first.contains("Local daemon"), "{first}");
        assert_no_box_corners(&first);
        state.handle_key(key_press(KeyCode::End));
        let last = render_to_string(&state, width, height);
        assert!(last.contains("Version"), "{last}");
        let resized = render_to_string(&state, 80, 16);
        if height < 40 {
            assert!(resized.contains("Missing --"), "{resized}");
        }
        state.handle_key(key_press(KeyCode::Up));
        let previous = render_to_string(&state, 80, 16);
        if height < 40 {
            assert_ne!(resized, previous);
        }
        state.handle_key(key_press(KeyCode::Esc));
    }
    for (shortcut, mode) in [
        (',', InputMode::Settings),
        ('h', InputMode::HostSwitcher),
        ('v', InputMode::LensSwitcher),
    ] {
        state.handle_key(key_press(KeyCode::Char('?')));
        state.handle_key(key_press(KeyCode::Char(shortcut)));
        assert_eq!(state.input_mode, mode);
        state.handle_key(key_press(KeyCode::Esc));
    }
}

#[test]
fn tui_report_preview_opens_scrolls_closes_borderlessly_and_supports_offline_reopen() {
    use baro_core::markers::{MarkerKind, MarkerProducer, MarkerScope, TaskId, TaskMarker};
    use baro_core::report::{HostAlias, IncidentReport, ReportBuildOptions};

    let mut sim = SimCollector::with_scenario(11, SimScenario::MlDataloader);
    let frames = sim.preseed_history(85);
    let mid_ts = frames.get(40).expect("mid").timestamp_ms;
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));

    let before_markers = render_to_string(&state, 110, 30);
    let _ = state.markers.ingest(TaskMarker::new(
        MarkerProducer::new("ci").expect("prod"),
        MarkerScope::new("train").expect("scope"),
        TaskId::new("secret-job-1").expect("id"),
        MarkerKind::Start,
        mid_ts,
    ));
    let after_markers = render_to_string(&state, 110, 30);
    // Optional task markers never move TUI rows or controls.
    assert_eq!(before_markers, after_markers);

    // Pressing `r` opens borderless redacted report preview; `j`/`k` scroll; `Esc` closes.
    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('r'))),
        LoopAction::Redraw
    );
    let preview_full = render_to_string(&state, 110, 30);
    assert_no_box_corners(&preview_full);
    assert!(preview_full.contains("Redacted incident report"));
    assert!(preview_full.contains("baro.incident_report.v1"));
    assert!(!preview_full.contains("secret-job-1"));

    let preview_narrow = render_to_string(&state, 68, 22);
    assert_no_box_corners(&preview_narrow);
    assert!(preview_narrow.contains("Redacted incident report"));

    let _ = state.handle_key(key_press(KeyCode::Char('j')));
    assert_eq!(state.report_scroll, 1);
    let _ = state.handle_key(key_press(KeyCode::Char('k')));
    assert_eq!(state.report_scroll, 0);
    let _ = state.handle_key(key_press(KeyCode::Esc));
    assert!(state.report_preview.is_none());

    // Offline reopened report renders cleanly even on an empty TUI state.
    let offline_report = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("offline-box").expect("alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("offline report");
    let mut empty_state = AppState::new(ThemeKind::Dark);
    empty_state.open_offline_viewer(offline_report, None);
    let reopened = render_to_string(&empty_state, 96, 26);
    assert_no_box_corners(&reopened);
    assert!(reopened.contains("offline-box"));
    // Pressing Esc in dedicated offline viewer exits cleanly instead of showing "Collecting initial telemetry...".
    assert_eq!(
        empty_state.handle_key(key_press(KeyCode::Esc)),
        LoopAction::Quit
    );

    // Failed TUI export (`x`) into an invalid/unwritable file-as-dir path sets a clear failure status
    // that stays visible even inside a narrow 40-column pane.
    let blocker =
        std::env::temp_dir().join(format!("baro-tui-export-blocker-{}", std::process::id()));
    let _ = std::fs::write(&blocker, "not-a-dir");
    state.set_report_export_dir(blocker.clone());
    let _ = state.handle_key(key_press(KeyCode::Char('r')));
    let _ = state.handle_key(key_press(KeyCode::Char('x')));
    assert!(
        state
            .report_status
            .as_deref()
            .is_some_and(|s| s.starts_with("Export failed")),
        "failed TUI export must update report_status, got {:?}",
        state.report_status
    );
    let narrow_err = render_to_string(&state, 40, 16);
    assert!(
        narrow_err.contains("Export failed"),
        "expected visible failure status in 40-col pane:\n{narrow_err}"
    );
    // Even at 40x10 short pane height, report preview reclaims subsystem rows so body text scrolls visibly.
    let short_pane = render_to_string(&state, 40, 10);
    assert!(
        short_pane.contains("Baro redacted") || short_pane.contains("Host alias"),
        "expected visible report body rows in 40x10 pane:\n{short_pane}"
    );
    let _ = std::fs::remove_file(&blocker);
}

#[test]
fn tui_offline_reopen_keeps_displayed_report_when_explicit_file_missing() {
    use baro_core::report::{HostAlias, IncidentReport, ReportBuildOptions};

    // Explicitly opened offline report whose file is later deleted MUST NOT silently switch to another report.
    let reload_dir =
        std::env::temp_dir().join(format!("baro-tui-reload-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&reload_dir);
    std::fs::create_dir_all(&reload_dir).expect("reload dir");
    let other_rep = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("unrelated-other").expect("alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("other");
    let _ = baro_core::report::save_incident_report_file(
        &reload_dir.join("baro-incident-999.json"),
        &other_rep,
    )
    .expect("save other");
    let missing_explicit = reload_dir.join("deleted-custom.json");
    let original_rep = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("original-custom").expect("alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("orig");
    let mut reload_state = AppState::new(ThemeKind::Dark);
    reload_state.set_report_export_dir(reload_dir.clone());
    reload_state.open_offline_viewer(original_rep, Some(missing_explicit));
    assert!(reload_state.reopen_saved_report_local().is_err());
    assert_eq!(
        reload_state
            .report_preview
            .as_ref()
            .map(|r| r.host_alias.as_str()),
        Some("original-custom")
    );
    let _ = std::fs::remove_dir_all(&reload_dir);
}

#[test]
fn tui_live_preview_export_refreshes_when_marker_file_exceeds_size_limit() {
    use baro_core::markers::{
        MAX_MARKER_INPUT_BYTES, MarkerKind, MarkerProducer, MarkerScope, MarkerText, TaskId,
        TaskMarker,
    };
    use baro_core::report::{load_incident_report_file, save_incident_report_file};

    let dir = std::env::temp_dir().join(format!("baro-tui-live-overflow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let markers_path = dir.join("markers.ndjson");

    let mut sim = SimCollector::with_scenario(13, SimScenario::MlDataloader);
    let frames = sim.preseed_history(8);
    let ts = frames.last().expect("frame").timestamp_ms;
    let marker = TaskMarker::new(
        MarkerProducer::new("bench-runner").expect("prod"),
        MarkerScope::new("epoch-1").expect("scope"),
        TaskId::new("run-1").expect("id"),
        MarkerKind::Start,
        ts,
    )
    .with_summary(MarkerText::new("clean approved phase").expect("sum"), true);
    let line = format!("{}\n", serde_json::to_string(&marker).expect("line"));
    std::fs::write(&markers_path, &line).expect("write marker");

    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.set_report_export_dir(dir.clone());
    let _ = state
        .markers
        .attach_file(markers_path.clone())
        .expect("attach");
    state.open_report_preview();
    assert_eq!(
        state
            .report_preview
            .as_ref()
            .and_then(|r| r.task_markers.markers.first())
            .and_then(|m| m.approved_summary.as_deref()),
        Some("clean approved phase")
    );

    // Save an independent offline report before overflow to ensure reopened offline docs stay untouched.
    let offline_path = dir.join("saved-offline.json");
    let saved_before = state.report_preview.clone().expect("before");
    let _ = save_incident_report_file(&offline_path, &saved_before).expect("save offline");

    // Grow the watched marker file past 256 KiB while the live preview stays open.
    let oversized = format!("{line}{}\n", "x".repeat(MAX_MARKER_INPUT_BYTES + 128));
    std::fs::write(&markers_path, oversized).expect("write oversized");

    let exported_path = state
        .export_frozen_report_local()
        .expect("export rebuilt fail-closed report");
    let exported = load_incident_report_file(&exported_path).expect("reload exported");
    assert!(exported.task_markers.stale_source);
    assert!(
        exported
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none()),
        "exported live preview must fail closed when marker file overflows"
    );
    assert!(
        state
            .report_preview
            .as_ref()
            .is_some_and(|r| r.task_markers.stale_source),
        "displayed live preview must also refresh to fail-closed state"
    );

    // Reopening the previously saved offline file must stay read-only and unaffected by the watched file.
    let reopened = load_incident_report_file(&offline_path).expect("reopen offline");
    state.open_reopened_report(reopened);
    let reexported = state.export_frozen_report_local().expect("export offline");
    let reexported_doc = load_incident_report_file(&reexported).expect("reload reexported");
    assert!(!reexported_doc.task_markers.stale_source);
    assert_eq!(
        reexported_doc
            .task_markers
            .markers
            .first()
            .and_then(|m| m.approved_summary.as_deref()),
        Some("clean approved phase")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tui_live_preview_marker_refresh_preserves_frozen_telemetry_timestamp() {
    use baro_core::markers::{
        MarkerKind, MarkerProducer, MarkerScope, MarkerText, TaskId, TaskMarker,
    };
    use baro_core::report::load_incident_report_file;

    let dir = std::env::temp_dir().join(format!("baro-tui-freeze-ts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let markers_path = dir.join("markers.ndjson");

    let mut sim = SimCollector::with_scenario(13, SimScenario::MlDataloader);
    let mut initial_frames = sim.preseed_history(28);
    let later_frames = initial_frames.split_off(8);
    let frozen_ts = initial_frames.last().expect("frame").timestamp_ms;
    let marker = TaskMarker::new(
        MarkerProducer::new("bench-runner").expect("prod"),
        MarkerScope::new("epoch-1").expect("scope"),
        TaskId::new("run-1").expect("id"),
        MarkerKind::Start,
        frozen_ts,
    )
    .with_summary(MarkerText::new("initial phase").expect("sum"), true);
    std::fs::write(
        &markers_path,
        format!("{}\n", serde_json::to_string(&marker).expect("line")),
    )
    .expect("write marker");

    let mut state =
        AppState::with_history(initial_frames, ThemePalette::from_kind(ThemeKind::Dark));
    state.set_report_export_dir(dir.clone());
    let _ = state
        .markers
        .attach_file(markers_path.clone())
        .expect("attach");
    state.open_report_preview();
    assert_eq!(
        state
            .report_preview
            .as_ref()
            .and_then(|r| r.target_measurements.as_ref())
            .map(|m| m.timestamp_ms),
        Some(frozen_ts)
    );

    // Advance live telemetry by 20 frames while the live preview stays open, then remove the marker file.
    for frame in later_frames {
        state.push_snapshot(frame);
    }
    std::fs::remove_file(&markers_path).expect("remove markers file");

    assert!(state.refresh_markers_file());
    let exported_path = state
        .export_frozen_report_local()
        .expect("export frozen preview");
    let exported = load_incident_report_file(&exported_path).expect("reload");
    assert_eq!(
        exported
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms),
        Some(frozen_ts),
        "marker refresh must NOT shift the frozen preview telemetry timestamp"
    );
    assert!(exported.task_markers.stale_source);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tui_report_preview_heading_row_never_jumps_during_live_anomalies() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(95);
    let healthy_frame = frames
        .iter()
        .find(|f| {
            baro_core::lens::evaluate(f, baro_core::types::Lens::Auto)
                .anomaly
                .is_none()
        })
        .cloned()
        .expect("healthy frame");
    let mut anomaly_frame = frames
        .iter()
        .find(|f| {
            baro_core::lens::evaluate(f, baro_core::types::Lens::Auto)
                .anomaly
                .is_some()
        })
        .cloned()
        .expect("anomaly frame");
    anomaly_frame.timestamp_ms = healthy_frame.timestamp_ms.saturating_add(1_000);

    let mut state = AppState::with_history(
        vec![healthy_frame],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.open_report_preview();

    for (w, h) in [(80_u16, 24_u16), (110, 30), (64, 14)] {
        let mut empty_state = AppState::new(ThemeKind::Dark);
        empty_state.open_report_preview();
        let empty_render = render_to_string(&empty_state, w, h);
        assert_no_box_corners(&empty_render);
        let row_empty = empty_render
            .lines()
            .position(|line| line.contains("Redacted incident report ·"))
            .expect("heading empty");

        let before = render_to_string(&state, w, h);
        assert_no_box_corners(&before);
        let row_before = before
            .lines()
            .position(|line| line.contains("Redacted incident report ·"))
            .expect("heading before");

        let mut anomaly_state = AppState::with_history(
            vec![anomaly_frame.clone()],
            ThemePalette::from_kind(ThemeKind::Dark),
        );
        anomaly_state.open_report_preview();
        let during = render_to_string(&anomaly_state, w, h);
        assert_no_box_corners(&during);
        let row_during = during
            .lines()
            .position(|line| line.contains("Redacted incident report ·"))
            .expect("heading during");

        assert_eq!(
            row_empty, row_before,
            "report preview heading jumped empty->populated at {w}x{h}: row {row_empty} -> {row_before}"
        );
        assert_eq!(
            row_before, row_during,
            "report preview heading jumped at {w}x{h}: row {row_before} -> {row_during}"
        );
    }
}

#[test]
fn tui_report_preserves_pinned_baseline_and_discloses_custom_lens_thresholds() {
    use baro_core::collector::Collector as _;
    use baro_core::profiles::{LensBook, LensConfig, Profile};

    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(40);
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    config.profiles.clear();
    let mut custom = Profile::preset(Lens::Agents);
    custom.name = String::from("Strict memory");
    custom.memory_warning = 5;
    config.profiles.push(custom);
    let book = LensBook::try_from(config).expect("custom lens book");
    let mut state =
        AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark)).with_lenses(book);

    // Select custom lens slot 1 ("Strict memory"), scrub back, pin baseline, step forward, and open Report.
    state.handle_key(key_press(KeyCode::Char('2')));
    state.handle_key(key_press(KeyCode::Char('[')));
    state.handle_key(key_press(KeyCode::Char('[')));
    state.handle_key(key_press(KeyCode::Char('p')));
    let pinned_ts = state
        .pinned_baseline()
        .map(|pin| pin.timestamp_ms)
        .expect("pinned baseline");
    state.handle_key(key_press(KeyCode::Char(']')));
    state.handle_key(key_press(KeyCode::Char('r')));

    assert_eq!(state.input_mode, InputMode::ReportPreview);
    let report = state.report_preview.as_ref().expect("report preview");
    assert_eq!(report.requested_range.pinned_baseline_ms, Some(pinned_ts));
    assert_eq!(report.baseline.selected_timestamp_ms, Some(pinned_ts));
    assert!(
        report
            .uncertainties
            .iter()
            .any(|u| u.code == "custom_lens_preset_thresholds"),
        "expected custom threshold disclosure in TUI report: {:?}",
        report.uncertainties
    );

    // Live playback with a pinned baseline must target the active live sample (never an earlier historical spike).
    state.handle_key(key_press(KeyCode::Esc));
    state.handle_key(key_press(KeyCode::Char('l')));
    state.handle_key(key_press(KeyCode::Char('p')));
    let live_pin_ts = state
        .pinned_baseline()
        .map(|pin| pin.timestamp_ms)
        .expect("live pinned baseline");
    let next_live = sim.collect().expect("next live sample");
    let next_live_ts = next_live.timestamp_ms;
    assert!(next_live_ts > live_pin_ts);
    state.push_snapshot(next_live);
    state.handle_key(key_press(KeyCode::Char('r')));
    let live_report = state.report_preview.as_ref().expect("live report preview");
    assert_eq!(live_report.requested_range.target_ms, Some(next_live_ts));
    assert_eq!(
        live_report.requested_range.pinned_baseline_ms,
        Some(live_pin_ts)
    );
    assert_eq!(
        live_report.baseline.selected_timestamp_ms,
        Some(live_pin_ts)
    );
    assert_eq!(
        live_report
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms),
        Some(next_live_ts)
    );
}
