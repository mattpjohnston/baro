#![forbid(unsafe_code)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use baro_core::collector::Collector as _;
use baro_core::comparison;
use baro_core::hosts::PeerStatus;
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkTracker};
use baro_core::pairing::{GapReason, StaleGapMarker};
use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    AttentionBucket, Bytes, FrameMetrics, HealthState, HostId, Lens, Millis, NonNegF32, Percent,
    Pid, ProcessSample, PsiMetric, SystemSnapshot, Watts,
};
use baro_tui::app::{AppState, LoopAction};
use baro_tui::theme::{ThemeKind, ThemePalette};
use baro_tui::ui;
use barod::client::PeerUpdate;
use barod::server::{DaemonConfig, DaemonServer};
use common::{assert_no_box_corners, buffer_row_text, render_to_string};

const REQUIRED_WIDTHS: [u16; 6] = [45, 58, 82, 100, 116, 148];
const SPARK_CHARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn height_for_width(width: u16) -> u16 {
    if width >= 100 { 32 } else { 24 }
}

fn base_snapshot(ts_ms: u64) -> TestResult<SystemSnapshot> {
    let mut snap = SimCollector::with_scenario(17, SimScenario::MlDataloader).collect()?;
    snap.timestamp_ms = ts_ms;
    snap.host.id = HostId::new("ws-node-01")?;
    snap.cpu.total_pct = Percent::new(8.0);
    snap.cpu.psi = Some(PsiMetric::new(Percent::new(1.0), Percent::ZERO));
    snap.cpu.irq_psi = None;
    snap.cpu.power_w = Some(Watts::new(24.0));
    snap.memory.used_pct = Percent::new(42.0);
    snap.memory.pressure_pct = Percent::new(5.0);
    snap.memory.psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.storage.busy_pct = Percent::new(4.0);
    snap.storage.await_ms = Millis::new(1.2);
    snap.storage.psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.network.recv_bytes_per_sec = 0;
    snap.network.send_bytes_per_sec = 0;
    snap.network.drops_per_sec = 0;
    snap.network.errs_per_sec = 0;
    snap.network.evidence = None;
    snap.frame = None;
    for gpu in &mut snap.gpus {
        gpu.busy_pct = Percent::new(6.0);
        gpu.throttled = false;
    }
    snap.processes = vec![
        ProcessSample {
            pid: Pid::new(2001).ok_or("pid 2001")?,
            ppid: 1,
            name: Arc::from("训练任务_超长名称_worker"),
            cmdline: Arc::from("python train.py --epochs 10"),
            cwd: Some(Arc::from("/home/matt/repos/baro/workloads/vision")),
            session_tag: Some(Arc::from("baro:Vision")),
            cpu_pct: NonNegF32::new(52.0),
            rss: Bytes(2 * 1_073_741_824),
            vram: Bytes(4 * 1_073_741_824),
            io_bytes_per_sec: 12 * 1_048_576,
        },
        ProcessSample {
            pid: Pid::new(2002).ok_or("pid 2002")?,
            ppid: 1,
            name: Arc::from("indexer-daemon"),
            cmdline: Arc::from("indexer --watch"),
            cwd: Some(Arc::from("/home/matt/repos/latis")),
            session_tag: Some(Arc::from("baro:Latis")),
            cpu_pct: NonNegF32::new(49.5),
            rss: Bytes(1_073_741_824),
            vram: Bytes(1_073_741_824),
            io_bytes_per_sec: 8 * 1_048_576,
        },
        ProcessSample {
            pid: Pid::new(2003).ok_or("pid 2003")?,
            ppid: 1,
            name: Arc::from("idle-helper"),
            cmdline: Arc::from("idle-helper"),
            cwd: Some(Arc::from("/tmp")),
            session_tag: None,
            cpu_pct: NonNegF32::new(0.4),
            rss: Bytes(64 * 1_048_576),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
    ];
    Ok(snap)
}

fn draw_lines(state: &AppState, width: u16, height: u16) -> Vec<String> {
    let rendered = render_to_string(state, width, height);
    assert_no_box_corners(&rendered);
    let lines: Vec<String> = rendered.lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), usize::from(height), "{rendered}");
    for (idx, line) in lines.iter().enumerate() {
        assert!(
            line.width() <= usize::from(width),
            "line {idx} exceeded {width} cells: {line:?}"
        );
    }
    lines
}

fn health_bullet_col(header: &str) -> TestResult<usize> {
    let byte_idx = header
        .find('●')
        .ok_or_else(|| format!("missing health bullet in header: {header:?}"))?;
    let before = header.get(..byte_idx).ok_or("invalid utf8 boundary")?;
    assert!(
        before.ends_with(' '),
        "lens/host text collided with health bullet without separating space: {header:?}"
    );
    Ok(before.width())
}

fn reading_right_col(line: &str, token: &str) -> TestResult<usize> {
    let byte_idx = line
        .find(token)
        .ok_or_else(|| format!("missing token {token:?} in row: {line:?}"))?;
    let prefix = line.get(..byte_idx).ok_or("invalid utf8 boundary")?;
    Ok(prefix.width() + token.width())
}

fn subsystem_rows_start(lines: &[String]) -> usize {
    if let Some(ribbon_hdr) = lines.iter().position(|l| l.contains("Pressure ribbon")) {
        // Skip the entire ribbon block so row lookups hit Current readings, not ribbon tracks.
        return lines
            .iter()
            .enumerate()
            .skip(ribbon_hdr + 1)
            .find(|(_, l)| l.starts_with('─'))
            .map_or(ribbon_hdr + 1, |(idx, _)| idx + 1);
    }
    0
}

fn find_subsystem_row<'a>(lines: &'a [String], prefix: &str) -> Option<&'a String> {
    lines
        .iter()
        .skip(subsystem_rows_start(lines))
        .find(|line| line.starts_with(prefix))
}

fn row_positions(lines: &[String], prefixes: &[&str]) -> TestResult<Vec<usize>> {
    let start = subsystem_rows_start(lines);
    prefixes
        .iter()
        .map(|prefix| {
            lines
                .iter()
                .enumerate()
                .skip(start)
                .find(|(_, line)| line.starts_with(prefix))
                .map(|(idx, _)| idx)
                .ok_or_else(|| format!("missing expected subsystem row {prefix:?}").into())
        })
        .collect()
}

fn has_inline_spark(line: &str) -> bool {
    let after_bar = line.split_once(']').map_or(line, |(_, rest)| rest);
    after_bar.chars().any(|ch| SPARK_CHARS.contains(&ch))
}

fn build_non_default_lens_book() -> TestResult<LensBook> {
    let mut config = LensConfig::default();
    let mut quiet_custom = Profile::preset(Lens::General);
    quiet_custom.name = String::from("Quiet Memory");
    quiet_custom.ribbon = false;
    quiet_custom.column = ExtraWorkloadColumn::Vram;
    quiet_custom.sort = SortBy::Memory;
    quiet_custom.memory_warning = 45;
    config.profiles.push(quiet_custom);

    let mut long_custom = Profile::preset(Lens::General);
    long_custom.name = String::from("Production Latency Monitor");
    long_custom.ribbon = true;
    long_custom.metrics = vec![
        Metric::Cpu,
        Metric::Memory,
        Metric::Storage,
        Metric::Network,
    ];
    config.profiles.push(long_custom);

    Ok(LensBook::try_from(config)?)
}

fn lens_transition_frames() -> TestResult<[SystemSnapshot; 4]> {
    let f0 = base_snapshot(100_000)?;
    let mut f1 = base_snapshot(101_000)?;
    f1.cpu.total_pct = Percent::new(100.0);
    f1.memory.used_pct = Percent::new(98.0);
    f1.network.recv_bytes_per_sec = 800 * 1_048_576;
    f1.network.send_bytes_per_sec = 223 * 1_048_576;
    f1.network.drops_per_sec = 5;
    f1.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(8.5),
        gpu_busy_ms: Millis::new(7.0),
        one_pct_low_fps: NonNegF32::new(112.0),
        target_name: String::from("cyberpunk.exe"),
    });

    let mut f2 = f1.clone();
    f2.timestamp_ms = 102_000;
    f2.memory.pressure_pct = Percent::new(72.0);
    f2.cpu.psi = Some(PsiMetric::new(Percent::new(45.0), Percent::new(12.0)));
    f2.storage.busy_pct = Percent::new(96.0);
    f2.storage.await_ms = Millis::new(62.0);
    f2.network.recv_bytes_per_sec = 10 * 1_073_741_824;
    f2.network.send_bytes_per_sec = 2_684_354_560;
    f2.network.drops_per_sec = 0;
    f2.network.errs_per_sec = 4;
    f2.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(104.2),
        gpu_busy_ms: Millis::new(22.0),
        one_pct_low_fps: NonNegF32::new(18.0),
        target_name: String::from("cyberpunk.exe"),
    });

    let mut f3 = base_snapshot(103_000)?;
    f3.cpu.total_pct = Percent::new(2.0);
    f3.memory.used_pct = Percent::new(9.0);
    f3.storage.busy_pct = Percent::new(1.0);
    f3.network.recv_bytes_per_sec = 512;
    f3.network.send_bytes_per_sec = 0;
    Ok([f0, f1, f2, f3])
}

