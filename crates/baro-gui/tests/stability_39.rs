#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Instant;

use baro_core::collector::Collector as _;
use baro_core::comparison;
use baro_core::hosts::PeerStatus;
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkTracker};
use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    AttentionBucket, Bytes, FrameMetrics, HealthState, HostId, Lens, Millis, NonNegF32, Percent,
    Pid, ProcessSample, PsiMetric, SystemSnapshot, Watts,
};
use baro_gui::actions::GuiAction;
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, build_subsystem_rows, network_context_slots_for_budget,
};
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, Pixels, Size, TestAppContext, VisualTestContext,
    point, px, size,
};

type TestResult<T = ()> = Result<T, String>;

const GUI_SIZES: [(f32, f32); 2] = [(1120.0, 510.0), (1120.0, 700.0)];

const CHROME_SELECTORS: [&str; 13] = [
    "baro-toolbar",
    "toggle-rail-btn",
    "manage-btn",
    "open-palette-btn",
    "open-prefs-btn",
    "open-report-btn",
    "baro-host-header",
    "baro-health-strip",
    "baro-action-pin",
    "baro-action-compare",
    "baro-action-investigate",
    "baro-action-preview",
    "baro-action-start",
];

const RIBBON_SELECTORS: [&str; 5] = [
    "baro-ribbon-section",
    "baro-ribbon-label",
    "baro-ribbon-canvas",
    "jump-spike-btn",
    "pause-ribbon-btn",
];

const SUBSYS_ROW_SELECTORS: [&str; 6] = [
    "baro-subsys-row-0",
    "baro-subsys-row-1",
    "baro-subsys-row-2",
    "baro-subsys-row-3",
    "baro-subsys-row-4",
    "baro-subsys-row-5",
];

const SUBSYS_READING_SELECTORS: [&str; 6] = [
    "baro-subsys-reading-0",
    "baro-subsys-reading-1",
    "baro-subsys-reading-2",
    "baro-subsys-reading-3",
    "baro-subsys-reading-4",
    "baro-subsys-reading-5",
];

