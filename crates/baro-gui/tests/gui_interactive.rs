#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use baro_core::collector::Collector as _;
use baro_core::hosts::PeerStatus;
use baro_core::profiles::{LensBook, LensConfig, Metric, Profile};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{
    Bytes, FrameMetrics, HostId, Lens, Millis, NonNegF32, Percent, Pid, ProcessSample,
};
use baro_gui::actions::{CloseWindow, CycleHudCorner, ToggleHudOverlay};
use baro_gui::hud::{
    HudCorner, HudOverlayConfig, HudOverlayView, OverlayBackendKind, OverlayClickThrough,
};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode, SystemAppearance, TargetOs};
use baro_gui::tray::build_tray_snapshot;
use baro_gui::view::{
    BaroGuiView, LIVE_ACTIVE_POLL_MS, LIVE_CONNECTING_POLL_MS, LIVE_INACTIVE_POLL_MS,
    LIVE_TRAY_ONLY_POLL_MS, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use barod::client::{MultiHostManager, PeerUpdate};
use gpui::{
    AppContext as _, Bounds, Context, Entity, InputEvent as _, KeyDownEvent, Keystroke, Modifiers,
    MouseButton, Pixels, Point, Render, Size, TestAppContext, VisualTestContext, Window,
    WindowBackgroundAppearance, WindowBounds, WindowOptions, div, point, prelude::*, px, size,
};

fn open_window_with_state(
    state: GuiState,
    source: TelemetrySource,
    viewport: Size<Pixels>,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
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

fn open_demo_view(
    viewport: Size<Pixels>,
    frames: usize,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, frames);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    open_window_with_state(state, source, viewport)
}

fn cleanup_window(mut vcx: VisualTestContext) {
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
}

#[test]
fn ribbon_drag_scrub_tracks_pointer_ignores_label_and_releases_off_ribbon() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 120).expect("demo view");

    let label_bounds = vcx.debug_bounds("baro-ribbon-label").expect("label bounds");
    let ribbon_bounds = vcx
        .debug_bounds("baro-ribbon-canvas")
        .expect("ribbon bounds");
    let workloads_bounds = vcx
        .debug_bounds("baro-workloads-hover")
        .expect("workloads bounds");

    // Clicking left of canvas X bounds (on track label) never initiates scrubbing.
    vcx.simulate_click(label_bounds.center(), Modifiers::none());
    let (scrubbing_after_label, scrubbed_after_label) = vcx.read_entity(&view, |v, _| {
        (v.state.is_scrubbing(), v.state.is_scrubbed())
    });
    assert!(!scrubbing_after_label);
    assert!(!scrubbed_after_label);

    // Mouse down at 25% of ribbon starts scrubbing in the first half.
    let y = ribbon_bounds.center().y;
    let x25 = ribbon_bounds.origin.x + ribbon_bounds.size.width * 0.25;
    vcx.simulate_mouse_down(Point::new(x25, y), MouseButton::Left, Modifiers::none());
    let (is_scrubbing, start_idx) = vcx.read_entity(&view, |v, _| {
        (v.state.is_scrubbing(), v.state.active_index())
    });
    assert!(is_scrubbing);
    assert!(
        start_idx.is_some_and(|idx| idx < 50),
        "expected index < 50 at 25%, got {start_idx:?}"
    );

    // Drag rightward to 75% advances scrub position.
    let x75 = ribbon_bounds.origin.x + ribbon_bounds.size.width * 0.75;
    vcx.simulate_mouse_move(
        Point::new(x75, y),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    let mid_idx = vcx.read_entity(&view, |v, _| v.state.active_index());
    assert!(
        mid_idx.is_some_and(|idx| idx > 70),
        "expected index > 70 at 75%, got {mid_idx:?}"
    );

    // Dragging vertically below the ribbon continues tracking X, and mouse-up outside stops drag.
    let x40 = ribbon_bounds.origin.x + ribbon_bounds.size.width * 0.40;
    let off_y = workloads_bounds.center().y;
    vcx.simulate_mouse_move(
        Point::new(x40, off_y),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    let off_idx = vcx.read_entity(&view, |v, _| v.state.active_index());
    assert!(
        off_idx.is_some_and(|idx| idx < 60),
        "expected index < 60 after dragging back to 40%, got {off_idx:?}"
    );

    vcx.simulate_mouse_up(Point::new(x40, off_y), MouseButton::Left, Modifiers::none());
    let (still_dragging, still_scrubbed, final_idx) = vcx.read_entity(&view, |v, _| {
        (
            v.state.is_scrubbing(),
            v.state.is_scrubbed(),
            v.state.active_index(),
        )
    });
    assert!(!still_dragging);
    assert!(still_scrubbed);
    assert_eq!(final_idx, off_idx);

    cleanup_window(vcx);
}

#[test]
fn overlay_inspector_occludes_workspace_clicks_and_preserves_mid_drag_scrub() {
    let (view, mut vcx) = open_demo_view(size(px(900.0), px(820.0)), 120).expect("demo view");

    let row0 = vcx
        .debug_bounds("baro-workload-row-0")
        .expect("workload row 0");
    vcx.simulate_click(row0.center(), Modifiers::none());

    let (inspector_open, selected_id) = vcx.read_entity(&view, |v, _| {
        (v.state.inspector_open, v.state.selected_workload_id.clone())
    });
    assert!(inspector_open);
    assert!(selected_id.is_some());

    let inspector_bounds = vcx
        .debug_bounds("baro-inspector")
        .expect("overlay inspector");
    assert_eq!(
        inspector_bounds.size.width,
        px(Density::Comfortable.metrics().inspector_width_px)
    );
    let ribbon_bounds = vcx
        .debug_bounds("baro-ribbon-canvas")
        .expect("ribbon bounds");

    // Clicking inside the overlay body over the ribbon/workloads must not scrub or reselect.
    vcx.simulate_click(
        Point::new(inspector_bounds.center().x, ribbon_bounds.center().y),
        Modifiers::none(),
    );
    vcx.simulate_click(inspector_bounds.center(), Modifiers::none());
    let (scrubbed_under_overlay, selected_after_occluded_click) = vcx.read_entity(&view, |v, _| {
        (v.state.is_scrubbed(), v.state.selected_workload_id.clone())
    });
    assert!(!scrubbed_under_overlay);
    assert_eq!(selected_after_occluded_click, selected_id);

    // Start drag-scrub on visible left ribbon and drag right onto occluded overlay inspector.
    let left_x = ribbon_bounds.origin.x + px(16.0);
    assert!(left_x < inspector_bounds.origin.x);
    let drag_y = ribbon_bounds.center().y;
    vcx.simulate_mouse_down(
        Point::new(left_x, drag_y),
        MouseButton::Left,
        Modifiers::none(),
    );
    let drag_start = vcx
        .read_entity(&view, |v, _| v.state.active_index())
        .expect("drag start idx");

    vcx.simulate_mouse_move(
        Point::new(inspector_bounds.center().x, drag_y),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    let drag_over_overlay = vcx.read_entity(&view, |v, _| v.state.active_index());
    assert!(
        drag_over_overlay.is_some_and(|idx| idx > drag_start + 10),
        "expected drag across overlay to advance past {drag_start}, got {drag_over_overlay:?}"
    );

    vcx.simulate_mouse_up(
        Point::new(inspector_bounds.center().x, drag_y),
        MouseButton::Left,
        Modifiers::none(),
    );
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_scrubbing()));

    let close_btn = vcx
        .debug_bounds("close-inspector-btn")
        .expect("inspector close button");
    vcx.simulate_click(close_btn.center(), Modifiers::none());
    assert!(!vcx.read_entity(&view, |v, _| v.state.inspector_open));
    assert!(vcx.debug_bounds("baro-inspector").is_none());

    cleanup_window(vcx);
}

#[test]
fn hover_freeze_locks_unfreezes_and_resets_when_switching_to_empty_host() {
    let mut sim = SimCollector::with_scenario(1, SimScenario::AgentsMemory);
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
    for snap in sim.preseed_history(10) {
        state.push_local_snapshot(snap);
    }
    let source = TelemetrySource::DemoSingle {
        sim,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    let (view, mut vcx) = open_window_with_state(state, source, size(px(1280.0), px(820.0)))
        .expect("single-host demo window");

    let workloads_bounds = vcx
        .debug_bounds("baro-workloads-hover")
        .expect("workloads hover");
    let outside_bounds = vcx.debug_bounds("open-palette-btn").expect("toolbar btn");

    vcx.simulate_mouse_move(workloads_bounds.center(), None, Modifiers::none());
    assert!(vcx.read_entity(&view, |v, _| v.state.stabilizer.is_hover_frozen()));

    vcx.simulate_mouse_move(outside_bounds.center(), None, Modifiers::none());
    assert!(!vcx.read_entity(&view, |v, _| v.state.stabilizer.is_hover_frozen()));

    // Hovering workloads then switching via `h` to an empty peer clears hover-freeze cleanly.
    vcx.simulate_mouse_move(workloads_bounds.center(), None, Modifiers::none());
    assert!(vcx.read_entity(&view, |v, _| v.state.stabilizer.is_hover_frozen()));
    vcx.simulate_keystrokes("h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_host_index()),
        1
    );
    assert!(vcx.debug_bounds("baro-workloads-hover").is_none());
    assert!(!vcx.read_entity(&view, |v, _| v.state.stabilizer.is_hover_frozen()));

    vcx.simulate_mouse_move(outside_bounds.center(), None, Modifiers::none());
    vcx.simulate_keystrokes("h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_host_index()),
        0
    );
    assert!(!vcx.read_entity(&view, |v, _| v.state.stabilizer.is_hover_frozen()));

    cleanup_window(vcx);
}

#[test]
fn text_size_shortcuts_scale_measurements_and_keep_settings_usable() -> gpui::Result<()> {
    let (_, mut cx) = open_demo_view(size(px(1280.), px(820.)), 30)?;
    let initial = cx.debug_bounds("baro-ribbon-label").expect("metric");
    cx.simulate_keystrokes("ctrl-= ctrl-= ctrl-= ctrl-=");
    cx.run_until_parked();
    let large = cx.debug_bounds("baro-ribbon-label").expect("larger metric");
    assert!(large.size.width > initial.size.width);
    cx.simulate_keystrokes("ctrl-= ctrl-= ctrl-= ctrl-= ctrl-=");
    cx.run_until_parked();
    let maximum = cx
        .debug_bounds("baro-ribbon-label")
        .expect("largest metric");
    assert!(maximum.size.width > large.size.width);
    cx.simulate_keystrokes("ctrl--");
    cx.run_until_parked();
    let smaller = cx
        .debug_bounds("baro-ribbon-label")
        .expect("smaller metric");
    assert!(smaller.size.width < maximum.size.width);
    cx.simulate_keystrokes("ctrl-=");
    cx.simulate_keystrokes("ctrl-, tab backspace");
    cx.run_until_parked();
    let field = cx.debug_bounds("settings-history-field").expect("history");
    let dialog = cx.debug_bounds("baro-settings-dialog").expect("dialog");
    assert!(dialog.contains(&field.center()));
    cx.simulate_keystrokes("escape ctrl-0");
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("baro-ribbon-label"), Some(initial));
    cleanup_window(cx);
    Ok(())
}

#[test]
fn keyboard_search_returns_to_its_button_after_about_and_settings() -> gpui::Result<()> {
    let (view, mut cx) = open_demo_view(size(px(1280.), px(820.)), 30)?;
    let activate = |cx: &mut VisualTestContext| -> gpui::Result<()> {
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: Keystroke::parse("enter")?,
        });
        cx.run_until_parked();
        Ok(())
    };
    cx.simulate_keystrokes("tab tab tab");
    activate(&mut cx)?;
    assert!(cx.debug_bounds("baro-palette-dialog").is_some());
    assert!(!view.read_with(&cx, |v, _| v.state.inspector_open));
    cx.simulate_keystrokes("a b o u t enter");
    assert!(view.read_with(&cx, |v, _| matches!(
        v.state.panel,
        Some(baro_gui::state::Panel::About)
    )));
    cx.simulate_keystrokes("escape");
    activate(&mut cx)?;
    assert!(cx.debug_bounds("baro-palette-dialog").is_some());
    cx.simulate_keystrokes("s e t t i n g s enter");
    assert!(cx.debug_bounds("baro-settings-dialog").is_some());
    cx.simulate_keystrokes("tab escape");
    activate(&mut cx)?;
    assert!(cx.debug_bounds("baro-palette-dialog").is_some());
    cx.simulate_keystrokes("escape tab");
    activate(&mut cx)?;
    assert!(cx.debug_bounds("baro-prefs-modal").is_some());
    cx.simulate_keystrokes("tab ctrl-,");
    assert!(cx.debug_bounds("baro-settings-dialog").is_some());
    cx.simulate_keystrokes("escape");
    activate(&mut cx)?;
    assert!(cx.debug_bounds("baro-prefs-modal").is_some());
    cleanup_window(cx);
    Ok(())
}

