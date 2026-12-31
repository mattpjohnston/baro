mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::collector::Collector as _;
use baro_core::comparison;
use baro_core::history::HistoryStore;
use baro_core::hosts::PeerStatus;
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    AttentionBucket, Bytes, HostId, Lens, NonNegF32, Percent, Pid, ProcessSample, PsiMetric,
    SystemSnapshot,
};
use baro_tui::app::{AppState, ComparisonNotice, ComparisonState, InputMode, LoopAction};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::client::PeerUpdate;
use common::{assert_no_box_corners, render_to_string};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn shift_key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::SHIFT)
}

fn healthy_snapshot(host: &str, ts_ms: u64) -> Result<SystemSnapshot, Box<dyn std::error::Error>> {
    let mut snap = SimCollector::new(11).collect()?;
    snap.host.id = HostId::new(host)?;
    snap.timestamp_ms = ts_ms;
    snap.cpu.total_pct = Percent::new(18.0);
    snap.cpu.psi = Some(PsiMetric::new(Percent::new(1.0), Percent::ZERO));
    snap.cpu.irq_psi = None;
    snap.memory.pressure_pct = Percent::new(20.0);
    snap.memory.psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.storage.busy_pct = Percent::new(8.0);
    snap.storage.psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.network.drops_per_sec = 0;
    snap.network.errs_per_sec = 0;
    snap.frame = None;
    for gpu in &mut snap.gpus {
        gpu.busy_pct = Percent::new(10.0);
        gpu.throttled = false;
    }
    Ok(snap)
}

fn stalled_snapshot(
    host: &str,
    ts_ms: u64,
    cpu_pct: f32,
    cpu_psi_full: f32,
) -> Result<SystemSnapshot, Box<dyn std::error::Error>> {
    let mut snap = healthy_snapshot(host, ts_ms)?;
    snap.cpu.total_pct = Percent::new(cpu_pct);
    snap.cpu.psi = Some(PsiMetric::new(
        Percent::new(55.0),
        Percent::new(cpu_psi_full),
    ));
    if let Some(p) = snap.processes.first_mut() {
        p.cpu_pct = NonNegF32::new(320.0);
        p.rss = Bytes(p.rss.as_u64().saturating_add(512 * 1024 * 1024));
    }
    Ok(snap)
}

fn preview_test_state() -> Result<(AppState, String), Box<dyn std::error::Error>> {
    let mut config = LensConfig::default();
    let mut net_only = Profile::preset(Lens::General);
    net_only.name = String::from("Net Focus");
    net_only.ribbon = false;
    net_only.metrics = vec![Metric::Network];
    net_only.column = ExtraWorkloadColumn::Vram;
    net_only.grouping = Grouping::Process;
    net_only.sort = SortBy::Memory;
    net_only.filter = String::from("preview-target");
    config.profiles.insert(0, net_only);
    let book = LensBook::try_from(config)?;

    let mut snap = healthy_snapshot("ws", 1_000)?;
    let mut target_a = snap.processes.first().ok_or("missing process")?.clone();
    target_a.pid = Pid::new(9001).ok_or("bad pid")?;
    target_a.name = Arc::from("preview-target-small");
    target_a.cpu_pct = NonNegF32::new(25.0);
    target_a.rss = Bytes(64 * 1024 * 1024);
    let mut target_b = target_a.clone();
    target_b.pid = Pid::new(9002).ok_or("bad pid")?;
    target_b.name = Arc::from("preview-target-big");
    target_b.rss = Bytes(512 * 1024 * 1024);
    let mut other = target_a.clone();
    other.pid = Pid::new(9003).ok_or("bad pid")?;
    other.name = Arc::from("background-shell");
    other.cpu_pct = NonNegF32::new(1.0);
    other.rss = Bytes(16 * 1024 * 1024);
    snap.processes = vec![target_a, target_b, other];

    let mut state = AppState::with_history(vec![snap], ThemePalette::from_kind(ThemeKind::Dark))
        .with_lenses(book);
    state.handle_key(key(KeyCode::Char('j')));
    let original_sel = state
        .selected_workload()
        .ok_or("missing selection")?
        .group
        .id
        .clone();
    Ok((state, original_sel))
}

