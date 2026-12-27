#![forbid(unsafe_code)]

mod common;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

use baro_core::hosts::{Endpoint, HostRegistry, PeerStatus};
use baro_core::pairing::{AccessScope, EndpointIdHex, PairingSession, PeerGrant, SasCode};
use baro_core::profiles::{LensBook, LensConfig, Profile};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, Lens, Percent};
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::host_manager::{HostEvent, HostManagerView};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::client::PeerUpdate;
use barod::pairing::{PairAvailability, PairingStatus};
use common::{assert_no_box_corners, render_to_string};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn demo_ml_state(frames: usize) -> AppState {
    let mut sim = SimCollector::with_scenario(11, SimScenario::MlDataloader);
    AppState::with_history(
        sim.preseed_history(frames),
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_demo_mode(true)
}

fn assert_inline_inspector_has_two_pids_and_hairline(
    screen: &str,
    pids: [&str; 2],
    context: &str,
) -> TestResult {
    assert_no_box_corners(screen);
    let lines: Vec<&str> = screen.lines().collect();
    let insp_row = lines
        .iter()
        .position(|line| line.contains("Inspector:"))
        .ok_or_else(|| format!("missing Inspector: in {context}:\n{screen}"))?;
    assert!(
        insp_row > 0,
        "Inspector appeared on row 0 with no hairline divider in {context}:\n{screen}"
    );
    let divider_row = lines.get(insp_row - 1).copied().unwrap_or("");
    assert!(
        divider_row.contains("───"),
        "expected hairline divider immediately above Inspector: in {context}, got {divider_row:?}:\n{screen}"
    );
    let insp_slice = lines.get(insp_row..).unwrap_or(&[]).join("\n");
    assert!(
        insp_slice.contains("Process tree"),
        "missing Process tree in {context}:\n{screen}"
    );
    for pid in pids {
        assert!(
            insp_slice.contains(pid),
            "missing member PID {pid} in {context}:\n{screen}"
        );
    }
    assert!(
        lines.last().is_some_and(|l| l.contains("[q] Quit")),
        "footer missing [q] Quit in {context}:\n{screen}"
    );
    Ok(())
}

#[test]
fn inline_inspector_renders_two_pids_and_hairline_across_all_sizes_and_side_gutter_at_116x40()
-> TestResult {
    let inline_sizes: [(u16, u16); 6] =
        [(45, 20), (58, 24), (70, 24), (80, 24), (100, 30), (110, 32)];

    // 1. Inspector alone and with Comparison open across all 6 inline geometries.
    for (w, h) in inline_sizes {
        let mut alone = demo_ml_state(120);
        alone.jump_to_peak_spike();
        assert_eq!(alone.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
        let screen_alone = render_to_string(&alone, w, h);
        assert_inline_inspector_has_two_pids_and_hairline(
            &screen_alone,
            ["1010", "1011"],
            &format!("alone {w}x{h}"),
        )?;

        // Also verify a workload carrying a session tag (`Claude Code · Baro`, PIDs 2010/2011).
        let mut session_alone = demo_ml_state(120);
        session_alone.handle_key(press(KeyCode::Char('j')));
        session_alone.handle_key(press(KeyCode::Enter));
        let session_screen = render_to_string(&session_alone, w, h);
        assert_inline_inspector_has_two_pids_and_hairline(
            &session_screen,
            ["2010", "2011"],
            &format!("session alone {w}x{h}"),
        )?;

        // Comparison + Inspector both open.
        let mut with_comp = demo_ml_state(120);
        assert_eq!(
            with_comp.handle_key(press(KeyCode::Char('c'))),
            LoopAction::Redraw
        );
        assert_eq!(
            with_comp.handle_key(press(KeyCode::Enter)),
            LoopAction::Redraw
        );
        let screen_comp = render_to_string(&with_comp, w, h);
        assert_inline_inspector_has_two_pids_and_hairline(
            &screen_comp,
            ["1010", "1011"],
            &format!("with comparison {w}x{h}"),
        )?;
        assert!(
            screen_comp.contains("Baseline period")
                || screen_comp.contains("Comparison")
                || screen_comp.contains("->"),
            "Comparison summary vanished while inline Inspector was open at {w}x{h}:\n{screen_comp}"
        );

        // Verify no orphaned trailing `Active` bucket heading immediately above the divider.
        let lines: Vec<&str> = screen_comp.lines().collect();
        if let Some(insp_row) = lines.iter().position(|line| line.contains("Inspector:"))
            && insp_row >= 2
        {
            let above_divider = lines.get(insp_row - 2).copied().unwrap_or("").trim();
            assert_ne!(
                above_divider, "Active",
                "orphaned Active bucket heading at {w}x{h}:\n{screen_comp}"
            );
        }
    }

    Ok(())
}

#[test]
fn auto_gaming_keeps_comparison_and_two_pids_visible_at_45x20_and_100x30() -> TestResult {
    // Gaming + Auto (6 subsystem rows) with Comparison AND Inspector keeps BOTH visible at 45x20 & 100x30.
    for (w, h) in [(45_u16, 20_u16), (58, 24), (100, 30)] {
        let mut sim = SimCollector::with_scenario(7, SimScenario::GamingStutter);
        let mut frames = sim.preseed_history(120);
        let helper_pid = baro_core::types::Pid::new(9099).ok_or("helper pid")?;
        for frame in &mut frames {
            if let Some(parent) = frame
                .processes
                .iter()
                .max_by(|a, b| a.cpu_pct.value().total_cmp(&b.cpu_pct.value()))
                .cloned()
            {
                let mut child = parent.clone();
                child.pid = helper_pid;
                child.ppid = parent.pid.get();
                frame.processes.push(child);
            }
        }
        let mut gaming = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark))
            .with_demo_mode(true);
        assert_eq!(
            gaming.handle_key(press(KeyCode::Char('2'))),
            LoopAction::Redraw
        );
        assert_eq!(
            gaming.handle_key(press(KeyCode::Char('c'))),
            LoopAction::Redraw
        );
        let pids: Vec<String> = gaming
            .selected_workload()
            .ok_or("missing gaming workload")?
            .group
            .members
            .iter()
            .take(2)
            .map(|m| m.pid.get().to_string())
            .collect();
        assert_eq!(pids.len(), 2, "expected gaming workload with >= 2 PIDs");
        assert_eq!(gaming.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
        let screen_gaming = render_to_string(&gaming, w, h);
        assert_inline_inspector_has_two_pids_and_hairline(
            &screen_gaming,
            [
                pids.first().map_or("", String::as_str),
                pids.get(1).map_or("", String::as_str),
            ],
            &format!("Auto Gaming comparison+inspector {w}x{h}"),
        )?;
        assert!(
            screen_gaming.contains("Baseline period")
                || screen_gaming.contains("Comparison")
                || screen_gaming.contains("->"),
            "Auto Gaming comparison vanished alongside Inspector at {w}x{h}:\n{screen_gaming}"
        );
    }

    Ok(())
}

#[test]
fn three_gpu_gaming_at_100x30_keeps_comparison_and_two_pids_visible() -> TestResult {
    let mut sim = SimCollector::with_scenario(7, SimScenario::GamingStutter);
    let mut frames = sim.preseed_history(120);
    let helper_pid = baro_core::types::Pid::new(9099).ok_or("helper pid")?;
    for frame in &mut frames {
        if let Some(base_gpu) = frame.gpus.first().cloned() {
            for extra_idx in 1..3_u32 {
                let mut g = base_gpu.clone();
                g.index = extra_idx;
                frame.gpus.push(g);
            }
        }
        if let Some(parent) = frame
            .processes
            .iter()
            .max_by(|a, b| a.cpu_pct.value().total_cmp(&b.cpu_pct.value()))
            .cloned()
        {
            let mut child = parent.clone();
            child.pid = helper_pid;
            child.ppid = parent.pid.get();
            frame.processes.push(child);
        }
    }
    let mut gaming = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark))
        .with_demo_mode(true);
    assert_eq!(
        gaming.handle_key(press(KeyCode::Char('2'))),
        LoopAction::Redraw
    );
    assert_eq!(
        gaming.handle_key(press(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    let pids: Vec<String> = gaming
        .selected_workload()
        .ok_or("missing 3-gpu gaming workload")?
        .group
        .members
        .iter()
        .take(2)
        .map(|m| m.pid.get().to_string())
        .collect();
    assert_eq!(pids.len(), 2);
    assert_eq!(gaming.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);

    let screen = render_to_string(&gaming, 100, 30);
    assert_inline_inspector_has_two_pids_and_hairline(
        &screen,
        [
            pids.first().map_or("", String::as_str),
            pids.get(1).map_or("", String::as_str),
        ],
        "3-GPU Gaming 100x30",
    )?;
    assert!(
        screen.contains("Baseline period")
            || screen.contains("Comparison")
            || screen.contains("->"),
        "3-GPU Gaming 100x30 hid Comparison while Inspector was open:\n{screen}"
    );
    assert!(
        screen.contains("3 GPUs"),
        "3-GPU Gaming 100x30 missing summarized GPU count:\n{screen}"
    );
    Ok(())
}

#[test]
fn filtered_matching_workload_stays_visible_with_inspector_open_at_80x21_and_100x28() {
    let mut state = demo_ml_state(120);
    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert!(state.inspector_open);
    state.handle_key(press(KeyCode::Char('/')));
    for ch in "claude".chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    state.handle_key(press(KeyCode::Enter));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.display_workloads().len(), 1);

    for (w, h) in [(80_u16, 21_u16), (100, 28)] {
        let screen = render_to_string(&state, w, h);
        assert_no_box_corners(&screen);
        assert!(
            screen.contains("Claude Code"),
            "matching workload 'Claude Code' vanished into empty table at {w}x{h} with Inspector open:\n{screen}"
        );
        assert!(
            screen.contains("Inspector: No matching workload"),
            "open Inspector missing filter-hidden status at {w}x{h}:\n{screen}"
        );
    }
}

#[test]
fn side_inspector_at_116x40_keeps_gutter_and_vertical_stability_across_live_transitions()
-> TestResult {
    // Side-by-side Inspector at 116x40 has clean horizontal gutter, unclipped State values,
    // and keeps Process tree + PID rows vertically stable across Active -> Pressured -> Active.
    let mut side = demo_ml_state(120);
    side.handle_key(press(KeyCode::Char('c')));
    side.handle_key(press(KeyCode::Enter));
    let screen_116 = render_to_string(&side, 116, 40);
    assert_no_box_corners(&screen_116);
    assert!(
        screen_116.contains("1010") && screen_116.contains("1011"),
        "expected both PIDs in 116x40 side inspector:\n{screen_116}"
    );
    assert!(
        screen_116.contains("680%")
            && screen_116.contains("23.0G")
            && screen_116.contains("2.4G/s"),
        "expected unclipped CPU/RSS/I/O readings in 116x40 side inspector:\n{screen_116}"
    );
    let collision_row = screen_116
        .lines()
        .find(|line| line.contains("train_eval.py") && line.contains("2.4G/s"))
        .ok_or_else(|| format!("missing workload row at 116x40:\n{screen_116}"))?;
    let io_end = collision_row
        .find("2.4G/s")
        .ok_or("missing 2.4G/s")?
        .saturating_add("2.4G/s".len());
    let after_io = collision_row.get(io_end..).unwrap_or("");
    let leading_spaces = after_io.chars().take_while(|&c| c == ' ').count();
    assert!(
        leading_spaces >= 3,
        "expected clean >= 3-space gutter between left I/O and right Inspector at 116x40, got {leading_spaces} in {collision_row:?}"
    );

    // Live transition Active -> Pressured -> Active at 116x40 and 148x40 must not shift Process tree rows.
    for w in [116_u16, 148] {
        let frames =
            SimCollector::with_scenario(11, SimScenario::MlDataloader).preseed_history(120);
        let active_frame = frames.first().ok_or("missing active frame")?.clone();
        let mut live = AppState::with_history(
            vec![active_frame.clone()],
            ThemePalette::from_kind(ThemeKind::Dark),
        );
        live.handle_key(press(KeyCode::Enter));
        let active_screen = render_to_string(&live, w, 40);
        assert!(
            active_screen.contains("State: Active"),
            "expected Active inspector state at {w}x40:\n{active_screen}"
        );
        let active_tree_row = active_screen
            .lines()
            .position(|l| l.contains("Process tree"))
            .ok_or("missing Process tree on active frame")?;

        // Push enough consecutive stall frames to cross stabilizer hysteresis into Pressured.
        for stall in frames.get(77..83).ok_or("missing stall frames")? {
            live.push_snapshot(stall.clone());
        }
        let pressured_screen = render_to_string(&live, w, 40);
        assert!(
            pressured_screen.contains("State: Pressured"),
            "expected Pressured inspector state at {w}x40:\n{pressured_screen}"
        );
        let pressured_tree_row = pressured_screen
            .lines()
            .position(|l| l.contains("Process tree"))
            .ok_or("missing Process tree on pressured frame")?;

        let last_ts = frames
            .get(82)
            .map_or(active_frame.timestamp_ms, |f| f.timestamp_ms);
        for step in 1..=6_u64 {
            let mut rec = active_frame.clone();
            rec.timestamp_ms = last_ts.saturating_add(step * 1_000);
            live.push_snapshot(rec);
        }
        let recovered_screen = render_to_string(&live, w, 40);
        assert!(
            recovered_screen.contains("State: Active"),
            "expected recovered Active inspector state at {w}x40:\n{recovered_screen}"
        );
        let recovered_tree_row = recovered_screen
            .lines()
            .position(|l| l.contains("Process tree"))
            .ok_or("missing Process tree on recovery frame")?;

        assert_eq!(
            active_tree_row, pressured_tree_row,
            "Inspector Process tree shifted row during Active -> Pressured at {w}x40:\n--- active ---\n{active_screen}\n--- pressured ---\n{pressured_screen}"
        );
        assert_eq!(
            pressured_tree_row, recovered_tree_row,
            "Inspector Process tree shifted row during Pressured -> Active at {w}x40"
        );
    }
    Ok(())
}

#[test]
fn zero_result_filter_empty_hint_narrow_indicator_caret_scroll_and_esc_cancel() {
    let mut state = demo_ml_state(120);
    let long_unicode = "🚀🔥日本語_long_unicode_filter_🧪⚡_train";

    // 1. Esc while typing cancels an edit back to empty filter AND restores original selected workload.
    let first_id = state.selected_workload_id.clone();
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    let second_id = state.selected_workload_id.clone();
    assert!(
        second_id.is_some() && second_id != first_id,
        "expected distinct second workload selected before filter edit"
    );

    assert_eq!(
        state.handle_key(press(KeyCode::Char('/'))),
        LoopAction::Redraw
    );
    for ch in long_unicode.chars() {
        assert_eq!(
            state.handle_key(press(KeyCode::Char(ch))),
            LoopAction::Redraw
        );
    }
    assert_eq!(state.input_mode, InputMode::Filtering);

    // While typing on narrow panes, left-truncation keeps the tail + caret visible without overflow.
    for (w, h) in [(45_u16, 20_u16), (58, 24), (20, 8)] {
        let typing = render_to_string(&state, w, h);
        assert_no_box_corners(&typing);
        let footer = typing.lines().last().unwrap_or("");
        assert!(
            footer.contains("Filter:") && footer.contains("_train_"),
            "expected tail-preserving left truncation with caret at {w}x{h}: {footer:?}"
        );
        assert!(
            footer.width() <= usize::from(w),
            "filter footer overflowed {w} cols ({}): {footer:?}",
            footer.width()
        );
    }

    // Esc cancels zero-result edit and restores prior empty filter AND exact 2nd workload selection.
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.filter_text, "");
    assert_eq!(state.selected_workload_id, second_id);
    assert!(state.display_workloads().len() >= 2);

    // Esc also restores original selection when typing temporarily matched a different row (`train`).
    state.handle_key(press(KeyCode::Char('/')));
    for ch in "train".chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    assert_eq!(state.selected_workload_id, first_id);
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.filter_text, "");
    assert_eq!(state.selected_workload_id, second_id);

    // 2. Esc while editing over an already committed filter restores that committed filter.
    state.handle_key(press(KeyCode::Char('/')));
    for ch in "claude".chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    state.handle_key(press(KeyCode::Enter));
    assert_eq!(state.filter_text, "claude");
    state.handle_key(press(KeyCode::Char('/')));
    for ch in "zzz".chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    assert_eq!(state.filter_text, "claudezzz");
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.filter_text, "claude");

    // 3. Committing a zero-result long Unicode filter renders explicit empty-state hint and keeps
    // active `Filter:` indicator visible on 45x20 and 58x24 panes.
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.filter_text, "");
    state.handle_key(press(KeyCode::Char('/')));
    for ch in long_unicode.chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    state.handle_key(press(KeyCode::Enter));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.display_workloads().len(), 0);

    for (w, h) in [(45_u16, 20_u16), (58, 24), (80, 24), (110, 32)] {
        let applied = render_to_string(&state, w, h);
        assert_no_box_corners(&applied);
        assert!(
            applied.contains("No workloads match filter"),
            "missing empty-state hint at {w}x{h}:\n{applied}"
        );
        assert!(
            applied.contains("[Esc]"),
            "missing [Esc] clear hint at {w}x{h}:\n{applied}"
        );
        let footer = applied.lines().last().unwrap_or("");
        assert!(
            footer.contains("Filter:"),
            "active Filter: indicator vanished from footer at {w}x{h}: {footer:?}"
        );
    }

    // Pressing Esc in Normal mode clears the committed filter cleanly.
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.filter_text, "");
    assert!(state.display_workloads().len() >= 2);
}