#[test]
fn command_palette_layout_backdrop_dismiss_and_keyboard_execution() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");

    let open_btn = vcx.debug_bounds("open-palette-btn").expect("palette btn");
    vcx.simulate_click(open_btn.center(), Modifiers::none());
    assert!(vcx.read_entity(&view, |v, _| v.state.palette_open));

    let backdrop = vcx
        .debug_bounds("baro-palette-backdrop")
        .expect("palette backdrop");
    let dialog = vcx
        .debug_bounds("baro-palette-dialog")
        .expect("palette dialog");
    assert!(
        dialog.size.height < backdrop.size.height - px(100.0),
        "dialog stretched to backdrop height: {:?} vs {:?}",
        dialog.size.height,
        backdrop.size.height
    );

    // Clicking empty backdrop below the modal dismisses the palette cleanly.
    vcx.simulate_click(
        Point::new(backdrop.center().x, dialog.bottom() + px(40.0)),
        Modifiers::none(),
    );
    assert!(!vcx.read_entity(&view, |v, _| v.state.palette_open));

    // Ctrl-K + typing "gaming lens" + Enter switches to Gaming lens.
    vcx.simulate_keystrokes("ctrl-k");
    assert!(vcx.read_entity(&view, |v, _| v.state.palette_open));
    vcx.simulate_keystrokes("g a m i n g space l e n s enter");
    let (palette_open, lens) = vcx.read_entity(&view, |v, _| (v.state.palette_open, v.state.lens));
    assert!(!palette_open);
    assert_eq!(lens, 4);

    // Navigating then hitting Escape closes and resets selection index.
    vcx.simulate_keystrokes("ctrl-k down down escape");
    let (closed, selected) = vcx.read_entity(&view, |v, _| {
        (v.state.palette_open, v.state.palette_selected)
    });
    assert!(!closed);
    assert_eq!(selected, 0);

    cleanup_window(vcx);
}

#[test]
fn responsive_rail_auto_collapse_and_toolbar_theme_density_controls() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");

    assert!(vcx.debug_bounds("baro-left-rail").is_some());
    assert!(vcx.debug_bounds("toggle-rail-btn").is_some());

    // Density and theme moved off the toolbar to keyboard, palette and the appearance panel.
    vcx.simulate_keystrokes("d");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.density),
        Density::Compact
    );

    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Daylight
    );
    assert!(vcx.debug_bounds("baro-ribbon-canvas").is_some());

    // Keep the readings visible before allocating space to the rail.
    vcx.simulate_resize(size(px(700.0), px(820.0)));
    vcx.refresh().expect("narrow resize redraw");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-left-rail").is_none());
    assert!(vcx.debug_bounds("toggle-rail-btn").is_none());
    vcx.simulate_keystrokes("b");
    assert!(!vcx.read_entity(&view, |v, _| v.state.rail_collapsed));

    // Widening back restores the left rail cleanly without surprise collapse.
    vcx.simulate_resize(size(px(1280.0), px(820.0)));
    vcx.refresh().expect("wide resize redraw");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-left-rail").is_some());
    assert!(vcx.debug_bounds("toggle-rail-btn").is_some());

    cleanup_window(vcx);
}

#[test]
fn close_window_action_removes_active_window_cleanly() {
    let (_view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 10).expect("demo view");
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    vcx.dispatch_action(CloseWindow);
    vcx.run_until_parked();
    assert!(vcx.cx.update(|app| app.windows().is_empty()));
}

#[test]
fn hud_overlay_toggle_syncs_host_theme_corner_and_cleans_up_on_close() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_open()));

    // Ctrl+Shift+O opens the Gaming HUD as a second GPUI window.
    vcx.simulate_keystrokes("ctrl-shift-o");
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);
    let (is_open, backend, click_through, hud_handle) = vcx.read_entity(&view, |v, _| {
        (
            v.is_hud_open(),
            v.hud_backend(),
            v.hud_click_through(),
            v.hud_window_handle(),
        )
    });
    assert!(is_open);
    assert_eq!(backend, Some(OverlayBackendKind::HeadlessPopUp));
    assert_eq!(click_through, Some(OverlayClickThrough::Unsupported));

    // Verify HUD renders its root, status row, and metrics row cleanly in its own window.
    let hud_handle = hud_handle.expect("hud window handle");
    let mut hud_vcx = VisualTestContext::from_window(hud_handle.into(), &vcx.cx);
    hud_vcx.refresh().expect("hud refresh");
    hud_vcx.run_until_parked();
    let hud_root = hud_vcx
        .debug_bounds("baro-hud-root")
        .expect("hud root bounds");
    let hud_status = hud_vcx
        .debug_bounds("baro-hud-status")
        .expect("hud status bounds");
    let hud_metrics = hud_vcx
        .debug_bounds("baro-hud-metrics")
        .expect("hud metrics bounds");
    assert!(hud_root.size.width > px(300.0) && hud_root.size.height > px(40.0));
    assert!(hud_status.bottom() <= hud_metrics.origin.y + px(4.0));
    assert!(hud_vcx.debug_bounds("baro-hud-host-mbp-m4").is_some());
    assert!(hud_vcx.debug_bounds("baro-hud-theme-Dark").is_some());

    // Switching host to win-gaming and toggling Daylight theme sync rendered HUD via cx.observe.
    vcx.simulate_keystrokes("h h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_view().host_label.to_string()),
        "win-gaming"
    );
    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Daylight
    );
    assert!(hud_vcx.debug_bounds("baro-hud-host-win-gaming").is_some());
    assert!(hud_vcx.debug_bounds("baro-hud-theme-Daylight").is_some());

    // Cycling HUD corner via Command Palette repositions HUD without leaking windows.
    vcx.simulate_keystrokes("ctrl-k m o v e space g a m i n g space h u d enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.hud_corner),
        HudCorner::BottomRight
    );
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);
    let reopened_hud = vcx
        .read_entity(&view, |v, _| v.hud_window_handle())
        .expect("reopened hud handle");
    let corner_after_reopen = vcx
        .cx
        .update(|app| reopened_hud.read_with(app, |hud, _| hud.corner()).ok());
    assert_eq!(corner_after_reopen, Some(HudCorner::BottomRight));

    // Toolbar button toggles HUD off cleanly.
    vcx.simulate_keystrokes("ctrl-shift-o");
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // Command Palette can toggle HUD back on, and CloseWindow cleans up BOTH windows (zero orphans).
    vcx.simulate_keystrokes("ctrl-k t o g g l e space g a m i n g space h u d enter");
    assert!(vcx.read_entity(&view, |v, _| v.is_hud_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);

    vcx.dispatch_action(CloseWindow);
    vcx.run_until_parked();
    assert!(vcx.cx.update(|app| app.windows().is_empty()));
}

#[test]
fn hud_external_close_direct_main_removal_and_cancellation_prevent_orphans() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 10).expect("demo view");

    // Rapid double toggle cancels before open_window creates a window (stays Closed, 1 window).
    vcx.update(|window, app| {
        view.update(app, |gui, cx| {
            gui.toggle_hud_overlay(window, cx);
            assert!(gui.is_hud_active());
            gui.toggle_hud_overlay(window, cx);
            assert!(!gui.is_hud_active());
        });
    });
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_active()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // Cancel synchronously while HudOverlayView is constructing (still in `Opening`): cleans up orphan.
    let saw_opening_during_construct = Rc::new(Cell::new(false));
    let saw_clone = Rc::clone(&saw_opening_during_construct);
    let cancel_sub = vcx.cx.update(|app| {
        let weak_main = view.downgrade();
        app.observe_new::<HudOverlayView>(move |_, _, cx| {
            if let Some(main_view) = weak_main.upgrade() {
                main_view.update(cx, |gui, cx| {
                    if gui.is_hud_active() && !gui.is_hud_open() {
                        saw_clone.set(true);
                        gui.close_hud_overlay(cx);
                    }
                });
            }
        })
    });
    vcx.update(|window, app| {
        view.update(app, |gui, cx| gui.open_hud_overlay(window, cx));
    });
    vcx.run_until_parked();
    drop(cancel_sub);
    assert!(saw_opening_during_construct.get());
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_active()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // External close of secondary HUD window resets main view cleanly to Closed.
    vcx.simulate_keystrokes("ctrl-shift-o");
    let hud_win = vcx
        .read_entity(&view, |v, _| v.hud_window_handle())
        .expect("hud open");
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);
    vcx.cx.update(|app| {
        let _ = hud_win.update(app, |_, win, _| win.remove_window());
    });
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_active()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // Direct main-window removal tears down HUD cleanly AND preserves outer `on_window_closed` quit observers.
    vcx.simulate_keystrokes("ctrl-shift-o");
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);
    let quit_observed = Rc::new(Cell::new(false));
    let quit_clone = Rc::clone(&quit_observed);
    let _quit_sub = vcx.cx.update(|app| {
        app.on_window_closed(move |app, _| {
            if app.windows().is_empty() {
                quit_clone.set(true);
            }
        })
    });
    vcx.update(|win, _| win.remove_window());
    vcx.run_until_parked();
    assert!(vcx.cx.update(|app| app.windows().is_empty()));
    assert!(quit_observed.get());
}

fn assert_hud_cells_contained(
    vcx: &mut VisualTestContext,
    expected_cells: &[&'static str],
    absent_cells: &[&'static str],
) {
    const ALL_HUD_CELLS: [&str; 5] = [
        "baro-hud-cell-frame",
        "baro-hud-cell-low",
        "baro-hud-cell-gpu-busy",
        "baro-hud-cell-cpu",
        "baro-hud-cell-gpu",
    ];

    for &sel in expected_cells {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "expected HUD metric cell {sel}"
        );
    }
    for &sel in absent_cells {
        assert!(
            vcx.debug_bounds(sel).is_none(),
            "cell {sel} should stay hidden at narrow HUD width"
        );
    }

    let root = vcx.debug_bounds("baro-hud-root");
    assert!(root.is_some(), "hud root missing");
    let metrics = vcx.debug_bounds("baro-hud-metrics");
    assert!(metrics.is_some(), "hud metrics missing");
    if let (Some(root), Some(metrics)) = (root, metrics) {
        assert!(metrics.right() <= root.right());
        let mut prev_right = None;
        for sel in ALL_HUD_CELLS {
            if let Some(cell) = vcx.debug_bounds(sel) {
                assert!(
                    cell.right() <= metrics.right(),
                    "cell {sel} exceeds metrics right edge ({:?} > {:?})",
                    cell.right(),
                    metrics.right()
                );
                if let Some(prev) = prev_right {
                    assert!(prev <= cell.origin.x, "cell {sel} overlaps previous cell");
                }
                prev_right = Some(cell.right());
            }
        }
    }
}

#[test]
fn hud_narrow_width_long_host_and_anomaly_preserve_limiter_without_overflow() {
    let long_host = "prod-gpu-cluster-node-01-west.internal";
    let host_id = HostId::new(long_host).expect("host id");
    let mut sim = SimCollector::with_scenario(42, SimScenario::GamingStutter);
    let mut snap = sim.preseed_history(5).remove(0);
    snap.host.id = host_id.clone();
    snap.frame = Some(FrameMetrics {
        frametime_ms: Millis::new(26.0),
        gpu_busy_ms: Millis::new(23.5),
        one_pct_low_fps: NonNegF32::new(36.0),
        target_name: String::from("cyberpunk-2077-very-long-binary-name.exe"),
    });
    snap.memory.pressure_pct = Percent::new(88.0);
    let mut state = GuiState::with_peers(
        vec![(host_id, PeerStatus::Local)],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    state.set_lens(4);
    state.push_local_snapshot(snap);

    let (view, mut vcx) = open_window_with_state(
        state,
        TelemetrySource::DemoSingle {
            sim,
            tick_ms: 60_000,
            last_tick: std::time::Instant::now(),
        },
        size(px(1280.0), px(820.0)),
    )
    .expect("demo view");
    vcx.simulate_keystrokes("ctrl-shift-o");
    let hud_handle = vcx
        .read_entity(&view, |v, _| v.hud_window_handle())
        .expect("hud open");
    let mut hud_vcx = VisualTestContext::from_window(hud_handle.into(), &vcx.cx);
    hud_vcx.refresh().expect("hud refresh");
    hud_vcx.run_until_parked();

    // Full 488px HUD keeps host bounded and fits anomaly + limiter + all 5 metric cells cleanly.
    let host_bounds = hud_vcx
        .debug_bounds("baro-hud-host-prod-gpu-cluster-node-01-west.internal")
        .expect("host group");
    let limiter_bounds = hud_vcx
        .debug_bounds("baro-hud-limiter")
        .expect("limiter pill alongside anomaly");
    assert!(host_bounds.right() <= limiter_bounds.origin.x);
    assert_hud_cells_contained(
        &mut hud_vcx,
        &[
            "baro-hud-cell-frame",
            "baro-hud-cell-low",
            "baro-hud-cell-gpu-busy",
            "baro-hud-cell-cpu",
            "baro-hud-cell-gpu",
        ],
        &[],
    );

    // At 460px transition width, every rendered metric cell stays strictly inside `baro-hud-metrics`.
    hud_vcx.simulate_resize(size(px(460.0), px(64.0)));
    hud_vcx.run_until_parked();
    assert_hud_cells_contained(
        &mut hud_vcx,
        &[
            "baro-hud-cell-frame",
            "baro-hud-cell-low",
            "baro-hud-cell-gpu-busy",
        ],
        &[],
    );

    // At 340px width, secondary CPU/GPU cells drop so gaming trio and limiter stay inside bounds.
    hud_vcx.simulate_resize(size(px(340.0), px(64.0)));
    hud_vcx.run_until_parked();
    let root_340 = hud_vcx.debug_bounds("baro-hud-root").expect("340px root");
    let limiter_340 = hud_vcx
        .debug_bounds("baro-hud-limiter")
        .expect("340px limiter");
    assert!(limiter_340.right() <= root_340.right());
    assert_hud_cells_contained(
        &mut hud_vcx,
        &[
            "baro-hud-cell-frame",
            "baro-hud-cell-low",
            "baro-hud-cell-gpu-busy",
        ],
        &["baro-hud-cell-cpu", "baro-hud-cell-gpu"],
    );

    // At 260px width, only Frame and 1% low remain, contained cleanly.
    hud_vcx.simulate_resize(size(px(260.0), px(64.0)));
    hud_vcx.run_until_parked();
    assert_hud_cells_contained(
        &mut hud_vcx,
        &["baro-hud-cell-frame", "baro-hud-cell-low"],
        &[
            "baro-hud-cell-gpu-busy",
            "baro-hud-cell-cpu",
            "baro-hud-cell-gpu",
        ],
    );
}

#[test]
fn hud_in_window_fallback_actions_and_stale_pills_work() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 15).expect("demo view");
    vcx.simulate_keystrokes("h h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_view().host_label.to_string()),
        "win-gaming"
    );

    vcx.update(|_, app| {
        view.update(app, BaroGuiView::open_hud_in_window);
    });
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.is_hud_in_window() && !v.is_hud_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);
    let before = vcx
        .debug_bounds("baro-hud-in-window")
        .expect("in-window hud top-right");

    // Dispatching `CycleHudCorner` action repaints in-window corner immediately without opening a window.
    vcx.dispatch_action(CycleHudCorner);
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.hud_corner),
        HudCorner::BottomRight
    );
    let after = vcx
        .debug_bounds("baro-hud-in-window")
        .expect("in-window hud bottom-right");
    assert!(after.origin.y > before.origin.y);
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // Combining `Reconnecting` + `Paused` keeps both badges visible strictly inside `left` without clipping or overlapping `right`.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.apply_peer_updates(vec![PeerUpdate::Status {
                host_idx: 2,
                status: PeerStatus::Reconnecting {
                    last_error: Some(String::from("timeout")),
                },
            }]);
            gui.state.step_scrub(-1);
            cx.notify();
        });
    });
    vcx.run_until_parked();
    let stale_bounds = vcx
        .debug_bounds("baro-hud-stale")
        .expect("stale pill present");
    let paused_bounds = vcx
        .debug_bounds("baro-hud-paused")
        .expect("paused pill present");
    let host_bounds = vcx
        .debug_bounds("baro-hud-host-win-gaming")
        .expect("stale in-window host");
    let right_bounds = vcx
        .debug_bounds("baro-hud-status-right")
        .expect("stale in-window right status");
    assert!(stale_bounds.right() <= host_bounds.right());
    assert!(paused_bounds.right() <= host_bounds.right());
    assert!(host_bounds.right() <= right_bounds.origin.x);

    // Narrow viewport (< 236px) clamps the in-window HUD inside main window bounds without overflow.
    vcx.simulate_resize(size(px(200.0), px(400.0)));
    vcx.run_until_parked();
    let narrow_root = vcx.debug_bounds("baro-hud-root").expect("narrow root");
    let narrow_metrics = vcx
        .debug_bounds("baro-hud-metrics")
        .expect("narrow metrics");
    assert!(narrow_root.origin.x >= px(0.0));
    assert!(narrow_root.right() <= px(200.0));
    assert!(narrow_metrics.right() <= narrow_root.right());
    let narrow_frame = vcx
        .debug_bounds("baro-hud-cell-frame")
        .expect("narrow frame cell");
    assert!(narrow_frame.right() <= narrow_metrics.right());

    // Direct `ToggleHudOverlay` action toggles in-window HUD off cleanly, then opens detached HUD when toggled on.
    vcx.dispatch_action(ToggleHudOverlay);
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_active()));
    assert!(vcx.debug_bounds("baro-hud-in-window").is_none());

    vcx.dispatch_action(ToggleHudOverlay);
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.is_hud_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);
}