fn mount_gui(
    state: GuiState,
    viewport: Size<Pixels>,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let sim = SimCollector::with_scenario(17, SimScenario::MlDataloader);
    let source = TelemetrySource::DemoSingle {
        sim,
        tick_ms: 60_000,
        last_tick: Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(viewport, |window, cx| {
        BaroGuiView::new(state, source, window, cx)
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

fn close_gui(mut vcx: VisualTestContext) {
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
}

fn push_frame(
    view: &Entity<BaroGuiView>,
    vcx: &mut VisualTestContext,
    snap: SystemSnapshot,
) -> TestResult {
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.push_local_snapshot(snap);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    Ok(())
}

fn fixture_snapshot(ts_ms: u64) -> TestResult<SystemSnapshot> {
    let mut snap = SimCollector::with_scenario(23, SimScenario::MlDataloader)
        .collect()
        .map_err(|err| err.to_string())?;
    snap.timestamp_ms = ts_ms;
    snap.host.id = HostId::new("desktop-node-01").map_err(|err| err.to_string())?;
    snap.cpu.total_pct = Percent::new(8.0);
    snap.cpu.psi = Some(PsiMetric::new(Percent::new(1.0), Percent::ZERO));
    snap.cpu.irq_psi = None;
    snap.cpu.power_w = Some(Watts::new(28.0));
    snap.memory.used_pct = Percent::new(42.0);
    snap.memory.pressure_pct = Percent::new(6.0);
    snap.memory.psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.storage.busy_pct = Percent::new(5.0);
    snap.storage.await_ms = Millis::new(1.1);
    snap.storage.psi = Some(PsiMetric::new(Percent::ZERO, Percent::ZERO));
    snap.network.recv_bytes_per_sec = 0;
    snap.network.send_bytes_per_sec = 0;
    snap.network.drops_per_sec = 0;
    snap.network.errs_per_sec = 0;
    snap.network.evidence = None;
    snap.frame = None;
    for gpu in &mut snap.gpus {
        gpu.busy_pct = Percent::new(12.0);
        gpu.throttled = false;
    }
    snap.processes = vec![
        ProcessSample {
            pid: Pid::new(3001).ok_or("pid 3001")?,
            ppid: 1,
            name: Arc::from("训练任务_超长名称_trainer"),
            cmdline: Arc::from("python train.py --batch 64"),
            cwd: Some(Arc::from("/home/matt/repos/baro/ml")),
            session_tag: Some(Arc::from("baro:Trainer")),
            cpu_pct: NonNegF32::new(52.0),
            rss: Bytes(2 * 1_073_741_824),
            vram: Bytes(4 * 1_073_741_824),
            io_bytes_per_sec: 16 * 1_048_576,
        },
        ProcessSample {
            pid: Pid::new(3002).ok_or("pid 3002")?,
            ppid: 1,
            name: Arc::from("indexer-worker"),
            cmdline: Arc::from("indexer --watch"),
            cwd: Some(Arc::from("/home/matt/repos/latis")),
            session_tag: Some(Arc::from("baro:Indexer")),
            cpu_pct: NonNegF32::new(49.5),
            rss: Bytes(1_073_741_824),
            vram: Bytes(1_073_741_824),
            io_bytes_per_sec: 8 * 1_048_576,
        },
        ProcessSample {
            pid: Pid::new(3003).ok_or("pid 3003")?,
            ppid: 1,
            name: Arc::from("bg-helper"),
            cmdline: Arc::from("bg-helper"),
            cwd: Some(Arc::from("/tmp")),
            session_tag: None,
            cpu_pct: NonNegF32::new(0.5),
            rss: Bytes(48 * 1_048_576),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
    ];
    Ok(snap)
}

fn capture_bounds(
    vcx: &mut VisualTestContext,
    selectors: &[&'static str],
) -> TestResult<Vec<(&'static str, Bounds<Pixels>)>> {
    selectors
        .iter()
        .map(|&sel| {
            let bounds = vcx
                .debug_bounds(sel)
                .ok_or_else(|| format!("missing expected selector {sel}"))?;
            Ok((sel, bounds))
        })
        .collect()
}

fn assert_bounds_unchanged(
    vcx: &mut VisualTestContext,
    expected: &[(&'static str, Bounds<Pixels>)],
    context: &str,
) -> TestResult {
    for &(sel, prev) in expected {
        let cur = vcx
            .debug_bounds(sel)
            .ok_or_else(|| format!("selector {sel} vanished during {context}"))?;
        assert_eq!(
            cur.origin, prev.origin,
            "{sel} origin moved during {context}"
        );
        assert_eq!(cur.size, prev.size, "{sel} size changed during {context}");
    }
    Ok(())
}

fn gui_lens_transition_frames() -> TestResult<[SystemSnapshot; 4]> {
    let f0 = fixture_snapshot(100_000)?;
    let mut f1 = fixture_snapshot(101_000)?;
    f1.cpu.total_pct = Percent::new(100.0);
    f1.memory.used_pct = Percent::new(98.0);
    f1.network.recv_bytes_per_sec = 900 * 1_048_576;
    f1.network.send_bytes_per_sec = 123 * 1_048_576;
    f1.network.drops_per_sec = 7;
    f1.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(104.2),
        gpu_busy_ms: Millis::new(22.0),
        one_pct_low_fps: NonNegF32::new(18.0),
        target_name: String::from("cyberpunk.exe"),
    });

    let mut f2 = f1.clone();
    f2.timestamp_ms = 102_000;
    f2.memory.pressure_pct = Percent::new(86.0);
    f2.cpu.psi = Some(PsiMetric::new(Percent::new(50.0), Percent::new(12.0)));
    f2.storage.busy_pct = Percent::new(96.0);
    f2.storage.await_ms = Millis::new(58.0);
    f2.network.recv_bytes_per_sec = 12 * 1_073_741_824;
    f2.network.send_bytes_per_sec = 536_870_912;

    let mut f3 = fixture_snapshot(103_000)?;
    f3.cpu.total_pct = Percent::new(2.0);
    f3.memory.used_pct = Percent::new(9.0);
    f3.network.recv_bytes_per_sec = 512;
    Ok([f0, f1, f2, f3])
}

fn verify_gui_lens_at_size(
    book: &LensBook,
    lens_name: &str,
    expect_ribbon: bool,
    expected_sub_rows: usize,
    frames: &[SystemSnapshot; 4],
    viewport: (f32, f32),
) -> TestResult {
    let (w, h) = viewport;
    let lens_idx = book
        .visible()
        .position(|name| name == lens_name)
        .ok_or_else(|| format!("missing expected lens {lens_name}"))?;
    let mut state =
        GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book.clone());
    state.set_lens(lens_idx);
    state.push_local_snapshot(frames.first().ok_or("f0")?.clone());

    let (view, mut vcx) = mount_gui(state, size(px(w), px(h))).map_err(|err| format!("{err:?}"))?;
    let mut selectors: Vec<&'static str> = CHROME_SELECTORS.to_vec();
    if expect_ribbon {
        selectors.extend(RIBBON_SELECTORS);
    } else {
        assert!(vcx.debug_bounds("baro-ribbon-canvas").is_none());
    }
    for idx in 0..expected_sub_rows {
        selectors.push(*SUBSYS_ROW_SELECTORS.get(idx).ok_or("row sel")?);
        selectors.push(*SUBSYS_READING_SELECTORS.get(idx).ok_or("reading sel")?);
    }
    selectors.push("baro-workloads-header");

    let baseline = capture_bounds(&mut vcx, &selectors)?;
    let host_hdr = vcx.debug_bounds("baro-host-header").ok_or("host header")?;
    let wl_hdr = vcx
        .debug_bounds("baro-workloads-header")
        .ok_or("workloads header")?;
    assert!(host_hdr.origin.y < wl_hdr.origin.y);
    if expect_ribbon {
        let ribbon_sec = vcx
            .debug_bounds("baro-ribbon-section")
            .ok_or("ribbon section")?;
        assert!(host_hdr.origin.y < ribbon_sec.origin.y);
        assert!(ribbon_sec.origin.y < wl_hdr.origin.y);
    }
    for (step, sample) in frames.iter().skip(1).enumerate() {
        push_frame(&view, &mut vcx, sample.clone())?;
        assert_bounds_unchanged(
            &mut vcx,
            &baseline,
            &format!("{lens_name} {w}x{h} step {step}"),
        )?;
    }
    if expect_ribbon {
        let peak_btn = vcx.debug_bounds("jump-spike-btn").ok_or("peak spike btn")?;
        assert!(peak_btn.bottom() <= px(h));
        vcx.simulate_click(peak_btn.center(), Modifiers::none());
        assert!(vcx.read_entity(&view, |v, _| v.state.is_scrubbed()));
        vcx.simulate_keystrokes("space");
    }
    if h >= 700.0 {
        let row0 = vcx.debug_bounds("baro-workload-row-0").ok_or("row 0")?;
        assert!(row0.bottom() <= px(h));
        let expected_id = vcx
            .read_entity(&view, |v, _| {
                v.state
                    .visible_workloads()
                    .iter_all()
                    .next()
                    .map(|row| row.group.id.clone())
            })
            .ok_or("first visible workload")?;
        vcx.simulate_click(row0.center(), Modifiers::none());
        let (open, selected) = vcx.read_entity(&view, |v, _| {
            (v.state.inspector_open, v.state.selected_workload_id.clone())
        });
        assert!(open);
        assert_eq!(selected.as_deref(), Some(expected_id.as_str()));
    }
    close_gui(vcx);
    Ok(())
}

#[test]
fn non_default_lenses_keep_toolbar_ribbon_actions_and_readings_fixed_at_short_and_ordinary_sizes()
-> TestResult {
    let mut config = LensConfig::default();
    let mut custom_no_ribbon = Profile::preset(Lens::General);
    custom_no_ribbon.name = String::from("Quiet Memory");
    custom_no_ribbon.ribbon = false;
    custom_no_ribbon.column = ExtraWorkloadColumn::Vram;
    custom_no_ribbon.sort = SortBy::Memory;
    custom_no_ribbon.memory_warning = 45;
    config.profiles.push(custom_no_ribbon);
    let book = LensBook::try_from(config)?;
    let frames = gui_lens_transition_frames()?;
    let lenses = [
        ("Auto", true, 5_usize),
        ("Development", true, 5),
        ("Compute", true, 5),
        ("Gaming", true, 6),
        ("Server", true, 4),
        ("Quiet Memory", false, 5),
    ];

    for viewport in GUI_SIZES {
        for (lens_name, expect_ribbon, expected_sub_rows) in lenses {
            verify_gui_lens_at_size(
                &book,
                lens_name,
                expect_ribbon,
                expected_sub_rows,
                &frames,
                viewport,
            )?;
        }
    }
    Ok(())
}

#[test]
fn disappearing_and_reordering_workloads_preserve_selection_and_inspector() -> TestResult {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.push_local_snapshot(fixture_snapshot(200_000)?);
    let (view, mut vcx) =
        mount_gui(state, size(px(1120.0), px(700.0))).map_err(|err| format!("{err:?}"))?;

    vcx.simulate_keystrokes("j j");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.selected_workload_id.clone()),
        Some(String::from("session:baro:Indexer"))
    );
    assert!(!vcx.read_entity(&view, |v, _| v.state.inspector_open));

    // Workload disappears while inspector is CLOSED -> must not silently clear or retarget to row 0.
    let mut f1 = fixture_snapshot(201_000)?;
    f1.processes.retain(|p| p.pid.get() != 3002);
    push_frame(&view, &mut vcx, f1)?;
    let (sel_after_vanish, active_sel) = vcx.read_entity(&view, |v, _| {
        (
            v.state.selected_workload_id.clone(),
            v.state
                .active_view()
                .selected_workload
                .map(|w| w.group.id.clone()),
        )
    });
    assert_eq!(sel_after_vanish.as_deref(), Some("session:baro:Indexer"));
    assert_eq!(active_sel, None);

    // Pressing Enter explains unavailability rather than silently opening Trainer.
    vcx.simulate_keystrokes("enter");
    assert!(vcx.read_entity(&view, |v, _| v.state.inspector_open));
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_some());

    // Navigating an empty workload list must not clear selection or let the inspector adopt an
    // unrelated workload when processes return.
    let mut empty_snap = fixture_snapshot(201_500)?;
    empty_snap.processes.clear();
    push_frame(&view, &mut vcx, empty_snap)?;
    vcx.simulate_keystrokes("j k");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.selected_workload_id.clone()),
        Some(String::from("session:baro:Indexer"))
    );
    let mut unrelated = fixture_snapshot(201_800)?;
    unrelated.processes.retain(|p| p.pid.get() == 3003);
    push_frame(&view, &mut vcx, unrelated)?;
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.selected_workload_id.clone()),
        Some(String::from("session:baro:Indexer"))
    );
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_some());

    // Workload reappears and overtakes Trainer on sustained CPU rise -> inspector restores Indexer.
    let mut f2 = fixture_snapshot(202_000)?;
    f2.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);
    f2.processes.get_mut(1).ok_or("p1")?.cpu_pct = NonNegF32::new(150.0);
    push_frame(&view, &mut vcx, f2.clone())?;
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_none());
    assert_eq!(
        vcx.read_entity(&view, |v, _| {
            v.state
                .active_view()
                .selected_workload
                .map(|w| w.group.id.clone())
        }),
        Some(String::from("session:baro:Indexer"))
    );

    let mut f3 = f2;
    f3.timestamp_ms = 203_000;
    push_frame(&view, &mut vcx, f3)?;
    let first_id = vcx
        .read_entity(&view, |v, _| {
            v.state
                .active_view()
                .workloads
                .first()
                .map(|row| row.group.id.clone())
        })
        .ok_or("promoted")?;
    assert_eq!(first_id, "session:baro:Indexer");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.selected_workload_id.clone()),
        Some(String::from("session:baro:Indexer"))
    );
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_unavailable_inspector_distinguishes_lens_hiding_compacted_history_and_absence() -> TestResult
{
    let mut config = LensConfig::default();
    let mut proc_lens = Profile::preset(Lens::General);
    proc_lens.name = String::from("Per Process");
    proc_lens.grouping = Grouping::Process;
    config.profiles.push(proc_lens);
    let book = LensBook::try_from(config)?;
    let proc_idx = book
        .visible()
        .position(|name| name == "Per Process")
        .ok_or("proc lens")?;

    let mut compacted = fixture_snapshot(205_000)?;
    compacted.processes.retain(|p| p.pid.get() != 3002);
    compacted.compacted_omitted_procs = 9;
    let recent = fixture_snapshot(206_000)?;

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book);
    state.push_local_snapshot(compacted);
    state.push_local_snapshot(recent);
    let (view, mut vcx) =
        mount_gui(state, size(px(1120.0), px(700.0))).map_err(|err| format!("{err:?}"))?;

    vcx.simulate_keystrokes("j j enter");
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_none());

    // Regrouping hides Indexer while PID 3002 is still present in the sample.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.set_lens(proc_idx);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_some());
    vcx.read_entity(&view, |v, _| {
        let active = v.state.active_view();
        assert_eq!(
            v.unavailable_inspector_message(&active),
            "Selected workload is hidden or regrouped by the current lens."
        );
    });

    // Scrubbing to compacted aged history reports partial/compacted retention, not absence.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.set_lens(0);
            gui.state.scrub_to_ratio(0.0);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_some());
    vcx.read_entity(&view, |v, _| {
        let active = v.state.active_view();
        assert_eq!(
            v.unavailable_inspector_message(&active),
            "Selected workload is not retained in this compacted sample."
        );
    });

    // Returning to live and genuinely removing PID 3002 reports sample unavailability.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.return_to_live();
            cx.notify();
        });
    });
    let mut absent = fixture_snapshot(207_000)?;
    absent.processes.retain(|p| p.pid.get() != 3002);
    push_frame(&view, &mut vcx, absent)?;
    assert!(vcx.debug_bounds("baro-inspector-unavailable").is_some());
    vcx.read_entity(&view, |v, _| {
        let active = v.state.active_view();
        assert_eq!(
            v.unavailable_inspector_message(&active),
            "Selected workload unavailable at this sample."
        );
    });
    close_gui(vcx);
    Ok(())
}

