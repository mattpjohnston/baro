use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;

use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{AttentionBucket, Lens};
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::theme::{ThemeKind, ThemePalette, parse_ghostty_theme};
use baro_tui::ui;

fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test backend init");
    terminal
        .draw(|frame| ui::render(frame, state))
        .expect("draw succeeds");
    let buf = terminal.backend().buffer();

    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            if let Some(cell) = buf.cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    out
}

fn assert_no_box_corners(rendered: &str) {
    for corner in ['┌', '┐', '└', '┘', '╭', '╮', '╰', '╯'] {
        assert!(
            !rendered.contains(corner),
            "found forbidden box corner '{corner}' in:\n{rendered}"
        );
    }
}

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
    assert!(full_spike.contains("Dataloader I/O starvation detected"));
    assert!(full_spike.contains("Inspector:"));
    assert!(full_spike.contains("Process tree"));
    assert!(full_spike.contains("(scrubbed)"));

    // 3. Compact terminal (80x24) shows merged I/O & Net and unclipped Quit hint + inline Inspector.
    let compact = render_to_string(&state, 80, 24);
    assert_no_box_corners(&compact);
    assert!(compact.contains("I/O & Net"));
    assert!(compact.contains("Inspector:"));
    assert!(compact.contains("[q] Quit"));

    // 4. Narrow split pane (68x26) shows Inspector too when toggled!
    let split = render_to_string(&state, 68, 26);
    assert_no_box_corners(&split);
    assert!(split.contains("Workload"));
    assert!(split.contains("Inspector:"));
    assert!(split.contains("[q] Quit"));

    // 5. Tiny terminal (40x12) must not panic or fail.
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
        let rendered = render_to_string(&state, 110, 32);
        assert!(rendered.contains("Frametime"));
        assert!(rendered.contains("GPU busy"));
        assert!(rendered.contains("CPU-bound frame pacing spike"));
    }
}

#[test]
fn handle_key_guards_repeats_modifiers_scrub_and_hover_freeze_selection() {
    let mut sim = SimCollector::new(7);
    let frames = sim.preseed_history(120);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit));

    // Release event must never toggle pause or trigger quit (H2).
    let mut release_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    release_q.kind = KeyEventKind::Release;
    assert_eq!(state.handle_key(release_q), LoopAction::Continue);

    // Ctrl+Q must NOT quit (H2).
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        LoopAction::Continue
    );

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

    // Jump to spike (`s`), step forward (`]`), resume live (`Space`), switch lens (`2`), quit (`q`).
    state.handle_key(key_press(KeyCode::Char('s')));
    assert!(state.paused);
    assert!(state.scrub_timestamp_ms.is_some());
    state.handle_key(key_press(KeyCode::Char('[')));
    state.handle_key(key_press(KeyCode::Char(']')));
    state.handle_key(key_press(KeyCode::Char(' ')));
    assert!(!state.paused);
    assert!(state.scrub_timestamp_ms.is_none());

    state.handle_key(key_press(KeyCode::Char('2')));
    assert_eq!(state.lens, Lens::Agents);
    assert_eq!(
        state.handle_key(key_press(KeyCode::Char('q'))),
        LoopAction::Quit
    );
}

#[test]
fn ghostty_theme_importer_parses_hex_and_ansi_slots() {
    let theme_txt = "\
        # Comment\n\
        background = #1a1b26\n\
        foreground = #c0caf5\n\
        selection-background = #283457\n\
        palette = 1=#f7768e\n\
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