#[test]
fn zero_result_filter_recovery_hint_matches_active_esc_precedence() {
    let mut state = demo_ml_state(120);
    state.handle_key(press(KeyCode::Char('/')));
    for ch in "no_match_for_mode_hint".chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    state.handle_key(press(KeyCode::Enter));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.display_workloads().len(), 0);

    // Filter recovery hint reflects active Esc precedence when Inspector or LensSwitcher is open.
    state.inspector_open = true;
    for (w, h) in [(58_u16, 24_u16), (110, 32)] {
        let insp_zero = render_to_string(&state, w, h);
        assert!(
            !insp_zero.contains("[Esc] to clear") && !insp_zero.contains("[Esc] Clear"),
            "hint falsely promised [Esc] clears filter while Inspector is open at {w}x{h}:\n{insp_zero}"
        );
        assert!(
            insp_zero.contains("close inspector")
                || insp_zero.contains("close insp.")
                || insp_zero.contains("[Esc] Close"),
            "expected Inspector-first Esc hint at {w}x{h}:\n{insp_zero}"
        );
    }
    // Pressing Esc once closes Inspector without clearing the filter.
    state.handle_key(press(KeyCode::Esc));
    assert!(!state.inspector_open);
    assert_ne!(state.filter_text, "");

    // Opening LensSwitcher and previewing another lens must NOT claim `[Esc] to clear`.
    state.handle_key(press(KeyCode::Char('v')));
    state.handle_key(press(KeyCode::Char('j')));
    let preview_zero = render_to_string(&state, 100, 30);
    assert!(
        !preview_zero.contains("[Esc] to clear") && preview_zero.contains("cancel preview"),
        "expected lens-preview Esc hint instead of filter clear:\n{preview_zero}"
    );
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_ne!(state.filter_text, "");

    // Pressing Esc in Normal mode (Inspector closed) clears the committed filter cleanly.
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.filter_text, "");
    assert!(state.display_workloads().len() >= 2);
}