fn read_lens_and_first_bucket(
    vcx: &VisualTestContext,
    view: &Entity<BaroGuiView>,
) -> TestResult<(usize, String, AttentionBucket)> {
    vcx.read_entity(view, |v, _| {
        let active = v.state.active_view();
        let label = active.evaluated.as_ref().ok_or("eval")?.label.clone();
        let bucket = active.workloads.first().ok_or("first row")?.bucket;
        Ok((v.state.lens, label, bucket))
    })
}

#[test]
fn gui_live_preview_matches_accepted_attention_buckets_without_jumping() -> TestResult {
    let mut config = LensConfig::default();
    let mut mem_sort = Profile::preset(Lens::General);
    mem_sort.name = String::from("Memory Sort");
    mem_sort.sort = SortBy::Memory;
    config.profiles.push(mem_sort);
    let book = LensBook::try_from(config)?;
    let mem_idx = book
        .visible()
        .position(|name| name == "Memory Sort")
        .ok_or("mem sort")?;

    let mut idle = fixture_snapshot(270_000)?;
    idle.memory.pressure_pct = Percent::new(20.0);
    idle.processes.truncate(1);
    let p0 = idle.processes.first_mut().ok_or("p0")?;
    p0.cpu_pct = NonNegF32::new(1.0);
    p0.rss = Bytes(32 * 1_048_576);
    p0.vram = Bytes(0);
    p0.io_bytes_per_sec = 0;

    let mut spike = idle.clone();
    spike.timestamp_ms = 271_000;
    spike.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);

    let mut state =
        GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book.clone());
    state.push_local_snapshot(idle.clone());
    state.push_local_snapshot(spike.clone());
    let (view, mut vcx) =
        mount_gui(state, size(px(1120.0), px(700.0))).map_err(|err| format!("{err:?}"))?;

    // Single-tick CPU spike stays Idle under live hysteresis during preview AND after Enter.
    assert_eq!(mem_idx, 6);
    assert_eq!(
        read_lens_and_first_bucket(&vcx, &view)?,
        (0, String::from("Default"), AttentionBucket::Idle)
    );
    vcx.simulate_keystrokes("v");
    let choice = vcx
        .debug_bounds("baro-lens-choice-6")
        .ok_or("mounted Memory Sort choice")?;
    vcx.simulate_click(choice.center(), Modifiers::none());
    assert!(vcx.debug_bounds("baro-lens-choice-6").is_some());
    assert_eq!(
        read_lens_and_first_bucket(&vcx, &view)?,
        (mem_idx, String::from("Memory Sort"), AttentionBucket::Idle)
    );

    vcx.simulate_keystrokes("enter");
    assert!(vcx.debug_bounds("baro-lens-choice-6").is_none());
    assert_eq!(
        read_lens_and_first_bucket(&vcx, &view)?,
        (mem_idx, String::from("Memory Sort"), AttentionBucket::Idle)
    );
    close_gui(vcx);

    // Cancel path leaves live stabilizer unmutated so tick 2 promotes cleanly to Active.
    let mut cancel_state =
        GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book);
    cancel_state.push_local_snapshot(idle);
    cancel_state.push_local_snapshot(spike.clone());
    cancel_state.apply_action(GuiAction::PreviewLenses);
    cancel_state.set_lens(mem_idx);
    let cancel_active = cancel_state.active_view();
    assert_eq!(
        cancel_active.evaluated.as_ref().ok_or("eval")?.label,
        "Memory Sort"
    );
    assert_eq!(
        cancel_active.workloads.first().ok_or("row")?.bucket,
        AttentionBucket::Idle
    );
    cancel_state.dismiss_panel();
    assert_eq!(cancel_state.lens, 0);
    let mut sustained = spike;
    sustained.timestamp_ms = 272_000;
    cancel_state.push_local_snapshot(sustained);
    assert_eq!(
        cancel_state
            .active_view()
            .workloads
            .first()
            .ok_or("promoted")?
            .bucket,
        AttentionBucket::Active
    );
    Ok(())
}

fn overflowing_scroll_snapshot(ts_ms: u64, host_id: &str) -> TestResult<SystemSnapshot> {
    let mut snap = fixture_snapshot(ts_ms)?;
    snap.host.id = HostId::new(host_id).map_err(|err| err.to_string())?;
    for extra in 0..8_u32 {
        let pid = 4100 + extra;
        snap.processes.push(ProcessSample {
            pid: Pid::new(pid).ok_or("extra pid")?,
            ppid: 1,
            name: Arc::from(format!("worker-{extra}")),
            cmdline: Arc::from(format!("worker-{extra} --serve")),
            cwd: Some(Arc::from(format!("/srv/worker-{extra}"))),
            session_tag: None,
            cpu_pct: NonNegF32::new(18.0),
            rss: Bytes(256 * 1_048_576),
            vram: Bytes(0),
            io_bytes_per_sec: 1_048_576,
        });
    }
    Ok(snap)
}