#[test]
fn keyboard_pin_compare_selected_against_pin_clear_and_58_col_layout() {
    let mut sim = SimCollector::new(11);
    let frames = sim.preseed_history(100);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));

    state.set_scrub_index(Some(10));
    state.handle_key(key(KeyCode::Char('j')));
    let selected_id = state
        .selected_workload()
        .expect("selection")
        .group
        .id
        .clone();

    assert_eq!(
        state.handle_key(key(KeyCode::Char('p'))),
        LoopAction::Redraw
    );
    assert!(matches!(
        state.comparison_state(),
        ComparisonState::Notice(ComparisonNotice::SameSample { .. })
    ));
    assert_eq!(
        state
            .selected_workload()
            .expect("stable selection")
            .group
            .id,
        selected_id
    );
    let pinned_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&pinned_58);
    assert!(pinned_58.contains("baseline pinned"), "{pinned_58}");

    assert_eq!(
        state.handle_key(key(KeyCode::Char('['))),
        LoopAction::Redraw
    );
    assert!(matches!(
        state.comparison_state(),
        ComparisonState::Notice(ComparisonNotice::InvalidOrder { .. })
    ));
    assert!(state.active_comparison().is_none());
    let invalid_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&invalid_58);
    assert!(invalid_58.contains("before baseline"), "{invalid_58}");

    assert_eq!(
        state.handle_key(key(KeyCode::Char('s'))),
        LoopAction::Redraw
    );
    let before = state.history.get(10).expect("baseline frame");
    let after = state.active_snapshot().expect("spike frame");
    let expected = comparison::compare(&before, &after).expect("valid comparison");
    let actual = state.active_comparison().expect("ready comparison");
    assert_eq!(actual.lines(3), expected.lines(3));

    let full_110 = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_110);
    for line in expected.lines(2) {
        assert!(
            full_110.contains(&line),
            "missing shared comparison line {line:?} in:\n{full_110}"
        );
    }

    let narrow_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&narrow_58);
    for line in expected.lines(1) {
        assert!(
            narrow_58.contains(&line),
            "missing 58-col comparison line {line:?} in:\n{narrow_58}"
        );
    }
    assert!(narrow_58.contains("[P] Clear"), "{narrow_58}");
    assert!(narrow_58.contains("[q] Quit"), "{narrow_58}");

    assert_eq!(
        state.handle_key(key(KeyCode::Char('l'))),
        LoopAction::Redraw
    );
    assert!(!state.is_scrubbed());
    assert!(state.active_comparison().is_some());

    state.inspector_open = true;
    assert_eq!(state.handle_key(key(KeyCode::Esc)), LoopAction::Redraw);
    assert!(!state.inspector_open);
    assert!(state.pinned_baseline().is_some());
    assert_eq!(state.handle_key(key(KeyCode::Esc)), LoopAction::Redraw);
    assert!(state.pinned_baseline().is_none());
    assert!(matches!(
        state.comparison_state(),
        ComparisonState::Inactive
    ));

    assert_eq!(
        state.handle_key(key(KeyCode::Char('p'))),
        LoopAction::Redraw
    );
    assert!(state.pinned_baseline().is_some());
    assert_eq!(
        state.handle_key(shift_key(KeyCode::Char('P'))),
        LoopAction::Redraw
    );
    assert!(state.pinned_baseline().is_none());
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(
        state.handle_key(shift_key(KeyCode::Char('P'))),
        LoopAction::Ignore
    );
}