#[test]
fn hud_in_window_clamps_short_workspace_and_long_primary_metric() {
    let (view, mut vcx) = open_demo_view(size(px(360.0), px(80.0)), 8).expect("demo view");
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            let host_id = gui.state.active_view().snapshot.map_or_else(
                || HostId::new("local").expect("local host"),
                |s| s.host.id.clone(),
            );
            let mut snap = SimCollector::with_scenario(19, SimScenario::GamingStutter)
                .preseed_history(1)
                .remove(0);
            snap.host.id = host_id;
            snap.frame = Some(FrameMetrics {
                frametime_ms: Millis::new(1234.5),
                gpu_busy_ms: Millis::new(900.0),
                one_pct_low_fps: NonNegF32::new(0.8),
                target_name: String::from("stress.exe"),
            });
            gui.state.push_local_snapshot(snap);
            gui.open_hud_in_window(cx);
        });
    });
    vcx.run_until_parked();

    // Short 80px window gives 44px workspace below toolbar; top and bottom anchors stay vertically contained.
    for expected_corner in [HudCorner::TopRight, HudCorner::BottomRight] {
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.state.hud_corner),
            expected_corner
        );
        let root = vcx.debug_bounds("baro-hud-root").expect("short hud root");
        let metrics = vcx
            .debug_bounds("baro-hud-metrics")
            .expect("short hud metrics");
        assert!(root.origin.y >= px(36.0));
        assert!(root.bottom() <= px(80.0));
        assert!(metrics.origin.y >= root.origin.y);
        assert!(metrics.bottom() <= root.bottom());
        vcx.dispatch_action(CycleHudCorner);
        vcx.run_until_parked();
    }

    // Ultra-narrow 120px width with a long frametime keeps primary Frame cell truncated inside `baro-hud-metrics`.
    vcx.simulate_resize(size(px(120.0), px(240.0)));
    vcx.run_until_parked();
    let root = vcx.debug_bounds("baro-hud-root").expect("120px hud root");
    let metrics = vcx
        .debug_bounds("baro-hud-metrics")
        .expect("120px hud metrics");
    let frame = vcx
        .debug_bounds("baro-hud-cell-frame")
        .expect("120px hud frame cell");
    assert!(root.origin.x >= px(0.0));
    assert!(root.right() <= px(120.0));
    assert!(metrics.right() <= root.right());
    assert!(frame.right() <= metrics.right());
    assert!(vcx.debug_bounds("baro-hud-cell-low").is_none());
}

#[test]
fn cmd_shortcuts_stop_propagation_and_ignore_held_repeats() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 8).expect("demo view");
    let platform_mods = Modifiers {
        platform: true,
        ..Modifiers::default()
    };
    let platform_shift_mods = Modifiers {
        platform: true,
        shift: true,
        ..Modifiers::default()
    };

    // Initial Cmd+K and held Cmd+K both consume the keystroke (`!propagate`) without held-repeat strobing.
    let res = vcx.update(|window, app| {
        window.dispatch_event(
            KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: platform_mods,
                    key: String::from("k"),
                    key_char: None,
                },
                is_held: false,
                prefer_character_input: false,
            }
            .to_platform_input(),
            app,
        )
    });
    assert!(!res.propagate);
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.state.palette_open));

    let held_k = vcx.update(|window, app| {
        window.dispatch_event(
            KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: platform_mods,
                    key: String::from("k"),
                    key_char: None,
                },
                is_held: true,
                prefer_character_input: false,
            }
            .to_platform_input(),
            app,
        )
    });
    assert!(!held_k.propagate);
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.state.palette_open));

    // Initial Cmd+Shift+O and held Cmd+Shift+O both stop propagation while ignoring held repeat.
    let res_o = vcx.update(|window, app| {
        window.dispatch_event(
            KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: platform_shift_mods,
                    key: String::from("o"),
                    key_char: None,
                },
                is_held: false,
                prefer_character_input: false,
            }
            .to_platform_input(),
            app,
        )
    });
    assert!(!res_o.propagate);
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.is_hud_open()));

    let held_o = vcx.update(|window, app| {
        window.dispatch_event(
            KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: platform_shift_mods,
                    key: String::from("o"),
                    key_char: None,
                },
                is_held: true,
                prefer_character_input: false,
            }
            .to_platform_input(),
            app,
        )
    });
    assert!(!held_o.propagate);
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.is_hud_open()));
}

struct StaleHudFrameProbe {
    hud: Entity<HudOverlayView>,
    observed_child_sizes: Rc<RefCell<Vec<Size<Pixels>>>>,
}

impl Render for StaleHudFrameProbe {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let observed = Rc::clone(&self.observed_child_sizes);
        div()
            .size_full()
            .flex()
            .items_start()
            .on_children_prepainted(move |bounds, _, _| {
                observed
                    .borrow_mut()
                    .extend(bounds.into_iter().map(|bound| bound.size));
            })
            .child(self.hud.clone())
    }
}

#[test]
fn stale_hud_overlay_paints_empty_before_deferred_removal() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 8).expect("demo view");
    // Unmatched generation paints empty on Frame 1 and removes the stale window during effect flush.
    let main_for_stale = view.clone();
    let frame1_child_sizes = Rc::new(RefCell::new(Vec::new()));
    let probe_sizes = Rc::clone(&frame1_child_sizes);
    let stale_win = vcx
        .cx
        .open_window(size(px(320.0), px(64.0)), move |win, cx| {
            let hud = cx.new(|hud_cx| {
                HudOverlayView::new(
                    &main_for_stale,
                    HudOverlayConfig {
                        corner: HudCorner::TopRight,
                        backend: OverlayBackendKind::HeadlessPopUp,
                        expected_generation: 999,
                        target_bounds: Bounds::new(
                            point(px(0.0), px(0.0)),
                            size(px(320.0), px(64.0)),
                        ),
                        target_scale: 1.0,
                    },
                    win,
                    hud_cx,
                )
            });
            StaleHudFrameProbe {
                hud,
                observed_child_sizes: Rc::clone(&probe_sizes),
            }
        });
    assert_eq!(*frame1_child_sizes.borrow(), vec![size(px(0.0), px(0.0))]);
    vcx.run_until_parked();
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);
    assert!(stale_win.read_with(&vcx.cx, |_, _| ()).is_err());

    // Desktop backends without native click-through also short-circuit `render` to empty `div()`.
    let unsupported_backend = if cfg!(target_os = "macos") {
        OverlayBackendKind::X11PopUp
    } else {
        OverlayBackendKind::MacOsPanel
    };
    vcx.update(|window, app| {
        view.update(app, |gui, cx| gui.open_hud_overlay(window, cx));
    });
    let main_for_empty = view.clone();
    let empty_win = vcx
        .cx
        .open_window(size(px(320.0), px(64.0)), move |win, cx| {
            HudOverlayView::new(
                &main_for_empty,
                HudOverlayConfig {
                    corner: HudCorner::TopRight,
                    backend: unsupported_backend,
                    expected_generation: 1,
                    target_bounds: Bounds::new(point(px(0.0), px(0.0)), size(px(320.0), px(64.0))),
                    target_scale: 1.0,
                },
                win,
                cx,
            )
        });
    let mut empty_vcx = VisualTestContext::from_window(empty_win.into(), &vcx.cx);
    empty_vcx.refresh().expect("refresh unsupported overlay");
    assert!(empty_vcx.debug_bounds("baro-hud-root").is_none());

    vcx.update(|_, app| {
        view.update(app, BaroGuiView::close_hud_overlay);
        let _ = empty_win.update(app, |_, win, _| win.remove_window());
    });
    vcx.run_until_parked();
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);
}

#[test]
fn hud_compositor_loss_fallback_checks_window_id_and_removes_single_window() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 8).expect("demo view");
    vcx.update(|window, app| {
        view.update(app, |gui, cx| gui.open_hud_overlay(window, cx));
    });
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |gui, _| gui.is_hud_open()));
    assert!(!vcx.read_entity(&view, |gui, _| gui.is_hud_in_window()));
    let hud_handle = vcx
        .read_entity(&view, |gui, _| gui.hud_window_handle())
        .expect("open HUD window handle");
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);

    // Mismatched WindowId must not demote an active detached HUD window.
    vcx.update(|window, app| {
        let main_window_id = window.window_handle().window_id();
        view.update(app, |gui, cx| {
            gui.fallback_hud_to_in_window_if_matching(main_window_id, cx);
        });
    });
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |gui, _| gui.is_hud_open()));
    assert!(!vcx.read_entity(&view, |gui, _| gui.is_hud_in_window()));
    assert_eq!(
        vcx.read_entity(&view, |gui, _| gui.hud_window_handle()),
        Some(hud_handle)
    );
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);

    // Matching WindowId transitions cleanly to in-window fallback and tears down the detached window.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.fallback_hud_to_in_window_if_matching(hud_handle.window_id(), cx);
        });
    });
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |gui, _| gui.is_hud_open()));
    assert!(vcx.read_entity(&view, |gui, _| gui.is_hud_in_window()));
    assert!(
        vcx.read_entity(&view, |gui, _| gui.hud_window_handle())
            .is_none()
    );
    assert!(hud_handle.read_with(&vcx.cx, |_, _| ()).is_err());
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);
    assert!(vcx.debug_bounds("baro-hud-root").is_some());
}