fn verify_lens_at_width(
    book: &LensBook,
    lens_name: &str,
    has_ribbon: bool,
    wide_prefixes: &[&str],
    frames: &[SystemSnapshot; 4],
    width: u16,
) -> TestResult {
    let lens_idx = book
        .visible()
        .position(|name| name == lens_name)
        .ok_or_else(|| format!("missing expected lens {lens_name}"))?;
    let height = height_for_width(width);
    let mut state = AppState::with_history(
        vec![frames.first().ok_or("f0")?.clone()],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book.clone());
    state.set_lens(lens_idx);

    let narrow = width < 70;
    let prefixes: Vec<&str> = wide_prefixes
        .iter()
        .map(|&p| match (narrow, p) {
            (true, " Frametime") => " Frame",
            (true, " Storage") => " I/O",
            _ => p,
        })
        .collect();

    let lines0 = draw_lines(&state, width, height);
    let hdr_bullet_0 = health_bullet_col(lines0.first().ok_or("header")?)?;
    let sub_rows_0 = row_positions(&lines0, &prefixes)?;
    let wl_hdr_0 = lines0
        .iter()
        .position(|line| line.contains("Workload"))
        .ok_or("workload header")?;
    let footer_0 = lines0.last().ok_or("footer")?.clone();
    assert!(footer_0.contains("[q] Quit"), "{lens_name} {width}");

    let first_row_y = *sub_rows_0.first().ok_or("first subsys row")?;
    if width >= 100 {
        let cpu_row = lines0.get(first_row_y).ok_or("cpu line")?;
        assert_eq!(
            lines0.iter().any(|l| l.contains("Pressure ribbon")),
            has_ribbon
        );
        assert_eq!(has_inline_spark(cpu_row), !has_ribbon, "{cpu_row:?}");
    }

    let first_edge_0 = reading_right_col(
        lines0.get(first_row_y).ok_or("first subsys line")?,
        if lens_name == "Gaming" { "--" } else { "8%" },
    )?;
    let net_idx = prefixes
        .iter()
        .position(|&p| p == " Network")
        .ok_or("network row")?;
    let net_row_y = *sub_rows_0.get(net_idx).ok_or("net row y")?;
    let net_edge_0 = reading_right_col(lines0.get(net_row_y).ok_or("net line")?, "0B/s")?;

    for (step, frame) in frames.iter().skip(1).enumerate() {
        state.push_snapshot(frame.clone());
        if step == 1 {
            state.apply_peer_update(PeerUpdate::StaleGap {
                host_idx: 0,
                gap: StaleGapMarker {
                    from_ts_ms: 101_000,
                    to_ts_ms: 102_000,
                    reason: GapReason::Disconnect,
                },
            });
        }
        let lines = draw_lines(&state, width, height);
        assert_eq!(
            health_bullet_col(lines.first().ok_or("hdr")?)?,
            hdr_bullet_0
        );
        assert_eq!(row_positions(&lines, &prefixes)?, sub_rows_0);
        assert_eq!(
            lines.iter().position(|line| line.contains("Workload")),
            Some(wl_hdr_0)
        );
        assert_eq!(lines.last().ok_or("footer")?, &footer_0);

        let first_token = match (lens_name, step) {
            ("Gaming", 0) => "8.5ms",
            ("Gaming", 1) => "104.2ms",
            ("Gaming", _) => "--",
            (_, 0 | 1) => "100%",
            (_, _) => "2%",
        };
        let first_line = lines.get(first_row_y).ok_or("first line")?;
        assert_eq!(reading_right_col(first_line, first_token)?, first_edge_0);
        let net_token = match step {
            0 => "1023M/s",
            1 => "12.5G/s",
            _ => "512B/s",
        };
        let net_line = lines.get(net_row_y).ok_or("net line")?;
        assert_eq!(reading_right_col(net_line, net_token)?, net_edge_0);
    }
    Ok(())
}

#[test]
fn non_default_lenses_hold_header_reading_and_workload_anchors_across_all_six_widths() -> TestResult
{
    let book = build_non_default_lens_book()?;
    let frames = lens_transition_frames()?;
    let target_lenses: [(&str, bool, &[&str]); 7] = [
        (
            "Auto",
            true,
            &[" CPU", " Memory", " GPU", " Storage", " Network"],
        ),
        (
            "Development",
            true,
            &[" CPU", " Memory", " GPU", " Storage", " Network"],
        ),
        (
            "Compute",
            true,
            &[" CPU", " Memory", " GPU", " Storage", " Network"],
        ),
        (
            "Gaming",
            true,
            &[
                " Frametime",
                " CPU",
                " Memory",
                " GPU",
                " Storage",
                " Network",
            ],
        ),
        ("Server", true, &[" CPU", " Memory", " Storage", " Network"]),
        (
            "Quiet Memory",
            false,
            &[" CPU", " Memory", " GPU", " Storage", " Network"],
        ),
        (
            "Production Latency Monitor",
            true,
            &[" CPU", " Memory", " Storage", " Network"],
        ),
    ];
    for (lens_name, has_ribbon, wide_prefixes) in target_lenses {
        for width in REQUIRED_WIDTHS {
            verify_lens_at_width(&book, lens_name, has_ribbon, wide_prefixes, &frames, width)?;
        }
    }
    Ok(())
}

#[test]
fn disappearing_and_reordering_workloads_preserve_selection_and_inspector() -> TestResult {
    let f0 = base_snapshot(200_000)?;
    let mut state = AppState::with_history(vec![f0], ThemePalette::from_kind(ThemeKind::Dark));

    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.selected_workload().ok_or("second")?.group.id,
        "session:baro:Latis"
    );

    // Workload disappears while inspector is CLOSED -> must not silently retarget to row 0.
    let mut f1 = base_snapshot(201_000)?;
    f1.processes.retain(|p| p.pid.get() != 2002);
    state.push_snapshot(f1);
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some("session:baro:Latis")
    );
    assert_eq!(state.selected_display_index(), None);
    assert!(state.selected_workload().is_none());

    let absent_closed = render_to_string(&state, 116, 32);
    assert_no_box_corners(&absent_closed);
    assert!(!absent_closed.contains('▶'), "{absent_closed}");
    assert!(
        absent_closed.contains("(selection absent)"),
        "{absent_closed}"
    );

    // Pressing Enter explains the missing workload without truncation rather than opening row 0.
    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert!(state.inspector_open);
    let absent_open = render_to_string(&state, 116, 32);
    assert!(
        absent_open.contains("Inspector: Workload unavailable")
            && absent_open.contains("Workload absent in this sample.")
            && absent_open.contains("j/k to select, Enter to close."),
        "{absent_open}"
    );
    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert!(!state.inspector_open);

    // Workload reappears and overtakes Vision after sustained CPU rise.
    state.inspector_open = true;
    let mut f2 = base_snapshot(202_000)?;
    f2.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);
    f2.processes.get_mut(1).ok_or("p1")?.cpu_pct = NonNegF32::new(140.0);
    state.push_snapshot(f2.clone());
    assert_eq!(
        state.selected_workload().ok_or("restored")?.group.id,
        "session:baro:Latis"
    );
    let restored = render_to_string(&state, 116, 32);
    assert!(
        restored.contains("Inspector: indexer-daemon · Latis"),
        "{restored}"
    );

    let mut f3 = f2;
    f3.timestamp_ms = 203_000;
    state.push_snapshot(f3);
    assert_eq!(
        state
            .display_workloads()
            .first()
            .ok_or("promoted")?
            .group
            .id,
        "session:baro:Latis"
    );
    assert_eq!(
        state.selected_workload().ok_or("still Latis")?.group.id,
        "session:baro:Latis"
    );
    Ok(())
}

