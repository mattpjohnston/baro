#![forbid(unsafe_code)]

use baro_core::hosts::PeerStatus;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, Lens};
use baro_gui::actions::CloseWindow;
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use gpui::{
    AppContext as _, Entity, Modifiers, MouseButton, Pixels, Point, Size, TestAppContext,
    VisualTestContext, px, size,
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
    assert_eq!(lens, Lens::Gaming);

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

    let density_btn = vcx
        .debug_bounds("toggle-density-btn")
        .expect("density button");
    vcx.simulate_click(density_btn.center(), Modifiers::none());
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.density),
        Density::Compact
    );

    let theme_btn = vcx.debug_bounds("toggle-theme-btn").expect("theme button");
    vcx.simulate_click(theme_btn.center(), Modifiers::none());
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.theme_mode),
        GuiThemeMode::Daylight
    );
    assert!(vcx.debug_bounds("baro-ribbon-canvas").is_some());

    // Shrinking below 760px auto-hides rail + toggle button and ignores `b` toggle.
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