#[test]
fn per_host_workspace_scroll_survives_refreshes_and_host_switches_at_short_height() -> TestResult {
    let mut state = GuiState::with_peers(
        vec![
            (
                HostId::new("desktop-node-01").map_err(|err| err.to_string())?,
                PeerStatus::Local,
            ),
            (
                HostId::new("peer-node-02").map_err(|err| err.to_string())?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(3),
                },
            ),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    state.push_peer_snapshot(0, overflowing_scroll_snapshot(200_000, "desktop-node-01")?);
    state.push_peer_snapshot(1, overflowing_scroll_snapshot(200_000, "peer-node-02")?);

    let (view, mut vcx) =
        mount_gui(state, size(px(1120.0), px(510.0))).map_err(|err| format!("{err:?}"))?;
    let row0_before = vcx
        .debug_bounds("baro-workload-row-0")
        .ok_or("row 0 before scroll")?
        .origin
        .y;
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            let handle = gui.active_workspace_scroll_handle();
            handle.set_offset(point(px(0.0), px(-90.0)));
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    let row0_scrolled = vcx
        .debug_bounds("baro-workload-row-0")
        .ok_or("row 0 after scroll")?
        .origin
        .y;
    assert!(
        row0_scrolled < row0_before,
        "expected rendered workload row to move upward on scroll ({row0_scrolled:?} vs {row0_before:?})"
    );

    push_frame(
        &view,
        &mut vcx,
        overflowing_scroll_snapshot(204_000, "desktop-node-01")?,
    )?;
    let row0_after_refresh = vcx
        .debug_bounds("baro-workload-row-0")
        .ok_or("row 0 after refresh")?
        .origin
        .y;
    assert_eq!(row0_after_refresh, row0_scrolled);

    vcx.simulate_keystrokes("h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_host_index()),
        1
    );
    let peer_row0_y = vcx
        .debug_bounds("baro-workload-row-0")
        .ok_or("peer row 0")?
        .origin
        .y;
    assert_eq!(peer_row0_y, row0_before);

    vcx.simulate_keystrokes("h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_host_index()),
        0
    );
    let restored_row0_y = vcx
        .debug_bounds("baro-workload-row-0")
        .ok_or("restored row 0")?
        .origin
        .y;
    assert_eq!(restored_row0_y, row0_scrolled);
    close_gui(vcx);
    Ok(())
}

#[test]
fn canceled_gui_lens_preview_preserves_same_timestamp_order_and_hysteresis() -> TestResult {
    let mut config = LensConfig::default();
    let mut mem_lens = Profile::preset(Lens::General);
    mem_lens.name = String::from("Strict Memory Preview");
    mem_lens.sort = SortBy::Memory;
    mem_lens.memory_warning = 15;
    config.profiles.push(mem_lens);
    let book = LensBook::try_from(config)?;
    let mem_idx = book
        .visible()
        .position(|name| name == "Strict Memory Preview")
        .ok_or("mem lens")?;

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book);
    state.push_local_snapshot(fixture_snapshot(250_000)?);
    assert_eq!(
        state
            .active_view()
            .workloads
            .first()
            .map(|w| w.group.id.as_str()),
        Some("session:baro:Trainer")
    );

    // Single-tick spike on Indexer must hold Trainer first until sustained on a second tick.
    let mut spike = fixture_snapshot(251_000)?;
    spike.processes.first_mut().ok_or("p0")?.cpu_pct = NonNegF32::new(40.0);
    spike.processes.get_mut(1).ok_or("p1")?.cpu_pct = NonNegF32::new(160.0);
    state.push_local_snapshot(spike.clone());
    let order_before_preview: Vec<String> = state
        .active_view()
        .workloads
        .iter()
        .map(|w| w.group.id.clone())
        .collect();
    assert_eq!(
        order_before_preview.first().map(String::as_str),
        Some("session:baro:Trainer")
    );

    // Open preview, inspect another lens, and cancel: same-timestamp order must stay identical.
    state.apply_action(GuiAction::PreviewLenses);
    state.set_lens(mem_idx);
    state.dismiss_panel();
    let order_after_cancel: Vec<String> = state
        .active_view()
        .workloads
        .iter()
        .map(|w| w.group.id.clone())
        .collect();
    assert_eq!(order_after_cancel, order_before_preview);

    // A sustained tick arriving while previewing another lens still advances committed hysteresis.
    state.apply_action(GuiAction::PreviewLenses);
    state.set_lens(mem_idx);
    let mut sustained = spike;
    sustained.timestamp_ms = 252_000;
    state.push_local_snapshot(sustained);
    state.dismiss_panel();
    assert_eq!(
        state
            .active_view()
            .workloads
            .first()
            .map(|w| w.group.id.as_str()),
        Some("session:baro:Indexer")
    );
    Ok(())
}

#[test]
fn gui_live_auto_preview_matches_sidebar_explanation_and_accepted_view() -> TestResult {
    let book = LensBook::default();
    let auto_idx = book
        .visible()
        .position(|name| name == "Auto")
        .ok_or("Auto lens")?;

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book);
    state.push_local_snapshot(fixture_snapshot(260_000)?);
    let (view, mut vcx) =
        mount_gui(state, size(px(1120.0), px(700.0))).map_err(|err| format!("{err:?}"))?;

    // Single transient frame-timing sample must NOT flip live Auto to Gaming before confirmation.
    let mut transient_game = fixture_snapshot(261_000)?;
    transient_game.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(16.6),
        gpu_busy_ms: Millis::new(12.0),
        one_pct_low_fps: NonNegF32::new(60.0),
        target_name: String::from("cyberpunk.exe"),
    });
    push_frame(&view, &mut vcx, transient_game.clone())?;

    // Open the real mounted lens picker (`v`) and click the Auto choice (`baro-lens-choice-1`).
    vcx.simulate_keystrokes("v");
    let auto_choice = vcx
        .debug_bounds("baro-lens-choice-1")
        .ok_or("mounted Auto choice in picker")?;
    vcx.simulate_click(auto_choice.center(), Modifiers::none());

    // Sidebar Active badge must sit on Default (`0`), NOT Gaming (`4`), and match rendered Auto
    // explanation, picker subtitle, and workspace label.
    assert!(vcx.debug_bounds("baro-rail-lens-active-0").is_some());
    assert!(vcx.debug_bounds("baro-rail-lens-active-4").is_none());
    assert!(vcx.debug_bounds("baro-auto-reason").is_some());
    let preview_label = vcx.read_entity(&view, |v, _| -> TestResult<String> {
        let active = v.state.active_view();
        let label = active.evaluated.as_ref().ok_or("eval")?.label.clone();
        let reason = v.rendered_auto_reason(active.snapshot.as_deref());
        let picker_sub = v
            .rendered_lens_choice_preview(auto_idx)
            .ok_or("picker preview")?;
        assert_eq!(label, "Auto (Default)");
        assert_eq!(picker_sub, reason);
        assert!(reason.contains("Default"), "{reason}");
        Ok(label)
    })?;

    // Press keyboard Enter on the mounted view (not `keep_preview()` directly): picker closes and
    // resolved Auto lens remains identical without jumping.
    vcx.simulate_keystrokes("enter");
    assert!(vcx.debug_bounds("baro-lens-choice-1").is_none());
    assert!(vcx.debug_bounds("baro-rail-lens-active-0").is_some());
    assert!(vcx.debug_bounds("baro-rail-lens-active-4").is_none());
    let accepted_label = vcx.read_entity(&view, |v, _| -> TestResult<String> {
        Ok(v.state
            .active_view()
            .evaluated
            .as_ref()
            .ok_or("accepted eval")?
            .label
            .clone())
    })?;
    assert_eq!(accepted_label, preview_label);

    // Three consecutive frame-timing samples confirm Gaming across workspace and sidebar.
    for offset in [1_000_u64, 2_000] {
        let mut confirmed_game = transient_game.clone();
        confirmed_game.timestamp_ms += offset;
        push_frame(&view, &mut vcx, confirmed_game)?;
    }
    assert!(vcx.debug_bounds("baro-rail-lens-active-4").is_some());
    assert!(vcx.debug_bounds("baro-rail-lens-active-0").is_none());
    vcx.read_entity(&view, |v, _| -> TestResult {
        assert_eq!(
            v.state
                .active_view()
                .evaluated
                .as_ref()
                .ok_or("confirmed eval")?
                .label,
            "Auto (Gaming)"
        );
        Ok(())
    })?;
    close_gui(vcx);
    Ok(())
}