#[test]
fn native_theme_syncs_appearance_cycles_and_updates_hud() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state =
        GuiState::with_peers(slots, 0, GuiThemeMode::Native, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 15);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    let (view, mut vcx) =
        open_window_with_state(state, source, size(px(1280.0), px(820.0))).expect("native view");

    // `TestWindow` starts with `WindowAppearance::Light`, syncing `Native` -> `Native-Light`.
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.theme_mode,
            v.state.system_appearance,
            v.state.effective_theme_tag()
        )),
        (
            GuiThemeMode::Native,
            SystemAppearance::Light,
            "Native-Light"
        )
    );
    let light_canvas = vcx.read_entity(&view, |v, _| v.state.resolved_palette().bg_canvas);

    vcx.simulate_keystrokes("ctrl-shift-o");
    let hud_handle = vcx
        .read_entity(&view, |v, _| v.hud_window_handle())
        .expect("hud window");
    let mut hud_vcx = VisualTestContext::from_window(hud_handle.into(), &vcx.cx);
    hud_vcx.refresh().expect("refresh light native hud");
    hud_vcx.run_until_parked();
    assert!(
        hud_vcx
            .debug_bounds("baro-hud-theme-Native-Light")
            .is_some()
    );

    // Simulated system appearance flip (using `set_system_appearance`, as `TestWindow` is `pub(crate)` in GPUI 0.3) updates main palette and detached HUD tag to `Native-Dark`.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.set_system_appearance(SystemAppearance::Dark);
            cx.notify();
        });
    });
    vcx.run_until_parked();
    hud_vcx.refresh().expect("refresh dark native hud");
    hud_vcx.run_until_parked();
    let dark_canvas = vcx.read_entity(&view, |v, _| v.state.resolved_palette().bg_canvas);
    assert_ne!(light_canvas, dark_canvas);
    assert!(hud_vcx.debug_bounds("baro-hud-theme-Native-Dark").is_some());

    // `t` cycles Native -> Dark -> Daylight -> Native (re-syncing Light window appearance).
    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Dark
    );
    assert!(hud_vcx.debug_bounds("baro-hud-theme-Dark").is_some());

    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Daylight
    );
    assert!(hud_vcx.debug_bounds("baro-hud-theme-Daylight").is_some());

    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.effective_theme_tag()),
        "Native-Light"
    );
    assert!(
        hud_vcx
            .debug_bounds("baro-hud-theme-Native-Light")
            .is_some()
    );

    // Command Palette direct theme actions update main state and detached HUD cleanly.
    vcx.simulate_keystrokes("ctrl-k t h e m e space b a r o space d a r k enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Dark
    );
    assert!(hud_vcx.debug_bounds("baro-hud-theme-Dark").is_some());

    vcx.simulate_keystrokes("ctrl-k t h e m e space o s space n a t i v e enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.effective_theme_tag()),
        "Native-Light"
    );
    assert!(
        hud_vcx
            .debug_bounds("baro-hud-theme-Native-Light")
            .is_some()
    );

    cleanup_window(vcx);
}

#[test]
fn macos_unified_titlebar_and_backdrop_transition_preserve_controls() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state =
        GuiState::with_peers(slots, 0, GuiThemeMode::Native, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 15);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    let (view, mut vcx) =
        open_window_with_state(state, source, size(px(1280.0), px(820.0))).expect("mac view");

    // Simulate macOS platform chrome and re-apply `Native` through Command Palette.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.set_target_os(TargetOs::MacOs);
            cx.notify();
        });
    });
    vcx.simulate_keystrokes("ctrl-k t h e m e space o s space n a t i v e enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_window_background()),
        WindowBackgroundAppearance::Blurred
    );
    let rail_native = vcx
        .debug_bounds("toggle-rail-btn")
        .expect("rail btn native");
    assert!(rail_native.origin.x >= px(78.0));

    // AppKit handles dragging natively; toolbar controls right after the 78px inset stay clickable.
    vcx.simulate_click(rail_native.center(), Modifiers::none());
    assert!(vcx.read_entity(&view, |v, _| v.state.rail_collapsed));
    vcx.simulate_click(rail_native.center(), Modifiers::none());
    assert!(!vcx.read_entity(&view, |v, _| v.state.rail_collapsed));

    // Cycling `Native -> Dark -> Daylight -> Native` updates window background and retains the 78px inset.
    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.theme_mode,
            v.active_window_background()
        )),
        (GuiThemeMode::Dark, WindowBackgroundAppearance::Opaque)
    );
    let rail_dark = vcx.debug_bounds("toggle-rail-btn").expect("rail btn dark");
    assert!(rail_dark.origin.x >= px(78.0));

    vcx.simulate_keystrokes("t t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.theme_mode,
            v.active_window_background()
        )),
        (GuiThemeMode::Native, WindowBackgroundAppearance::Blurred)
    );

    cleanup_window(vcx);
}

#[test]
fn windows_fluent_chrome_and_mica_guard_align_rows_cleanly() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state =
        GuiState::with_peers(slots, 0, GuiThemeMode::Native, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 15);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    let (view, mut vcx) =
        open_window_with_state(state, source, size(px(1280.0), px(820.0))).expect("win view");

    // Pre-22621 / disabled DirectComposition falls back to `Opaque` while keeping Fluent geometry.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state.set_target_os(TargetOs::Windows);
            gui.state.set_windows_mica_supported(false);
            cx.notify();
        });
    });
    vcx.simulate_keystrokes("ctrl-k t h e m e space o s space n a t i v e enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_window_background()),
        WindowBackgroundAppearance::Opaque
    );

    // Build 22621+ enables `MicaBackdrop` on Native and drops back to `Opaque` in `Dark`.
    vcx.update(|_, app| {
        view.update(app, |gui, _| gui.state.set_windows_mica_supported(true));
    });
    vcx.simulate_keystrokes("t");
    vcx.simulate_keystrokes("ctrl-k t h e m e space o s space n a t i v e enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_window_background()),
        WindowBackgroundAppearance::MicaBackdrop
    );

    let rail = vcx.debug_bounds("baro-left-rail").expect("left rail");
    let host_pill = vcx
        .debug_bounds("baro-fluent-active-host")
        .expect("fluent host pill");
    let lens_pill = vcx
        .debug_bounds("baro-fluent-active-lens")
        .expect("fluent lens pill");
    assert!((host_pill.origin.x - (rail.origin.x + px(12.0))).abs() < px(0.5));
    assert!((lens_pill.origin.x - (rail.origin.x + px(12.0))).abs() < px(0.5));
    assert!((host_pill.size.width - px(3.0)).abs() < px(0.5));
    assert!((host_pill.size.height - px(14.0)).abs() < px(0.5));

    let active_host_x = vcx
        .debug_bounds("baro-rail-host-content-0")
        .expect("active host content")
        .origin
        .x;
    let inactive_host_x = vcx
        .debug_bounds("baro-rail-host-content-1")
        .expect("inactive host content")
        .origin
        .x;
    assert!((active_host_x - inactive_host_x).abs() < px(0.5));

    let active_lens_x = vcx
        .debug_bounds("baro-rail-lens-content-0")
        .expect("active lens content")
        .origin
        .x;
    let inactive_lens_x = vcx
        .debug_bounds("baro-rail-lens-content-1")
        .expect("inactive lens content")
        .origin
        .x;
    assert!((active_lens_x - inactive_lens_x).abs() < px(0.5));

    vcx.simulate_keystrokes("t");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_window_background()),
        WindowBackgroundAppearance::Opaque
    );
    assert!(vcx.debug_bounds("baro-fluent-active-host").is_none());

    cleanup_window(vcx);
}

#[test]
fn quick_glance_exposes_actions_and_switches_hosts_by_keyboard() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");
    vcx.simulate_keystrokes("ctrl-shift-g");
    let qg_handle = vcx
        .read_entity(&view, |v, _| v.quick_glance_window_handle())
        .expect("quick-glance handle");
    let mut qg_vcx = VisualTestContext::from_window(qg_handle.into(), &vcx.cx);
    qg_vcx.refresh().expect("refresh quick-glance");
    qg_vcx.run_until_parked();
    qg_vcx.simulate_accessibility_activation();
    qg_vcx.simulate_keystrokes("h");
    qg_vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_host_index()),
        1
    );
    let tree = qg_vcx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap_or_default();
    assert!(tree.contains("Quick-Glance") && tree.contains("Open Baro"));

    qg_vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    cleanup_window(vcx);
}

#[test]
fn quick_glance_popover_switches_hosts_toggles_hud_and_dismisses_cleanly() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");
    let open_calls = Rc::new(Cell::new(0_usize));
    let quit_calls = Rc::new(Cell::new(0_usize));
    let open_clone = Rc::clone(&open_calls);
    let quit_clone = Rc::clone(&quit_calls);

    vcx.update(|_, app| {
        view.update(app, |gui, _| {
            gui.set_app_callbacks(
                Rc::new(move |_| {
                    open_clone.set(open_clone.get() + 1);
                }),
                Rc::new(move |_| {
                    quit_clone.set(quit_clone.get() + 1);
                }),
            );
        });
    });

    // Open Quick-Glance via Ctrl+Shift+G shortcut.
    vcx.simulate_keystrokes("ctrl-shift-g");
    assert!(vcx.read_entity(&view, |v, _| v.is_quick_glance_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);

    let qg_handle = vcx
        .read_entity(&view, |v, _| v.quick_glance_window_handle())
        .expect("quick-glance handle");
    let mut qg_vcx = VisualTestContext::from_window(qg_handle.into(), &vcx.cx);
    qg_vcx.refresh().expect("refresh quick-glance");
    qg_vcx.run_until_parked();
    assert!(qg_vcx.debug_bounds("baro-quick-glance").is_some());
    assert!(qg_vcx.debug_bounds("baro-qg-theme-Dark").is_some());
    assert!(qg_vcx.debug_bounds("baro-qg-host-0").is_some());
    assert!(qg_vcx.debug_bounds("baro-qg-host-1").is_some());

    // Clicking host row switches active host live on the backing GuiState.
    let host2 = qg_vcx.debug_bounds("baro-qg-host-2").expect("qg host 2");
    qg_vcx.simulate_click(host2.center(), Modifiers::none());
    qg_vcx.run_until_parked();
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_view().host_label.to_string()),
        "win-gaming"
    );

    // Clicking HUD button toggles Gaming HUD overlay on and off from Quick-Glance.
    let hud_btn = qg_vcx.debug_bounds("baro-qg-hud").expect("qg hud btn");
    qg_vcx.simulate_click(hud_btn.center(), Modifiers::none());
    qg_vcx.run_until_parked();
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.is_hud_active()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 3);

    let hud_btn_off = qg_vcx.debug_bounds("baro-qg-hud").expect("qg hud btn off");
    qg_vcx.simulate_click(hud_btn_off.center(), Modifiers::none());
    qg_vcx.run_until_parked();
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_hud_active()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 2);

    // Clicking Open Baro fires the app open callback and closes Quick-Glance.
    let open_btn = qg_vcx.debug_bounds("baro-qg-open").expect("qg open btn");
    qg_vcx.simulate_click(open_btn.center(), Modifiers::none());
    qg_vcx.run_until_parked();
    vcx.run_until_parked();
    assert_eq!(open_calls.get(), 1);
    assert_eq!(quit_calls.get(), 0);
    assert!(!vcx.read_entity(&view, |v, _| v.is_quick_glance_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // Command Palette opens Quick-Glance and Escape closes it cleanly.
    vcx.simulate_keystrokes("ctrl-k t o g g l e space q u i c k enter");
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.is_quick_glance_open()));
    let qg_handle2 = vcx
        .read_entity(&view, |v, _| v.quick_glance_window_handle())
        .expect("quick-glance palette handle");
    let mut qg_vcx2 = VisualTestContext::from_window(qg_handle2.into(), &vcx.cx);
    qg_vcx2.refresh().expect("refresh quick-glance 2");
    qg_vcx2.simulate_keystrokes("escape");
    qg_vcx2.run_until_parked();
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_quick_glance_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    vcx.simulate_keystrokes("ctrl-shift-g");
    assert!(vcx.read_entity(&view, |gui, _| gui.is_quick_glance_open()));
    vcx.simulate_keystrokes("escape");
    assert!(!vcx.read_entity(&view, |gui, _| gui.is_quick_glance_open()));

    // OS blur dismissal closes Quick-Glance and sets the 250ms tray-click debounce guard.
    vcx.simulate_keystrokes("ctrl-shift-g");
    let qg_handle3 = vcx
        .read_entity(&view, |v, _| v.quick_glance_window_handle())
        .expect("quick-glance blur handle");
    let mut qg_vcx3 = VisualTestContext::from_window(qg_handle3.into(), &vcx.cx);
    qg_vcx3.refresh().expect("refresh quick-glance 3");
    qg_vcx3.update(|win, _| win.activate_window());
    qg_vcx3.run_until_parked();
    qg_vcx3.deactivate_window();
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_quick_glance_open()));
    assert_eq!(vcx.cx.update(|app| app.windows().len()), 1);

    // Tray icon click within debounce window stays closed rather than reopening immediately.
    vcx.update(|win, app| {
        view.update(app, |gui, cx| {
            gui.toggle_quick_glance_from_tray(None, Some(win), cx);
        });
    });
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.is_quick_glance_open()));

    cleanup_window(vcx);
}

fn reopen_attached_main_window(
    app_cx: &TestAppContext,
    view: &Entity<BaroGuiView>,
) -> Option<gpui::WindowHandle<BaroGuiView>> {
    let reopened_slot = Rc::new(RefCell::new(None));
    let slot_clone = Rc::clone(&reopened_slot);
    let view_for_open = view.clone();
    app_cx.update(|app| {
        let open_task = app.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.0), px(0.0)),
                    size(px(1280.0), px(820.0)),
                ))),
                focus: true,
                ..Default::default()
            },
            move |window, cx| {
                view_for_open.update(cx, |gui, cx| gui.attach_main_window(window, cx));
                view_for_open
            },
        );
        app.spawn(async move |_| {
            if let Ok(win) = open_task.await {
                *slot_clone.borrow_mut() = Some(win);
            }
        })
        .detach();
    });
    app_cx.run_until_parked();
    reopened_slot.borrow_mut().take()
}