#[test]
fn empty_filter_recovery_action_never_clips_at_45x20_with_comparison() -> TestResult {
    let mut state = demo_ml_state(120);
    state.handle_key(press(KeyCode::Char('c')));
    state.handle_key(press(KeyCode::Char('/')));
    for ch in "no_match_for_mode_hint".chars() {
        state.handle_key(press(KeyCode::Char(ch)));
    }
    state.handle_key(press(KeyCode::Enter));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.display_workloads().len(), 0);

    let screen = render_to_string(&state, 45, 20);
    assert_no_box_corners(&screen);
    assert!(
        screen.contains("No workloads match")
            && (screen.contains("[Esc] to clear") || screen.contains("[Esc] clear")),
        "empty-filter recovery action 'clear' clipped at 45x20 with Comparison open:\n{screen}"
    );

    state.inspector_open = true;
    let insp_screen = render_to_string(&state, 45, 20);
    assert_no_box_corners(&insp_screen);
    assert!(
        !insp_screen.contains("[Esc] to clear")
            && (insp_screen.contains("close inspector") || insp_screen.contains("close insp.")),
        "empty-filter inspector recovery hint clipped or wrong at 45x20:\n{insp_screen}"
    );

    // VS16 emoji (`❤️`), Arabic lam-alef (`لا`), and halfwidth katakana dakuten (`ｶﾞ`) all occupy
    // 2 terminal cells in Ratatui; verify full `[Esc] to clear` stays unclipped at 45x20 with
    // Comparison open.
    for tricky_query in [
        "123456789012345678❤️",
        "123456789012345678لا",
        "12345678901234567ｶﾞ",
        "123456789012345678ｶﾞ",
    ] {
        let mut tricky = demo_ml_state(120);
        tricky.handle_key(press(KeyCode::Char('c')));
        tricky.handle_key(press(KeyCode::Char('/')));
        for ch in tricky_query.chars() {
            tricky.handle_key(press(KeyCode::Char(ch)));
        }
        tricky.handle_key(press(KeyCode::Enter));
        let tricky_screen = render_to_string(&tricky, 45, 20);
        assert_no_box_corners(&tricky_screen);
        let lines: Vec<&str> = tricky_screen.lines().collect();
        let wl_hdr = lines
            .iter()
            .position(|l| l.contains("Workload"))
            .ok_or_else(|| format!("missing Workload header in:\n{tricky_screen}"))?;
        let workload_rows = lines
            .get(wl_hdr + 1..lines.len().saturating_sub(1))
            .unwrap_or(&[])
            .join("\n");
        assert!(
            workload_rows.contains("[Esc] to clear"),
            "query {tricky_query:?} clipped `[Esc] to clear` in workload rows at 45x20:\n{tricky_screen}"
        );
    }

    // A 50-char ASCII query truncates the inner query BEFORE wrapping in quotes so the closing
    // quotation mark is never lost in the workload body rows (both with and without Comparison).
    let long_ascii = "a".repeat(50);
    for with_comp in [false, true] {
        let mut long_state = demo_ml_state(120);
        if with_comp {
            long_state.handle_key(press(KeyCode::Char('c')));
        }
        long_state.handle_key(press(KeyCode::Char('/')));
        for ch in long_ascii.chars() {
            long_state.handle_key(press(KeyCode::Char(ch)));
        }
        long_state.handle_key(press(KeyCode::Enter));
        let long_screen = render_to_string(&long_state, 45, 20);
        assert_no_box_corners(&long_screen);
        let lines: Vec<&str> = long_screen.lines().collect();
        let wl_hdr = lines
            .iter()
            .position(|l| l.contains("Workload"))
            .ok_or_else(|| format!("missing Workload header in:\n{long_screen}"))?;
        let workload_rows = lines
            .get(wl_hdr + 1..lines.len().saturating_sub(1))
            .unwrap_or(&[])
            .join("\n");
        assert!(
            workload_rows.contains("…\"") && workload_rows.contains("[Esc] to clear"),
            "50-char ASCII query lost closing quote or recovery hint in workload rows (with_comp={with_comp}):\n{long_screen}"
        );
    }
    Ok(())
}