#[test]
fn automatic_pin_does_not_report_a_period_that_includes_or_follows_the_cursor() {
    let mut state = AppState::with_history(
        SimCollector::new(7).preseed_history(120),
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    let peak = state.active_comparison().expect("peak comparison");
    let period = peak.baseline_period.expect("period");
    assert!(peak.before_ms < period.last_ms);
    let peak_index = state.active_index().expect("peak index");
    let period_end = state
        .history
        .index_by_timestamp(period.last_ms)
        .expect("period end");

    state.set_scrub_index(Some(period_end));
    let earlier = state.active_comparison().expect("exact pair within period");
    assert_eq!(
        (earlier.before_ms, earlier.after_ms),
        (peak.before_ms, period.last_ms)
    );
    assert!(earlier.baseline_period.is_none());

    state.set_scrub_index(Some(peak_index));
    let restored = state.active_comparison().expect("restored peak comparison");
    assert_eq!(
        (restored.before_ms, restored.after_ms),
        (peak.before_ms, peak.after_ms)
    );
    assert_eq!(restored.baseline_period, Some(period));
}

#[test]
fn spike_compare_shortcut_handles_peak_pair_scrubbed_spike_and_no_healthy_cases()
-> Result<(), Box<dyn std::error::Error>> {
    let frames = vec![
        healthy_snapshot("ws", 1_000)?,
        healthy_snapshot("ws", 2_000)?,
        stalled_snapshot("ws", 3_000, 82.0, 10.0)?,
        healthy_snapshot("ws", 4_000)?,
        stalled_snapshot("ws", 5_000, 99.0, 45.0)?,
        healthy_snapshot("ws", 6_000)?,
    ];
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));

    assert_eq!(
        state.handle_key(key(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    let expected_peak = comparison::peak_pair(&state.history).expect("peak pair");
    assert_eq!((expected_peak.0.index, expected_peak.1), (3, 4));
    assert!(expected_peak.0.period.short_history);
    assert_eq!(state.pinned_baseline_index(), Some(3));
    assert_eq!(state.active_index(), Some(4));
    assert!(state.active_comparison().is_some());

    state.set_scrub_index(Some(2));
    assert_eq!(
        state.handle_key(key(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    assert_eq!(state.pinned_baseline_index(), Some(1));
    assert_eq!(state.active_index(), Some(2));
    let comp = state.active_comparison().expect("earlier spike comparison");
    assert_eq!(comp.before_ms, 2_000);
    assert!(comp.baseline_period.expect("short baseline").short_history);
    assert_eq!(comp.after_ms, 3_000);
    let period_text = render_to_string(&state, 58, 20);
    assert!(period_text.contains("Short baseline"), "{period_text}");

    let no_prior = vec![
        stalled_snapshot("ws", 1_000, 96.0, 30.0)?,
        healthy_snapshot("ws", 2_000)?,
    ];
    let mut no_prior_state =
        AppState::with_history(no_prior, ThemePalette::from_kind(ThemeKind::Dark));
    assert_eq!(
        no_prior_state.handle_key(key(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    assert_eq!(no_prior_state.active_index(), Some(0));
    assert!(no_prior_state.active_comparison().is_none());
    assert!(matches!(
        no_prior_state.comparison_state(),
        ComparisonState::Notice(ComparisonNotice::NoPrecedingHealthy)
    ));
    let rendered_58 = render_to_string(&no_prior_state, 58, 20);
    assert_no_box_corners(&rendered_58);
    assert!(
        rendered_58.contains("no earlier clear baseline"),
        "{rendered_58}"
    );

    let all_healthy = vec![
        healthy_snapshot("ws", 1_000)?,
        healthy_snapshot("ws", 2_000)?,
    ];
    let mut healthy_state =
        AppState::with_history(all_healthy, ThemePalette::from_kind(ThemeKind::Dark));
    assert_eq!(
        healthy_state.handle_key(key(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    assert!(matches!(
        healthy_state.comparison_state(),
        ComparisonState::Notice(ComparisonNotice::NoSpikeInHistory)
    ));
    let healthy_58 = render_to_string(&healthy_state, 58, 20);
    assert!(
        healthy_58.contains("no spike in retained history"),
        "{healthy_58}"
    );
    Ok(())
}

#[test]
fn comparisons_never_cross_hosts() -> Result<(), Box<dyn std::error::Error>> {
    let mut multi = AppState::with_peers(
        vec![
            (HostId::new("host-a")?, PeerStatus::Local),
            (
                HostId::new("host-b")?,
                PeerStatus::Connected {
                    rtt_ms: Some(2),
                    transport: String::from("tcp"),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    multi.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: vec![
            healthy_snapshot("host-a", 1_000)?,
            stalled_snapshot("host-a", 2_000, 95.0, 30.0)?,
        ],
        status: PeerStatus::Local,
    });
    multi.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: vec![
            healthy_snapshot("host-b", 1_000)?,
            healthy_snapshot("host-b", 3_000)?,
        ],
        status: PeerStatus::Connected {
            rtt_ms: Some(2),
            transport: String::from("tcp"),
        },
    });
    multi.handle_key(key(KeyCode::Char('c')));
    assert!(multi.active_comparison().is_some());

    multi.handle_key(key(KeyCode::Tab));
    assert_eq!(multi.active_host_index(), 1);
    assert!(multi.pinned_baseline().is_none());
    assert!(multi.active_comparison().is_none());
    assert!(matches!(
        multi.comparison_state(),
        ComparisonState::Inactive
    ));

    multi.handle_key(key(KeyCode::Tab));
    assert_eq!(multi.active_host_index(), 0);
    assert!(multi.active_comparison().is_some());

    let mut mixed = AppState::new(ThemeKind::Dark);
    mixed.push_snapshot(healthy_snapshot("host-a", 1_000)?);
    mixed.handle_key(key(KeyCode::Char('p')));
    mixed.push_snapshot(stalled_snapshot("host-b", 2_000, 95.0, 25.0)?);
    assert!(mixed.active_comparison().is_none());
    assert!(matches!(
        mixed.comparison_state(),
        ComparisonState::Notice(ComparisonNotice::HostMismatch)
    ));
    let mismatch_58 = render_to_string(&mixed, 58, 20);
    assert!(mismatch_58.contains("different hosts"), "{mismatch_58}");
    Ok(())
}

#[test]
fn comparison_handles_rollover_and_partial_compaction() -> Result<(), Box<dyn std::error::Error>> {
    let mut rollover = AppState::new(ThemeKind::Dark);
    rollover.history = HistoryStore::new(NonZeroUsize::MIN.saturating_add(3));
    rollover.push_snapshot(healthy_snapshot("ws", 1_000)?);
    rollover.push_snapshot(healthy_snapshot("ws", 2_000)?);
    rollover.set_scrub_index(Some(0));
    rollover.handle_key(key(KeyCode::Char('p')));
    assert_eq!(rollover.pinned_baseline_index(), Some(0));
    rollover.return_to_live();
    rollover.push_snapshot(healthy_snapshot("ws", 3_000)?);
    rollover.push_snapshot(healthy_snapshot("ws", 4_000)?);
    rollover.push_snapshot(stalled_snapshot("ws", 5_000, 92.0, 20.0)?);
    assert_eq!(rollover.pinned_baseline_index(), None);
    assert!(rollover.active_comparison().is_none());
    assert!(matches!(
        rollover.comparison_state(),
        ComparisonState::Notice(ComparisonNotice::BaselineEvicted { baseline_ms: 1_000 })
    ));
    let evicted_58 = render_to_string(&rollover, 58, 20);
    assert_no_box_corners(&evicted_58);
    assert!(evicted_58.contains("rolled out"), "{evicted_58}");

    let mut base = healthy_snapshot("ws", 10_000)?;
    base.processes.clear();
    for i in 0_u32..80 {
        base.processes.push(ProcessSample {
            pid: Pid::new(7_000 + i).expect("pid"),
            ppid: 1,
            name: Arc::from(format!("worker-{i:02}")),
            cmdline: Arc::from(format!("/bin/worker-{i:02}")),
            cwd: None,
            session_tag: None,
            cpu_pct: NonNegF32::new(if i == 0 { 15.0 } else { 0.5 }),
            rss: Bytes((8 + u64::from(i)) * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        });
    }
    let mut aged = AppState::new(ThemeKind::Dark);
    for tick in 0_u64..40 {
        let mut frame = base.clone();
        frame.timestamp_ms = 10_000 + tick * 1_000;
        if tick == 39 {
            frame.cpu.total_pct = Percent::new(88.0);
            frame.cpu.psi = Some(PsiMetric::new(Percent::new(45.0), Percent::new(10.0)));
            if let Some(p0) = frame.processes.first_mut() {
                p0.cpu_pct = NonNegF32::new(240.0);
            }
        }
        aged.push_snapshot(frame);
    }
    aged.set_scrub_index(Some(0));
    aged.handle_key(key(KeyCode::Char('p')));
    aged.return_to_live();
    let partial_comp = aged.active_comparison().expect("partial comparison");
    assert!(partial_comp.partial);
    let partial_58 = render_to_string(&aged, 58, 20);
    assert_no_box_corners(&partial_58);
    let expected_lines = partial_comp.lines(1);
    assert!(
        expected_lines.iter().any(|line| line.contains("Partial")),
        "expected partial notice from shared Comparison::lines: {expected_lines:?}"
    );
    for line in expected_lines {
        assert!(
            partial_58.contains(&line),
            "missing shared partial comparison line {line:?} in:\n{partial_58}"
        );
    }
    Ok(())
}

#[test]
fn auto_reason_uses_shared_api_across_breakpoints_and_help_is_discoverable()
-> Result<(), Box<dyn std::error::Error>> {
    let gaming_frames =
        SimCollector::with_scenario(5, SimScenario::GamingStutter).preseed_history(90);
    let mut state = AppState::with_history(gaming_frames, ThemePalette::from_kind(ThemeKind::Dark));

    assert_eq!(state.auto_reason(), None);
    let default_58 = render_to_string(&state, 58, 20);
    assert!(!default_58.contains("Auto:"), "{default_58}");

    assert_eq!(
        state.handle_key(key(KeyCode::Char('2'))),
        LoopAction::Redraw
    );
    let snap = state.active_snapshot().expect("active snapshot");
    let expected_reason = state.lenses.auto_reason(&snap);
    assert_eq!(
        state.auto_reason().as_deref(),
        Some(expected_reason.as_str())
    );
    assert!(expected_reason.contains("Gaming"));

    for (w, h) in [(110, 32), (80, 24), (58, 20)] {
        let rendered = render_to_string(&state, w, h);
        assert_no_box_corners(&rendered);
        assert!(
            rendered.contains(&expected_reason),
            "missing Auto reason {expected_reason:?} at {w}x{h}:\n{rendered}"
        );
    }

    // Auto reason and active spike comparison coexist cleanly at 58x20 without losing footer.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('c'))),
        LoopAction::Redraw
    );
    let auto_comp_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&auto_comp_58);
    assert!(auto_comp_58.contains(&expected_reason), "{auto_comp_58}");
    assert!(auto_comp_58.contains("[q] Quit"), "{auto_comp_58}");

    let mut quiet_snap = healthy_snapshot("ws", 1_000)?;
    for gpu in &mut quiet_snap.gpus {
        gpu.vram_used = Bytes(0);
    }
    for proc in &mut quiet_snap.processes {
        proc.vram = Bytes(0);
        proc.session_tag = None;
    }
    let mut quiet =
        AppState::with_history(vec![quiet_snap], ThemePalette::from_kind(ThemeKind::Dark));
    quiet.handle_key(key(KeyCode::Char('2')));
    let quiet_reason = quiet
        .lenses
        .auto_reason(&quiet.active_snapshot().expect("quiet snap"));
    assert!(quiet_reason.contains("Default"), "{quiet_reason}");
    let quiet_58 = render_to_string(&quiet, 58, 20);
    assert!(quiet_58.contains(&quiet_reason), "{quiet_58}");

    assert_eq!(
        state.handle_key(key(KeyCode::Char('?'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Help);
    let help_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&help_58);
    assert!(help_58.contains("Pin baseline"), "{help_58}");
    assert!(help_58.contains("Compare spike"), "{help_58}");
    assert!(help_58.contains("Preview lenses"), "{help_58}");
    assert_eq!(state.handle_key(key(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Normal);
    Ok(())
}

#[test]
fn lens_switcher_live_previews_custom_layout_with_instant_undo_cancel_and_no_cli_handoff()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut state, original_sel) = preview_test_state()?;

    assert_eq!(
        state.handle_key(key(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::LensSwitcher);

    // Highlight Auto -> live preview displays shared Auto reason with zero CLI handoff.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(state.lens, 0);
    assert!(state.is_previewing_lens());
    let expected_auto = state.lenses.auto_reason_live(&state.history);
    let auto_preview = render_to_string(&state, 110, 32);
    assert_no_box_corners(&auto_preview);
    assert!(!auto_preview.contains("baro lenses"), "{auto_preview}");
    assert!(!auto_preview.contains("--help"), "{auto_preview}");
    assert!(
        auto_preview.contains(&expected_auto),
        "missing shared Auto reason {expected_auto:?} in:\n{auto_preview}"
    );

    // Highlight custom `Net Focus` -> live preview updates ribbon, metrics, column, group, sort, filter.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('j'))),
        LoopAction::Redraw
    );
    assert_eq!(state.lens, 0);
    assert!(state.is_previewing_lens());
    let rows = state.display_workloads();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.first().expect("memory-sorted first").group.label,
        "preview-target-big"
    );

    let custom_full = render_to_string(&state, 110, 32);
    assert_no_box_corners(&custom_full);
    assert!(!custom_full.contains("baro lenses"), "{custom_full}");
    assert!(!custom_full.contains("Pressure ribbon"), "{custom_full}");
    assert!(custom_full.contains("Network"), "{custom_full}");
    assert!(!custom_full.contains("Storage"), "{custom_full}");
    assert!(custom_full.contains("VRAM"), "{custom_full}");
    assert!(custom_full.contains("preview-target-big"), "{custom_full}");

    let custom_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&custom_58);
    assert!(!custom_58.contains("baro lenses"), "{custom_58}");
    assert!(custom_58.contains("Net Focus"), "{custom_58}");
    assert!(custom_58.contains("Network"), "{custom_58}");
    assert!(custom_58.contains("preview-target"), "{custom_58}");

    // Instant undo (`u`) reverts preview and selection while staying in the picker.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('u'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::LensSwitcher);
    assert!(!state.is_previewing_lens());
    assert_eq!(state.display_workloads().len(), 3);
    assert_eq!(
        state.selected_workload().expect("restored sel").group.id,
        original_sel
    );

    // Move back onto custom lens and cancel with Esc -> restores Default and original selection.
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(key(KeyCode::Tab));
    assert!(state.is_previewing_lens());
    assert_eq!(state.handle_key(key(KeyCode::Esc)), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.lens, 0);
    assert_eq!(state.display_workloads().len(), 3);
    assert_eq!(
        state.selected_workload().expect("canceled sel").group.id,
        original_sel
    );
    Ok(())
}

#[test]
fn lens_switcher_preview_preserves_hysteresis_applies_on_enter_and_handles_tiny_viewports()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut state, _) = preview_test_state()?;

    let mut stall_frame = stalled_snapshot("ws", 2_000, 96.0, 20.0)?;
    stall_frame.processes = state.active_snapshot().expect("snap").processes.clone();
    if let Some(p) = stall_frame.processes.first_mut() {
        p.cpu_pct = NonNegF32::new(280.0);
    }
    state.push_snapshot(stall_frame);
    let bucket_before = state.display_workloads().first().expect("first").bucket;

    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(shift_key(KeyCode::BackTab));
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(
        state
            .display_workloads()
            .first()
            .expect("first after")
            .bucket,
        bucket_before
    );
    assert_ne!(bucket_before, AttentionBucket::Pressured);

    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(key(KeyCode::Char('j')));
    assert_eq!(state.handle_key(key(KeyCode::Enter)), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.lenses.label(state.lens), "Net Focus");
    assert_eq!(state.display_workloads().len(), 2);

    state.handle_key(key(KeyCode::Char('v')));
    let tiny = render_to_string(&state, 40, 12);
    assert_no_box_corners(&tiny);
    assert!(!tiny.contains("baro lenses"), "{tiny}");
    Ok(())
}

#[cfg(unix)]
struct DirCleanup(std::path::PathBuf);

#[cfg(unix)]
impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
const PTY_COMPARE_PREVIEW_DRIVER: &str = r#"
import codecs, fcntl, os, pty, re, select, signal, struct, subprocess, sys, termios, time

baro_bin = sys.argv[1]
master, slave = pty.openpty()
ROWS, COLS = 20, 58
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))

cmd = [baro_bin, "--demo", "--demo-scenario", "ml"]

# Fork a tiny session leader that holds the controlling PTY open until after baro exits
# and verifies termios restoration before the session terminates (avoiding macOS vrevoke
# invalidating the slave fd on session-leader exit).
leader_pid = os.fork()
if leader_pid == 0:
    child = None
    stop_requested = False
    def handle_term(_signum, _frame):
        global stop_requested
        stop_requested = True

    signal.signal(signal.SIGTERM, handle_term)
    try:
        os.close(master)
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        initial = termios.tcgetattr(slave)
        child = subprocess.Popen(
            cmd,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            close_fds=True,
        )
        while True:
            rc = child.poll()
            if rc is not None:
                break
            if stop_requested:
                child.kill()
                child.wait(timeout=2)
                os._exit(128 + signal.SIGTERM)
            time.sleep(0.02)
        after = termios.tcgetattr(slave)
        os.close(slave)
        if after != initial:
            sys.stderr.write("terminal settings changed\n")
            sys.stderr.flush()
            os._exit(99)
        os._exit(rc if rc >= 0 else 128 + (-rc))
    except BaseException as exc:
        if child is not None and child.poll() is None:
            try:
                child.kill()
                child.wait(timeout=2)
            except BaseException:
                pass
        sys.stderr.write(f"session leader failed: {exc}\n")
        sys.stderr.flush()
        os._exit(98)

os.close(slave)
slave = None
leader_reaped = False

buf = bytearray()
grid = [[" "] * COLS for _ in range(ROWS)]
row = col = 0
pending = ""
decoder = codecs.getincrementaldecoder("utf-8")("replace")
TOKEN = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])|\x1b[^\[]|\x1b\[[0-9;?]*$|\x1b$|(.)", re.S)

def screen():
    return "\n".join("".join(line) for line in grid)

def check_no_cli_handoff():
    cur = screen()
    if "baro lenses" in cur:
        sys.exit(f"unexpected CLI handoff in rendered screen:\n{cur}")

def feed(chunk):
    global row, col, pending
    buf.extend(chunk)
    text, pending = pending + decoder.decode(chunk), ""
    for token in TOKEN.finditer(text):
        args, command, char = token.groups()
        if command == "H":
            parts = (args or "1;1").split(";")
            row = max(0, int(parts[0] or "1") - 1)
            col = max(0, int(parts[1] if len(parts) > 1 and parts[1] else "1") - 1)
        elif command == "J":
            check_no_cli_handoff()
            mode = int((args or "0").split(";")[0] or "0")
            if mode == 0:
                if row < ROWS:
                    for c in range(min(col, COLS), COLS):
                        grid[row][c] = " "
                for r in range(row + 1, ROWS):
                    grid[r][:] = [" "] * COLS
            elif mode == 1:
                for r in range(0, min(row, ROWS)):
                    grid[r][:] = [" "] * COLS
                if row < ROWS:
                    for c in range(0, min(col + 1, COLS)):
                        grid[row][c] = " "
            elif mode in (2, 3):
                for line in grid:
                    line[:] = [" "] * COLS
        elif command == "K":
            mode = int((args or "0").split(";")[0] or "0")
            if mode == 2:
                check_no_cli_handoff()
            if row < ROWS:
                if mode == 0:
                    for c in range(min(col, COLS), COLS):
                        grid[row][c] = " "
                elif mode == 1:
                    for c in range(0, min(col + 1, COLS)):
                        grid[row][c] = " "
                elif mode == 2:
                    grid[row][:] = [" "] * COLS
        elif command == "C":
            col += int((args or "1").split(";")[0] or "1")
        elif command == "l" and args == "?25":
            check_no_cli_handoff()
        elif char is not None:
            if row < ROWS and col < COLS and char.isprintable():
                grid[row][col] = char
                col += 1
        elif command is None and token.end() == len(text):
            pending = token.group()
    check_no_cli_handoff()

def pump(timeout=0.05):
    r, _, _ = select.select([master], [], [], timeout)
    if not r:
        return False
    try:
        chunk = os.read(master, 4096)
    except OSError:
        return False
    if not chunk:
        return False
    feed(chunk)
    return True

def wait_for(text, shown=True, timeout=15.0):
    deadline = time.monotonic() + timeout
    while (text in screen()) != shown:
        if time.monotonic() > deadline:
            sys.exit(f"timed out waiting for {text!r} shown={shown}:\n{screen()}")
        pump(0.05)

def send(data, text, shown=True):
    os.write(master, data)
    wait_for(text, shown)

def resize(rows, cols):
    global ROWS, COLS, grid, row, col
    ROWS, COLS = rows, cols
    grid = [[" "] * COLS for _ in range(ROWS)]
    row = col = 0
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

def wait_leader_exit(timeout=10.0):
    global leader_reaped
    deadline = time.monotonic() + timeout
    status = None
    while status is None:
        pump(0.05)
        pid, st = os.waitpid(leader_pid, os.WNOHANG)
        if pid == leader_pid:
            leader_reaped = True
            status = st
            break
        if time.monotonic() > deadline:
            sys.exit("timed out waiting for baro session to exit")
    while pump(0.05):
        pass
    if os.WIFEXITED(status):
        return os.WEXITSTATUS(status)
    return 128 + os.WTERMSIG(status)

snapshots = []
def capture():
    snapshots.append(screen())

try:
    wait_for("Quit")
    wait_for("▶")
    capture()

    # 1. Discoverable help at 58x20, then resize down to 38x10 and back
    send(b"?", "Pin baseline")
    wait_for("Compare spike")
    wait_for("Home/End Jump")
    capture()
    resize(10, 38)
    wait_for("PgUp/PgDn Page…")
    send(b"G", "Version")
    capture()
    resize(20, 58)
    wait_for("Home/End Jump")
    send(b"G", "Version")
    capture()
    send(b"\x1b", "Keyboard controls", shown=False)

    # 2. Spike vs preceding healthy comparison shortcut, then clear
    send(b"c", "Healthy ->")
    capture()
    send(b"P", "Healthy ->", shown=False)

    # 3. Auto lens displays shared Auto reason
    send(b"2", "Auto:")
    capture()

    # 4. Open lens switcher, preview custom lens live, undo, cancel, quit
    send(b"v", "Net Preview")
    wait_for("Lenses  Auto (active)")
    capture()
    send(b"j", "Previewing Net Preview")
    capture()
    send(b"u", "Lenses  Auto (active)")
    send(b"\x1b", "[j/k]Prev", shown=False)
    os.write(master, b"q")

    rc = wait_leader_exit(timeout=10.0)
    if b"\x1b[?1049l" not in buf or b"\x1b[?25h" not in buf:
        sys.exit("terminal not restored")
    if re.search(rb"\x1b\[(?:\d+;)*(?:3[0-8]|4[0-8]|9[0-7]|10[0-7])(?:;\d+)*m", buf):
        sys.exit("colour in NO_COLOR mode")
    full_stream = re.sub(rb"\x1b\[[0-9;]*H", b" ", buf)
    full_stream = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", full_stream)
    if b"baro lenses" in full_stream:
        sys.exit("unexpected CLI handoff in full PTY stream")
    sys.stdout.write("\n".join(snapshots))
    sys.exit(rc)
finally:
    if not leader_reaped:
        try:
            os.kill(leader_pid, signal.SIGTERM)
        except OSError:
            pass
        reap_deadline = time.monotonic() + 2.0
        while time.monotonic() < reap_deadline:
            try:
                pid, _ = os.waitpid(leader_pid, os.WNOHANG)
                if pid == leader_pid:
                    leader_reaped = True
                    break
            except OSError:
                leader_reaped = True
                break
            time.sleep(0.02)
    if not leader_reaped:
        try:
            os.killpg(leader_pid, signal.SIGKILL)
        except OSError:
            try:
                os.kill(leader_pid, signal.SIGKILL)
            except OSError:
                pass
        try:
            os.waitpid(leader_pid, 0)
        except OSError:
            pass
    if master is not None:
        try:
            os.close(master)
        except OSError:
            pass
"#;

#[cfg(unix)]
// REASON(2026-12-19): Drives the real `baro` binary inside an isolated 58x20 PTY for black-box TUI E2E verification.
#[expect(clippy::disallowed_types)]
fn run_pty_58_demo(
    sandbox: &std::path::Path,
    lenses_path: &std::path::Path,
) -> std::io::Result<std::process::Output> {
    std::process::Command::new("python3")
        .arg("-c")
        .arg(PTY_COMPARE_PREVIEW_DRIVER)
        .arg(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_CONFIG_HOME", sandbox.join("config"))
        .env("XDG_RUNTIME_DIR", sandbox)
        .env("BARO_HOSTS_PATH", sandbox.join("hosts.json"))
        .env("BARO_LENSES_PATH", lenses_path)
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .output()
}

#[cfg(unix)]
#[test]
fn pty_58_column_compare_auto_reason_and_live_lens_preview()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let sandbox = std::env::temp_dir().join(format!(
        "baro-pty-compare-preview-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&sandbox)?;
    let _cleanup = DirCleanup(sandbox.clone());

    let mut config = LensConfig::default();
    let mut custom = Profile::preset(Lens::General);
    custom.name = String::from("Net Preview");
    custom.ribbon = false;
    custom.metrics = vec![Metric::Network];
    config.profiles.insert(0, custom);
    let book = LensBook::try_from(config)?;
    let lenses_path = sandbox.join("lenses.json");
    fs::write(&lenses_path, serde_json::to_string_pretty(&book)?)?;

    let out = run_pty_58_demo(&sandbox, &lenses_path)?;
    assert!(
        out.status.success(),
        "58-col PTY demo failed ({:?}): {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let screen = String::from_utf8_lossy(&out.stdout);
    assert!(screen.contains("▶"), "no selection in monochrome mode");
    assert!(screen.contains(env!("CARGO_PKG_VERSION")));
    assert!(screen.contains("Version"), "could not reach end of help");
    assert!(screen.contains("Pin baseline"), "missing help in PTY");
    assert!(
        screen.contains("Compare spike"),
        "missing compare help in PTY"
    );
    assert!(
        screen.contains("Healthy ->"),
        "missing shared spike comparison output in PTY"
    );
    assert!(screen.contains("Auto:"), "missing Auto reason in PTY");
    assert!(
        screen.contains("Net Preview"),
        "missing custom lens live preview in PTY"
    );
    assert!(
        !screen.contains("baro lenses"),
        "unexpected CLI handoff in PTY output"
    );
    Ok(())
}

#[test]
fn partial_process_warning_survives_frame_time_on_a_short_terminal() {
    let mut state = AppState::new(ThemeKind::Dark);
    let mut frames = SimCollector::with_scenario(7, SimScenario::GamingStutter).preseed_history(81);
    let mut base = frames.remove(0);
    base.processes.clear();
    state.push_snapshot(base);
    state.push_snapshot(frames.pop().unwrap());
    state.set_scrub_index(Some(0));
    state.handle_key(key(KeyCode::Char('p')));
    state.set_scrub_index(Some(1));
    state.handle_key(key(KeyCode::Char('c')));
    let comparison = state.active_comparison().unwrap();
    assert!(comparison.frame_time_delta_ms.is_some() && comparison.partial);
    for height in 15..=20 {
        let view = render_to_string(&state, 58, height);
        assert!(view.contains("Partial"), "{view}");
    }
}

#[test]
fn debug_state_notice_and_comparison_both_fit_at_45x20_with_inspector_open() {
    let frames = SimCollector::with_scenario(5, SimScenario::GamingStutter).preseed_history(90);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    let gaming = state
        .lenses
        .visible()
        .position(|name| name == "Gaming")
        .expect("Gaming lens");
    state.set_lens(gaming);
    state.handle_key(key(KeyCode::Char('c')));
    state.inspector_open = true;
    let label = state
        .active_comparison()
        .and_then(|comparison| comparison.baseline_period)
        .expect("comparison baseline")
        .label();
    state.debug_state_notice = Some(String::from("Debug state write failed"));

    let view = render_to_string(&state, 45, 20);
    assert_no_box_corners(&view);
    for expected in [
        label.as_str(),
        "Debug state write failed",
        "Inspector:",
        "Workload",
        "[q] Quit",
    ] {
        assert!(view.contains(expected), "missing {expected:?}:\n{view}");
    }
}

#[test]
fn training_pair_stays_on_its_host_while_reconnecting() -> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::new(7);
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("training")?, PeerStatus::Local),
            (HostId::new("other")?, PeerStatus::Local),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_demo_mode(true);
    state.push_peer_backfill(0, sim.preseed_history(120));
    assert!(
        render_to_string(&state, 58, 24)
            .lines()
            .next()
            .unwrap()
            .contains("Demo")
    );
    state.handle_key(key(KeyCode::Char('c')));
    let report = state.active_comparison().expect("training incident");
    let comparison = render_to_string(&state, 58, 24);
    assert!(comparison.lines().next().unwrap().contains("training"));
    assert!(comparison.contains("Host linux-ml"), "{comparison}");
    assert_eq!(
        (report.before_ms, report.after_ms),
        (1_765_320_066_000, 1_765_320_080_000)
    );
    assert_eq!(
        report.workloads.first().expect("training workload").id,
        "tree:1010:train_eval.py"
    );
    state.handle_key(key(KeyCode::Enter));
    state.handle_key(key(KeyCode::Tab));
    assert!(!state.inspector_open);
    state.set_peer_status(0, PeerStatus::Reconnecting { last_error: None });
    state.handle_key(key(KeyCode::Tab));
    assert!(state.inspector_open);
    assert_eq!(
        state.selected_workload().unwrap().group.id,
        report.workloads.first().expect("training workload").id
    );
    assert_eq!(
        serde_json::to_value(state.active_comparison().unwrap())?,
        serde_json::to_value(report)?
    );
    for width in [45, 58, 82, 116] {
        let screen = render_to_string(&state, width, 24);
        let header = screen.lines().next().unwrap();
        assert!(
            header.contains("Stale") && !header.contains("Live"),
            "{header}"
        );
    }
    Ok(())
}

#[test]
fn an_empty_reconnect_waits_for_data_before_marking_the_host_live() {
    let mut sim = SimCollector::new(7);
    let mut state = AppState::with_history(
        sim.preseed_history(2),
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.set_peer_status(0, PeerStatus::Reconnecting { last_error: None });
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: Vec::new(),
        status: PeerStatus::Local,
    });
    let cached = render_to_string(&state, 58, 24);
    assert!(cached.lines().next().unwrap().contains("Stale"), "{cached}");
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: 0,
        snapshot: Box::new(sim.collect().unwrap()),
        status: PeerStatus::Local,
    });
    let fresh = render_to_string(&state, 58, 24);
    assert!(fresh.lines().next().unwrap().contains("Live"), "{fresh}");
}

#[test]
fn a_pinned_endpoint_stops_at_the_last_sample_and_expires_explicitly() {
    let mut sim = SimCollector::new(7);
    let mut state = AppState::new(ThemeKind::Dark);
    state.history = HistoryStore::new(NonZeroUsize::new(3).unwrap());
    for frame in sim.preseed_history(2) {
        state.push_snapshot(frame);
    }
    for ch in ['[', 'p', ']'] {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    let pair = state.active_comparison().unwrap();
    state.push_snapshot(sim.collect().unwrap());
    assert_eq!(state.active_comparison().unwrap().after_ms, pair.after_ms);
    for _ in 0..2 {
        state.push_snapshot(sim.collect().unwrap());
    }
    let expired = render_to_string(&state, 58, 24);
    assert!(
        expired.contains("expired") && expired.contains("[l]"),
        "{expired}"
    );
    assert!(state.active_snapshot().is_none());
    state.handle_key(key(KeyCode::Char('l')));
    assert!(state.active_snapshot().is_some());
}

#[test]
fn auto_holds_lens_while_inspecting_and_decouples_tui_peer_ambient_health() {
    let mut config = baro_core::profiles::LensConfig::default();
    let compute = config
        .profiles
        .iter_mut()
        .find(|p| p.base == Lens::MlCompute)
        .expect("compute profile");
    compute.memory_warning = 25;
    let book = LensBook::try_from(config).expect("valid lens book");

    let mut state = AppState::new(ThemeKind::Dark).with_lenses(book);
    state.set_lens(1);

    let mut compute_snap = SimCollector::new(7).collect().expect("sim");
    compute_snap.frame = None;
    compute_snap.memory.psi = None;
    compute_snap.memory.pressure_pct = baro_core::types::Percent::new(30.0);
    let mut quiet = compute_snap.clone();
    quiet.gpus.clear();
    quiet.processes.clear();
    for i in 0..3 {
        let mut s = quiet.clone();
        s.timestamp_ms += i * 1000;
        state.push_snapshot(s);
    }
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");

    // Open inspector: Auto holds Default even after 3 consecutive Compute samples.
    state.inspector_open = true;
    for i in 3..6 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_snapshot(s);
    }
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");
    let held_screen = render_to_string(&state, 100, 28);
    assert!(
        held_screen.contains("Auto suggests Compute (held while inspecting)"),
        "expected held-auto suggestion in TUI render:\n{held_screen}"
    );

    // Close inspector with Esc: Auto immediately applies the Compute transition.
    state.handle_key(key(KeyCode::Esc));
    assert!(!state.inspector_open);
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Compute)");

    // Host-level ambient peer health stays decoupled from Compute's custom 25% memory_warning.
    assert_eq!(
        state.peer_summaries().first().expect("local peer").health,
        baro_core::types::HealthState::Healthy
    );
}

#[test]
fn tui_auto_hold_syncs_after_host_switch_and_backfill() {
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("host-a").expect("a"), PeerStatus::Local),
            (HostId::new("host-b").expect("b"), PeerStatus::Local),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.set_lens(1);

    let mut compute_snap = SimCollector::new(7).collect().expect("sim");
    compute_snap.frame = None;
    compute_snap.memory.psi = None;
    let mut quiet = compute_snap.clone();
    quiet.gpus.clear();
    quiet.processes.clear();
    for i in 0..3 {
        let mut s = quiet.clone();
        s.timestamp_ms += i * 1000;
        state.push_peer_snapshot(0, s);
    }
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");

    // Switch to host B, let host A advance to Compute in background, switch back, open inspector.
    state.switch_host(1);
    for i in 3..6 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_peer_snapshot(0, s);
    }
    state.switch_host(0);
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Compute)");
    state.inspector_open = true;
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Compute)");

    // Close inspector, backfill quiet samples, reopen inspector before next tick -> holds Default.
    state.handle_key(key(KeyCode::Esc));
    let backfill: Vec<_> = (6..9)
        .map(|i| {
            let mut s = quiet.clone();
            s.timestamp_ms += i * 1000;
            s
        })
        .collect();
    state.push_peer_backfill(0, backfill);
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");
    state.inspector_open = true;
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");
}