#[test]
fn tray_keep_alive_preserves_state_and_reattaches_main_window() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");
    let app_cx = vcx.cx.clone();
    // TestPlatform uses light OS appearance; launching with forced Dark theme must preserve `system_appearance`.
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.system_appearance,
            build_tray_snapshot(&v.state, false).dark_panel
        )),
        (SystemAppearance::Light, false)
    );

    let reopen_requests = Rc::new(Cell::new(0_usize));
    let reopen_req_clone = Rc::clone(&reopen_requests);
    vcx.update(|_, app| {
        view.update(app, |gui, _| {
            gui.set_keep_alive_in_tray(true);
            gui.set_app_callbacks(
                Rc::new(move |_| {
                    reopen_req_clone.set(reopen_req_clone.get() + 1);
                }),
                Rc::new(|_| {}),
            );
        });
    });
    vcx.simulate_keystrokes("h");
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.active_host_index(),
            v.state.active_view().host_label.to_string(),
            v.state.history().len()
        )),
        (1, String::from("linux-ml"), 30)
    );

    // Closing the main window removes all windows while BaroGuiView retains telemetry & host state.
    vcx.update(|win, _| win.remove_window());
    vcx.run_until_parked();
    assert!(app_cx.update(|app| app.windows().is_empty()));
    assert_eq!(
        app_cx.read_entity(&view, |gui, _| (
            gui.state.active_host_index(),
            gui.state.history().len()
        )),
        (1, 30)
    );

    // Falling back to in-window HUD while closed in tray requests reopening the main window.
    app_cx.update(|app| {
        view.update(app, |gui, cx| {
            gui.toggle_quick_glance_from_tray(None, None, cx);
            gui.open_hud_in_window(cx);
        });
    });
    app_cx.run_until_parked();
    assert_eq!(reopen_requests.get(), 1);
    assert!(app_cx.read_entity(&view, |gui, _| gui.is_hud_in_window()));
    app_cx.update(|app| {
        view.update(app, BaroGuiView::close_quick_glance);
    });
    app_cx.run_until_parked();

    // Reopen Baro by attaching a fresh GPUI window to the preserved `BaroGuiView` entity.
    let reopened = reopen_attached_main_window(&app_cx, &view).expect("reopen main window");
    assert_eq!(app_cx.update(|app| app.windows().len()), 1);

    let mut vcx2 = VisualTestContext::from_window(reopened.into(), &app_cx);
    vcx2.refresh().expect("refresh reopened window");
    vcx2.run_until_parked();
    assert!(vcx2.debug_bounds("baro-left-rail").is_some());
    assert!(vcx2.debug_bounds("baro-hud-in-window").is_some());
    vcx2.update(|_, app| {
        view.update(app, BaroGuiView::close_hud_overlay);
    });
    vcx2.run_until_parked();
    assert_eq!(
        vcx2.read_entity(&view, |v, _| (
            v.state.active_host_index(),
            v.state.theme_mode,
            v.state.system_appearance,
            build_tray_snapshot(&v.state, false).dark_panel
        )),
        (1, GuiThemeMode::Dark, SystemAppearance::Light, false)
    );

    // Re-attached focus and keyboard controls remain active.
    vcx2.simulate_keystrokes("t");
    assert_eq!(
        vcx2.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Daylight
    );

    vcx2.update(|_, app| {
        view.update(app, |gui, _| gui.set_keep_alive_in_tray(false));
    });
    cleanup_window(vcx2);
    assert!(app_cx.update(|app| app.windows().is_empty()));
}

#[test]
fn idle_workloads_collapse_toggle_and_inspector_tree_cap_in_live_view() {
    let mut sim = SimCollector::new(77);
    let mut snap = sim.collect().expect("base snapshot");
    snap.processes.clear();

    // One large active workload with 80 worker processes (tests inspector tree cap of 64).
    let root_pid = Pid::new(500).expect("root pid");
    snap.processes.push(ProcessSample {
        pid: root_pid,
        ppid: 1,
        name: Arc::from("cargo-build"),
        cmdline: Arc::from("cargo build --release"),
        cwd: Some(Arc::from("/home/matt/repos/baro")),
        cpu_pct: NonNegF32::new(65.0),
        rss: Bytes(512 * 1024 * 1024),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
        session_tag: None,
    });
    for i in 1_u32..80 {
        snap.processes.push(ProcessSample {
            pid: Pid::new(500 + i).expect("worker pid"),
            ppid: root_pid.get(),
            name: Arc::from(format!("worker-{i:02}")),
            cmdline: Arc::from(format!("rustc worker-{i:02}")),
            cwd: Some(Arc::from("/home/matt/repos/baro")),
            cpu_pct: NonNegF32::new(0.5),
            rss: Bytes(16 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            session_tag: None,
        });
    }
    // 80 distinct idle daemons (tests default collapse to 8 + expand to 64 + overflow caption).
    for i in 0_u32..80 {
        snap.processes.push(ProcessSample {
            pid: Pid::new(2000 + i).expect("idle pid"),
            ppid: 1,
            name: Arc::from(format!("idle-svc-{i:02}")),
            cmdline: Arc::from(format!("/usr/sbin/idle-svc-{i:02}")),
            cwd: None,
            cpu_pct: NonNegF32::ZERO,
            rss: Bytes((4 + u64::from(i)) * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
            session_tag: None,
        });
    }

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.push_local_snapshot(snap);

    let (view, mut vcx) = open_window_with_state(
        state,
        TelemetrySource::DemoMulti {
            hosts: Vec::new(),
            tick_ms: 60_000,
            last_tick: Instant::now(),
        },
        size(px(1120.0), px(1200.0)),
    )
    .expect("many-procs window");

    // 1 active row (row 0) + 8 collapsed idle rows (rows 1..=8), no row 9 yet.
    assert!(vcx.debug_bounds("baro-workload-row-0").is_some());
    assert!(vcx.debug_bounds("baro-workload-row-8").is_some());
    assert!(vcx.debug_bounds("baro-workload-row-9").is_none());
    let toggle_bounds = vcx
        .debug_bounds("baro-workloads-toggle-idle")
        .expect("expand idle toggle button");
    assert!(vcx.debug_bounds("baro-workloads-idle-overflow").is_none());

    // Clicking the toggle expands idle workloads up to 64 and reveals the background overflow caption.
    vcx.simulate_click(toggle_bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.state.show_all_idle()));
    assert!(vcx.debug_bounds("baro-workload-row-64").is_some());
    assert!(vcx.debug_bounds("baro-workload-row-65").is_none());
    assert!(vcx.debug_bounds("baro-workloads-idle-overflow").is_some());

    // Clicking the active 80-process workload opens the inspector capped at 64 processes with overflow.
    let active_row = vcx
        .debug_bounds("baro-workload-row-0")
        .expect("active workload row");
    vcx.simulate_click(active_row.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-inspector").is_some());
    assert!(vcx.debug_bounds("baro-inspector-tree-overflow").is_some());

    // Keyboard shortcut `i` collapses expanded idle rows back to 8 without mouse clicks.
    vcx.simulate_keystrokes("i");
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.show_all_idle()));
    assert!(vcx.debug_bounds("baro-workload-row-9").is_none());

    // Scrubbing onto a compacted aged frame shows the partial-history indicator badge.
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            let mut extra = gui.state.history().latest().expect("latest").clone();
            for tick in 1_u64..35 {
                extra.timestamp_ms = extra.timestamp_ms.saturating_add(1_000);
                gui.state.push_local_snapshot(extra.clone());
                let _ = tick;
            }
            gui.state.scrub_to_ratio(0.0);
            cx.notify();
        });
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-workloads-aged-partial").is_some());

    cleanup_window(vcx);
}

#[test]
fn live_view_next_poll_delay_adapts_across_connecting_active_inactive_overlay_and_tray() {
    let state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    let manager = MultiHostManager::start(Vec::new());
    let (view, mut vcx) = open_window_with_state(
        state,
        TelemetrySource::LiveMulti(manager),
        size(px(1120.0), px(700.0)),
    )
    .expect("live view");
    let app_cx = vcx.cx.clone();

    // Empty connecting state polls at 100ms while window is open.
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.next_poll_delay()),
        Duration::from_millis(LIVE_CONNECTING_POLL_MS)
    );

    // An unreachable host error backs off from 100ms even while history is empty.
    vcx.update(|_, app| {
        view.update(app, |gui, _| {
            gui.state.last_poll_error = Some(String::from("connection refused"));
            gui.state.set_window_active(true);
        });
    });
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.next_poll_delay()),
        Duration::from_millis(LIVE_ACTIVE_POLL_MS)
    );

    // Push a live frame -> active = 250ms, inactive = 500ms, closed-in-tray = 1000ms, tray+Quick-Glance = 250ms.
    let mut sim = SimCollector::new(3);
    let snap = sim.collect().expect("snap");
    vcx.update(|_, app| {
        view.update(app, |gui, _| {
            gui.state.push_local_snapshot(snap);
            gui.state.set_window_active(true);
            gui.set_keep_alive_in_tray(true);
        });
    });
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.next_poll_delay()),
        Duration::from_millis(LIVE_ACTIVE_POLL_MS)
    );

    vcx.update(|_, app| {
        view.update(app, |gui, _| gui.state.set_window_active(false));
    });
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.next_poll_delay()),
        Duration::from_millis(LIVE_INACTIVE_POLL_MS)
    );

    vcx.update(|win, _| win.remove_window());
    vcx.run_until_parked();
    assert_eq!(
        app_cx.read_entity(&view, |v, _| v.next_poll_delay()),
        Duration::from_millis(LIVE_TRAY_ONLY_POLL_MS)
    );

    app_cx.update(|app| {
        view.update(app, |gui, cx| {
            gui.toggle_quick_glance_from_tray(None, None, cx);
        });
    });
    app_cx.run_until_parked();
    assert_eq!(
        app_cx.read_entity(&view, |v, _| v.next_poll_delay()),
        Duration::from_millis(LIVE_ACTIVE_POLL_MS)
    );

    app_cx.update(|app| {
        view.update(app, |gui, cx| {
            gui.set_keep_alive_in_tray(false);
            gui.close_quick_glance(cx);
        });
    });
    app_cx.run_until_parked();
}

#[test]
fn custom_lens_shortcuts_and_palette_respect_hidden_presets_and_ribbon_settings() {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut config = LensConfig {
        hide_auto: true,
        ..LensConfig::default()
    };
    config.profiles.clear();
    let mut custom = Profile::preset(Lens::General);
    custom.name = String::from("Memory focus");
    custom.metrics = vec![Metric::Memory];
    custom.ribbon = false;
    config.profiles.push(custom);
    let book = LensBook::try_from(config).expect("custom lens book");
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None)
        .with_lenses(book);
    preseed_demo_multi(&mut state, &mut sims, 10);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: Instant::now(),
    };
    let (view, mut vcx) = open_window_with_state(state, source, size(px(1280.0), px(820.0)))
        .expect("custom lens view");

    assert!(vcx.debug_bounds("baro-rail-lens-content-1").is_some());
    assert!(vcx.debug_bounds("baro-rail-lens-content-2").is_none());
    assert!(vcx.debug_bounds("baro-ribbon-canvas").is_some());

    vcx.simulate_keystrokes("2");
    vcx.refresh().expect("render custom lens");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.lens_label()),
        "Memory focus"
    );
    assert!(vcx.debug_bounds("baro-ribbon-canvas").is_none());

    vcx.simulate_keystrokes("9");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.lens_label()),
        "Memory focus"
    );
    vcx.simulate_keystrokes("1");
    vcx.refresh().expect("render default lens");
    assert!(vcx.debug_bounds("baro-ribbon-canvas").is_some());
    vcx.simulate_keystrokes("ctrl-k m e m o r y space f o c u s enter");
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.lens_label()),
        "Memory focus"
    );

    cleanup_window(vcx);
}

fn open_settings_demo() -> gpui::Result<(
    Entity<BaroGuiView>,
    VisualTestContext,
    baro_gui::settings::SimulatedBackend,
)> {
    let (view, vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30)?;
    let backend = vcx
        .read_entity(&view, |v, _| v.demo_settings())
        .ok_or_else(|| std::io::Error::other("expected demo settings"))?;
    Ok((view, vcx, backend))
}

fn settings_of(
    view: &Entity<BaroGuiView>,
    vcx: &mut VisualTestContext,
) -> baro_gui::settings::SettingsEditor {
    vcx.read_entity(view, |v, _| v.settings.clone())
}