#[test]
fn incident_report_discoverability_word_wrap_and_narrow_footer() -> TestResult {
    let mut state = demo_ml_state(120);

    // 1. Help documents `r` for incident reports and supports direct `r` jump.
    state.handle_key(press(KeyCode::Char('?')));
    let help_wide = render_to_string(&state, 110, 32);
    assert!(
        help_wide.contains("redacted incident report"),
        "Help must document [r] incident report:\n{help_wide}"
    );
    state.handle_key(press(KeyCode::Char('r')));
    assert_eq!(state.input_mode, InputMode::ReportPreview);
    state.handle_key(press(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);

    // 2. Responsive normal-mode footers advertise `[r] Report` across compact & full widths.
    for (w, h) in [(70_u16, 24_u16), (80, 24), (100, 30), (110, 32), (148, 44)] {
        let screen = render_to_string(&state, w, h);
        let footer = screen.lines().last().unwrap_or("");
        assert!(
            footer.contains("[r] Report"),
            "missing [r] Report in single-host footer at {w}x{h}: {footer:?}"
        );
    }

    // 3. Open report with peak comparison so timestamps and prose wrap cleanly on word boundaries.
    state.handle_key(press(KeyCode::Char('c')));
    state.handle_key(press(KeyCode::Char('r')));
    assert_eq!(state.input_mode, InputMode::ReportPreview);

    let rep_100 = render_to_string(&state, 100, 30);
    assert_no_box_corners(&rep_100);
    let comp = state.active_comparison().ok_or("missing comparison")?;
    let before_ts = comp.before_ms.to_string();
    let after_ts = comp.after_ms.to_string();
    assert!(
        rep_100.contains(&before_ts) && rep_100.contains(&after_ts),
        "timestamps ({before_ts}, {after_ts}) must not split mid-number at 100x30:\n{rep_100}"
    );

    for (w, h) in [(45_u16, 20_u16), (58, 24)] {
        let rep_narrow = render_to_string(&state, w, h);
        assert_no_box_corners(&rep_narrow);
        assert!(
            rep_narrow.contains("simulation"),
            "word 'simulation' must not wrap mid-word at {w}x{h}:\n{rep_narrow}"
        );
        let footer = rep_narrow.lines().last().unwrap_or("");
        assert!(
            footer.contains("[x] Export") && footer.contains("[Esc] Close"),
            "narrow report footer dropped export/close at {w}x{h}: {footer:?}"
        );
    }

    // 4. Scrolled ultra-narrow report at 20x8 breaks 29-char timestamp ranges at the range separator
    // instead of splitting individual timestamps mid-number.
    state.report_scroll = 0;
    let mut seen_lines = Vec::new();
    for _ in 0..80 {
        let frame = render_to_string(&state, 20, 8);
        assert_no_box_corners(&frame);
        seen_lines.extend(frame.lines().map(str::to_owned));
        let prev = state.report_scroll;
        state.handle_key(press(KeyCode::Char('j')));
        if state.report_scroll == prev {
            break;
        }
    }
    let joined = seen_lines.join("\n");
    for ts in ["1765320000000", "1765320119000", &before_ts, &after_ts] {
        assert!(
            seen_lines.iter().any(|line| line.contains(ts)),
            "timestamp {ts} split mid-token when scrolled at 20x8:\n{joined}"
        );
    }
    Ok(())
}

const OFFLINE_SANITIZATION_CASES: [(&str, &str, &[&str]); 43] = [
    ("connection timed out", "Connection timed out", &[]),
    ("I/O error", "I/O error", &[]),
    (
        "timed out resolving lab:47621: DNS lookup capacity reached",
        "DNS lookup capacity reached",
        &["lab", "47621"],
    ),
    (
        "tcp://lab:47621: timed out resolving lab:47621: DNS lookup capacity reached",
        "tcp endpoint: DNS lookup capacity reached",
        &["lab", "47621"],
    ),
    (
        "tcp: timeout. Network is unreachable",
        "tcp endpoint: Network is unreachable",
        &["timeout"],
    ),
    (
        "tcp: Connection refused",
        "tcp endpoint: Connection refused",
        &[],
    ),
    (
        "tcp: timeout: unknown detail",
        "tcp endpoint",
        &["timeout", "unknown detail"],
    ),
    (
        "unix:///tmp/Team: timeout.sock. Network is unreachable",
        "unix endpoint: Network is unreachable",
        &["/tmp", "Team", "timeout.sock"],
    ),
    (
        "unix:///tmp/Dr. timeout.sock",
        "unix endpoint",
        &["/tmp", "Dr.", "timeout"],
    ),
    (
        "unix:///tmp/caf\u{00e9}\u{001b}[31m.sock: PERMISSION DENIED",
        "unix endpoint: Permission denied",
        &["/tmp", "caf\u{00e9}", "[31m", ".sock"],
    ),
    (
        "[2001:db8::1]:47621",
        "Connection failed",
        &["2001:db8", "47621"],
    ),
    (
        "secret.internal:443",
        "Connection failed",
        &["secret.internal", "443"],
    ),
    (
        "alice@secret.internal",
        "Connection failed",
        &["alice", "secret.internal"],
    ),
    (
        "https://secret.internal/path",
        "Connection failed",
        &["https", "secret.internal", "/path"],
    ),
    ("([)]", "Connection failed", &["([)]"]),
    ("foo: bar", "Connection failed", &["foo"]),
    (
        "unix:///nonexistent/baro-audit-offline.sock: No such file or directory (os error 2)",
        "unix endpoint: No such file or directory",
        &["nonexistent", "baro-audit-offline.sock"],
    ),
    (
        "unix:///tmp/my private dir/baro.sock: No such file or directory",
        "unix endpoint: No such file or directory",
        &["my private dir", "baro.sock"],
    ),
    (
        "failed on \"unix:///tmp/my private/barod.sock\"",
        "unix endpoint",
        &["/tmp", "my private", "barod.sock"],
    ),
    (
        "failed on \"unix:///tmp/Dr. Alice.sock",
        "unix endpoint",
        &["/tmp", "Dr.", "Alice"],
    ),
    (
        "unix:///tmp/timeout.sock: Permission denied",
        "unix endpoint: Permission denied",
        &["/tmp", "timeout.sock"],
    ),
    (
        "unix:///tmp/timeout.sock",
        "unix endpoint",
        &["/tmp", "timeout"],
    ),
    (
        "failed on \"/tmp/my private/barod.sock\"",
        "local endpoint",
        &["/tmp", "my private", "barod.sock"],
    ),
    (
        "/private/barod.sock: Permission denied",
        "local endpoint: Permission denied",
        &["/private", "barod.sock"],
    ),
    (
        "failed on (\"/tmp/barod.sock\"). Permission denied",
        "local endpoint: Permission denied",
        &["/tmp", "barod.sock"],
    ),
    (
        "failed on \"/tmp/barod.sock\". Permission denied",
        "local endpoint: Permission denied",
        &["/tmp", "barod.sock"],
    ),
    (
        "failed on '/tmp/James'.backup/barod.sock': Permission denied",
        "local endpoint: Permission denied",
        &["/tmp", "James", "backup", "barod.sock"],
    ),
    (
        "unix:///proc/self/foo[bar/barod.sock: Permission denied",
        "unix endpoint: Permission denied",
        &["/proc", "foo[bar", "barod.sock"],
    ),
    (
        "unix:///tmp/foo[bar, private/barod.sock: Permission denied",
        "unix endpoint: Permission denied",
        &["/tmp", "foo[bar", "private", "barod.sock"],
    ),
    (
        "unix:///tmp/foo[bar/barod.sock: [Errno 13] Permission denied",
        "unix endpoint: Permission denied",
        &["/tmp", "foo[bar", "barod.sock"],
    ),
    (
        "unix:///tmp/[Team: Alpha]/barod.sock: Permission denied",
        "unix endpoint: Permission denied",
        &["/tmp", "Team", "Alpha", "barod.sock"],
    ),
    (
        "unix:///tmp/[Team: Alpha]",
        "unix endpoint",
        &["/tmp", "Team", "Alpha"],
    ),
    (
        "unix:///tmp/foo(bar)/barod.sock: permission denied",
        "unix endpoint: Permission denied",
        &["/tmp", "foo(bar)", "(bar)", "barod.sock"],
    ),
    (
        "(unix:///tmp/foo(bar)/barod.sock): failed",
        "unix endpoint",
        &["/tmp", "foo(bar)", "(bar)", "barod.sock"],
    ),
    (
        "tcp://10.0.0.5:47621: Connection refused (os error 111)",
        "tcp endpoint: Connection refused",
        &["10.0.0.5", "47621"],
    ),
    (
        "ssh://alice@secret.internal:22?bin=/opt/barod: Permission denied",
        "ssh endpoint: Permission denied",
        &["alice", "secret.internal", "/opt/barod"],
    ),
    (
        "ssh://alice@[::1]:22?bin=/private/barod: Permission denied",
        "ssh endpoint: Permission denied",
        &["alice", "::1", "]:22", "/private/barod", "bin="],
    ),
    (
        "pair://0123456789abcdef?addr=10.0.0.9:443: handshake failed",
        "pair endpoint: Handshake failed",
        &["0123456789abcdef", "10.0.0.9"],
    ),
    (
        "pair://0123456789abcdef?host_id=lab(old)&addr=[2001:db8::1]:47621&addr=[2001:db8::2]:47621: timed out",
        "pair endpoint: Connection timed out",
        &[
            "0123456789abcdef",
            "lab",
            "old",
            "2001:db8::1",
            "2001:db8::2",
            "47621",
        ],
    ),
    (
        "pair://0123456789abcdef?relay=https://relay.internal&addr=[2001:db8::1]:47621&addr=[fe80::2]:47621: dial timeout",
        "pair endpoint: Connection timed out",
        &[
            "0123456789abcdef",
            "relay.internal",
            "2001:db8",
            "fe80",
            "47621",
        ],
    ),
    (
        "pair://0123456789abcdef?addr=[2001:db8::1]:47621,[2001:db8::2]:47621: network is unreachable",
        "pair endpoint: Network is unreachable",
        &["0123456789abcdef", "2001:db8::1", "2001:db8::2", "47621"],
    ),
    (
        "[tcp://[::1]:47621]: Connection refused",
        "tcp endpoint: Connection refused",
        &["::1", "47621"],
    ),
    (
        "failed on /tmp/foo(bar)/baz.sock: permission denied",
        "local endpoint: Permission denied",
        &["/tmp", "foo(bar)", "(bar)", "baz.sock"],
    ),
];

#[test]
fn offline_peer_empty_state_sanitizes_uris_anchors_footer_and_preserves_peer_index() -> TestResult {
    for (raw_err, expected_msg, forbidden) in OFFLINE_SANITIZATION_CASES {
        let mut state = AppState::with_peers(
            vec![
                (HostId::new("local")?, PeerStatus::Local),
                (
                    HostId::new("lab")?,
                    PeerStatus::Connected {
                        rtt_ms: Some(3),
                        transport: String::from("tcp"),
                    },
                ),
                (HostId::new("offline")?, PeerStatus::Connecting),
            ],
            2,
            ThemePalette::from_kind(ThemeKind::Dark),
        );
        state.apply_peer_update(PeerUpdate::Status {
            host_idx: 2,
            status: PeerStatus::Reconnecting {
                last_error: Some(String::from(raw_err)),
            },
        });

        for (w, h) in [(45_u16, 20_u16), (58, 24), (80, 24)] {
            let screen = render_to_string(&state, w, h);
            assert_no_box_corners(&screen);
            let lines: Vec<&str> = screen.lines().collect();
            assert_eq!(lines.len(), usize::from(h));
            let header = lines.first().copied().unwrap_or("");
            assert!(
                header.contains("offline (3/3)") && header.contains("reconnecting"),
                "expected peer index (3/3) and status in header at {w}x{h}: {header:?}"
            );
            let prompt_idx = lines
                .iter()
                .position(|l| l.contains("Press [h]"))
                .ok_or_else(|| format!("missing recovery prompt at {w}x{h}:\n{screen}"))?;
            let err_block = lines
                .get(1..prompt_idx)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.chars().all(|c| c == '─'))
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                err_block, expected_msg,
                "unexpected fail-closed sanitized error at {w}x{h} for {raw_err:?}:\n{screen}"
            );
            for secret in forbidden {
                assert!(
                    !screen.contains(secret),
                    "private URI/path token {secret:?} leaked at {w}x{h}:\n{screen}"
                );
            }
            // Footer MUST be anchored strictly to row `height - 1` (never floating at row 4/5).
            let last_row = lines.last().copied().unwrap_or("");
            assert!(
                last_row.contains("[q] Quit") && last_row.contains("[h]"),
                "footer not anchored to bottom row at {w}x{h}:\n{screen}"
            );
            for (idx, row) in lines.iter().enumerate().take(lines.len() - 1) {
                assert!(
                    !row.contains("[q] Quit"),
                    "footer floated onto row {idx} instead of row {} at {w}x{h}:\n{screen}",
                    lines.len() - 1
                );
            }
        }
    }
    Ok(())
}