#[test]
fn narrow_absence_draft_preview_and_empty_list_navigation_stay_honest() -> TestResult {
    let book = build_non_default_lens_book()?;
    let quiet_idx = book
        .visible()
        .position(|n| n == "Quiet Memory")
        .ok_or("quiet lens")?;
    let mut state = AppState::with_history(
        vec![base_snapshot(210_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    let mut expected_procs_cols = Vec::new();
    for width in [45_u16, 58, 70, 72, 82, 100] {
        let col = reading_right_col(
            draw_lines(&state, width, height_for_width(width))
                .iter()
                .find(|l| l.contains("Workload"))
                .ok_or("wl hdr")?,
            "Procs",
        )?;
        expected_procs_cols.push((width, col));
    }

    // Open a genuine unsaved Lens Manager draft preview (`Ctrl+P` on editable `Quiet Memory`),
    // which passes `sel_idx = None` while the selected workload IS present in the previewed rows.
    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    for _ in 0..quiet_idx {
        assert_eq!(
            state.handle_key(press(KeyCode::Char('j'))),
            LoopAction::Redraw
        );
    }
    assert_eq!(
        state.handle_key(press(KeyCode::Char('e'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        LoopAction::Redraw
    );
    let draft_preview = render_to_string(&state, 148, 32);
    assert!(
        draft_preview.contains("Preview 'Quiet Memory' (unsaved)"),
        "expected unsaved draft preview screen:\n{draft_preview}"
    );
    assert!(
        draft_preview.contains("indexer-daemon"),
        "expected selected workload in draft preview:\n{draft_preview}"
    );
    assert!(
        !draft_preview.contains("(selection absent)") && !draft_preview.contains("(absent)"),
        "unsaved draft preview falsely flagged selection absent:\n{draft_preview}"
    );
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);

    // 45, 58, 82, and 100 col headers show complete `Workload (absent)` without shifting `Procs`.
    let mut vanished = base_snapshot(211_000)?;
    vanished.processes.retain(|p| p.pid.get() != 2002);
    state.push_snapshot(vanished);
    for (width, expected_procs_col) in expected_procs_cols {
        let lines = draw_lines(&state, width, height_for_width(width));
        let wl_hdr = lines
            .iter()
            .find(|l| l.contains("Workload"))
            .ok_or("wl hdr")?;
        assert!(
            wl_hdr.contains("Workload (absent)"),
            "expected complete absence indicator at {width}: {wl_hdr:?}"
        );
        assert_eq!(reading_right_col(wl_hdr, "Procs")?, expected_procs_col);
    }

    // Navigating an empty list must NOT clear selection or let the open inspector adopt an
    // unrelated workload when processes recover.
    state.inspector_open = true;
    let mut empty_snap = base_snapshot(212_000)?;
    empty_snap.processes.clear();
    state.push_snapshot(empty_snap);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('k'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some("session:baro:Latis")
    );
    let mut unrelated = base_snapshot(213_000)?;
    unrelated.processes.retain(|p| p.pid.get() == 2003);
    state.push_snapshot(unrelated);
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some("session:baro:Latis")
    );
    assert!(state.selected_workload().is_none());
    Ok(())
}

#[test]
fn hidden_or_regrouped_selection_distinguishes_lens_hiding_from_sample_absence() -> TestResult {
    let mut cfg = LensConfig::default();
    let mut proc_lens = Profile::preset(Lens::General);
    proc_lens.name = String::from("Per Process");
    proc_lens.grouping = Grouping::Process;
    cfg.profiles.push(proc_lens);

    let mut filtered_lens = Profile::preset(Lens::General);
    filtered_lens.name = String::from("Vision Only");
    filtered_lens.filter = String::from("Vision");
    cfg.profiles.push(filtered_lens);

    let book = LensBook::try_from(cfg)?;
    let proc_idx = book
        .visible()
        .position(|n| n == "Per Process")
        .ok_or("proc lens")?;
    let filtered_idx = book
        .visible()
        .position(|n| n == "Vision Only")
        .ok_or("filtered lens")?;

    let mut state = AppState::with_history(
        vec![base_snapshot(215_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some("session:baro:Latis")
    );

    // Regrouping to Process changes IDs while PID 2002 is still present: report hidden, NOT absent.
    state.set_lens(proc_idx);
    state.inspector_open = true;
    for width in [70_u16, 72, 82, 100] {
        let lines = draw_lines(&state, width, 24);
        let wl_hdr = lines
            .iter()
            .find(|l| l.contains("Workload"))
            .ok_or("wl hdr")?;
        assert!(
            wl_hdr.contains("Workload (hidden)"),
            "expected untruncated hidden badge at {width}: {wl_hdr:?}"
        );
    }
    let regrouped_wide = render_to_string(&state, 116, 32);
    assert!(
        regrouped_wide.contains("Inspector: Workload hidden")
            && regrouped_wide.contains("regrouped by the current lens.")
            && !regrouped_wide.contains("absent in"),
        "{regrouped_wide}"
    );

    // Lens filter hiding the selected workload also reports hidden, NOT absent from sample.
    state.set_lens(filtered_idx);
    let filtered_wide = render_to_string(&state, 116, 32);
    assert!(
        filtered_wide.contains("Inspector: Workload hidden")
            && !filtered_wide.contains("absent in"),
        "{filtered_wide}"
    );

    // Returning to Default and actually removing PID 2002 reports genuine sample absence.
    state.set_lens(0);
    let mut vanished = base_snapshot(216_000)?;
    vanished.processes.retain(|p| p.pid.get() != 2002);
    state.push_snapshot(vanished);
    let absent_wide = render_to_string(&state, 116, 32);
    assert!(
        absent_wide.contains("Inspector: Workload unavailable")
            && absent_wide.contains("Workload absent in this sample.")
            && absent_wide.contains("j/k to select, Enter to close."),
        "{absent_wide}"
    );
    Ok(())
}

#[test]
fn active_text_filter_does_not_mask_disappeared_workload_as_filter_mismatch() -> TestResult {
    let mut state = AppState::with_history(
        vec![base_snapshot(218_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some("session:baro:Latis")
    );

    // Activate a text filter matching the selected workload via real keystrokes.
    assert_eq!(
        state.handle_key(press(KeyCode::Char('/'))),
        LoopAction::Redraw
    );
    for ch in ['L', 'a', 't', 'i', 's'] {
        assert_eq!(
            state.handle_key(press(KeyCode::Char(ch))),
            LoopAction::Redraw
        );
    }
    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert!(state.selected_workload().is_some());

    // When PID 2002 genuinely disappears while the text filter is active, visible rows are empty:
    // report absence with `Enter to close.` (no misleading `j/k to select`).
    let mut vanished = base_snapshot(219_000)?;
    vanished.processes.retain(|p| p.pid.get() != 2002);
    state.push_snapshot(vanished);
    let absent_open = render_to_string(&state, 116, 32);
    assert!(
        absent_open.contains("Workload (absent)")
            && absent_open.contains("Inspector: Workload unavailable")
            && absent_open.contains("Workload absent in this sample.")
            && absent_open.contains("Enter to close.")
            && !absent_open.contains("j/k to select")
            && !absent_open.contains("Inspector: No matching workload"),
        "{absent_open}"
    );
    state.inspector_open = false;
    let absent_closed = render_to_string(&state, 116, 32);
    assert!(
        absent_closed.contains("(selection absent)"),
        "{absent_closed}"
    );
    state.inspector_open = true;
    let lines_70 = draw_lines(&state, 70, 24);
    let hdr_70 = lines_70
        .iter()
        .find(|l| l.contains("Workload"))
        .ok_or("70-col hdr")?;
    assert!(hdr_70.contains("Workload (absent)"), "{hdr_70:?}");

    // While `InputMode::Filtering` is active, Enter confirms the filter and j/k types characters,
    // so neither `j/k to select` nor `Enter to close` may appear in the empty inspector.
    assert_eq!(
        state.handle_key(press(KeyCode::Char('/'))),
        LoopAction::Redraw
    );
    let filtering_absent = render_to_string(&state, 116, 32);
    assert!(
        filtering_absent.contains("Inspector: Workload unavailable")
            && filtering_absent.contains("Workload absent in this sample.")
            && !filtering_absent.contains("j/k to select")
            && !filtering_absent.contains("Enter to close"),
        "misleading inspector action hint rendered during InputMode::Filtering:\n{filtering_absent}"
    );
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);

    // When PID 2002 returns and a non-matching text filter hides it, report filter mismatch.
    state.push_snapshot(base_snapshot(220_000)?);
    state.filter_text = String::from("no-such-workload");
    let filtered_wide = render_to_string(&state, 116, 32);
    assert!(
        filtered_wide.contains("Inspector: No matching workload")
            && !filtered_wide.contains("(selection absent)")
            && !filtered_wide.contains("absent in"),
        "{filtered_wide}"
    );
    Ok(())
}

#[test]
fn compacted_history_reports_partial_sample_instead_of_confirmed_absence() -> TestResult {
    let mut compacted = base_snapshot(218_000)?;
    compacted.processes.retain(|p| p.pid.get() != 2002);
    compacted.compacted_omitted_procs = 12;
    let recent = base_snapshot(219_000)?;

    let mut state = AppState::with_history(
        vec![compacted, recent],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some("session:baro:Latis")
    );
    assert!(state.selected_workload().is_some());

    // Scrub onto the compacted aged frame omitting PID 2002: report partial history, not absence.
    state.set_scrub_index(Some(0));
    let wide_open = render_to_string(&state, 116, 32);
    assert!(
        wide_open.contains("Workload (partial)")
            && wide_open.contains("Inspector: Partial sample")
            && wide_open.contains("Not kept in compacted sample.")
            && wide_open.contains("j/k to select, Enter to close.")
            && !wide_open.contains("(selection absent)")
            && !wide_open.contains("absent in"),
        "{wide_open}"
    );
    // Compact 82x18 gives the inline inspector 3 rows; all 3 lines must fit without clipping.
    let compact_82x18 = render_to_string(&state, 82, 18);
    assert!(
        compact_82x18.contains("Inspector: Partial sample")
            && compact_82x18.contains("Not kept in compacted sample.")
            && compact_82x18.contains("j/k to select, Enter to close.")
            && !compact_82x18.contains("absent in"),
        "82x18 compact inspector clipped partial-history explanation:\n{compact_82x18}"
    );
    // While filtering with non-empty visible rows, omit the `j/k` and `Enter to close` hint.
    assert_eq!(
        state.handle_key(press(KeyCode::Char('/'))),
        LoopAction::Redraw
    );
    let filtering_partial = render_to_string(&state, 116, 32);
    assert!(
        filtering_partial.contains("Inspector: Partial sample")
            && filtering_partial.contains("Not kept in compacted sample.")
            && !filtering_partial.contains("j/k to select")
            && !filtering_partial.contains("Enter to close"),
        "misleading partial inspector hint rendered while filtering:\n{filtering_partial}"
    );
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    state.inspector_open = false;
    let wide_closed = render_to_string(&state, 116, 32);
    assert!(
        wide_closed.contains("(partial history)") && !wide_closed.contains("(selection absent)"),
        "{wide_closed}"
    );
    state.inspector_open = true;
    for width in [45_u16, 58, 70, 82, 100] {
        let lines = draw_lines(&state, width, 24);
        let wl_hdr = lines
            .iter()
            .find(|l| l.contains("Workload"))
            .ok_or("wl hdr")?;
        assert!(
            wl_hdr.contains("Workload (partial)"),
            "expected untruncated partial badge at {width}: {wl_hdr:?}"
        );
    }

    // When a partial sample has an empty visible list, omit the `j/k` selection hint.
    let mut empty_partial = base_snapshot(221_000)?;
    empty_partial.processes.clear();
    state.set_scrub_index(None);
    state.push_snapshot(empty_partial);
    let empty_partial_screen = render_to_string(&state, 116, 32);
    assert!(
        empty_partial_screen.contains("Inspector: Partial sample")
            && empty_partial_screen.contains("Not kept in partial sample.")
            && empty_partial_screen.contains("Enter to close.")
            && !empty_partial_screen.contains("j/k to select"),
        "{empty_partial_screen}"
    );
    Ok(())
}

fn open_lens_preview_at(state: &mut AppState, target_idx: usize) {
    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    for _ in 0..target_idx {
        assert_eq!(
            state.handle_key(press(KeyCode::Char('j'))),
            LoopAction::Redraw
        );
    }
    assert!(state.is_previewing_lens());
}

#[test]
fn tui_live_preview_matches_accepted_attention_buckets_without_jumping() -> TestResult {
    let mut cfg = LensConfig::default();
    let mut mem_sort = Profile::preset(Lens::General);
    mem_sort.name = String::from("Memory Sort");
    mem_sort.sort = SortBy::Memory;
    cfg.profiles.push(mem_sort);
    let book = LensBook::try_from(cfg)?;
    let mem_idx = book
        .visible()
        .position(|n| n == "Memory Sort")
        .ok_or("mem sort")?;

    let mut idle = base_snapshot(225_000)?;
    idle.memory.pressure_pct = Percent::new(20.0);
    idle.processes.truncate(1);
    let p0 = idle.processes.first_mut().ok_or("p0")?;
    p0.cpu_pct = NonNegF32::new(1.0);
    p0.rss = Bytes(32 * 1_048_576);
    p0.vram = Bytes(0);
    p0.io_bytes_per_sec = 0;

    let mut spike = idle.clone();
    spike.timestamp_ms = 226_000;
    spike.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);

    // Accept path: live preview matches accepted bucket (Idle) with zero transition jump.
    let mut accept_state =
        AppState::with_history(vec![idle.clone()], ThemePalette::from_kind(ThemeKind::Dark))
            .with_lenses(book.clone());
    accept_state.push_snapshot(spike.clone());
    assert_eq!(
        accept_state
            .display_workloads()
            .first()
            .ok_or("base")?
            .bucket,
        AttentionBucket::Idle
    );
    open_lens_preview_at(&mut accept_state, mem_idx);
    let preview_bucket = accept_state
        .display_workloads()
        .first()
        .ok_or("preview")?
        .bucket;
    assert_eq!(preview_bucket, AttentionBucket::Idle);
    assert_eq!(
        accept_state.handle_key(press(KeyCode::Enter)),
        LoopAction::Redraw
    );
    assert!(!accept_state.is_previewing_lens());
    assert_eq!(
        accept_state
            .display_workloads()
            .first()
            .ok_or("accepted")?
            .bucket,
        preview_bucket
    );

    // Cancel path: previewing leaves live stabilizer untouched; tick 2 still promotes to Active.
    let mut cancel_state =
        AppState::with_history(vec![idle], ThemePalette::from_kind(ThemeKind::Dark))
            .with_lenses(book);
    cancel_state.push_snapshot(spike.clone());
    open_lens_preview_at(&mut cancel_state, mem_idx);
    assert_eq!(
        cancel_state
            .display_workloads()
            .first()
            .ok_or("cancel preview")?
            .bucket,
        AttentionBucket::Idle
    );
    assert_eq!(
        cancel_state.handle_key(press(KeyCode::Esc)),
        LoopAction::Redraw
    );
    let mut sustained = spike;
    sustained.timestamp_ms = 227_000;
    cancel_state.push_snapshot(sustained);
    assert_eq!(
        cancel_state
            .display_workloads()
            .first()
            .ok_or("promoted")?
            .bucket,
        AttentionBucket::Active
    );
    Ok(())
}

#[test]
fn header_meta_fields_drop_power_atomically_without_partial_truncation() -> TestResult {
    let mut snap = base_snapshot(230_000)?;
    snap.host.uptime_secs = 14 * 86_400 + 3 * 3_600;
    snap.cpu.power_w = Some(Watts::new(72.0));
    snap.gpus.first_mut().ok_or("gpu0")?.power_w = Some(Watts::new(212.0));

    let single =
        AppState::with_history(vec![snap.clone()], ThemePalette::from_kind(ThemeKind::Dark));
    for width in [86_u16, 88] {
        let hdr = draw_lines(&single, width, 24)
            .into_iter()
            .next()
            .ok_or("hdr")?;
        assert!(
            hdr.contains("up 14d 03h") && !hdr.contains("CPU+GPU") && !hdr.contains('…'),
            "power truncated partially at single-host width {width}: {hdr:?}"
        );
    }
    for width in [90_u16, 100, 116] {
        let hdr = draw_lines(&single, width, 24)
            .into_iter()
            .next()
            .ok_or("hdr")?;
        assert!(
            hdr.contains("up 14d 03h") && hdr.contains("CPU+GPU 284W") && !hdr.contains('…'),
            "expected complete uptime and power at width {width}: {hdr:?}"
        );
    }

    // Multi-host header keeps uptime intact and drops power cleanly without shifting health bullet.
    let mut multi = AppState::with_peers(
        vec![
            (HostId::new("ws-node-01")?, PeerStatus::Local),
            (
                HostId::new("peer-node-02")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(3),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    multi.push_peer_snapshot(0, snap.clone());
    let hdr_with_power = draw_lines(&multi, 88, 24)
        .into_iter()
        .next()
        .ok_or("multi hdr")?;
    assert!(
        hdr_with_power.contains("up 14d 03h")
            && !hdr_with_power.contains("CPU+GPU")
            && !hdr_with_power.contains('…'),
        "multi-host power partially truncated at 88 cols: {hdr_with_power:?}"
    );
    let mut no_power = snap;
    no_power.timestamp_ms = 231_000;
    no_power.cpu.power_w = None;
    no_power.gpus.first_mut().ok_or("gpu0")?.power_w = None;
    multi.push_peer_snapshot(0, no_power);
    let hdr_without_power = draw_lines(&multi, 88, 24)
        .into_iter()
        .next()
        .ok_or("multi hdr 2")?;
    assert_eq!(
        health_bullet_col(&hdr_with_power)?,
        health_bullet_col(&hdr_without_power)?
    );
    Ok(())
}

#[test]
fn tui_live_auto_preview_matches_accepted_view_without_jumping() -> TestResult {
    let mut state = AppState::with_history(
        vec![base_snapshot(220_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    let mut transient_game = base_snapshot(221_000)?;
    transient_game.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(16.6),
        gpu_busy_ms: Millis::new(12.0),
        one_pct_low_fps: NonNegF32::new(60.0),
        target_name: String::from("cyberpunk.exe"),
    });
    state.push_snapshot(transient_game.clone());

    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert!(state.is_previewing_lens());
    let preview_label = state.evaluated().ok_or("preview eval")?.label;
    let preview_reason = state.auto_reason().ok_or("preview auto reason")?;
    assert_eq!(preview_label, "Auto (Default)");
    assert!(preview_reason.contains("Default"), "{preview_reason}");

    assert_eq!(state.handle_key(press(KeyCode::Enter)), LoopAction::Redraw);
    assert!(!state.is_previewing_lens());
    assert_eq!(
        state.evaluated().ok_or("accepted eval")?.label,
        preview_label
    );

    for offset in [1_000_u64, 2_000] {
        let mut confirmed = transient_game.clone();
        confirmed.timestamp_ms += offset;
        state.push_snapshot(confirmed);
    }
    assert_eq!(
        state.evaluated().ok_or("confirmed eval")?.label,
        "Auto (Gaming)"
    );
    Ok(())
}

#[test]
fn canceled_lens_preview_preserves_same_timestamp_order_and_advances_committed_hysteresis()
-> TestResult {
    let mut cfg = LensConfig::default();
    let mut strict = Profile::preset(Lens::General);
    strict.name = String::from("Strict Mem");
    strict.memory_warning = 15;
    strict.sort = SortBy::Memory;
    cfg.profiles.push(strict);

    let book = LensBook::try_from(cfg)?;
    let strict_idx = book
        .visible()
        .position(|n| n == "Strict Mem")
        .ok_or("strict")?;

    let mut state = AppState::with_history(
        vec![base_snapshot(300_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book);
    let mut spike = base_snapshot(301_000)?;
    spike.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);
    spike.processes.get_mut(1).ok_or("p1")?.cpu_pct = NonNegF32::new(160.0);
    state.push_snapshot(spike.clone());
    let held_order: Vec<String> = state
        .display_workloads()
        .iter()
        .map(|w| w.group.id.clone())
        .collect();
    assert_eq!(
        held_order.first().map(String::as_str),
        Some("session:baro:Vision")
    );

    // Same-timestamp live ordering after a single-tick spike survives preview + undo/cancel.
    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    for _ in 0..strict_idx {
        assert_eq!(
            state.handle_key(press(KeyCode::Char('j'))),
            LoopAction::Redraw
        );
    }
    assert!(state.is_previewing_lens());
    assert_eq!(
        state.handle_key(press(KeyCode::Char('u'))),
        LoopAction::Redraw
    );
    let after_undo: Vec<String> = state
        .display_workloads()
        .iter()
        .map(|w| w.group.id.clone())
        .collect();
    assert_eq!(after_undo, held_order);
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    let after_cancel: Vec<String> = state
        .display_workloads()
        .iter()
        .map(|w| w.group.id.clone())
        .collect();
    assert_eq!(after_cancel, held_order);

    // Live ticks arriving while previewing still advance committed hysteresis.
    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    let mut sustained = spike;
    sustained.timestamp_ms = 302_000;
    state.push_snapshot(sustained);
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(
        state
            .display_workloads()
            .first()
            .ok_or("promoted")?
            .group
            .id,
        "session:baro:Latis"
    );
    Ok(())
}

#[test]
fn canceled_preview_from_empty_lens_restores_none_selection() -> TestResult {
    let mut cfg = LensConfig::default();
    let mut filtered_empty = Profile::preset(Lens::General);
    filtered_empty.name = String::from("Empty Match");
    filtered_empty.filter = String::from("no-matching-workload-xyz");
    cfg.profiles.push(filtered_empty);
    let book = LensBook::try_from(cfg)?;
    let empty_idx = book
        .visible()
        .position(|n| n == "Empty Match")
        .ok_or("empty")?;

    let mut state = AppState::with_history(
        vec![base_snapshot(302_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book);
    state.set_lens(empty_idx);
    state.selected_workload_id = None;
    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('k'))),
        LoopAction::Redraw
    );
    assert!(state.selected_workload_id.is_some());
    assert_eq!(state.handle_key(press(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.selected_workload_id, None);

    // Pressing the original empty lens's numeric shortcut while previewing a populated lens must
    // also restore `None` instead of leaking the preview-only selection.
    let digit = char::from_digit(u32::try_from(empty_idx + 1)?, 10).ok_or("lens digit")?;
    assert_eq!(
        state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    assert_eq!(
        state.handle_key(press(KeyCode::Char('k'))),
        LoopAction::Redraw
    );
    assert!(state.selected_workload_id.is_some());
    assert_eq!(
        state.handle_key(press(KeyCode::Char(digit))),
        LoopAction::Redraw
    );
    assert_eq!(state.selected_workload_id, None);

    let mut matching_after = base_snapshot(303_000)?;
    matching_after.processes.first_mut().ok_or("p0")?.name =
        Arc::from("no-matching-workload-xyz-job");
    state.push_snapshot(matching_after);
    assert!(state.selected_workload().is_some());
    Ok(())
}

#[test]
fn canceled_custom_threshold_lens_preview_preserves_live_hysteresis() -> TestResult {
    let mut cfg = LensConfig::default();
    let mut strict = Profile::preset(Lens::General);
    strict.name = String::from("Strict Mem");
    strict.memory_warning = 15;
    cfg.profiles.push(strict);
    let book = LensBook::try_from(cfg)?;
    let strict_idx = book
        .visible()
        .position(|n| n == "Strict Mem")
        .ok_or("strict")?;

    let mut idle_base = base_snapshot(310_000)?;
    idle_base.memory.pressure_pct = Percent::new(20.0);
    idle_base.processes.truncate(1);
    let p0 = idle_base.processes.first_mut().ok_or("p0")?;
    p0.cpu_pct = NonNegF32::new(1.0);
    p0.rss = Bytes(32 * 1_048_576);
    p0.vram = Bytes(0);
    p0.io_bytes_per_sec = 0;
    let mut prev_state = AppState::with_history(
        vec![idle_base.clone()],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book);
    assert_eq!(
        prev_state.display_workloads().first().ok_or("idle")?.bucket,
        AttentionBucket::Idle
    );

    let mut active_tick = idle_base;
    active_tick.timestamp_ms = 311_000;
    active_tick.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);
    prev_state.push_snapshot(active_tick.clone());
    assert_eq!(
        prev_state
            .display_workloads()
            .first()
            .ok_or("pending")?
            .bucket,
        AttentionBucket::Idle
    );
    assert_eq!(
        prev_state.handle_key(press(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    for _ in 0..strict_idx {
        assert_eq!(
            prev_state.handle_key(press(KeyCode::Char('j'))),
            LoopAction::Redraw
        );
    }
    assert_eq!(
        prev_state.handle_key(press(KeyCode::Esc)),
        LoopAction::Redraw
    );
    active_tick.timestamp_ms = 312_000;
    prev_state.push_snapshot(active_tick);
    assert_eq!(
        prev_state
            .display_workloads()
            .first()
            .ok_or("promoted")?
            .bucket,
        AttentionBucket::Active
    );
    Ok(())
}

#[test]
fn unavailable_gpu_shows_gap_and_aligned_missing_markers_across_all_widths() -> TestResult {
    let mut no_gpu = base_snapshot(400_000)?;
    no_gpu.gpus.clear();
    let state_no_gpu =
        AppState::with_history(vec![no_gpu], ThemePalette::from_kind(ThemeKind::Dark));
    for width in REQUIRED_WIDTHS {
        let lines = draw_lines(&state_no_gpu, width, height_for_width(width));
        let gpu_row = find_subsystem_row(&lines, " GPU").ok_or("missing GPU row")?;
        assert!(
            gpu_row.contains("--"),
            "expected -- at {width}: {gpu_row:?}"
        );
        assert!(
            gpu_row.contains("Unavailable") || gpu_row.contains("unavailable"),
            "{gpu_row:?}"
        );
        if width < 70 {
            let cpu_row = find_subsystem_row(&lines, " CPU").ok_or("cpu")?;
            assert_eq!(
                reading_right_col(gpu_row, "--")?,
                reading_right_col(cpu_row, "8%")?,
                "narrow unavailable GPU `--` misaligned with CPU `%` at {width}"
            );
        }
        if width >= 100 {
            let gpu_ribbon = lines
                .iter()
                .find(|l| l.starts_with(" GPU "))
                .ok_or("GPU ribbon")?;
            assert!(gpu_ribbon.contains("Peak         --"), "{gpu_ribbon:?}");
            assert!(!gpu_ribbon.chars().any(|c| "⣀⠤⠒⠉!".contains(c)));
            assert!(!has_inline_spark(gpu_row));
        }
    }
    Ok(())
}

#[test]
fn multi_gpu_layouts_mark_throttling_without_color_and_avoid_duplicate_sparklines() -> TestResult {
    // Sparse, reordered GPU indices (`[1, 3]` -> `[3, 1]`): row labels, alerts, compact/narrow
    // throttling tags, and hidden-ribbon sparklines must track `gpu.index`, never vector slot.
    let mut multi0 = base_snapshot(410_000)?;
    let template = multi0.gpus.first().cloned().ok_or("gpu0")?;
    let mut g1_a = template.clone();
    g1_a.index = 1;
    g1_a.name = String::from("NVIDIA GeForce RTX 4090");
    g1_a.busy_pct = Percent::new(10.0);
    g1_a.throttled = false;
    let mut g3_a = g1_a.clone();
    g3_a.index = 3;
    g3_a.busy_pct = Percent::new(92.0);
    multi0.gpus = vec![g1_a.clone(), g3_a.clone()];

    let mut multi1 = multi0.clone();
    multi1.timestamp_ms = 411_000;
    let mut g1_b = g1_a;
    g1_b.busy_pct = Percent::new(14.0);
    g1_b.throttled = true;
    let mut g3_b = g3_a;
    g3_b.busy_pct = Percent::new(90.0);
    multi1.gpus = vec![g3_b, g1_b];
    multi1.cpu.psi = Some(PsiMetric::new(Percent::new(50.0), Percent::new(15.0)));
    multi1.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(220.0);

    let mut multi2 = multi1.clone();
    multi2.timestamp_ms = 412_000;

    let mut multi_state = AppState::with_history(
        vec![multi0.clone()],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    multi_state.push_snapshot(multi1.clone());
    multi_state.push_snapshot(multi2);

    for width in REQUIRED_WIDTHS {
        let lines = draw_lines(&multi_state, width, height_for_width(width));
        let screen = lines.join("\n");
        if width >= 100 {
            let row3 = find_subsystem_row(&lines, " GPU 3").ok_or("GPU 3")?;
            let row1 = find_subsystem_row(&lines, " GPU 1").ok_or("GPU 1")?;
            assert!(row1.contains("Throttling"), "{row1:?}");
            assert!(!row3.contains("Throttling"), "{row3:?}");
            assert!(!has_inline_spark(row3) && !has_inline_spark(row1));
            assert!(screen.contains("GPU 1 (NVIDIA GeForce RTX 4090) is currently throttling"));
        } else {
            let gpu_row = find_subsystem_row(&lines, " GPU").ok_or("GPU row")?;
            assert!(
                gpu_row.contains("GPU 1 throttling"),
                "expected explicit throttling GPU index at {width}: {gpu_row:?}"
            );
            if width >= 58 {
                assert!(gpu_row.contains("2 GPUs"), "{gpu_row:?}");
            }
            if width == 82 {
                assert!(gpu_row.contains("GPU 3"), "{gpu_row:?}");
            }
        }
        if width < 70 {
            let wl_row = lines
                .iter()
                .find(|l| l.contains("训练任务"))
                .ok_or("narrow workload row")?;
            assert!(wl_row.starts_with('!'), "{wl_row:?}");
        }
    }

    // Hidden-ribbon inline sparkline follows `gpu.index` across reordered `[1, 3]` -> `[3, 1]`.
    let book = build_non_default_lens_book()?;
    let quiet_idx = book
        .visible()
        .position(|n| n == "Quiet Memory")
        .ok_or("quiet")?;
    let mut spark_state = AppState::with_history(
        vec![multi0, multi1],
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_lenses(book);
    spark_state.set_lens(quiet_idx);
    let spark_lines = draw_lines(&spark_state, 148, 32);
    let row3_spark = find_subsystem_row(&spark_lines, " GPU 3")
        .ok_or("spark GPU 3")?
        .split_once(']')
        .map_or("", |(_, rest)| rest);
    let row1_spark = find_subsystem_row(&spark_lines, " GPU 1")
        .ok_or("spark GPU 1")?
        .split_once(']')
        .map_or("", |(_, rest)| rest);
    assert!(row3_spark.contains("██"), "GPU 3 spark: {row3_spark:?}");
    assert!(
        !row1_spark.contains('█'),
        "GPU 1 spark leaked GPU 3 high sample: {row1_spark:?}"
    );
    Ok(())
}

#[test]
fn four_gpu_hidden_throttling_stays_visible_at_100_and_148_cols() -> TestResult {
    // 4-GPU host with realistic long GPU names and sparse hidden throttled GPU 5 must keep the
    // throttling summary visible at both 100 and 148 cols.
    let mut quad = base_snapshot(420_000)?;
    let template = quad.gpus.first().cloned().ok_or("gpu0")?;
    quad.gpus = [0_u32, 1, 2, 5]
        .into_iter()
        .map(|idx| {
            let mut g = template.clone();
            g.index = idx;
            g.name = String::from("NVIDIA GeForce RTX 4090");
            g.throttled = idx == 5;
            g
        })
        .collect();
    let quad_state = AppState::with_history(vec![quad], ThemePalette::from_kind(ThemeKind::Dark));
    for width in [100_u16, 148] {
        let quad_screen = render_to_string(&quad_state, width, 32);
        assert!(
            quad_screen.contains("(+1 more: GPU 5 throttling)"),
            "hidden GPU 5 throttling clipped at {width}:\n{quad_screen}"
        );
    }

    // Two-digit throttled GPU index (`10`) must remain visible at 45 cols without dropping.
    let mut high_idx = base_snapshot(421_000)?;
    let mut g10 = template.clone();
    g10.index = 10;
    g10.name = String::from("NVIDIA GeForce RTX 4090");
    g10.busy_pct = Percent::new(18.0);
    g10.throttled = true;
    let mut g12 = g10.clone();
    g12.index = 12;
    g12.busy_pct = Percent::new(90.0);
    g12.throttled = false;
    high_idx.gpus = vec![g12, g10];
    let high_state =
        AppState::with_history(vec![high_idx], ThemePalette::from_kind(ThemeKind::Dark));
    let narrow_lines = draw_lines(&high_state, 45, 24);
    let narrow_gpu = find_subsystem_row(&narrow_lines, " GPU").ok_or("45-col GPU row")?;
    assert!(
        narrow_gpu.contains("GPU 10 thr"),
        "two-digit throttled GPU vanished at 45 cols: {narrow_gpu:?}"
    );

    // Compact 70-col GPU row with 4 throttling GPUs must keep progressive throttling fallback
    // (`GPU 1 (+3) thr`) and busiest device (`GPU 3`) visible inside the 28-cell context budget.
    let mut all_thr = base_snapshot(422_000)?;
    all_thr.gpus = [1_u32, 2, 3, 4]
        .into_iter()
        .map(|idx| {
            let mut g = template.clone();
            g.index = idx;
            g.name = String::from("NVIDIA GeForce RTX 4090");
            g.busy_pct = Percent::new(if idx == 3 { 92.0 } else { 20.0 });
            g.throttled = true;
            g
        })
        .collect();
    let thr_state = AppState::with_history(vec![all_thr], ThemePalette::from_kind(ThemeKind::Dark));
    let lines_70 = draw_lines(&thr_state, 70, 24);
    let gpu_70 = find_subsystem_row(&lines_70, " GPU").ok_or("70-col GPU row")?;
    assert!(
        gpu_70.contains("GPU 1 (+3) thr") && gpu_70.contains("GPU 3"),
        "70-col compact GPU dropped throttling or busiest device: {gpu_70:?}"
    );
    Ok(())
}

fn tui_network_event_frames() -> TestResult<Vec<SystemSnapshot>> {
    let mut tracker = NetworkTracker::default();
    let bad = InterfaceInterval {
        interface: String::from("eth0"),
        kind: InterfaceKind::Ethernet,
        direction: Direction::Receive,
        packets: 200,
        drops: 8,
        errors: 2,
    };
    let bad_heavy = InterfaceInterval {
        interface: String::from("eth0"),
        kind: InterfaceKind::Ethernet,
        direction: Direction::Receive,
        packets: 1_000,
        drops: 120,
        errors: 12,
    };
    let quiet = InterfaceInterval {
        interface: String::from("eth0"),
        kind: InterfaceKind::Ethernet,
        direction: Direction::Receive,
        packets: 200,
        drops: 0,
        errors: 0,
    };

    let mut frames = Vec::with_capacity(7);
    for tick in 0_u64..7 {
        let mut f = base_snapshot(500_000 + tick * 1_000)?;
        let (rx_mib, tx_mib, drops, errs, sample) = match tick {
            1 | 3 => (100, 20, 8, 2, bad.clone()),
            2 => (1_023, 120, 120, 12, bad_heavy.clone()),
            _ => (40, 10, 0, 0, quiet.clone()),
        };
        f.network.recv_bytes_per_sec = rx_mib * 1_048_576;
        f.network.send_bytes_per_sec = tx_mib * 1_048_576;
        f.network.drops_per_sec = drops;
        f.network.errs_per_sec = errs;
        f.network.evidence = tracker.observe([sample], 1_000);
        frames.push(f);
    }
    Ok(frames)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NetworkAnchors {
    rx: Option<usize>,
    tx: Option<usize>,
    drops_unit: Option<usize>,
    errs_unit: Option<usize>,
}

fn capture_network_anchors(net_line: &str) -> NetworkAnchors {
    NetworkAnchors {
        rx: net_line.find("Rx"),
        tx: net_line.find("Tx"),
        drops_unit: net_line.find("/s drops"),
        errs_unit: net_line.find("/s errors"),
    }
}

fn assert_active_network_order(net_line: &str, width: u16, drops: u64, errs: u64) -> TestResult {
    let drops_tok = format!("{}/s drops", baro_core::types::format_event_count(drops));
    let errs_tok = format!("{}/s errors", baro_core::types::format_event_count(errs));
    assert!(
        net_line.contains(&drops_tok) && net_line.contains(&errs_tok),
        "missing active network events at {width}: {net_line:?}"
    );
    let drops_pos = net_line.find(&drops_tok).ok_or("drops pos")?;
    let errs_pos = net_line.find(&errs_tok).ok_or("errs pos")?;
    assert!(drops_pos < errs_pos, "reordered drops/errors: {net_line:?}");
    if width >= 100 {
        let rx_pos = net_line.find("Rx").ok_or("rx pos")?;
        let tx_pos = net_line.find("Tx").ok_or("tx pos")?;
        assert!(
            rx_pos < tx_pos && tx_pos < drops_pos,
            "network fields jumped order when drops became non-zero at {width}: {net_line:?}"
        );
    } else if width >= 58 {
        let rx_pos = net_line.find("Rx").ok_or("rx pos")?;
        assert!(
            rx_pos < drops_pos,
            "Rx moved past drops at {width}: {net_line:?}"
        );
        assert!(
            !net_line.trim_end().ends_with("Tx"),
            "dangling Tx label without rate at {width}: {net_line:?}"
        );
    }
    Ok(())
}

fn assert_network_anchors(net_line: &str, width: u16, step: usize, base: NetworkAnchors) {
    let cur = capture_network_anchors(net_line);
    assert_eq!(
        cur, base,
        "network anchors shifted at {width} step {step}: {net_line:?}"
    );
}

#[test]
fn network_independent_counter_transitions_and_large_counts_hold_anchors_across_widths()
-> TestResult {
    // Exercise independent transitions `0/0 -> 8/0 -> 8/2 -> 0/2 -> 9999/2 -> 10000/2 -> 1_000_000/120_000 -> 0/0`.
    let cases: [(u64, u64, u64, u64); 8] = [
        (40, 10, 0, 0),
        (100, 20, 8, 0),
        (100, 20, 8, 2),
        (100, 20, 0, 2),
        (1_023, 120, 9_999, 2),
        (1_023, 120, 10_000, 2),
        (1_023, 120, 1_000_000, 120_000),
        (40, 10, 0, 0),
    ];
    let mut frames = Vec::with_capacity(cases.len());
    for (idx, &(rx_mib, tx_mib, drops, errs)) in cases.iter().enumerate() {
        let mut snap = base_snapshot(550_000 + u64::try_from(idx)? * 1_000)?;
        snap.network.recv_bytes_per_sec = rx_mib * 1_048_576;
        snap.network.send_bytes_per_sec = tx_mib * 1_048_576;
        snap.network.drops_per_sec = drops;
        snap.network.errs_per_sec = errs;
        frames.push(snap);
    }

    for width in [45_u16, 58, 70, 82, 100, 116, 148] {
        let height = height_for_width(width);
        let mut state = AppState::with_history(
            vec![frames.first().ok_or("f0")?.clone()],
            ThemePalette::from_kind(ThemeKind::Dark),
        );
        let initial = draw_lines(&state, width, height);
        let net_y = initial
            .iter()
            .position(|l| l.starts_with(" Network"))
            .ok_or("net row")?;
        let base_anchors = capture_network_anchors(initial.get(net_y).ok_or("net0")?);
        assert!(base_anchors.drops_unit.is_some());
        assert!(base_anchors.errs_unit.is_some());

        for (step, frame) in frames.iter().enumerate().skip(1) {
            state.push_snapshot(frame.clone());
            let lines = draw_lines(&state, width, height);
            let net_line = lines.get(net_y).ok_or("net line")?;
            assert_network_anchors(net_line, width, step, base_anchors);
            if frame.network.drops_per_sec > 0 || frame.network.errs_per_sec > 0 {
                let drops_tok = format!(
                    "{}/s drops",
                    baro_core::types::format_event_count(frame.network.drops_per_sec)
                );
                let errs_tok = format!(
                    "{}/s errors",
                    baro_core::types::format_event_count(frame.network.errs_per_sec)
                );
                assert!(
                    net_line.contains(&drops_tok) && net_line.contains(&errs_tok),
                    "expected {drops_tok:?} and {errs_tok:?} at {width} step {step}: {net_line:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn network_active_errors_remain_visible_at_44_cols_and_100g_45_cols() -> TestResult {
    // 44 cols (`budget = 26`): both drops and compact errors (`2e/s`) must stay visible and
    // anchored across `0/0 -> 8/0 -> 8/2 -> 0/2 -> 0/0`.
    let cases_44: [(u64, u64); 5] = [(0, 0), (8, 0), (8, 2), (0, 2), (0, 0)];
    let mut state_44 = AppState::with_history(
        vec![{
            let mut s = base_snapshot(560_000)?;
            s.network.recv_bytes_per_sec = 40 * 1_048_576;
            s.network.send_bytes_per_sec = 10 * 1_048_576;
            s
        }],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    let init_44 = draw_lines(&state_44, 44, 24);
    let net_y_44 = init_44
        .iter()
        .position(|l| l.starts_with(" Network"))
        .ok_or("net44")?;
    let init_line_44 = init_44.get(net_y_44).ok_or("net44 line")?;
    let drops_col_44 = init_line_44.find("/s drops").ok_or("drops44")?;
    let errs_col_44 = init_line_44.find("e/s").ok_or("errs44")?;
    for (idx, &(drops, errs)) in cases_44.iter().enumerate().skip(1) {
        let mut s = base_snapshot(560_000 + u64::try_from(idx)? * 1_000)?;
        s.network.recv_bytes_per_sec = 40 * 1_048_576;
        s.network.send_bytes_per_sec = 10 * 1_048_576;
        s.network.drops_per_sec = drops;
        s.network.errs_per_sec = errs;
        state_44.push_snapshot(s);
        let lines = draw_lines(&state_44, 44, 24);
        let net_line = lines.get(net_y_44).ok_or("net44 step")?;
        assert_eq!(
            net_line.find("/s drops"),
            Some(drops_col_44),
            "{net_line:?}"
        );
        assert_eq!(net_line.find("e/s"), Some(errs_col_44), "{net_line:?}");
        assert!(
            net_line.contains(&format!("{drops}/s drops"))
                && net_line.contains(&format!("{errs}e/s")),
            "44-col active events dropped at step {idx}: {net_line:?}"
        );
    }

    // Extreme narrow widths (< 34 cols, budget < 16) prioritize active errors over idle drops.
    let mut tiny = base_snapshot(580_000)?;
    tiny.network.recv_bytes_per_sec = 40 * 1_048_576;
    tiny.network.drops_per_sec = 0;
    tiny.network.errs_per_sec = 2;
    let tiny_state = AppState::with_history(vec![tiny], ThemePalette::from_kind(ThemeKind::Dark));
    let tiny_32 = draw_lines(&tiny_state, 32, 24)
        .into_iter()
        .find(|l| l.starts_with(" Network"))
        .ok_or("net32")?;
    assert!(
        tiny_32.contains("2/s errors"),
        "32-col network row hid active errors behind idle drops: {tiny_32:?}"
    );
    let tiny_28 = draw_lines(&tiny_state, 28, 24)
        .into_iter()
        .find(|l| l.starts_with(" Network"))
        .ok_or("net28")?;
    assert!(
        tiny_28.contains("2e/s"),
        "28-col network row hid compact active errors: {tiny_28:?}"
    );
    Ok(())
}

#[test]
fn network_high_throughput_boundaries_hold_anchors_across_widths() -> TestResult {
    // Consecutive throughput jumps crossing `99.9G/s -> 100G/s -> 1.0T/s` on the SAME AppState
    // must hold exact horizontal column anchors (zero shift) across 45, 58, 82, and 100 cols.
    let gib: u64 = 1 << 30;
    let high_rate_cases: [(u64, u64, u64, &str, &str); 4] = [
        (99 * gib + (9 * gib) / 10, 0, 2, "99.9G/s", "0/s drops"),
        (100 * gib, 8, 2, "100G/s", "8/s drops"),
        (1_024 * gib, 10_000, 2, "1.0T/s", "10k/s drops"),
        (40 * 1_048_576, 0, 0, "40M/s", "0/s drops"),
    ];
    let first_case = *high_rate_cases.first().ok_or("first high-rate")?;
    for width in [45_u16, 58, 82, 100] {
        let height = height_for_width(width);
        let mut s0 = base_snapshot(570_000)?;
        s0.network.recv_bytes_per_sec = first_case.0;
        s0.network.send_bytes_per_sec = 0;
        s0.network.drops_per_sec = first_case.1;
        s0.network.errs_per_sec = first_case.2;
        let mut state = AppState::with_history(vec![s0], ThemePalette::from_kind(ThemeKind::Dark));
        let init = draw_lines(&state, width, height);
        let net_y = init
            .iter()
            .position(|l| l.starts_with(" Network"))
            .ok_or("high-rate net row")?;
        let base_anchors = capture_network_anchors(init.get(net_y).ok_or("high-rate net0")?);
        assert!(base_anchors.drops_unit.is_some() && base_anchors.errs_unit.is_some());
        if width >= 58 {
            assert!(base_anchors.rx.is_some());
        }

        for (idx, &(rx, drops, errs, exp_rate, exp_drops)) in high_rate_cases.iter().enumerate() {
            if idx > 0 {
                let mut s = base_snapshot(570_000 + u64::try_from(idx)? * 1_000)?;
                s.network.recv_bytes_per_sec = rx;
                s.network.send_bytes_per_sec = 0;
                s.network.drops_per_sec = drops;
                s.network.errs_per_sec = errs;
                state.push_snapshot(s);
            }
            let lines = draw_lines(&state, width, height);
            let net_line = lines.get(net_y).ok_or("high-rate net line")?;
            assert_network_anchors(net_line, width, idx, base_anchors);
            assert!(
                net_line.contains(exp_rate)
                    && net_line.contains(exp_drops)
                    && net_line.contains(&format!("{errs}/s errors")),
                "high-rate network line drifted or hid errors at {width} step {idx}: {net_line:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn network_event_notices_sustained_pressure_and_recovery_hold_layout_across_all_widths()
-> TestResult {
    let frames = tui_network_event_frames()?;
    assert_eq!(
        frames
            .get(1)
            .ok_or("f1")?
            .network
            .evidence
            .as_ref()
            .ok_or("n")?
            .health,
        HealthState::Notice
    );
    assert_eq!(
        frames
            .get(3)
            .ok_or("f3")?
            .network
            .evidence
            .as_ref()
            .ok_or("p")?
            .health,
        HealthState::Pressured
    );
    assert_eq!(
        frames
            .get(6)
            .ok_or("f6")?
            .network
            .evidence
            .as_ref()
            .ok_or("h")?
            .health,
        HealthState::Healthy
    );

    for width in REQUIRED_WIDTHS {
        let height = height_for_width(width);
        let mut state = AppState::with_history(
            vec![frames.first().ok_or("f0")?.clone()],
            ThemePalette::from_kind(ThemeKind::Dark),
        );
        let initial = draw_lines(&state, width, height);
        let bullet_col = health_bullet_col(initial.first().ok_or("hdr")?)?;
        let net_y = initial
            .iter()
            .position(|l| l.starts_with(" Network"))
            .ok_or("net row")?;
        let initial_net = initial.get(net_y).ok_or("net line")?;
        let net_edge = reading_right_col(initial_net, "50M/s")?;
        let base_anchors = capture_network_anchors(initial_net);
        let wl_y = initial
            .iter()
            .position(|l| l.contains("Workload"))
            .ok_or("wl hdr")?;
        let footer = initial.last().ok_or("footer")?.clone();

        for (step, frame) in frames.iter().enumerate().skip(1) {
            state.push_snapshot(frame.clone());
            let lines = draw_lines(&state, width, height);
            assert_eq!(health_bullet_col(lines.first().ok_or("hdr")?)?, bullet_col);
            assert_eq!(
                lines.iter().position(|l| l.starts_with(" Network")),
                Some(net_y)
            );
            let expected_rate = match step {
                1 | 3 => "120M/s",
                2 => "1.1G/s",
                _ => "50M/s",
            };
            let net_line = lines.get(net_y).ok_or("net line")?;
            assert_eq!(reading_right_col(net_line, expected_rate)?, net_edge);
            assert_network_anchors(net_line, width, step, base_anchors);
            assert_eq!(
                lines.iter().position(|l| l.contains("Workload")),
                Some(wl_y)
            );
            assert_eq!(lines.last().ok_or("footer")?, &footer);
            if (1..=3).contains(&step) {
                assert_active_network_order(
                    net_line,
                    width,
                    frame.network.drops_per_sec,
                    frame.network.errs_per_sec,
                )?;
            }
            if width >= 100 && step == 3 {
                let net_ribbon = lines
                    .iter()
                    .find(|l| l.starts_with(" Net "))
                    .ok_or("Net ribbon")?;
                assert!(
                    net_ribbon.contains('·')
                        && net_ribbon.contains('•')
                        && net_ribbon.contains('!'),
                    "{net_ribbon:?}"
                );
            }
        }
    }
    Ok(())
}

struct TempSandbox(PathBuf);

impl Drop for TempSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// REASON(2026-12-25): Executes the built `baro` CLI binary against a local loopback daemon to verify exact timestamp parity.
#[expect(clippy::disallowed_types)]
fn run_baro_cli(sandbox: &Path, args: &[&str]) -> TestResult<Value> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_RUNTIME_DIR", sandbox)
        .env("XDG_CONFIG_HOME", sandbox)
        .env("BARO_HOSTS_PATH", sandbox.join("hosts.json"))
        .env("BARO_LENSES_PATH", sandbox.join("lenses.json"))
        .env("NO_COLOR", "1")
        .args(args)
        .output()?;
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "cli failed for {args:?}: {out:?}"
    );
    let stdout = String::from_utf8(out.stdout)?;
    Ok(serde_json::from_str(&stdout)?)
}

#[test]
fn cli_and_tui_match_exact_timestamp_semantics_for_unavailable_gpu_network_and_workloads()
-> TestResult {
    let root = std::env::temp_dir().join(format!("baro-s39-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root)?;
    let _guard = TempSandbox(root.clone());

    let mut f0 = base_snapshot(1_765_400_000_000)?;
    f0.gpus.clear();
    let mut f1 = f0.clone();
    f1.timestamp_ms += 1_000;
    f1.network.drops_per_sec = 6;
    f1.network.errs_per_sec = 1;
    f1.processes.retain(|p| p.pid.get() != 2002);

    let mut f2 = f1.clone();
    f2.timestamp_ms += 1_000;
    f2.memory.pressure_pct = Percent::new(88.0);
    f2.cpu.total_pct = Percent::new(92.0);
    f2.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(260.0);

    let frames = vec![f0.clone(), f1, f2.clone()];
    let server = DaemonServer::spawn(
        SimCollector::new(7),
        DaemonConfig {
            tick_ms: 60_000,
            preseed: frames.clone(),
            ..DaemonConfig::default()
        },
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let uri = format!("tcp://{addr}");

    let once = run_baro_cli(&root, &["--host", &uri, "--once", "--json"])?;
    assert_eq!(
        once.get("timestamp_ms").and_then(Value::as_u64),
        Some(f2.timestamp_ms)
    );
    assert_eq!(
        once.get("gpus").and_then(Value::as_array).map(Vec::len),
        Some(0)
    );

    let from_str = f0.timestamp_ms.to_string();
    let to_str = f2.timestamp_ms.to_string();
    let cli_cmp = run_baro_cli(
        &root,
        &[
            "history", "--host", &uri, "--from", &from_str, "--to", &to_str, "--json",
        ],
    )?;

    let mut tui_state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    tui_state.set_scrub_index(Some(0));
    assert!(tui_state.pin_baseline());
    tui_state.set_scrub_index(Some(2));
    let tui_cmp = tui_state.active_comparison().ok_or("tui comparison")?;
    let core_cmp = comparison::compare(&f0, &f2).ok_or("core comparison")?;
    assert_eq!(cli_cmp, serde_json::to_value(&tui_cmp)?);
    assert_eq!(cli_cmp, serde_json::to_value(&core_cmp)?);
    assert_eq!(cli_cmp.get("max_gpu_busy_delta_pp"), Some(&Value::Null));

    let mut term = Terminal::new(TestBackend::new(58, 24))?;
    term.draw(|frame| ui::render(frame, &tui_state))?;
    let header_row = buffer_row_text(term.backend().buffer(), 0, 58);
    assert!(header_row.contains("Stalled"), "{header_row:?}");

    server.shutdown();
    listener.join().map_err(|_| "listener thread panicked")?;
    Ok(())
}

fn compute_and_quiet_pair_with_cpu_worker() -> TestResult<(SystemSnapshot, SystemSnapshot)> {
    let mut compute = SimCollector::with_scenario(7, SimScenario::MlDataloader).collect()?;
    compute.frame = None;
    compute.memory.psi = None;
    compute.memory.pressure_pct = Percent::new(20.0);
    compute.processes.push(ProcessSample {
        pid: Pid::new(4040).ok_or("pid")?,
        ppid: 1,
        name: Arc::from("worker-cpu"),
        cmdline: Arc::from("worker-cpu --batch"),
        cwd: Some(Arc::from("/srv/batch")),
        session_tag: None,
        cpu_pct: NonNegF32::new(480.0),
        rss: Bytes(512 * 1_048_576),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    });
    let mut quiet = compute.clone();
    quiet.gpus.clear();
    for proc in &mut quiet.processes {
        proc.vram = Bytes(0);
        proc.session_tag = None;
    }
    Ok((compute, quiet))
}

#[test]
fn tui_lens_preview_preserves_committed_auto_hold_across_live_ticks() -> TestResult {
    let mut config = LensConfig::default();
    let compute = config
        .profiles
        .iter_mut()
        .find(|profile| profile.base == Lens::MlCompute)
        .ok_or("compute profile")?;
    compute.filter = String::from("train");
    let book = LensBook::try_from(config)?;
    let auto_idx = book
        .visible()
        .position(|label| label == "Auto")
        .ok_or("Auto lens")?;

    let (compute_snap, quiet) = compute_and_quiet_pair_with_cpu_worker()?;
    let mut state = AppState::new(ThemeKind::Dark).with_lenses(book);
    state.set_lens(auto_idx);
    for i in 0..3_u64 {
        let mut frame = quiet.clone();
        frame.timestamp_ms += i * 1_000;
        state.push_snapshot(frame);
    }
    assert_eq!(state.evaluated().ok_or("eval")?.label, "Auto (Default)");
    assert!(
        state
            .display_workloads()
            .iter()
            .any(|row| row.group.label == "worker-cpu")
    );

    // Inspect so committed Auto holds Default, then preview a non-Auto lens while Compute ticks.
    state.handle_key(press(KeyCode::Enter));
    assert!(state.inspector_open);
    state.handle_key(press(KeyCode::Char('v')));
    state.handle_key(press(KeyCode::Down));
    assert!(state.is_previewing_lens() && state.active_lens_index() != auto_idx);
    for i in 3..6_u64 {
        let mut frame = compute_snap.clone();
        frame.timestamp_ms += i * 1_000;
        state.push_snapshot(frame);
    }

    // Cancelling preview must restore held Auto (Default) rows instead of Compute's filtered cache.
    state.handle_key(press(KeyCode::Esc));
    assert!(state.inspector_open && !state.is_previewing_lens());
    assert_eq!(
        state.evaluated().ok_or("held eval")?.label,
        "Auto (Default)"
    );
    assert!(
        state
            .auto_reason()
            .as_deref()
            .is_some_and(|reason| reason.contains("held while inspecting")),
        "{:?}",
        state.auto_reason()
    );
    let restored: Vec<&str> = state
        .display_workloads()
        .iter()
        .map(|row| row.group.label.as_str())
        .collect();
    assert!(restored.contains(&"worker-cpu"), "{restored:?}");

    // Closing the inspector releases the Auto hold and applies Compute's filter immediately.
    state.handle_key(press(KeyCode::Esc));
    assert!(!state.inspector_open);
    assert_eq!(
        state.evaluated().ok_or("released eval")?.label,
        "Auto (Compute)"
    );
    let released: Vec<&str> = state
        .display_workloads()
        .iter()
        .map(|row| row.group.label.as_str())
        .collect();
    assert!(
        !released.contains(&"worker-cpu") && released.iter().any(|label| label.contains("train")),
        "{released:?}"
    );
    Ok(())
}

#[test]
fn tui_startup_preferred_process_lens_initializes_visible_selection() -> TestResult {
    let mut config = LensConfig::default();
    let mut procs = Profile::preset(Lens::General);
    procs.name = String::from("Procs");
    procs.grouping = Grouping::Process;
    config.profiles.push(procs);
    config
        .hosts
        .insert(String::from("local"), String::from("Procs"));
    let book = LensBook::try_from(config)?;

    // Mirror `baro --demo` startup: seed history under Default, then apply local preferred lenses.
    let seeded = AppState::with_history(
        vec![base_snapshot(410_000)?],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    let seeded_id = seeded
        .selected_workload_id
        .clone()
        .ok_or("seeded default selection")?;
    assert!(
        !seeded_id.starts_with("pid:"),
        "expected Default grouping ID before preferred lens load, got {seeded_id:?}"
    );

    let mut state = seeded.with_lenses(book);
    assert_eq!(state.lenses.label(state.lens), "Procs");
    assert_eq!(state.selected_display_index(), Some(0));
    let startup_id = state
        .selected_workload_id
        .clone()
        .ok_or("preferred lens startup selection")?;
    assert!(
        startup_id.starts_with("pid:"),
        "expected process-grouped startup selection under Procs, got {startup_id:?}"
    );
    assert_eq!(
        state
            .display_workloads()
            .first()
            .map(|row| row.group.id.as_str()),
        Some(startup_id.as_str())
    );

    // Pressing Enter opens the inspector on the highlighted process rather than "Workload hidden".
    state.handle_key(press(KeyCode::Enter));
    assert!(state.inspector_open);
    let inspected_screen = render_to_string(&state, 100, 32);
    assert!(
        inspected_screen.contains("Inspector:") && !inspected_screen.contains("Workload hidden"),
        "startup preferred lens should inspect the visible process:\n{inspected_screen}"
    );

    // Subsequent lens changes after startup still preserve selection without silent retargeting.
    state.set_lens(0);
    assert_eq!(
        state.selected_workload_id.as_deref(),
        Some(startup_id.as_str())
    );
    let switched_screen = render_to_string(&state, 100, 32);
    assert!(
        switched_screen.contains("Workload hidden"),
        "post-startup lens change should preserve inspected selection as hidden:\n{switched_screen}"
    );
    Ok(())
}