#[test]
fn settings_keyboard_save_then_confirmed_restart_stays_local_while_viewing_peer() {
    use baro_core::settings::DaemonSettings;
    use baro_gui::settings::SettingsConfirm;
    let (view, mut vcx, backend) = open_settings_demo().expect("settings demo");
    vcx.update(|_, cx| view.update(cx, |v, _| v.state.select_host(1)));
    let peers_before = vcx.read_entity(&view, |v, _| v.state.host_count());

    vcx.simulate_keystrokes("ctrl-,");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert!(ed.open);
    assert_eq!(
        (ed.interval_draft.as_str(), ed.history_draft.as_str()),
        ("1000", "900")
    );
    assert!(vcx.debug_bounds("baro-settings-dialog").is_some());

    // Digits edit the draft instead of switching lenses.
    let lens_before = vcx.read_entity(&view, |v, _| v.state.lens);
    vcx.simulate_keystrokes("backspace backspace backspace backspace 5 0 0 enter");
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(&view, |v, _| v.state.lens), lens_before);
    let ed = settings_of(&view, &mut vcx);
    let saved = DaemonSettings::new(500, 900).expect("valid");
    assert_eq!(ed.saved, Some(saved));
    assert!(ed.restart_pending(), "active stays 1000 ms until restart");
    assert_eq!(backend.snapshot(), (saved, Some(DaemonSettings::default())));

    // Restart needs confirmation; Escape keeps the daemon running.
    vcx.simulate_keystrokes("r");
    assert_eq!(
        settings_of(&view, &mut vcx).confirm,
        Some(SettingsConfirm::Restart)
    );
    assert!(vcx.debug_bounds("baro-settings-restart-warning").is_some());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert!(ed.open && ed.confirm.is_none());
    assert_eq!(backend.snapshot().1, Some(DaemonSettings::default()));

    vcx.simulate_keystrokes("r enter");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(ed.active, Some(Ok(saved)));
    assert!(!ed.restart_pending());
    assert_eq!(backend.snapshot(), (saved, Some(saved)));

    vcx.simulate_keystrokes("r");
    let newer = DaemonSettings::new(300, 900).expect("valid settings");
    backend.set_saved(newer);
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(settings_of(&view, &mut vcx).saved, Some(newer));
    assert_eq!(backend.snapshot(), (newer, Some(saved)));
    vcx.simulate_keystrokes("r enter");
    vcx.run_until_parked();
    assert_eq!(backend.snapshot(), (newer, Some(newer)));

    // The viewed peer and fleet are untouched by the local restart.
    let (host_idx, host_count) = vcx.read_entity(&view, |v, _| {
        (v.state.active_host_index(), v.state.host_count())
    });
    assert_eq!((host_idx, host_count), (1, peers_before));

    vcx.simulate_keystrokes("escape");
    assert!(!settings_of(&view, &mut vcx).open);
    cleanup_window(vcx);
}

#[test]
fn settings_pointer_validation_conflict_reset_and_cancel() {
    use baro_core::settings::DaemonSettings;
    let (view, mut vcx, backend) = open_settings_demo().expect("settings demo");

    // Pointer access through the Command Palette.
    vcx.simulate_keystrokes("ctrl-k s e t t i n g s enter");
    vcx.run_until_parked();
    assert!(settings_of(&view, &mut vcx).open);

    // Invalid interval is rejected and nothing is written.
    let interval = vcx
        .debug_bounds("settings-interval-field")
        .expect("interval field");
    vcx.simulate_click(interval.center(), Modifiers::none());
    vcx.simulate_keystrokes("backspace backspace backspace backspace 1 0");
    let save = vcx.debug_bounds("settings-save-btn").expect("save btn");
    vcx.simulate_click(save.center(), Modifiers::none());
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert!(ed.draft().is_err());
    assert!(matches!(
        ed.notice,
        Some(baro_gui::settings::SettingsNotice::Error(_))
    ));
    assert_eq!(backend.snapshot().0, DaemonSettings::default());

    // Restart is refused while the draft is unsaved.
    let restart = vcx
        .debug_bounds("settings-restart-btn")
        .expect("restart btn");
    vcx.simulate_click(restart.center(), Modifiers::none());
    assert!(settings_of(&view, &mut vcx).confirm.is_none());

    // Fix the draft and edit history via pointer focus.
    vcx.simulate_keystrokes("0");
    let history = vcx
        .debug_bounds("settings-history-field")
        .expect("history field");
    vcx.simulate_click(history.center(), Modifiers::none());
    vcx.simulate_keystrokes("backspace backspace backspace 1 2 0");
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(
        ed.draft(),
        DaemonSettings::new(100, 120).map_err(String::from)
    );

    // Another client saves first: the draft survives and the baseline refreshes.
    let other = DaemonSettings::new(2_000, 900).expect("valid");
    backend.set_saved(other);
    vcx.simulate_click(save.center(), Modifiers::none());
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(ed.saved, Some(other));
    assert_eq!(
        (ed.interval_draft.as_str(), ed.history_draft.as_str()),
        ("100", "120")
    );
    assert!(matches!(
        ed.notice,
        Some(baro_gui::settings::SettingsNotice::Error(_))
    ));
    assert_eq!(backend.snapshot().0, other);

    // Saving again after review lands against the new baseline.
    let save_after = vcx.debug_bounds("settings-save-btn").expect("save btn");
    assert_eq!(
        save_after, save,
        "conflict notice must not shift the buttons"
    );
    vcx.simulate_click(save.center(), Modifiers::none());
    vcx.run_until_parked();
    let mine = DaemonSettings::new(100, 120).expect("valid");
    assert_eq!(backend.snapshot().0, mine);
    assert_eq!(settings_of(&view, &mut vcx).saved, Some(mine));

    // Defaults only fill the draft; Cancel closes without writing.
    let reset = vcx.debug_bounds("settings-reset-btn").expect("reset btn");
    vcx.simulate_click(reset.center(), Modifiers::none());
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(ed.draft(), Ok(DaemonSettings::default()));
    let cancel = vcx.debug_bounds("settings-cancel-btn").expect("cancel btn");
    vcx.simulate_click(cancel.center(), Modifiers::none());
    assert!(!settings_of(&view, &mut vcx).open);
    assert_eq!(backend.snapshot().0, mine);

    // Reopening reads the saved file again rather than the discarded draft.
    vcx.simulate_keystrokes("ctrl-,");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(
        (ed.interval_draft.as_str(), ed.history_draft.as_str()),
        ("100", "120")
    );
    cleanup_window(vcx);
}

#[test]
fn settings_keyboard_stop_and_start_preserve_focus_confirm_and_remote_isolation() {
    use baro_core::settings::DaemonSettings;
    use baro_gui::settings::{SettingsConfirm, SettingsField, SettingsNotice};
    let (view, mut vcx, backend) = open_settings_demo().expect("settings demo");
    vcx.update(|_, cx| view.update(cx, |v, _| v.state.select_host(1)));
    let peers_before = vcx.read_entity(&view, |v, _| v.state.host_count());

    vcx.simulate_keystrokes("ctrl-,");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-settings-daemon-status").is_some());

    vcx.simulate_keystrokes("s");
    vcx.run_until_parked();
    assert_eq!(backend.snapshot().1, Some(DaemonSettings::default()));
    assert!(matches!(
        settings_of(&view, &mut vcx).notice,
        Some(SettingsNotice::Info(_))
    ));

    vcx.simulate_keystrokes("tab x");
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(ed.focus, SettingsField::History);
    assert_eq!(ed.confirm, Some(SettingsConfirm::Stop));
    assert!(vcx.debug_bounds("baro-settings-stop-warning").is_some());

    vcx.simulate_keystrokes("tab escape");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert!(ed.open && ed.confirm.is_none());
    assert_eq!(ed.focus, SettingsField::History);
    assert_eq!(backend.snapshot().1, Some(DaemonSettings::default()));

    vcx.simulate_keystrokes("x enter");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(backend.snapshot().1, None);
    assert!(matches!(ed.active, Some(Err(_))));

    vcx.simulate_keystrokes("r");
    let ed = settings_of(&view, &mut vcx);
    assert!(ed.confirm.is_none());
    assert_eq!(backend.snapshot().1, None);
    assert!(matches!(ed.notice, Some(SettingsNotice::Error(_))));

    vcx.simulate_keystrokes("x");
    assert!(settings_of(&view, &mut vcx).confirm.is_none());

    vcx.simulate_keystrokes("backspace backspace backspace 6 0 0 s");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(backend.snapshot().1, None);
    assert_eq!(ed.history_draft, "600");
    assert!(matches!(ed.notice, Some(SettingsNotice::Error(_))));

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    let saved = DaemonSettings::new(1000, 600).expect("valid");
    assert_eq!(backend.snapshot(), (saved, None));

    let newer = DaemonSettings::new(500, 600).expect("valid");
    backend.set_saved(newer);
    vcx.simulate_keystrokes("s");
    vcx.run_until_parked();
    assert_eq!(settings_of(&view, &mut vcx).saved, Some(newer));
    assert_eq!(backend.snapshot(), (newer, None));

    vcx.simulate_keystrokes("s");
    vcx.run_until_parked();
    let ed = settings_of(&view, &mut vcx);
    assert_eq!(ed.active, Some(Ok(newer)));
    assert!(!ed.restart_pending());
    assert_eq!(backend.snapshot(), (newer, Some(newer)));

    let (host_idx, host_count) = vcx.read_entity(&view, |v, _| {
        (v.state.active_host_index(), v.state.host_count())
    });
    assert_eq!((host_idx, host_count), (1, peers_before));

    vcx.simulate_keystrokes("escape");
    assert!(!settings_of(&view, &mut vcx).open);
    cleanup_window(vcx);
}