#[test]
fn unavailable_gpu_preserves_gaps_and_fixed_bounds_at_short_and_ordinary_sizes() -> TestResult {
    let mut no_gpu = fixture_snapshot(300_000)?;
    no_gpu.gpus.clear();
    let mut no_gpu_2 = no_gpu.clone();
    no_gpu_2.timestamp_ms = 301_000;
    no_gpu_2.cpu.total_pct = Percent::new(99.0);

    for (w, h) in GUI_SIZES {
        let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        state.push_local_snapshot(no_gpu.clone());
        let (view, mut vcx) =
            mount_gui(state, size(px(w), px(h))).map_err(|err| format!("{err:?}"))?;

        vcx.read_entity(&view, |v, _| -> TestResult {
            let active = v.state.active_view();
            let gpu_track = active
                .ribbon
                .tracks
                .iter()
                .find(|t| t.metric == Metric::Gpu)
                .ok_or("gpu track")?;
            assert_eq!(gpu_track.peak, "--");
            assert!(gpu_track.samples.iter().all(|s| s.norm.is_none()));
            let rows = build_subsystem_rows(
                active.snapshot.as_deref().ok_or("snap")?,
                active.evaluated.as_ref().ok_or("eval")?,
            );
            let gpu_row = rows
                .iter()
                .find(|r| r.metric == Metric::Gpu)
                .ok_or("gpu row")?;
            assert_eq!(gpu_row.primary, "--");
            assert!(gpu_row.context.contains("unavailable"));
            Ok(())
        })?;

        let selectors: Vec<&'static str> = CHROME_SELECTORS
            .iter()
            .chain(RIBBON_SELECTORS.iter())
            .copied()
            .collect();
        let before = capture_bounds(&mut vcx, &selectors)?;
        push_frame(&view, &mut vcx, no_gpu_2.clone())?;
        assert_bounds_unchanged(&mut vcx, &before, &format!("unavailable gpu {w}x{h}"))?;
        close_gui(vcx);
    }
    Ok(())
}

#[test]
fn multi_gpu_preserves_single_measurement_and_non_color_throttling_at_short_and_ordinary_sizes()
-> TestResult {
    let mut multi_healthy = fixture_snapshot(310_000)?;
    let mut g_high = multi_healthy.gpus.first().cloned().ok_or("g_high")?;
    g_high.index = 3;
    g_high.name = String::from("RTX 4090");
    g_high.busy_pct = Percent::new(15.0);
    g_high.throttled = false;
    let mut g_low = g_high.clone();
    g_low.index = 1;
    g_low.busy_pct = Percent::new(82.0);
    // Sparse, reordered GPU indices (`3`, `1`): UI row labels must match `gpu.index`, not slot.
    multi_healthy.gpus = vec![g_high, g_low];

    let mut multi_throttled = multi_healthy.clone();
    multi_throttled.timestamp_ms = 311_000;
    multi_throttled.gpus.first_mut().ok_or("g3")?.throttled = true;

    let mut multi_recovered = multi_healthy.clone();
    multi_recovered.timestamp_ms = 312_000;

    for (w, h) in GUI_SIZES {
        let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        state.push_local_snapshot(multi_healthy.clone());
        let (view, mut vcx) =
            mount_gui(state, size(px(w), px(h))).map_err(|err| format!("{err:?}"))?;

        let mut selectors: Vec<&'static str> = CHROME_SELECTORS
            .iter()
            .chain(RIBBON_SELECTORS.iter())
            .copied()
            .collect();
        for idx in 0..6 {
            selectors.push(*SUBSYS_ROW_SELECTORS.get(idx).ok_or("row sel")?);
            selectors.push(*SUBSYS_READING_SELECTORS.get(idx).ok_or("reading sel")?);
        }
        let before = capture_bounds(&mut vcx, &selectors)?;

        push_frame(&view, &mut vcx, multi_throttled.clone())?;
        assert_bounds_unchanged(&mut vcx, &before, &format!("multi-gpu throttled {w}x{h}"))?;

        vcx.read_entity(&view, |v, _| -> TestResult {
            let active = v.state.active_view();
            let ev = active.evaluated.as_ref().ok_or("eval")?;
            assert!(
                ev.anomaly
                    .as_ref()
                    .ok_or("anomaly")?
                    .detail
                    .contains("GPU 3 (RTX 4090)")
            );
            let gpu_tracks = active
                .ribbon
                .tracks
                .iter()
                .filter(|t| t.metric == Metric::Gpu)
                .count();
            assert_eq!(gpu_tracks, 1, "multi-GPU must not duplicate ribbon tracks");
            let rows = build_subsystem_rows(active.snapshot.as_deref().ok_or("snap")?, ev);
            let r3 = rows.iter().find(|r| r.label == "GPU 3").ok_or("GPU 3")?;
            let r1 = rows.iter().find(|r| r.label == "GPU 1").ok_or("GPU 1")?;
            assert_eq!(r3.state, HealthState::Stalled);
            assert!(r3.context.contains("Throttling"));
            assert_eq!(r1.state, HealthState::Healthy);
            assert!(!r1.context.contains("Throttling"));
            Ok(())
        })?;

        push_frame(&view, &mut vcx, multi_recovered.clone())?;
        assert_bounds_unchanged(&mut vcx, &before, &format!("multi-gpu recovered {w}x{h}"))?;
        close_gui(vcx);
    }
    Ok(())
}