#[test]
fn header_lens_spacing_has_trailing_space_at_all_widths() -> TestResult {
    let mut cfg = LensConfig::default();
    let mut cjk = Profile::preset(Lens::General);
    cjk.name = String::from("日本語の長いカスタムレンズ");
    cfg.profiles.push(cjk);
    let book = LensBook::try_from(cfg)?;
    let cjk_idx = book
        .visible()
        .position(|n| n == "日本語の長いカスタムレンズ")
        .ok_or("missing cjk lens")?;

    let mut state = demo_ml_state(120).with_lenses(book);
    for (w, h) in [
        (45_u16, 20_u16),
        (58, 24),
        (80, 24),
        (100, 30),
        (116, 40),
        (148, 44),
    ] {
        for mode_step in 0..3 {
            match mode_step {
                0 => {
                    state.input_mode = InputMode::Normal;
                    state.set_lens(1);
                }
                1 => {
                    state.set_lens(0);
                    state.handle_key(press(KeyCode::Char('v')));
                    state.handle_key(press(KeyCode::Char('j')));
                    state.handle_key(press(KeyCode::Char('j')));
                }
                _ => {
                    state.handle_key(press(KeyCode::Esc));
                    state.set_lens(cjk_idx);
                }
            }
            let screen = render_to_string(&state, w, h);
            let header = screen.lines().next().unwrap_or("");
            assert!(
                !header.contains("…●"),
                "header lens label collided with health bullet at {w}x{h}: {header:?}"
            );
            if let Some(bullet_byte) = header.find('●') {
                let before = header.get(..bullet_byte).unwrap_or("");
                assert!(
                    before.ends_with(' '),
                    "expected trailing space before ● at {w}x{h}: {header:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn narrow_auto_anomaly_priority_and_45_col_host_switcher() -> TestResult {
    // P2 #7: Narrow Auto lens prioritizes active Pressured/Stalled anomaly over Auto reason.
    let mut narrow_auto = demo_ml_state(120);
    narrow_auto.handle_key(press(KeyCode::Char('2')));
    narrow_auto.handle_key(press(KeyCode::Char('c')));
    for (w, h) in [(45_u16, 20_u16), (58, 24), (45, 16)] {
        let screen = render_to_string(&narrow_auto, w, h);
        let lines: Vec<&str> = screen.lines().collect();
        let row1 = lines.get(1).copied().unwrap_or("");
        assert!(
            row1.contains("Possible I/O-limited GPU"),
            "active Stall anomaly must take row 1 priority over Auto: at {w}x{h}:\n{screen}"
        );
    }

    // P2 #9: Host Switcher fits complete CPU% digits with `%` unit at 45x20.
    let mut multi = AppState::with_peers(
        vec![
            (HostId::new("mbp-m4")?, PeerStatus::Local),
            (HostId::new("linux-ml")?, PeerStatus::Local),
            (HostId::new("win-gaming")?, PeerStatus::Local),
        ],
        2,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    let sims = [
        (0, SimScenario::AgentsMemory, "mbp-m4", 38.0_f32),
        (1, SimScenario::MlDataloader, "linux-ml", 58.0_f32),
        (2, SimScenario::GamingStutter, "win-gaming", 100.0_f32),
    ];
    for (idx, scen, name, cpu) in sims {
        let mut frames = SimCollector::with_scenario(7 + idx as u64, scen).preseed_history(5);
        for f in &mut frames {
            f.host.id = HostId::new(name)?;
            f.cpu.total_pct = Percent::new(cpu);
        }
        multi.apply_peer_update(PeerUpdate::Backfill {
            host_idx: idx,
            frames,
            status: PeerStatus::Local,
        });
    }
    multi.handle_key(press(KeyCode::Char('h')));
    let switcher_45 = render_to_string(&multi, 45, 20);
    assert_no_box_corners(&switcher_45);
    for expected in ["38%", "58%", "100%"] {
        assert!(
            switcher_45.contains(expected),
            "Host Switcher at 45x20 clipped CPU reading {expected}:\n{switcher_45}"
        );
    }
    Ok(())
}

fn tcp_peer_state() -> TestResult<AppState> {
    let tcp_ep = Endpoint::parse("tcp://127.0.0.1:47621")?;
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("lab")?,
                PeerStatus::Connected {
                    rtt_ms: Some(3),
                    transport: String::from("tcp"),
                },
            ),
        ],
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_peer_endpoints(vec![Vec::new(), vec![tcp_ep]]);
    let frames = SimCollector::with_scenario(11, SimScenario::MlDataloader).preseed_history(10);
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames,
        status: PeerStatus::Connected {
            rtt_ms: Some(3),
            transport: String::from("tcp"),
        },
    });
    Ok(state)
}

#[test]
fn rejected_remote_tcp_settings_has_no_bogus_errors_or_offline() -> TestResult {
    let mut state = tcp_peer_state()?;
    state.handle_key(press(KeyCode::Char(',')));
    assert_eq!(state.input_mode, InputMode::Settings);
    for (w, h) in [(58_u16, 24_u16), (100, 30)] {
        let modal = render_to_string(&state, w, h);
        assert_no_box_corners(&modal);
        assert!(
            !modal.contains("! Enter a sampling interval")
                && !modal.contains("! Enter a history capacity")
                && !modal.contains('▸'),
            "rejected TCP settings rendered bogus validation error or focus cursor at {w}x{h}:\n{modal}"
        );
        assert!(
            modal.contains("Saved:  unavailable")
                && !modal.contains("requires remote-config grant"),
            "rejected TCP settings mislabeled Saved: at {w}x{h}:\n{modal}"
        );
        assert!(
            modal.contains("Active: unavailable over tcp://") && !modal.contains("offline"),
            "rejected TCP settings mislabeled live peer as offline at {w}x{h}:\n{modal}"
        );
        assert!(
            modal.contains("Unsupported transport") && modal.contains("[Esc] Close"),
            "rejected TCP settings missing unsupported status/close at {w}x{h}:\n{modal}"
        );
    }
    Ok(())
}

#[test]
fn narrow_footers_keep_compare_lens_help_esc_and_pair_actions_discoverable() -> TestResult {
    let mut state = tcp_peer_state()?;
    let mh_58 = render_to_string(&state, 58, 24);
    let ftr_58 = mh_58.lines().last().unwrap_or("");
    assert!(
        ftr_58.contains("[p/c] Compare")
            && ftr_58.contains("[,] Settings")
            && ftr_58.contains("[v]")
            && ftr_58.contains("[h]")
            && ftr_58.contains("[?]")
            && ftr_58.contains("[q] Quit"),
        "multi-host 58x24 footer missing controls: {ftr_58:?}"
    );
    let mh_45 = render_to_string(&state, 45, 20);
    let ftr_45 = mh_45.lines().last().unwrap_or("");
    assert!(
        ftr_45.contains("[v]")
            && ftr_45.contains("[h]")
            && ftr_45.contains("[,]")
            && ftr_45.contains("[?]")
            && ftr_45.contains("[q] Quit"),
        "multi-host 45x20 footer missing [v]/[?]: {ftr_45:?}"
    );
    let mh_80 = render_to_string(&state, 80, 24);
    assert!(
        mh_80.lines().last().unwrap_or("").contains("[r] Report"),
        "multi-host 80x24 footer missing [r] Report:\n{mh_80}"
    );

    // Add/Edit Host footer keeps [Esc] across 54..=73 cols.
    state.host_manager.open();
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::Reloaded(Ok(HostRegistry::default())));
    state.input_mode = InputMode::HostManager;
    state.handle_key(press(KeyCode::Char('a')));
    assert!(matches!(state.host_manager.view, HostManagerView::Edit(_)));
    for w in [54_u16, 58, 60, 73] {
        let screen = render_to_string(&state, w, 24);
        assert_no_box_corners(&screen);
        let footer = screen.lines().last().unwrap_or("");
        assert!(
            footer.contains("[Esc]") && footer.contains("[Enter]Save"),
            "Add/Edit Host footer omitted [Esc] at {w} cols: {footer:?}"
        );
    }
    state.handle_key(press(KeyCode::Esc));
    Ok(())
}