#[test]
fn settings_pointer_start_stop_confirm_and_compact_layout_stability() {
    use baro_core::settings::DaemonSettings;
    use baro_gui::settings::SettingsConfirm;
    let (view, mut vcx) = open_demo_view(size(px(760.0), px(620.0)), 30).expect("compact demo");
    let backend = vcx
        .read_entity(&view, |v, _| v.demo_settings())
        .expect("demo settings");

    vcx.simulate_keystrokes("ctrl-,");
    vcx.run_until_parked();

    let dialog = vcx.debug_bounds("baro-settings-dialog").expect("dialog");
    let status = vcx
        .debug_bounds("baro-settings-daemon-status")
        .expect("daemon status");
    let start_btn = vcx.debug_bounds("settings-start-btn").expect("start btn");
    let stop_btn = vcx.debug_bounds("settings-stop-btn").expect("stop btn");
    let restart_btn = vcx
        .debug_bounds("settings-restart-btn")
        .expect("restart btn");
    let save_btn = vcx.debug_bounds("settings-save-btn").expect("save btn");

    for bounds in [status, start_btn, stop_btn, restart_btn, save_btn] {
        assert!(bounds.origin.x >= dialog.origin.x);
        assert!(bounds.origin.x + bounds.size.width <= dialog.origin.x + dialog.size.width);
        assert!(bounds.origin.y >= dialog.origin.y);
        assert!(bounds.origin.y + bounds.size.height <= dialog.origin.y + dialog.size.height);
    }
    assert!(status.origin.x + status.size.width <= start_btn.origin.x);
    assert!(start_btn.origin.x + start_btn.size.width <= stop_btn.origin.x);
    assert!(stop_btn.origin.x + stop_btn.size.width <= restart_btn.origin.x);

    vcx.simulate_click(stop_btn.center(), Modifiers::none());
    assert_eq!(
        settings_of(&view, &mut vcx).confirm,
        Some(SettingsConfirm::Stop)
    );
    assert!(vcx.debug_bounds("baro-settings-stop-warning").is_some());
    let keep = vcx
        .debug_bounds("settings-keep-running-btn")
        .expect("keep running btn");
    vcx.simulate_click(keep.center(), Modifiers::none());
    assert!(settings_of(&view, &mut vcx).confirm.is_none());
    assert_eq!(backend.snapshot().1, Some(DaemonSettings::default()));

    vcx.simulate_click(stop_btn.center(), Modifiers::none());
    let confirm_stop = vcx
        .debug_bounds("settings-confirm-stop-btn")
        .expect("confirm stop btn");
    vcx.simulate_click(confirm_stop.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(backend.snapshot().1, None);
    assert_eq!(vcx.debug_bounds("settings-start-btn"), Some(start_btn));
    assert_eq!(vcx.debug_bounds("settings-stop-btn"), Some(stop_btn));
    assert_eq!(vcx.debug_bounds("settings-restart-btn"), Some(restart_btn));
    assert_eq!(vcx.debug_bounds("settings-save-btn"), Some(save_btn));

    vcx.simulate_click(start_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(backend.snapshot().1, Some(DaemonSettings::default()));
    assert_eq!(vcx.debug_bounds("settings-start-btn"), Some(start_btn));
    assert_eq!(vcx.debug_bounds("settings-stop-btn"), Some(stop_btn));
    assert_eq!(vcx.debug_bounds("settings-restart-btn"), Some(restart_btn));
    assert_eq!(vcx.debug_bounds("settings-save-btn"), Some(save_btn));

    vcx.simulate_keystrokes("escape");
    backend.set_active(None);
    vcx.simulate_keystrokes("ctrl-,");
    vcx.run_until_parked();
    assert!(matches!(settings_of(&view, &mut vcx).active, Some(Err(_))));
    let start_after = vcx.debug_bounds("settings-start-btn").expect("start btn");
    assert_eq!(start_after, start_btn);
    vcx.simulate_click(start_after.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(backend.snapshot().1, Some(DaemonSettings::default()));

    cleanup_window(vcx);
}

#[test]
fn health_and_history_updates_keep_workspace_controls_and_table_in_place() {
    let mut sim = SimCollector::with_scenario(12, SimScenario::MlDataloader);
    let mut initial = sim.preseed_history(5).remove(0);
    initial.storage.psi = None;
    initial.storage.await_ms = Millis::new(0.1);
    initial.memory.psi = None;
    initial.memory.pressure_pct = Percent::new(0.0);
    initial.network.drops_per_sec = 0;
    initial.network.errs_per_sec = 0;
    let mut next = initial.clone();
    next.timestamp_ms += 1000;
    next.memory.pressure_pct = Percent::new(99.0);
    let mut recovered = initial.clone();
    recovered.timestamp_ms += 3000;
    let mut notice = initial.clone();
    notice.timestamp_ms += 2000;
    notice.network.drops_per_sec = 10_000;
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.push_local_snapshot(initial);
    let source = TelemetrySource::DemoSingle {
        sim,
        tick_ms: 60_000,
        last_tick: Instant::now(),
    };
    let (view, mut vcx) =
        open_window_with_state(state, source, size(px(1280.0), px(820.0))).expect("workspace");
    let selectors = [
        "baro-health-strip",
        "baro-ribbon-canvas",
        "pause-ribbon-btn",
        "baro-workloads-hover",
    ];
    let before = selectors.map(|id| vcx.debug_bounds(id).expect(id));
    for sample in [next, notice, recovered] {
        vcx.update(|_, app| {
            view.update(app, |gui, cx| {
                gui.state.push_local_snapshot(sample);
                cx.notify();
            });
        });
        vcx.refresh().expect("updated frame");
        vcx.run_until_parked();
        for (id, previous) in selectors.into_iter().zip(before) {
            let current = vcx.debug_bounds(id).expect(id);
            assert_eq!(current.origin, previous.origin, "{id} moved on telemetry");
            if id != "baro-workloads-hover" {
                assert_eq!(current.size, previous.size, "{id} resized on telemetry");
            }
        }
    }
    cleanup_window(vcx);
}

#[test]
fn a_short_workspace_keeps_the_first_workload_in_view() {
    let (_, mut vcx) = open_demo_view(size(px(900.0), px(610.0)), 20).expect("workspace");
    let row = vcx
        .debug_bounds("baro-workload-row-0")
        .expect("first workload");
    assert!(row.bottom() <= px(610.0), "first row offscreen: {row:?}");
    cleanup_window(vcx);
}

#[test]
fn settings_unreadable_file_reports_actions_and_preserves_the_failed_operation() {
    use baro_gui::settings::{SettingsEditor, SettingsNotice, SettingsReadout};
    let mut editor = SettingsEditor::default();
    assert!(editor.open());
    editor.apply_loaded(Err("invalid daemon.json".into()));
    assert!(editor.begin_start().is_none());
    assert!(matches!(&editor.notice, Some(SettingsNotice::Error(e)) if e.contains("cannot start")));
    assert!(!editor.request_restart());
    assert!(
        matches!(&editor.notice, Some(SettingsNotice::Error(e)) if e.contains("cannot restart"))
    );
    editor.close();
    assert!(editor.open());
    editor.apply_loaded(Ok(SettingsReadout {
        saved: baro_core::settings::DaemonSettings::default(),
        active: Err("offline".into()),
    }));
    assert!(editor.begin_start().is_some());
    editor.finish_start(Err("could not open socket".into()));
    editor.apply_loaded(Err("invalid daemon.json".into()));
    assert!(matches!(editor.notice, Some(SettingsNotice::Error(e))
        if e.contains("could not open socket") && e.contains("invalid daemon.json")));
}

type ReportLayoutBounds = (
    Bounds<Pixels>,
    Bounds<Pixels>,
    Bounds<Pixels>,
    Bounds<Pixels>,
);

fn inject_sensitive_gui_snapshot_and_markers(
    view: &Entity<BaroGuiView>,
    vcx: &mut VisualTestContext,
    export_dir: &std::path::Path,
) -> Result<ReportLayoutBounds, String> {
    use std::fmt::Write as _;

    use baro_core::markers::{
        MarkerKind, MarkerProducer, MarkerScope, MarkerText, TaskId, TaskMarker,
    };

    let (first_ts, last_ts) = vcx.update(|_, app| {
        view.update(app, |gui, cx| -> Result<(u64, u64), String> {
            gui.state.set_report_export_dir(export_dir.to_path_buf());
            let mut latest = gui
                .state
                .history()
                .latest()
                .ok_or_else(|| String::from("missing latest snapshot"))?
                .clone();
            latest.timestamp_ms = latest.timestamp_ms.saturating_add(1_000);
            latest.host.id =
                HostId::new("secret-gui-10.99.88.77").map_err(|err| err.to_string())?;
            if let Some(proc0) = latest.processes.first_mut() {
                proc0.pid = Pid::new(987_654).ok_or_else(|| String::from("invalid pid"))?;
                proc0.cmdline =
                    Arc::from("python3 --secret=gui-token-XYZ /home/matt/private-gui/run.py");
                proc0.cwd = Some(Arc::from("/home/matt/private-gui/repo"));
                proc0.session_tag = Some(Arc::from("gui-private-session-444"));
            }
            gui.state.push_local_snapshot(latest);
            cx.notify();
            let first = gui
                .state
                .history()
                .get(0)
                .ok_or_else(|| String::from("missing first snapshot"))?
                .timestamp_ms;
            let last = gui
                .state
                .history()
                .latest()
                .ok_or_else(|| String::from("missing last snapshot"))?
                .timestamp_ms;
            Ok((first, last))
        })
    })?;
    vcx.refresh().map_err(|err| err.to_string())?;
    vcx.run_until_parked();

    let before = (
        vcx.debug_bounds("baro-left-rail")
            .ok_or_else(|| String::from("missing rail bounds"))?,
        vcx.debug_bounds("baro-ribbon-canvas")
            .ok_or_else(|| String::from("missing ribbon bounds"))?,
        vcx.debug_bounds("baro-workloads-hover")
            .ok_or_else(|| String::from("missing workloads bounds"))?,
        vcx.debug_bounds("open-report-btn")
            .ok_or_else(|| String::from("missing report btn bounds"))?,
    );

    let mid_ts = first_ts + (last_ts.saturating_sub(first_ts)) / 2;
    let mut ndjson = String::from("malformed-marker-json\n");
    for i in 0..40_u64 {
        let _ = writeln!(
            ndjson,
            "{{\"producer\":\"flooder\",\"scope\":\"batch\",\"task_id\":\"f-{i}\",\"kind\":\"start\",\"timestamp_ms\":{}}}",
            mid_ts.saturating_sub(1_000) + i * 25
        );
    }
    let unapproved = TaskMarker::new(
        MarkerProducer::new("agent").map_err(|err| err.to_string())?,
        MarkerScope::new("/home/matt/private-scope").map_err(|err| err.to_string())?,
        TaskId::new("private-ticket-888").map_err(|err| err.to_string())?,
        MarkerKind::Fail,
        mid_ts,
    )
    .with_summary(
        MarkerText::new("unapproved secret=gui-password-999").map_err(|err| err.to_string())?,
        false,
    );
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            let _ = gui.state.ingest_task_marker(unapproved);
            let _ = gui.state.ingest_task_markers_ndjson(&ndjson);
            cx.notify();
        });
    });
    vcx.refresh().map_err(|err| err.to_string())?;
    vcx.run_until_parked();
    Ok(before)
}

#[test]
fn desktop_report_keyboard_copy_export_reopen_and_non_moving_markers() {
    use baro_core::markers::MAX_MARKERS_PER_PRODUCER_WINDOW;
    use baro_core::report::{IncidentReport, REPORT_SCHEMA_ID, RedactedFieldCategory};

    let export_dir =
        std::env::temp_dir().join(format!("baro-gui-report-kb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&export_dir);
    std::fs::create_dir_all(&export_dir).expect("create export dir");

    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 90).expect("demo view");
    let (before_rail, before_ribbon, before_workloads, before_report_btn) =
        inject_sensitive_gui_snapshot_and_markers(&view, &mut vcx, &export_dir)
            .expect("inject sensitive fixture");

    // Optional task markers MUST NOT move any toolbar, rail, ribbon, or workload controls.
    assert_eq!(vcx.debug_bounds("baro-left-rail"), Some(before_rail));
    assert_eq!(vcx.debug_bounds("baro-ribbon-canvas"), Some(before_ribbon));
    assert_eq!(
        vcx.debug_bounds("baro-workloads-hover"),
        Some(before_workloads)
    );
    assert_eq!(vcx.debug_bounds("open-report-btn"), Some(before_report_btn));
    assert!(!vcx.read_entity(&view, |v, _| {
        v.state.active_view().ribbon.marker_ticks.is_empty()
    }));

    // Keyboard flow: `r` opens overlay modal without shifting workspace bounds; `c` copies redacted JSON.
    vcx.simulate_keystrokes("r");
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));
    assert!(vcx.debug_bounds("baro-report-dialog").is_some());
    assert_eq!(vcx.debug_bounds("baro-ribbon-canvas"), Some(before_ribbon));

    vcx.simulate_keystrokes("c");
    vcx.run_until_parked();
    let copied_json = vcx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard JSON");
    let parsed_clip = IncidentReport::from_json_str(&copied_json).expect("valid clipboard report");
    assert_eq!(parsed_clip.schema, REPORT_SCHEMA_ID);
    assert!(!parsed_clip.redaction.automatic_upload);
    assert!(
        parsed_clip
            .redaction
            .omits(RedactedFieldCategory::CommandLines)
    );
    assert_eq!(parsed_clip.task_markers.rejected_malformed_count, 1);
    assert_eq!(
        parsed_clip.task_markers.dropped_flood_count,
        40 - MAX_MARKERS_PER_PRODUCER_WINDOW
    );
    for secret in [
        "secret-gui",
        "10.99.88.77",
        "gui-token-XYZ",
        "private-gui",
        "gui-private-session-444",
        "987654",
        "private-scope",
        "private-ticket-888",
        "gui-password-999",
    ] {
        assert!(
            !copied_json.contains(secret),
            "desktop clipboard JSON leaked `{secret}`"
        );
    }

    // `m` copies summary, `j`/`k` scroll, `x` exports locally, `o` reopens offline without mutating live buffers.
    vcx.simulate_keystrokes("m j k x");
    vcx.run_until_parked();
    let exported_path = vcx
        .read_entity(&view, |v, _| {
            v.state
                .last_exported_report_path()
                .map(std::path::Path::to_path_buf)
        })
        .expect("exported report path");
    assert!(exported_path.is_file());
    let live_frames_before = vcx.read_entity(&view, |v, _| v.state.history().len());

    vcx.simulate_keystrokes("o");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.is_report_reopened(),
            v.state.history().len()
        )),
        (true, live_frames_before)
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));

    cleanup_window(vcx);
    let _ = std::fs::remove_dir_all(&export_dir);
}