fn gui_network_event_frames() -> TestResult<Vec<SystemSnapshot>> {
    let mut tracker = NetworkTracker::default();
    let degraded = InterfaceInterval {
        interface: String::from("enp5s0"),
        kind: InterfaceKind::Wireless,
        direction: Direction::Transmit,
        packets: 250,
        drops: 9,
        errors: 3,
    };
    let degraded_heavy = InterfaceInterval {
        interface: String::from("enp5s0"),
        kind: InterfaceKind::Wireless,
        direction: Direction::Transmit,
        packets: 1_000,
        drops: 120,
        errors: 14,
    };
    let clean = InterfaceInterval {
        interface: String::from("enp5s0"),
        kind: InterfaceKind::Wireless,
        direction: Direction::Transmit,
        packets: 250,
        drops: 0,
        errors: 0,
    };

    let mut frames = Vec::with_capacity(7);
    for tick in 0_u64..7 {
        let mut f = fixture_snapshot(400_000 + tick * 1_000)?;
        let (rx_mib, tx_mib, drops, errs, sample) = match tick {
            1 | 3 => (90, 30, 9, 3, degraded.clone()),
            2 => (1_023, 120, 120, 14, degraded_heavy.clone()),
            _ => (25, 10, 0, 0, clean.clone()),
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

fn verify_gui_network_comparison_parity(
    view: &Entity<BaroGuiView>,
    vcx: &mut VisualTestContext,
    frames: &[SystemSnapshot],
) -> TestResult {
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.apply_action(GuiAction::ComparePeak);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();

    vcx.read_entity(view, |v, _| -> TestResult {
        let gui_cmp = v.state.changes().ok_or("gui network peak comparison")?;
        let (base_sel, peak_idx) =
            comparison::peak_pair(v.state.history()).ok_or("core peak pair")?;
        let base_snap = v.state.history().get(base_sel.index).ok_or("baseline")?;
        let peak_snap = v.state.history().get(peak_idx).ok_or("peak")?;
        let expected = comparison::compare(&base_snap, &peak_snap).ok_or("core compare")?;
        assert_eq!(gui_cmp.before_ms, expected.before_ms);
        assert_eq!(gui_cmp.after_ms, expected.after_ms);
        assert_eq!(gui_cmp.before_health, expected.before_health);
        assert_eq!(gui_cmp.after_health, expected.after_health);
        assert_eq!(gui_cmp.network_before, expected.network_before);
        assert_eq!(gui_cmp.network_after, expected.network_after);
        assert_eq!(
            gui_cmp.lines(4),
            expected
                .with_baseline_period(Some(base_sel.period))
                .lines(4)
        );
        Ok(())
    })?;

    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.return_to_live();
            gui.state.scrub_to_ratio(0.0);
            gui.state.apply_action(GuiAction::PinSample);
            gui.state.step_scrub(3);
            gui.state.apply_action(GuiAction::CompareSample);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    vcx.read_entity(view, |v, _| -> TestResult {
        let exact_cmp = v.state.changes().ok_or("exact gui comparison")?;
        let expected = comparison::compare(frames.first().ok_or("f0")?, frames.get(3).ok_or("f3")?)
            .ok_or("core exact compare")?;
        assert_eq!(exact_cmp.before_ms, expected.before_ms);
        assert_eq!(exact_cmp.after_ms, expected.after_ms);
        assert_eq!(exact_cmp.before_health, HealthState::Healthy);
        assert_eq!(exact_cmp.after_health, HealthState::Pressured);
        assert_eq!(exact_cmp.lines(4), expected.lines(4));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn network_event_notices_sustained_pressure_and_recovery_hold_gui_geometry_and_match_core()
-> TestResult {
    let frames = gui_network_event_frames()?;

    for (w, h) in GUI_SIZES {
        let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        state.push_local_snapshot(frames.first().ok_or("f0")?.clone());
        let (view, mut vcx) =
            mount_gui(state, size(px(w), px(h))).map_err(|err| format!("{err:?}"))?;

        let mut selectors: Vec<&'static str> = CHROME_SELECTORS
            .iter()
            .chain(RIBBON_SELECTORS.iter())
            .copied()
            .collect();
        for idx in 0..5 {
            selectors.push(*SUBSYS_ROW_SELECTORS.get(idx).ok_or("row sel")?);
            selectors.push(*SUBSYS_READING_SELECTORS.get(idx).ok_or("reading sel")?);
        }
        selectors.extend([
            "baro-net-ctx-0",
            "baro-net-ctx-1",
            "baro-net-ctx-2",
            "baro-net-ctx-3",
            "baro-workloads-header",
        ]);
        let before = capture_bounds(&mut vcx, &selectors)?;
        let net_row_y = before
            .iter()
            .find(|(s, _)| *s == "baro-net-ctx-0")
            .ok_or("net ctx 0")?
            .1
            .origin
            .y;
        for slot in ["baro-net-ctx-1", "baro-net-ctx-2", "baro-net-ctx-3"] {
            let slot_y = before
                .iter()
                .find(|(s, _)| *s == slot)
                .ok_or(slot)?
                .1
                .origin
                .y;
            assert_eq!(
                slot_y, net_row_y,
                "network context slot {slot} wrapped onto a second line at {w}x{h}"
            );
        }

        for (step, sample) in frames.iter().enumerate().skip(1) {
            push_frame(&view, &mut vcx, sample.clone())?;
            assert_bounds_unchanged(
                &mut vcx,
                &before,
                &format!("network event step {step} at {w}x{h}"),
            )?;
            if step == 3 {
                vcx.read_entity(&view, |v, _| -> TestResult {
                    let active = v.state.active_view();
                    let ev = active.evaluated.as_ref().ok_or("eval")?;
                    assert_eq!(ev.health, HealthState::Pressured);
                    let rows = build_subsystem_rows(active.snapshot.as_deref().ok_or("snap")?, ev);
                    let net_row = rows
                        .iter()
                        .find(|r| r.metric == Metric::Network)
                        .ok_or("net row")?;
                    // Fixed display order (`Rx`, `Tx`, `drops/s`, `errors/s`) prevents readings
                    // from jumping horizontally when drops/errors cross zero.
                    assert_eq!(net_row.context, "Rx 90M/s  Tx 30M/s  9 drops/s  3 errors/s");
                    let net_track = active
                        .ribbon
                        .tracks
                        .iter()
                        .find(|t| t.metric == Metric::Network)
                        .ok_or("net track")?;
                    assert_eq!(net_track.peak, "120/s");
                    assert_eq!(
                        net_track.samples.last().map(|s| s.state),
                        Some(HealthState::Pressured)
                    );
                    Ok(())
                })?;
            }
        }

        verify_gui_network_comparison_parity(&view, &mut vcx, &frames)?;
        close_gui(vcx);
    }
    Ok(())
}

#[test]
fn network_errors_remain_visible_on_single_line_at_900px_gui_width() -> TestResult {
    let cases: [(u64, u64, u64, u64); 6] = [
        (25, 10, 0, 0),
        (90, 30, 9, 0),
        (90, 30, 9, 3),
        (90, 30, 0, 3),
        (1_023, 120, 10_000, 3),
        (25, 10, 0, 0),
    ];
    let mut frames = Vec::with_capacity(cases.len());
    for (idx, &(rx_mib, tx_mib, drops, errs)) in cases.iter().enumerate() {
        let mut f =
            fixture_snapshot(450_000 + u64::try_from(idx).map_err(|e| e.to_string())? * 1_000)?;
        f.network.recv_bytes_per_sec = rx_mib * 1_048_576;
        f.network.send_bytes_per_sec = tx_mib * 1_048_576;
        f.network.drops_per_sec = drops;
        f.network.errs_per_sec = errs;
        frames.push(f);
    }

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.push_local_snapshot(frames.first().ok_or("f0")?.clone());
    let (view, mut vcx) =
        mount_gui(state, size(px(900.0), px(700.0))).map_err(|err| format!("{err:?}"))?;

    // Comfortable left rail remains visible at 900px, leaving ~332px for network context.
    vcx.read_entity(&view, |v, _| {
        assert!(!v.state.rail_collapsed && !v.state.is_rail_auto_collapsed());
    });
    assert!(
        vcx.debug_bounds("baro-net-ctx-1").is_none(),
        "Tx slot must yield at 900px so Rx, drops, and errors fit on line 1"
    );

    let selectors = [
        "baro-subsys-row-4",
        "baro-net-ctx-0",
        "baro-net-ctx-2",
        "baro-net-ctx-3",
    ];
    let before = capture_bounds(&mut vcx, &selectors)?;
    let row_bounds = before.first().ok_or("row")?.1;
    let rx_bounds = before.get(1).ok_or("rx")?.1;
    let drops_bounds = before.get(2).ok_or("drops")?.1;
    let errs_bounds = before.get(3).ok_or("errs")?.1;
    assert_eq!(drops_bounds.origin.y, rx_bounds.origin.y);
    assert_eq!(errs_bounds.origin.y, rx_bounds.origin.y);
    assert!(
        errs_bounds.origin.x + errs_bounds.size.width
            <= row_bounds.origin.x + row_bounds.size.width,
        "errors slot clipped past network row right edge at 900px: {errs_bounds:?} vs {row_bounds:?}"
    );

    for (step, sample) in frames.iter().enumerate().skip(1) {
        push_frame(&view, &mut vcx, sample.clone())?;
        assert!(vcx.debug_bounds("baro-net-ctx-1").is_none());
        assert_bounds_unchanged(
            &mut vcx,
            &before,
            &format!("900px network transition step {step}"),
        )?;
    }
    close_gui(vcx);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NetSlotArrangement {
    SingleLine,
    WrappedRow,
    WrappedStacked,
}

struct CompactNetCase<'a> {
    viewport: Size<Pixels>,
    zoom_steps: u8,
    expected_budget_rems: f32,
    expected_drops_rems: f32,
    expected_errs_rems: f32,
    arrangement: NetSlotArrangement,
    label: &'a str,
}

fn assert_network_slot_geometry(
    spec: &CompactNetCase<'_>,
    actual_rem: f32,
    row_bounds: Bounds<Pixels>,
    reading_bounds: Bounds<Pixels>,
    drops_bounds: Bounds<Pixels>,
    errs_bounds: Bounds<Pixels>,
) {
    let expected_drops_px = spec.expected_drops_rems * actual_rem;
    let expected_errs_px = spec.expected_errs_rems * actual_rem;
    if spec.zoom_steps == 8 {
        assert!(
            drops_bounds.size.width / px(1.0) >= 87.5 && errs_bounds.size.width / px(1.0) >= 87.5,
            "{}: 2x slot width below 2.75rem (88px) for 9999d/9999e: drops={drops_bounds:?} errs={errs_bounds:?}",
            spec.label
        );
    }
    assert!(
        (drops_bounds.size.width / px(1.0) - expected_drops_px).abs() < 0.5
            && (errs_bounds.size.width / px(1.0) - expected_errs_px).abs() < 0.5,
        "{}: expected slot widths ({expected_drops_px}px, {expected_errs_px}px), got drops={drops_bounds:?} errs={errs_bounds:?}",
        spec.label
    );
    assert!(
        reading_bounds.origin.x >= row_bounds.origin.x
            && reading_bounds.right() <= row_bounds.right(),
        "{}: primary reading clipped horizontally outside row: reading={reading_bounds:?} row={row_bounds:?}",
        spec.label
    );
    assert!(
        drops_bounds.origin.x + drops_bounds.size.width
            <= row_bounds.origin.x + row_bounds.size.width
            && errs_bounds.origin.x + errs_bounds.size.width
                <= row_bounds.origin.x + row_bounds.size.width,
        "{}: slots clipped past row right edge: drops={drops_bounds:?} errs={errs_bounds:?} row={row_bounds:?}",
        spec.label
    );
    match spec.arrangement {
        NetSlotArrangement::SingleLine => {
            assert_eq!(drops_bounds.origin.y, errs_bounds.origin.y);
            assert!(
                drops_bounds.origin.x + drops_bounds.size.width < errs_bounds.origin.x,
                "{}: drops overlapped errors: {drops_bounds:?} vs {errs_bounds:?}",
                spec.label
            );
        }
        NetSlotArrangement::WrappedRow => {
            assert_eq!(drops_bounds.origin.y, errs_bounds.origin.y);
            assert!(
                drops_bounds.origin.x + drops_bounds.size.width < errs_bounds.origin.x,
                "{}: wrapped drops overlapped errors: {drops_bounds:?} vs {errs_bounds:?}",
                spec.label
            );
            assert!(
                drops_bounds.origin.y >= reading_bounds.bottom()
                    && errs_bounds.origin.y >= reading_bounds.bottom(),
                "{}: wrapped slots did not sit below reading: reading={reading_bounds:?} drops={drops_bounds:?} errs={errs_bounds:?}",
                spec.label
            );
            assert!(
                drops_bounds.bottom() <= row_bounds.bottom()
                    && errs_bounds.bottom() <= row_bounds.bottom(),
                "{}: wrapped slots overflowed row bottom: row={row_bounds:?} drops={drops_bounds:?} errs={errs_bounds:?}",
                spec.label
            );
        }
        NetSlotArrangement::WrappedStacked => {
            assert!(
                drops_bounds.origin.y >= reading_bounds.bottom(),
                "{}: stacked drops did not sit below reading: reading={reading_bounds:?} drops={drops_bounds:?}",
                spec.label
            );
            assert!(
                errs_bounds.origin.y >= drops_bounds.bottom(),
                "{}: stacked errors overlapped drops vertically: drops={drops_bounds:?} errs={errs_bounds:?}",
                spec.label
            );
            assert!(
                errs_bounds.bottom() <= row_bounds.bottom(),
                "{}: stacked errors overflowed row bottom: row={row_bounds:?} errs={errs_bounds:?}",
                spec.label
            );
        }
    }
}

fn verify_compact_network_slots_mounted(
    spec: &CompactNetCase<'_>,
    frames: &[SystemSnapshot],
    cases: &[(u64, u64, &str, &str)],
) -> TestResult {
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.push_local_snapshot(frames.first().ok_or("f0")?.clone());
    let (view, mut vcx) = mount_gui(state, spec.viewport).map_err(|err| format!("{err:?}"))?;

    for _ in 0..spec.zoom_steps {
        vcx.simulate_keystrokes("ctrl-=");
    }
    vcx.refresh().map_err(|err| format!("{err:?}"))?;
    vcx.run_until_parked();
    let expected_rem_px = 16.0 * (1.0 + f32::from(spec.zoom_steps) * 0.125);
    let actual_rem = vcx.update(|window, _| window.rem_size() / px(1.0));
    assert!(
        (actual_rem - expected_rem_px).abs() < 0.01,
        "{}: expected rem_size {expected_rem_px}px, got {actual_rem}px",
        spec.label
    );

    assert!(vcx.debug_bounds("baro-net-ctx-0").is_none());
    assert!(vcx.debug_bounds("baro-net-ctx-1").is_none());
    let selectors = [
        "baro-subsys-row-4",
        "baro-subsys-reading-4",
        "baro-net-ctx-2",
        "baro-net-ctx-3",
    ];
    let before = capture_bounds(&mut vcx, &selectors)?;
    assert_network_slot_geometry(
        spec,
        actual_rem,
        before.first().ok_or("row")?.1,
        before.get(1).ok_or("reading")?.1,
        before.get(2).ok_or("drops")?.1,
        before.get(3).ok_or("errs")?.1,
    );

    for (step, (sample, &(_, _, exp_drops, exp_errs))) in
        frames.iter().zip(cases.iter()).enumerate()
    {
        if step > 0 {
            push_frame(&view, &mut vcx, sample.clone())?;
        }
        assert!(vcx.debug_bounds("baro-net-ctx-0").is_none());
        assert!(vcx.debug_bounds("baro-net-ctx-1").is_none());
        assert_bounds_unchanged(&mut vcx, &before, &format!("{} step {step}", spec.label))?;
        vcx.read_entity(&view, |v, _| -> TestResult {
            let active = v.state.active_view();
            let rows = build_subsystem_rows(
                active.snapshot.as_deref().ok_or("snap")?,
                active.evaluated.as_ref().ok_or("eval")?,
            );
            let net_row = rows
                .iter()
                .find(|r| r.metric == Metric::Network)
                .ok_or("net row")?;
            assert_eq!(
                network_context_slots_for_budget(net_row, spec.expected_budget_rems),
                vec![(2, String::from(exp_drops)), (3, String::from(exp_errs))],
                "{}: narrow GUI slot identity flipped at step {step}",
                spec.label
            );
            Ok(())
        })?;
    }
    close_gui(vcx);
    Ok(())
}

const FULL_EVENT_CASES: [(u64, u64, &str, &str); 7] = [
    (0, 0, "0 drops/s", "0 errors/s"),
    (8, 0, "8 drops/s", "0 errors/s"),
    (8, 2, "8 drops/s", "2 errors/s"),
    (0, 2, "0 drops/s", "2 errors/s"),
    (9_999, 9_999, "9999 drops/s", "9999 errors/s"),
    (10_000, 10_000, "10k drops/s", "10k errors/s"),
    (0, 0, "0 drops/s", "0 errors/s"),
];
const COMPACT_EVENT_CASES: [(u64, u64, &str, &str); 7] = [
    (0, 0, "0d/s", "0e/s"),
    (8, 0, "8d/s", "0e/s"),
    (8, 2, "8d/s", "2e/s"),
    (0, 2, "0d/s", "2e/s"),
    (9_999, 9_999, "9999d/s", "9999e/s"),
    (10_000, 10_000, "10kd/s", "10ke/s"),
    (0, 0, "0d/s", "0e/s"),
];
const TIGHT_EVENT_CASES: [(u64, u64, &str, &str); 7] = [
    (0, 0, "0d", "0e"),
    (8, 0, "8d", "0e"),
    (8, 2, "8d", "2e"),
    (0, 2, "0d", "2e"),
    (9_999, 9_999, "9999d", "9999e"),
    (10_000, 10_000, "10kd", "10ke"),
    (0, 0, "0d", "0e"),
];

#[test]
fn narrow_gui_network_slots_preserve_identity_and_geometry_across_transitions() -> TestResult {
    let mut frames = Vec::with_capacity(COMPACT_EVENT_CASES.len());
    for (idx, &(drops, errs, _, _)) in COMPACT_EVENT_CASES.iter().enumerate() {
        let mut f =
            fixture_snapshot(460_000 + u64::try_from(idx).map_err(|e| e.to_string())? * 1_000)?;
        f.network.recv_bytes_per_sec = 90 * 1_048_576;
        f.network.send_bytes_per_sec = 30 * 1_048_576;
        f.network.drops_per_sec = drops;
        f.network.errs_per_sec = errs;
        frames.push(f);
    }

    // Single-line compact (`3.75rem`) at 560px@1x, 900px@2x, 800px@2x, and wrapped 440px@2x;
    // single-line tight (`2.75rem`, reclaiming unused gauge) at 768px@2x and 640px@2x;
    // wrapped 2-line full event slots (`6.25rem`/`6.75rem`) at 512px@2x;
    // stacked tight (`2.75rem` each, `flex_col`) at 200px@2x (`5.25rem < 6.0rem`).
    for spec in [
        CompactNetCase {
            viewport: size(px(560.0), px(700.0)),
            zoom_steps: 0,
            expected_budget_rems: 13.0,
            expected_drops_rems: 3.75,
            expected_errs_rems: 3.75,
            arrangement: NetSlotArrangement::SingleLine,
            label: "560px@1x",
        },
        CompactNetCase {
            viewport: size(px(900.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 11.375,
            expected_drops_rems: 3.75,
            expected_errs_rems: 3.75,
            arrangement: NetSlotArrangement::SingleLine,
            label: "900px@2x",
        },
        CompactNetCase {
            viewport: size(px(800.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 8.25,
            expected_drops_rems: 3.75,
            expected_errs_rems: 3.75,
            arrangement: NetSlotArrangement::SingleLine,
            label: "800px@2x",
        },
        CompactNetCase {
            viewport: size(px(440.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 12.75,
            expected_drops_rems: 3.75,
            expected_errs_rems: 3.75,
            arrangement: NetSlotArrangement::WrappedRow,
            label: "440px@2x-wrapped",
        },
    ] {
        verify_compact_network_slots_mounted(&spec, &frames, &COMPACT_EVENT_CASES)?;
    }
    for spec in [
        CompactNetCase {
            viewport: size(px(768.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 7.25,
            expected_drops_rems: 2.75,
            expected_errs_rems: 2.75,
            arrangement: NetSlotArrangement::SingleLine,
            label: "768px@2x",
        },
        CompactNetCase {
            viewport: size(px(640.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 6.0625,
            expected_drops_rems: 2.75,
            expected_errs_rems: 2.75,
            arrangement: NetSlotArrangement::SingleLine,
            label: "640px@2x",
        },
        CompactNetCase {
            viewport: size(px(200.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 5.25,
            expected_drops_rems: 2.75,
            expected_errs_rems: 2.75,
            arrangement: NetSlotArrangement::WrappedStacked,
            label: "200px@2x-stacked",
        },
    ] {
        verify_compact_network_slots_mounted(&spec, &frames, &TIGHT_EVENT_CASES)?;
    }
    verify_compact_network_slots_mounted(
        &CompactNetCase {
            viewport: size(px(512.0), px(700.0)),
            zoom_steps: 8,
            expected_budget_rems: 15.0,
            expected_drops_rems: 6.25,
            expected_errs_rems: 6.75,
            arrangement: NetSlotArrangement::WrappedRow,
            label: "512px@2x-wrapped",
        },
        &frames,
        &FULL_EVENT_CASES,
    )?;
    Ok(())
}

fn ml_and_quiet_pair() -> TestResult<(SystemSnapshot, SystemSnapshot)> {
    let mut compute = SimCollector::with_scenario(7, SimScenario::MlDataloader)
        .collect()
        .map_err(|err| err.to_string())?;
    compute.frame = None;
    compute.memory.psi = None;
    compute.memory.pressure_pct = Percent::new(20.0);
    let mut quiet = compute.clone();
    quiet.gpus.clear();
    for proc in &mut quiet.processes {
        proc.vram = Bytes(0);
        proc.session_tag = None;
    }
    Ok((compute, quiet))
}

#[test]
fn gui_auto_picker_subtitle_preserves_inspection_hold_while_previewing_other_lens() -> TestResult {
    let book = LensBook::default();
    let default_idx = book
        .visible()
        .position(|label| label == "Default")
        .ok_or("Default lens")?;
    let auto_idx = book
        .visible()
        .position(|label| label == "Auto")
        .ok_or("Auto lens")?;
    let (compute_snap, quiet) = ml_and_quiet_pair()?;

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable).with_lenses(book);
    state.set_lens(auto_idx);
    for i in 0..3_u64 {
        let mut frame = quiet.clone();
        frame.timestamp_ms += i * 1_000;
        state.push_local_snapshot(frame);
    }
    assert_eq!(state.lens_label(), "Auto (Default)");

    let (view, mut vcx) =
        mount_gui(state, size(px(1120.0), px(700.0))).map_err(|err| format!("{err:?}"))?;
    vcx.update_entity(&view, |v, cx| {
        v.state
            .select_workload(String::from("inspect-target"), true);
        cx.notify();
    });
    for i in 3..6_u64 {
        let mut frame = compute_snap.clone();
        frame.timestamp_ms += i * 1_000;
        push_frame(&view, &mut vcx, frame)?;
    }

    let expected_held = "Default · Auto suggests Compute (held while inspecting)";
    vcx.read_entity(&view, |v, _| -> TestResult {
        assert_eq!(v.state.lens_label(), "Auto (Default)");
        assert_eq!(
            v.rendered_auto_reason(v.state.active_view().snapshot.as_deref()),
            expected_held
        );
        Ok(())
    })?;

    // Preview Compute in mounted picker: Auto row subtitle must retain the committed hold.
    vcx.simulate_keystrokes("v");
    let compute_choice = vcx
        .debug_bounds("baro-lens-choice-3")
        .ok_or("mounted Compute choice in picker")?;
    vcx.simulate_click(compute_choice.center(), Modifiers::none());
    vcx.read_entity(&view, |v, _| -> TestResult {
        assert_eq!(v.state.lens_label(), "Compute");
        assert_eq!(
            v.rendered_lens_choice_preview(auto_idx).as_deref(),
            Some(expected_held)
        );
        Ok(())
    })?;

    // Escape cancels preview and restores held Auto (Default); CloseInspector releases the hold.
    vcx.simulate_keystrokes("escape");
    vcx.read_entity(&view, |v, _| -> TestResult {
        assert_eq!(v.state.lens_label(), "Auto (Default)");
        assert_eq!(
            v.rendered_auto_reason(v.state.active_view().snapshot.as_deref()),
            expected_held
        );
        Ok(())
    })?;
    vcx.update_entity(&view, |v, cx| {
        v.state.apply_action(GuiAction::CloseInspector);
        cx.notify();
    });
    vcx.read_entity(&view, |v, _| -> TestResult {
        assert_eq!(v.state.lens_label(), "Auto (Compute)");
        let unheld = v
            .rendered_lens_choice_preview(auto_idx)
            .ok_or("unheld Auto picker subtitle")?;
        assert!(
            unheld.starts_with("Compute") && !unheld.contains("held while inspecting"),
            "{unheld:?}"
        );
        Ok(())
    })?;

    // Non-Auto committed lens during inspection must not attach a hold to Auto preview.
    vcx.update_entity(&view, |v, cx| {
        v.state.set_lens(default_idx);
        v.state
            .select_workload(String::from("inspect-target"), true);
        cx.notify();
    });
    vcx.read_entity(&view, |v, _| -> TestResult {
        assert_eq!(v.state.committed_auto_hold(), None);
        let sub = v
            .rendered_lens_choice_preview(auto_idx)
            .ok_or("Auto picker subtitle while committed Default")?;
        assert!(
            sub.starts_with("Compute") && !sub.contains("held while inspecting"),
            "{sub:?}"
        );
        Ok(())
    })?;
    Ok(())
}