#[test]
fn pair_modal_hides_open_and_join_when_policy_disabled_even_with_grants() -> TestResult {
    let mut state = tcp_peer_state()?;
    state.host_manager.open();
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::Reloaded(Ok(HostRegistry::default())));
    state.input_mode = InputMode::HostManager;

    // Pair & Access Grants modal respects policy-disabled vs enabled at 58x24.
    state.handle_key(press(KeyCode::Char('p')));
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
        availability: PairAvailability::PolicyDisabled {
            reason: String::from("disabled in policy"),
        },
        policy_enabled: false,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: Vec::new(),
        pending_sessions: Vec::new(),
    })));
    let disabled_pair = render_to_string(&state, 58, 24);
    let disabled_ftr = disabled_pair.lines().last().unwrap_or("");
    assert!(
        disabled_ftr.contains("[g] Refresh")
            && disabled_ftr.contains("[Esc] Back")
            && !disabled_ftr.contains("[o]")
            && !disabled_ftr.contains("[i]")
            && !disabled_ftr.contains("[c]SAS"),
        "policy-disabled empty Pair modal advertised disabled actions: {disabled_ftr:?}"
    );

    // Policy-disabled with persisted grants still hides Open/Join while keeping Revoke/Refresh.
    let peer_eid =
        EndpointIdHex::new("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")?;
    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
        availability: PairAvailability::PolicyDisabled {
            reason: String::from("disabled in policy"),
        },
        policy_enabled: false,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: vec![PeerGrant {
            peer_id: peer_eid,
            label: Some(String::from("mbp-gui")),
            scope: AccessScope::MonitoringReadOnly,
            created_at_unix: 1_700_000_000,
            expires_at_unix: None,
            verified_host_id: HostId::new("mbp-m4").ok(),
            revoked: false,
        }],
        pending_sessions: Vec::new(),
    })));
    for (w, h) in [(110_u16, 32_u16), (58, 24), (45, 20)] {
        let disabled_with_grants = render_to_string(&state, w, h);
        let ftr = disabled_with_grants.lines().last().unwrap_or("");
        assert!(
            !ftr.contains("[o]")
                && !ftr.contains("Open")
                && !ftr.contains("[i]")
                && !ftr.contains("Join")
                && !ftr.contains("Accept"),
            "policy-disabled Pair modal with persisted grants advertised Open/Join at {w}x{h}: {ftr:?}"
        );
        assert!(
            ftr.contains("[r]") && ftr.contains("[g]") && ftr.contains("[Esc]"),
            "policy-disabled Pair modal with persisted grants dropped Revoke/Refresh/Esc at {w}x{h}: {ftr:?}"
        );
    }

    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
        availability: PairAvailability::Idle,
        policy_enabled: true,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: Vec::new(),
        pending_sessions: Vec::new(),
    })));
    let enabled_pair = render_to_string(&state, 58, 24);
    let enabled_ftr = enabled_pair.lines().last().unwrap_or("");
    assert!(
        enabled_ftr.contains("[i]Join")
            && enabled_ftr.contains("[x]Rej")
            && enabled_ftr.contains("[g]Ref")
            && enabled_ftr.contains("[Esc]"),
        "policy-enabled 58x24 Pair modal hid narrow actions: {enabled_ftr:?}"
    );
    Ok(())
}