#[test]
fn tui_compare_clearing_pin_with_no_spike_releases_held_auto_lens_and_reprojects() {
    let mut config = baro_core::profiles::LensConfig::default();
    let compute = config
        .profiles
        .iter_mut()
        .find(|p| p.base == Lens::MlCompute)
        .expect("compute profile");
    compute.filter = String::from("no-matching-compute-workload");
    let book = LensBook::try_from(config).expect("valid lens book");

    let mut state = AppState::new(ThemeKind::Dark).with_lenses(book);
    state.set_lens(1);

    // Build healthy snapshots with no spikes in history so `c` clears the pin and stays live.
    let mut compute_snap = healthy_snapshot("local", 1_000).expect("healthy");
    for gpu in &mut compute_snap.gpus {
        gpu.busy_pct = Percent::new(65.0);
    }
    let mut quiet = healthy_snapshot("local", 1_000).expect("healthy");
    quiet.gpus.clear();
    for proc in &mut quiet.processes {
        proc.vram = baro_core::types::Bytes(0);
        proc.session_tag = None;
    }

    for i in 0..3 {
        let mut s = quiet.clone();
        s.timestamp_ms += i * 1000;
        state.push_snapshot(s);
    }
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");
    assert_ne!(state.display_workloads().len(), 0);

    // Pin a baseline with `p`, let Auto's live target move to Compute while held on Default.
    state.handle_key(key(KeyCode::Char('p')));
    assert!(state.pinned_baseline().is_some());
    for i in 3..6 {
        let mut s = compute_snap.clone();
        s.timestamp_ms += i * 1000;
        state.push_snapshot(s);
    }
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Default)");
    assert_ne!(state.display_workloads().len(), 0);

    // Press `c` with no spike in history: clears pin, immediately releases Auto hold,
    // reprojects workloads to Compute's filter, and opening inspector holds Compute (not Default).
    state.handle_key(key(KeyCode::Char('c')));
    assert!(state.pinned_baseline().is_none());
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Compute)");
    assert_eq!(
        state.display_workloads().len(),
        0,
        "expected Compute filter to reproject rows immediately after compare cleared pin"
    );
    state.inspector_open = true;
    assert_eq!(state.evaluated().expect("eval").label, "Auto (Compute)");
}
