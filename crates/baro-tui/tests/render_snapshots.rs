use ratatui::Terminal;
use ratatui::backend::TestBackend;

use baro_core::sim::SimCollector;
use baro_tui::app::AppState;
use baro_tui::theme::ThemeKind;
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
            out.push_str(buf[(x, y)].symbol());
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

#[test]
fn tui_renders_cleanly_across_breakpoints_and_scrub_states() {
    let mut sim = SimCollector::new(11);
    let frames = sim.preseed_history(120);
    let mut state = AppState::with_history(frames, ThemeKind::Dark);

    // 1. Full terminal (110x32) live frame.
    let full_live = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_live);
    assert!(full_live.contains("baro"));
    assert!(full_live.contains("Pressure ribbon"));
    assert!(full_live.contains("Workload"));

    // 2. Full terminal scrubbed to dataloader I/O spike + Inspector open.
    state.jump_to_peak_spike();
    state.inspector_open = true;
    let full_spike = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_spike);
    assert!(full_spike.contains("Dataloader I/O starvation detected"));
    assert!(full_spike.contains("Inspector:"));
    assert!(full_spike.contains("Process tree"));

    // 3. Compact terminal (80x24).
    state.inspector_open = false;
    let compact = render_to_string(&state, 80, 24);
    assert_no_box_corners(&compact);
    assert!(compact.contains("CPU"));
    assert!(compact.contains("Memory"));

    // 4. Narrow Rex split (68x26).
    let split = render_to_string(&state, 68, 26);
    assert_no_box_corners(&split);
    assert!(split.contains("Workload"));

    // 5. Tiny terminal (40x12) must not panic or wrap-crash.
    let tiny = render_to_string(&state, 40, 12);
    assert_no_box_corners(&tiny);
    assert!(tiny.contains("baro"));
}