#[test]
fn pair_modal_policy_disabled_with_pending_hides_confirm_sas_and_keeps_esc_at_72_and_80_cols()
-> TestResult {
    let mut state = tcp_peer_state()?;
    state.host_manager.open();
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::Reloaded(Ok(HostRegistry::default())));
    state.input_mode = InputMode::HostManager;
    state.handle_key(press(KeyCode::Char('p')));
    let _ = state.take_host_command();

    let peer_eid =
        EndpointIdHex::new("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")?;
    let sas = SasCode::parse("482913")?;
    let pending = PairingSession {
        invite_id: String::from("inv-99"),
        invite_token: None,
        scope: AccessScope::MonitoringReadOnly,
        peer_id: Some(peer_eid.clone()),
        peer_label: Some(String::from("work-laptop")),
        sas_code: Some(sas),
        expires_at_unix: 2_000_000_000,
        relay_url: None,
        qr_text: None,
        qr_error: None,
    };
    let grant = PeerGrant {
        peer_id: peer_eid,
        label: Some(String::from("mbp-gui")),
        scope: AccessScope::MonitoringReadOnly,
        created_at_unix: 1_700_000_000,
        expires_at_unix: None,
        verified_host_id: HostId::new("mbp-m4").ok(),
        revoked: false,
    };

    for with_grants in [false, true] {
        state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
            availability: PairAvailability::PolicyDisabled {
                reason: String::from("disabled in policy"),
            },
            policy_enabled: false,
            policy_path: String::from("/etc/baro/device-policy.jsonc"),
            policy_error: None,
            helper_available: true,
            endpoint_online: false,
            endpoint_id: None,
            relay_url: None,
            direct_addrs: Vec::new(),
            grants: if with_grants {
                vec![grant.clone()]
            } else {
                Vec::new()
            },
            pending_sessions: vec![pending.clone()],
        })));
        for w in [72_u16, 80, 58, 45] {
            let screen = render_to_string(&state, w, 24);
            let ftr = screen.lines().last().unwrap_or("");
            assert!(
                !ftr.contains("Confirm SAS")
                    && !ftr.contains("[c]")
                    && !ftr.contains("[o]")
                    && !ftr.contains("Open")
                    && !ftr.contains("[i]")
                    && !ftr.contains("Join")
                    && !ftr.contains("Accept"),
                "policy-disabled pending Pair modal advertised Confirm SAS / Open / Join at {w} cols: {ftr:?}"
            );
            assert!(
                ftr.contains("[x]") && ftr.contains("[g]") && ftr.contains("[Esc]"),
                "policy-disabled pending Pair modal dropped Reject/Refresh/Esc at {w} cols: {ftr:?}"
            );
            if w >= 72 {
                assert!(
                    ftr.contains("[Esc] Back") && ftr.contains("[x] Reject"),
                    "policy-disabled pending Pair modal clipped [Esc] Back at {w} cols: {ftr:?}"
                );
                if with_grants {
                    assert!(
                        ftr.contains("[r] Revoke"),
                        "policy-disabled pending+grants Pair modal dropped [r] Revoke at {w} cols: {ftr:?}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
mod pty_e2e {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::TestResult;

    struct DirCleanup(PathBuf);

    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_sandbox(tag: &str) -> TestResult<(PathBuf, DirCleanup)> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "baro-narrow-ux-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        let guard = DirCleanup(dir.clone());
        Ok((dir, guard))
    }

    const PTY_HARNESS: &str = r#"
import codecs, fcntl, json, os, pty, re, select, struct, subprocess, sys, termios, time, unicodedata

mode = sys.argv[1]
baro_bin = sys.argv[2]
cols = int(sys.argv[3])
rows = int(sys.argv[4])
baro_args = sys.argv[5:]

class Screen:
    def __init__(self, w, h):
        self.w = w
        self.h = h
        self.grid = [[" "] * w for _ in range(h)]
        self.row = 0
        self.col = 0
        self.esc = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")

    def _clear_line(self, r, c0, c1):
        for c in range(max(0, c0), min(self.w, c1)):
            self.grid[r][c] = " "

    def _apply_csi(self, body, final):
        raw_params = body.lstrip("?").split(";") if body else []
        params = [int(p) if p.isdigit() else 0 for p in raw_params]
        p0 = params[0] if params else 0
        if final in ("H", "f"):
            r = (params[0] if len(params) >= 1 and params[0] > 0 else 1) - 1
            c = (params[1] if len(params) >= 2 and params[1] > 0 else 1) - 1
            self.row = max(0, min(self.h - 1, r))
            self.col = max(0, min(self.w - 1, c))
        elif final == "A":
            self.row = max(0, self.row - max(1, p0))
        elif final == "B":
            self.row = min(self.h - 1, self.row + max(1, p0))
        elif final == "C":
            self.col = min(self.w - 1, self.col + max(1, p0))
        elif final == "D":
            self.col = max(0, self.col - max(1, p0))
        elif final == "J":
            if p0 == 2:
                for r in range(self.h):
                    self._clear_line(r, 0, self.w)
            elif p0 == 0:
                self._clear_line(self.row, self.col, self.w)
                for r in range(self.row + 1, self.h):
                    self._clear_line(r, 0, self.w)
            elif p0 == 1:
                for r in range(0, self.row):
                    self._clear_line(r, 0, self.w)
                self._clear_line(self.row, 0, self.col + 1)
        elif final == "K":
            if p0 == 2:
                self._clear_line(self.row, 0, self.w)
            elif p0 == 0:
                self._clear_line(self.row, self.col, self.w)
            elif p0 == 1:
                self._clear_line(self.row, 0, self.col + 1)

    def feed(self, data):
        text = self.decoder.decode(data)
        for ch in text:
            if self.esc:
                self.esc += ch
                if self.esc.startswith("\x1b["):
                    if len(self.esc) >= 3 and "@" <= ch <= "~":
                        self._apply_csi(self.esc[2:-1], ch)
                        self.esc = ""
                elif self.esc.startswith("\x1b]"):
                    if ch == "\x07" or self.esc.endswith("\x1b\\"):
                        self.esc = ""
                elif len(self.esc) >= 2:
                    self.esc = ""
                continue
            if ch == "\x1b":
                self.esc = ch
            elif ch == "\r":
                self.col = 0
            elif ch == "\n":
                self.row = min(self.h - 1, self.row + 1)
            elif ch >= " ":
                w = 2 if unicodedata.east_asian_width(ch) in ("W", "F") else (0 if unicodedata.combining(ch) else 1)
                if w == 0:
                    continue
                if self.col < self.w:
                    self.grid[self.row][self.col] = ch
                    if w == 2 and self.col + 1 < self.w:
                        self.grid[self.row][self.col + 1] = ""
                self.col = min(self.w, self.col + w)

    def lines(self):
        return ["".join(r).rstrip() for r in self.grid]

    def text(self):
        return "\n".join(self.lines())

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

def attach_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

proc = None
raw_out = bytearray()
scr = Screen(cols, rows)

def read_once(timeout):
    r, _, _ = select.select([master], [], [], timeout)
    if not r:
        return False
    try:
        chunk = os.read(master, 8192)
    except OSError:
        return False
    if not chunk:
        return False
    raw_out.extend(chunk)
    scr.feed(chunk)
    return True

def wait_for(pred, desc, timeout=10.0):
    deadline = time.monotonic() + timeout
    while True:
        if pred(scr):
            return scr.text()
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise AssertionError(f"timeout waiting for {desc}; screen:\n{scr.text()}")
        read_once(min(rem, 0.05))

def wait_exit(timeout=5.0):
    deadline = time.monotonic() + timeout
    while proc.poll() is None:
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise RuntimeError("baro did not exit cleanly within timeout")
        read_once(min(rem, 0.05))
    drain_deadline = time.monotonic() + 1.0
    while time.monotonic() < drain_deadline and read_once(0.05):
        pass
    return proc.returncode

try:
    proc = subprocess.Popen(
        [baro_bin, *baro_args],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        preexec_fn=attach_ctty,
        close_fds=True,
    )
    os.close(slave)
    slave = -1

    snapshots = {}
    if mode == "narrow-ml":
        wait_for(lambda s: "[q] Quit" in s.text() and "Workload" in s.text(), "initial ml dashboard")
        os.write(master, b"c")
        wait_for(lambda s: "Stalled" in s.text() and "[P] Clear" in s.text(), "peak comparison")
        os.write(master, b"\r")
        snapshots["inspector_comp"] = wait_for(
            lambda s: "Inspector:" in s.text() and "Process tree" in s.text() and "1010" in s.text() and "1011" in s.text(),
            "inline inspector with two PIDs",
        )
        os.write(master, b"\x1b")
        wait_for(lambda s: "Inspector:" not in s.text(), "inspector closed")
        os.write(master, b"P")
        wait_for(lambda s: "[p/c] Compare" in s.text(), "comparison cleared")
        os.write(master, b"/")
        os.write(master, "🚀🔥日本語_long_unicode_filter_🧪⚡_train".encode("utf-8"))
        snapshots["filter_typing"] = wait_for(
            lambda s: "Filter:" in s.lines()[-1] and "_train_" in s.lines()[-1],
            "left-truncated filter with caret",
        )
        os.write(master, b"\x1b")
        snapshots["filter_canceled"] = wait_for(
            lambda s: "train_eval.py" in s.text() and "Filter:" not in s.lines()[-1],
            "Esc canceled filter edit",
        )
        os.write(master, b"/no_such_match_xyz\r")
        snapshots["filter_zero"] = wait_for(
            lambda s: (
                "No workloads match filter" in s.text()
                and "[Esc] to clear" in s.text()
                and 'Filter: "no_such_match_xyz"' in s.lines()[-1]
            ),
            "committed zero-result filter hint and indicator",
        )
        os.write(master, b"\x1b")
        wait_for(lambda s: "train_eval.py" in s.text(), "Esc cleared committed filter")
        os.write(master, b"r")
        snapshots["report_narrow"] = wait_for(
            lambda s: "Redacted incident report" in s.text() and "[x] Export" in s.lines()[-1] and "[Esc] Close" in s.lines()[-1],
            "narrow report preview and footer",
        )
        os.write(master, b"\x1b")
        wait_for(lambda s: "Workload" in s.text(), "report closed")
        os.write(master, b"?")
        snapshots["help"] = wait_for(
            lambda s: "redacted incident report" in s.text(),
            "help documents report shortcut",
        )
        os.write(master, b"\x1b")
        wait_for(lambda s: "Workload" in s.text(), "help closed")
        os.write(master, b"q")
        rc = wait_exit()
    elif mode == "narrow-multi":
        snapshots["multi_45"] = wait_for(
            lambda s: "[v]" in s.lines()[-1] and "[?]" in s.lines()[-1] and "[q] Quit" in s.lines()[-1],
            "45x20 multi-host footer with [v] and [?]",
        )
        os.write(master, b"h")
        snapshots["switcher_45"] = wait_for(
            lambda s: (
                "Host" in s.text()
                and "Transport" in s.text()
                and sum(
                    1
                    for line in s.lines()
                    if "●" in line
                    and any(h in line for h in ("mbp-m4", "linux-ml", "win-gaming"))
                    and line.rstrip().endswith("%")
                )
                >= 3
            ),
            "45x20 host switcher with all 3 complete CPU% readings",
        )
        os.write(master, b"\x1b")
        wait_for(lambda s: "Workload" in s.text(), "switcher closed")
        os.write(master, b"q")
        rc = wait_exit()
    elif mode == "offline-peer":
        snapshots["offline"] = wait_for(
            lambda s: (
                "offline (2/2)" in s.lines()[0]
                and "reconnecting" in s.lines()[0]
                and "unix endpoint" in s.text()
                and "[q] Quit" in s.lines()[-1]
            ),
            "offline peer empty state with sanitized error and bottom-anchored footer",
        )
        os.write(master, b"q")
        rc = wait_exit()
    else:
        raise AssertionError(f"unknown mode {mode}")

    if b"\x1b[?1049l" not in raw_out or b"\x1b[?25h" not in raw_out:
        raise RuntimeError("terminal not restored on exit")
    sys.stdout.write(json.dumps({"rc": rc, "snapshots": snapshots}))
    sys.exit(rc)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5)
    if slave >= 0:
        os.close(slave)
    os.close(master)
"#;

    // REASON(2026-12-27): Drives the real built `baro` binary inside an isolated PTY to verify end-to-end TUI rendering and keyboard flows.
    #[expect(clippy::disallowed_types)]
    fn run_pty(
        mode: &str,
        sandbox: &std::path::Path,
        cols: u16,
        rows: u16,
        args: &[&str],
    ) -> TestResult<serde_json::Value> {
        let mut cmd = std::process::Command::new("python3");
        cmd.arg("-c")
            .arg(PTY_HARNESS)
            .arg(mode)
            .arg(env!("CARGO_BIN_EXE_baro"))
            .arg(cols.to_string())
            .arg(rows.to_string())
            .args(args)
            .env("HOME", sandbox)
            .env("XDG_CONFIG_HOME", sandbox.join("config"))
            .env("XDG_RUNTIME_DIR", sandbox.join("runtime"))
            .env("BARO_HOSTS_PATH", sandbox.join("hosts.json"))
            .env("BARO_LENSES_PATH", sandbox.join("lenses.json"))
            .env("TERM", "xterm-256color");
        let output = cmd.output()?;
        if !output.status.success() {
            return Err(format!(
                "PTY mode {mode} failed ({:?}):\nstderr:\n{}\nstdout:\n{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout),
            )
            .into());
        }
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        Ok(parsed)
    }

    fn snapshot_field<'a>(value: &'a serde_json::Value, key: &str) -> TestResult<&'a str> {
        value
            .get("snapshots")
            .and_then(|s| s.get(key))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("missing snapshot {key}").into())
    }

    #[test]
    fn pty_narrow_inspector_filter_report_and_host_switcher() -> TestResult {
        let (sandbox, _guard) = make_sandbox("ml-multi")?;
        let ml = run_pty(
            "narrow-ml",
            &sandbox,
            58,
            24,
            &["--demo", "--demo-scenario", "ml"],
        )?;
        assert_eq!(ml.get("rc").and_then(serde_json::Value::as_i64), Some(0));
        let insp = snapshot_field(&ml, "inspector_comp")?;
        super::assert_inline_inspector_has_two_pids_and_hairline(
            insp,
            ["1010", "1011"],
            "PTY 58x24",
        )?;
        let filter_zero = snapshot_field(&ml, "filter_zero")?;
        assert!(
            filter_zero.contains("No workloads match filter")
                && filter_zero.contains("[Esc] to clear")
                && !filter_zero.contains("no_such_match_xyz_"),
            "PTY filter_zero captured uncommitted typing state:\n{filter_zero}"
        );

        let multi = run_pty("narrow-multi", &sandbox, 45, 20, &["--demo-multi-host"])?;
        assert_eq!(multi.get("rc").and_then(serde_json::Value::as_i64), Some(0));
        let switcher = snapshot_field(&multi, "switcher_45")?;
        let pct_rows = switcher
            .lines()
            .filter(|line| {
                line.contains('●')
                    && ["mbp-m4", "linux-ml", "win-gaming"]
                        .iter()
                        .any(|host| line.contains(host))
                    && line.trim_end().ends_with('%')
            })
            .count();
        assert!(
            pct_rows >= 3,
            "expected all 3 hosts in 45x20 PTY Host Switcher to end with complete CPU%, got {pct_rows}:\n{switcher}"
        );
        Ok(())
    }

    #[test]
    fn pty_offline_peer_sanitizes_private_uri_and_anchors_footer() -> TestResult {
        use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
        use baro_core::types::HostId;

        let (sandbox, _guard) = make_sandbox("offline")?;
        let mut reg = HostRegistry::default();
        reg.upsert(HostEntry {
            label: HostId::new("offline")?,
            endpoints: vec![Endpoint::parse(
                "unix:///nonexistent/baro-secret-audit-offline.sock",
            )?],
            icon: None,
        });
        fs::write(
            sandbox.join("hosts.json"),
            serde_json::to_string_pretty(&reg)?,
        )?;

        let res = run_pty(
            "offline-peer",
            &sandbox,
            58,
            24,
            &["-S", "offline", "--no-autostart"],
        )?;
        assert_eq!(res.get("rc").and_then(serde_json::Value::as_i64), Some(0));
        let screen = snapshot_field(&res, "offline")?;
        super::assert_no_box_corners(screen);
        assert!(
            !screen.contains("baro-secret-audit-offline") && !screen.contains("nonexistent"),
            "PTY offline empty state leaked raw private URI:\n{screen}"
        );
        assert!(
            screen.contains("unix endpoint"),
            "PTY offline empty state missing sanitized endpoint label:\n{screen}"
        );
        let lines: Vec<&str> = screen.lines().collect();
        assert!(
            lines.first().is_some_and(|h| h.contains("offline (2/2)")),
            "PTY offline header missing (2/2) peer index:\n{screen}"
        );
        assert!(
            lines.get(23).is_some_and(|f| f.contains("[q] Quit")),
            "PTY offline footer not anchored to bottom row 23:\n{screen}"
        );
        Ok(())
    }
}