#[test]
fn desktop_report_mouse_palette_and_offline_window_parity() {
    let export_dir =
        std::env::temp_dir().join(format!("baro-gui-report-mouse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&export_dir);
    std::fs::create_dir_all(&export_dir).expect("create export dir");

    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 60).expect("demo view");
    let (_, _, _, report_btn) =
        inject_sensitive_gui_snapshot_and_markers(&view, &mut vcx, &export_dir)
            .expect("inject sensitive fixture");

    // Mouse parity: toolbar button opens, modal buttons copy summary / export / close cleanly.
    vcx.simulate_click(report_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));

    let copy_summary_btn = vcx
        .debug_bounds("report-copy-summary-btn")
        .expect("copy summary btn");
    vcx.simulate_click(copy_summary_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    let copied_summary = vcx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard summary");
    assert!(copied_summary.contains("Baro redacted incident report (v1, baro.incident_report.v1)"));
    assert!(!copied_summary.contains("gui-password-999"));

    let export_btn = vcx.debug_bounds("report-export-btn").expect("export btn");
    vcx.simulate_click(export_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    let exported_path = vcx
        .read_entity(&view, |v, _| {
            v.state
                .last_exported_report_path()
                .map(std::path::Path::to_path_buf)
        })
        .expect("exported path");

    let close_btn = vcx.debug_bounds("report-close-btn").expect("close btn");
    vcx.simulate_click(close_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));

    // Command Palette also opens redacted report preview via keyboard search.
    vcx.simulate_keystrokes("ctrl-k p r e v i e w space r e d a c t e d enter");
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    cleanup_window(vcx);

    // Reopen saved file in a completely offline `TelemetrySource::OfflineReport` window (zero live host access).
    let mut offline_state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    offline_state
        .open_offline_report_session(&exported_path)
        .expect("reopen offline");
    let (offline_view, mut offline_vcx) = open_window_with_state(
        offline_state,
        TelemetrySource::OfflineReport,
        size(px(1120.0), px(700.0)),
    )
    .expect("offline window");
    assert!(offline_vcx.read_entity(&offline_view, |v, _| {
        v.state.is_report_modal_open() && v.state.is_report_reopened()
    }));
    assert!(offline_vcx.debug_bounds("baro-report-dialog").is_some());
    // Closing and re-opening (`Esc` then `r`) in offline mode preserves the loaded offline document!
    offline_vcx.simulate_keystrokes("escape r");
    offline_vcx.run_until_parked();
    assert!(offline_vcx.read_entity(&offline_view, |v, _| {
        v.state.is_report_modal_open()
            && v.state.is_report_reopened()
            && v.state
                .report_preview()
                .is_some_and(|r| r.coverage.sample_count > 0)
    }));
    cleanup_window(offline_vcx);

    // Exported desktop filename is neutral (no host alias embedded).
    let fname = exported_path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("fname");
    assert!(fname.starts_with("baro-incident-"));
    assert!(!fname.contains("host-"));

    let _ = std::fs::remove_dir_all(&export_dir);
}

#[test]
fn desktop_reopen_replaces_stale_status_on_error_and_aligns_ribbon_markers() {
    use baro_core::markers::{MarkerKind, MarkerProducer, MarkerScope, TaskId, TaskMarker};

    let export_dir =
        std::env::temp_dir().join(format!("baro-gui-report-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&export_dir);
    std::fs::create_dir_all(&export_dir).expect("create err dir");

    let mut err_state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    err_state.set_report_export_dir(export_dir.clone());
    err_state.open_report_preview();
    let exported_path = err_state
        .export_active_report_default()
        .expect("export baseline");
    std::fs::write(&exported_path, "{broken json").expect("corrupt file");
    assert!(err_state.reopen_last_exported_report().is_err());
    assert!(
        err_state
            .report_status
            .as_deref()
            .is_some_and(|s| s.starts_with("Reopen failed:"))
    );
    let _ = std::fs::remove_dir_all(&export_dir);

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    let mut sim = SimCollector::with_scenario(3, SimScenario::AgentsMemory);
    let base = sim.preseed_history(1).remove(0);
    for ts in [0_u64, 1_000, 61_000, 62_000] {
        let mut frame = base.clone();
        frame.timestamp_ms = ts;
        state.push_local_snapshot(frame);
    }
    let _ = state.ingest_task_marker(TaskMarker::new(
        MarkerProducer::new("ci").expect("p"),
        MarkerScope::new("build").expect("s"),
        TaskId::new("t1").expect("id"),
        MarkerKind::Fail,
        1_000,
    ));
    let ticks = state.active_view().ribbon.marker_ticks;
    assert_eq!(ticks.len(), 1);
    let ratio = ticks.first().expect("tick").ratio;
    // Frame index 1 of 4 maps to 1/3 (~0.333), matching the ribbon sample & scrub cursor (not 1/62 = 0.016).
    assert!(
        (ratio - (1.0 / 3.0)).abs() < 0.02,
        "expected marker ratio ~0.333 aligned to frame index, got {ratio}"
    );

    // Long-running span starting before retained history (10_000..=61_000 vs retained 20_000..=62_000)
    // must draw ONLY the in-window Finish boundary at 61_000 and never a fabricated Start at frame 0.
    let mut clipped_state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    for ts in [20_000_u64, 40_000, 61_000, 62_000] {
        let mut frame = base.clone();
        frame.timestamp_ms = ts;
        clipped_state.push_local_snapshot(frame);
    }
    let _ = clipped_state.ingest_task_marker(
        TaskMarker::new(
            MarkerProducer::new("ci").expect("p"),
            MarkerScope::new("long-job").expect("s"),
            TaskId::new("t-span").expect("id"),
            MarkerKind::Start,
            10_000,
        )
        .with_end_timestamp_ms(61_000)
        .expect("end ts"),
    );
    let clipped_ticks = clipped_state.active_view().ribbon.marker_ticks;
    assert_eq!(clipped_ticks.len(), 1);
    let only = clipped_ticks.first().expect("end tick");
    assert_eq!(only.kind, MarkerKind::Finish);
    assert!(
        (only.ratio - (2.0 / 3.0)).abs() < 0.02,
        "expected in-window end tick at ~0.667, got {}",
        only.ratio
    );
}

#[test]
fn desktop_palette_preserves_reopened_report_for_copy_and_peer_provenance_updates_report() {
    use baro_core::report::{
        HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions, save_incident_report_file,
    };

    let dir = std::env::temp_dir().join(format!("baro-gui-pal-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let saved_path = dir.join("baro-incident-offline.json");
    let saved_report = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("offline-archived-box").expect("alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("saved report");
    let _ = save_incident_report_file(&saved_path, &saved_report).expect("save");

    let (view, mut vcx) = open_demo_view(size(px(1200.0), px(720.0)), 16).expect("demo view");
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state
                .reopen_report_from_file(&saved_path)
                .expect("reopen in live session");
            gui.state.apply_peer_update(PeerUpdate::Provenance {
                host_idx: 0,
                source_kind: ReplaySourceKind::LiveDaemon,
                history_capacity: Some(30),
                tick_ms: Some(1_000),
            });
            cx.notify();
        });
    });
    vcx.run_until_parked();

    // Opening Command Palette (`Ctrl+K`) while viewing a reopened report and running Copy JSON
    // MUST copy the displayed reopened report (`offline-archived-box`), NOT live telemetry.
    vcx.simulate_keystrokes("ctrl-k");
    vcx.run_until_parked();
    vcx.update(|_, app| {
        view.update(app, |gui, cx| {
            gui.state
                .set_palette_query(String::from("Copy redacted incident report JSON"));
            let executed = gui.state.execute_selected_palette_command();
            assert_eq!(executed, Some(baro_gui::actions::GuiAction::CopyReportJson));
            let active = gui.state.active_or_built_report().expect("active report");
            assert_eq!(active.host_alias.as_str(), "offline-archived-box");
            let built_live = gui
                .state
                .build_active_incident_report()
                .expect("live build");
            assert_eq!(
                built_live.provenance.source_history_capacity_frames,
                Some(30)
            );
            assert_eq!(built_live.provenance.cadence_ms, Some(1_000));
            cx.notify();
        });
    });

    cleanup_window(vcx);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gui_live_preview_copy_and_export_fail_closed_when_marker_file_overflows() {
    use baro_core::markers::MAX_MARKER_INPUT_BYTES;
    use baro_core::report::load_incident_report_file;

    let dir = std::env::temp_dir().join(format!("baro-gui-live-overflow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let markers_path = dir.join("markers.ndjson");

    let mut sim = SimCollector::with_scenario(13, SimScenario::MlDataloader);
    let frames = sim.preseed_history(8);
    let ts = frames.last().expect("frame").timestamp_ms;
    let line = format!(
        "{{\"producer\":\"bench-runner\",\"scope\":\"epoch-1\",\"task_id\":\"run-1\",\"kind\":\"start\",\"timestamp_ms\":{ts},\"summary\":\"clean approved phase\",\"approved_for_export\":true}}\n"
    );
    std::fs::write(&markers_path, &line).expect("write marker");

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Compact);
    for frame in frames {
        state.push_peer_snapshot(0, frame);
    }
    state.set_report_export_dir(dir.clone());
    let _ = state
        .attach_markers_file(markers_path.clone())
        .expect("attach");
    state.open_report_preview();
    assert_eq!(
        state
            .report_preview()
            .and_then(|r| r.task_markers.markers.first())
            .and_then(|m| m.approved_summary.as_deref()),
        Some("clean approved phase")
    );

    // Export an offline copy before overflow so we can verify reopened offline reports stay immutable.
    let offline_path = state
        .export_active_report_default()
        .expect("export clean report");

    // Grow the watched marker file past 256 KiB while the live preview modal remains open.
    let oversized = format!("{line}{}\n", "y".repeat(MAX_MARKER_INPUT_BYTES + 128));
    std::fs::write(&markers_path, oversized).expect("write oversized");

    // Copy/export from the open live preview must rebuild and fail closed instead of returning stale preview.
    let active_for_copy = state.active_or_built_report().expect("active copy report");
    assert!(active_for_copy.task_markers.stale_source);
    assert!(
        active_for_copy
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none()),
        "copied live preview must fail closed on marker file overflow"
    );
    let exported_path = state
        .export_active_report_default()
        .expect("export fail-closed report");
    let exported = load_incident_report_file(&exported_path).expect("reload exported");
    assert!(exported.task_markers.stale_source);
    assert!(
        exported
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none())
    );

    // Reopening the previously exported clean offline report must stay unaffected by the watched file.
    state
        .reopen_report_from_file(&offline_path)
        .expect("reopen clean offline report");
    let active_offline = state
        .active_or_built_report()
        .expect("active offline report");
    assert!(!active_offline.task_markers.stale_source);
    assert_eq!(
        active_offline
            .task_markers
            .markers
            .first()
            .and_then(|m| m.approved_summary.as_deref()),
        Some("clean approved phase")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gui_offline_session_survives_close_and_failed_reopen_and_live_refresh_keeps_ts() {
    use baro_core::markers::MAX_MARKER_INPUT_BYTES;
    use baro_core::report::{
        HostAlias, IncidentReport, ReportBuildOptions, save_incident_report_file,
    };

    let dir = std::env::temp_dir().join(format!("baro-gui-r9-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");

    // 1. Offline-only session: close modal -> delete source file -> failed reopen must stay ReopenedOffline.
    let saved_path = dir.join("archived.json");
    let archived = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("offline-keep-me").expect("alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("archived report");
    let _ = save_incident_report_file(&saved_path, &archived).expect("save archived");

    let mut offline_state = GuiState::new(GuiThemeMode::Dark, Density::Compact);
    offline_state.set_report_export_dir(dir.clone());
    offline_state
        .open_offline_report_session(&saved_path)
        .expect("open offline session");
    offline_state.close_report_preview();
    std::fs::remove_file(&saved_path).expect("remove archived source");
    assert!(offline_state.reopen_last_exported_report().is_err());
    assert!(offline_state.is_report_modal_open());
    assert!(
        offline_state.is_report_reopened(),
        "failed reopen in offline session must remain ReopenedOffline, not enter PreviewLive"
    );
    let active = offline_state
        .active_or_built_report()
        .expect("active offline report");
    assert_eq!(active.host_alias.as_str(), "offline-keep-me");

    // 2. Live preview: advancing telemetry + marker overflow must preserve the frozen telemetry timestamp.
    let markers_path = dir.join("markers.ndjson");
    let mut sim = SimCollector::with_scenario(13, SimScenario::MlDataloader);
    let mut initial = sim.preseed_history(28);
    let later = initial.split_off(8);
    let frozen_ts = initial.last().expect("frame").timestamp_ms;
    let line = format!(
        "{{\"producer\":\"bench-runner\",\"scope\":\"epoch-1\",\"task_id\":\"run-1\",\"kind\":\"start\",\"timestamp_ms\":{frozen_ts},\"summary\":\"initial phase\",\"approved_for_export\":true}}\n"
    );
    std::fs::write(&markers_path, &line).expect("write marker");

    let mut live_state = GuiState::new(GuiThemeMode::Dark, Density::Compact);
    for frame in initial {
        live_state.push_peer_snapshot(0, frame);
    }
    let _ = live_state
        .attach_markers_file(markers_path.clone())
        .expect("attach");
    live_state.open_report_preview();
    for frame in later {
        live_state.push_peer_snapshot(0, frame);
    }
    let oversized = format!("{line}{}\n", "z".repeat(MAX_MARKER_INPUT_BYTES + 128));
    std::fs::write(&markers_path, oversized).expect("write oversized");

    let refreshed = live_state.active_or_built_report().expect("refreshed copy");
    assert_eq!(
        refreshed
            .target_measurements
            .as_ref()
            .map(|m| m.timestamp_ms),
        Some(frozen_ts),
        "GUI live marker refresh must preserve frozen preview telemetry timestamp"
    );
    assert!(refreshed.task_markers.stale_source);
    assert!(
        refreshed
            .task_markers
            .markers
            .iter()
            .all(|m| m.producer_redacted && m.scope_redacted && m.approved_summary.is_none())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn report_modal_closes_before_settings_manage_and_information_panels() {
    let (view, mut vcx) = open_demo_view(size(px(1280.0), px(820.0)), 30).expect("demo view");

    vcx.simulate_keystrokes("r");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-report-dialog").is_some());

    // Ctrl+, must close the report modal so Settings is visibly on top (never hidden underneath).
    vcx.simulate_keystrokes("ctrl-,");
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));
    assert!(vcx.debug_bounds("baro-report-dialog").is_none());
    assert!(vcx.debug_bounds("baro-settings-dialog").is_some());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    // Ctrl+Shift+M must also close the report modal before opening Manage.
    vcx.simulate_keystrokes("r");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-report-dialog").is_some());
    vcx.simulate_keystrokes("ctrl-shift-m");
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));
    assert!(vcx.debug_bounds("baro-report-dialog").is_none());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    // Native Help menu action (AboutBaro) must also close the report modal cleanly.
    vcx.simulate_keystrokes("r");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-report-dialog").is_some());
    vcx.dispatch_action(baro_gui::actions::AboutBaro);
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));
    assert!(vcx.debug_bounds("baro-report-dialog").is_none());
    assert!(vcx.read_entity(&view, |v, _| matches!(
        v.state.panel,
        Some(baro_gui::state::Panel::About)
    )));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    // Command Palette About action must also close the report modal cleanly.
    vcx.simulate_keystrokes("r");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("baro-report-dialog").is_some());
    vcx.simulate_keystrokes("ctrl-k a b o u t enter");
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.state.is_report_modal_open()));
    assert!(vcx.debug_bounds("baro-report-dialog").is_none());
    assert!(vcx.read_entity(&view, |v, _| matches!(
        v.state.panel,
        Some(baro_gui::state::Panel::About)
    )));
    cleanup_window(vcx);
}

#[test]
fn gui_report_preserves_pinned_baseline_in_scrubbed_and_live_modes_and_custom_thresholds() {
    let (slots, mut sims) = demo_multi_host_collectors();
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
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None)
        .with_lenses(book);
    preseed_demo_multi(&mut state, &mut sims, 40);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: Instant::now(),
    };
    let (view, mut vcx) = open_window_with_state(state, source, size(px(1280.0), px(820.0)))
        .expect("custom lens report view");

    // Select custom lens slot 1 ("Strict memory"), scrub back, pin baseline, advance target, and open Report.
    vcx.simulate_keystrokes("2 [ [ [ p ] r");
    vcx.run_until_parked();
    let (pinned_ts, report) = vcx.read_entity(&view, |v, _| {
        (v.state.pinned_time(), v.state.report_preview().cloned())
    });
    let report = report.expect("report preview open");
    assert_eq!(report.requested_range.pinned_baseline_ms, pinned_ts);
    assert_eq!(report.baseline.selected_timestamp_ms, pinned_ts);
    assert!(
        report
            .uncertainties
            .iter()
            .any(|u| u.code == "custom_lens_preset_thresholds"),
        "expected custom threshold disclosure in GUI report: {:?}",
        report.uncertainties
    );
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    // Returning to live clears the pinned baseline so the next report returns to default live targeting.
    vcx.simulate_keystrokes("space r");
    vcx.run_until_parked();
    let live_report = vcx
        .read_entity(&view, |v, _| v.state.report_preview().cloned())
        .expect("live gui report");
    assert_eq!(live_report.requested_range.pinned_baseline_ms, None);
    assert_eq!(live_report.requested_range.target_ms, None);
    cleanup_window(vcx);
}
