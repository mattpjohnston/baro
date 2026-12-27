#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::time::Instant;

use baro_core::report::{HostAlias, IncidentReport, ReportBuildOptions, save_incident_report_file};
use baro_core::sim::{SimCollector, SimScenario};
use baro_gui::actions::GuiAction;
use baro_gui::hud::{
    HUD_HEIGHT_PX, HUD_MARGIN_PX, HudCorner, OverlayDisplayServer,
    build_overlay_window_plan_with_insets, hud_a11y_label,
};
use baro_gui::quick_glance::{
    QUICK_GLANCE_MARGIN_PX, QUICK_GLANCE_WIDTH_PX, QuickGlanceTarget,
    build_quick_glance_window_plan_with_insets,
};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode, PlatformChrome, TargetOs};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
    scroll_thumb_geometry,
};
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, Pixels, Size, TestAppContext, VisualTestContext,
    point, px, size,
};

fn open_multi_host_gui(
    active_host: usize,
    density: Density,
    viewport: Size<Pixels>,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, active_host, GuiThemeMode::Dark, density, None);
    preseed_demo_multi(&mut state, &mut sims, 120);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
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

fn a11y_tree(vcx: &mut VisualTestContext) -> serde_json::Value {
    vcx.simulate_accessibility_activation();
    let _ = vcx.refresh();
    vcx.run_until_parked();
    let raw = vcx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

fn a11y_nodes(tree: &serde_json::Value) -> Vec<&serde_json::Value> {
    tree.get("nodes")
        .and_then(serde_json::Value::as_object)
        .map_or_default(|map| map.values().collect())
}

fn focused_a11y_node(tree: &serde_json::Value) -> Option<(String, String)> {
    let id = tree
        .get("active_descendant_focus")
        .and_then(serde_json::Value::as_str)
        .or_else(|| tree.get("gpui_focus").and_then(serde_json::Value::as_str))?;
    let node = tree.get("nodes")?.get(id)?;
    let role = node
        .pointer("/aria/role")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let label = node
        .pointer("/aria/label")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some((role, label))
}

#[test]
fn gui_01_short_viewports_keep_primary_workload_visible_and_scroll_sidebar() -> gpui::Result<()> {
    for (w, h) in [(1120.0, 510.0), (900.0, 510.0)] {
        for density in [Density::Comfortable, Density::Compact] {
            let (_, mut vcx) = open_multi_host_gui(1, density, size(px(w), px(h)))?;
            let row0 = vcx
                .debug_bounds("baro-workload-row-0")
                .expect("primary workload row");
            let investigate = vcx
                .debug_bounds("baro-action-investigate")
                .expect("investigate peak action");
            assert!(
                row0.bottom() <= px(h),
                "primary workload clipped at {w}x{h} ({density:?}): {row0:?}"
            );
            assert!(
                investigate.bottom() <= px(h),
                "investigation action clipped at {w}x{h} ({density:?}): {investigate:?}"
            );
            close_gui(vcx);
        }
    }

    let (_, mut vcx) = open_multi_host_gui(1, Density::Comfortable, size(px(900.0), px(420.0)))?;
    let investigate_420 = vcx
        .debug_bounds("baro-action-investigate")
        .expect("investigate peak action at 900x420");
    assert!(
        investigate_420.size.height >= px(20.0),
        "investigation action must not squish vertically at 900x420: {investigate_420:?}"
    );
    let footer = vcx
        .debug_bounds("baro-rail-footer")
        .expect("pinned rail footer");
    let rail_scroll = vcx
        .debug_bounds("baro-rail-scroll")
        .expect("scrollable rail region");
    assert!(
        footer.bottom() <= px(420.0),
        "sidebar footer clipped off-screen at 900x420: {footer:?}"
    );
    assert!(
        rail_scroll.bottom() <= footer.top() + px(1.0),
        "sidebar scroll region must stay above pinned footer: scroll={rail_scroll:?} footer={footer:?}"
    );
    assert!(vcx.debug_bounds("baro-rail-scroll-cue").is_some());
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_02_sidebar_host_labels_have_full_width_without_2_to_4_char_truncation() -> gpui::Result<()> {
    for (density, min_label_w) in [(Density::Compact, 118.0), (Density::Comfortable, 146.0)] {
        let (_, mut vcx) = open_multi_host_gui(1, density, size(px(1440.0), px(900.0)))?;
        for (idx, sel) in [
            "baro-rail-host-label-0",
            "baro-rail-host-label-1",
            "baro-rail-host-label-2",
        ]
        .into_iter()
        .enumerate()
        {
            let bounds = vcx.debug_bounds(sel).expect("host label bounds");
            assert!(
                bounds.size.width >= px(min_label_w),
                "host label {idx} too narrow in {density:?}: {bounds:?} (expected >= {min_label_w}px)"
            );
        }
        close_gui(vcx);
    }
    Ok(())
}

#[test]
fn gui_03_about_baro_renders_synchronous_blue_dial_mark() -> gpui::Result<()> {
    let (view, mut vcx) =
        open_multi_host_gui(1, Density::Comfortable, size(px(1280.0), px(800.0)))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.state.apply_action(GuiAction::About);
            cx.notify();
        });
    });
    vcx.refresh()?;
    vcx.run_until_parked();

    let mark = vcx
        .debug_bounds("baro-about-mark")
        .expect("About Baro blue dial mark must render immediately");
    assert!((mark.size.width - px(78.0)).abs() < px(0.5));
    assert!((mark.size.height - px(78.0)).abs() < px(0.5));
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_04_what_changed_displays_actual_active_lens_label() -> gpui::Result<()> {
    let (_, mut vcx) = open_multi_host_gui(1, Density::Comfortable, size(px(1280.0), px(800.0)))?;
    // Switch to slot 4 ("Compute") and investigate peak (`x`).
    vcx.simulate_keystrokes("4 x");
    let tree = a11y_tree(&mut vcx);
    let dialog_desc = a11y_nodes(&tree)
        .into_iter()
        .find(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Dialog")
                && n.pointer("/aria/label").and_then(serde_json::Value::as_str)
                    == Some("What changed?")
        })
        .and_then(|n| {
            n.pointer("/aria/description")
                .and_then(serde_json::Value::as_str)
        })
        .expect("What changed? dialog description");
    assert!(
        dialog_desc.contains("Compute lens"),
        "expected active Compute lens in What changed? subtitle, got: {dialog_desc:?}"
    );
    assert!(
        !dialog_desc.contains("Default lens"),
        "must not hardcode Default lens when Compute is active: {dialog_desc:?}"
    );
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_05_offline_report_mode_hides_live_controls_and_recovers_cleanly_on_escape()
-> gpui::Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("baro-gui-offline-ux-{stamp}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("incident.json");
    let frames = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(30);
    let report = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("offline-host").expect("alias"),
            ..ReportBuildOptions::default()
        },
    )
    .expect("build report");
    let _ = save_incident_report_file(&path, &report).expect("save report");

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state
        .open_offline_report_session(&path)
        .expect("open offline session");
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1120.0), px(700.0)), |window, cx| {
        BaroGuiView::new(state, TelemetrySource::OfflineReport, window, cx)
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();

    assert!(vcx.debug_bounds("baro-report-dialog").is_some());
    for forbidden in [
        "toggle-rail-btn",
        "manage-btn",
        "open-palette-btn",
        "baro-left-rail",
        "baro-ribbon-section",
        "baro-action-pin",
        "jump-spike-btn",
    ] {
        assert!(
            vcx.debug_bounds(forbidden).is_none(),
            "live control {forbidden} must be hidden in offline report mode"
        );
    }

    // Escape closes the report modal onto a clean offline summary card (not waiting for telemetry).
    vcx.simulate_keystrokes("escape");
    assert!(vcx.debug_bounds("baro-report-dialog").is_none());
    assert!(vcx.debug_bounds("baro-offline-card").is_some());
    assert!(vcx.debug_bounds("baro-ribbon-section").is_none());

    // Live modal shortcuts stay disabled in offline mode.
    vcx.simulate_keystrokes("ctrl-, ctrl-shift-m ctrl-k");
    assert!(vcx.debug_bounds("baro-settings-dialog").is_none());
    assert!(vcx.debug_bounds("baro-management").is_none());
    assert!(vcx.debug_bounds("baro-palette-dialog").is_none());

    // Pressing `r` reopens the preserved offline report cleanly.
    vcx.simulate_keystrokes("r");
    assert!(vcx.read_entity(&view, |v, _| {
        v.state.is_report_modal_open() && v.state.is_report_reopened()
    }));
    assert!(vcx.debug_bounds("baro-report-dialog").is_some());

    close_gui(vcx);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_06_command_palette_and_appearance_fit_short_and_narrow_viewports_with_scroll_cues()
-> gpui::Result<()> {
    for (w, h) in [(900.0, 420.0), (900.0, 510.0), (640.0, 700.0)] {
        let (_, mut vcx) = open_multi_host_gui(1, Density::Comfortable, size(px(w), px(h)))?;
        vcx.simulate_keystrokes("ctrl-k");
        let palette = vcx
            .debug_bounds("baro-palette-dialog")
            .expect("palette dialog bounds");
        let footer = vcx
            .debug_bounds("baro-palette-footer")
            .expect("palette footer bounds");
        assert!(
            palette.top() >= px(0.0) && palette.bottom() <= px(h),
            "palette overflowed {w}x{h}: {palette:?}"
        );
        assert!(
            footer.bottom() <= palette.bottom() + px(1.0),
            "palette footer clipped at {w}x{h}: footer={footer:?} palette={palette:?}"
        );
        assert!(vcx.debug_bounds("baro-palette-scroll-cue").is_some());

        vcx.simulate_keystrokes("escape");
        vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
        vcx.refresh()?;
        vcx.run_until_parked();
        let prefs = vcx
            .debug_bounds("baro-prefs-modal")
            .expect("prefs modal bounds");
        let done = vcx.debug_bounds("prefs-close-btn").expect("Done button");
        assert!(
            prefs.top() >= px(0.0) && prefs.bottom() <= px(h),
            "Appearance modal overflowed {w}x{h}: {prefs:?}"
        );
        assert!(
            done.top() >= prefs.top() && done.bottom() <= prefs.bottom(),
            "Pinned Done header button clipped at {w}x{h}: done={done:?} prefs={prefs:?}"
        );
        assert!(vcx.debug_bounds("baro-prefs-scroll-cue").is_some());
        close_gui(vcx);
    }
    Ok(())
}

#[test]
fn gui_07_hud_and_quick_glance_clear_toolbar_and_avoid_collision() {
    let display = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0)));
    let toolbar_clearance = px(44.0);
    let hud_plan = build_overlay_window_plan_with_insets(
        OverlayDisplayServer::Wayland,
        HudCorner::TopRight,
        display,
        None,
        toolbar_clearance,
        px(0.0),
    )
    .expect("hud plan");
    assert!(
        hud_plan.target_bounds.origin.y >= toolbar_clearance,
        "HUD must clear top toolbar: {:?}",
        hud_plan.target_bounds
    );

    let qg_top =
        toolbar_clearance.max(px(HUD_MARGIN_PX)) + px(HUD_HEIGHT_PX + QUICK_GLANCE_MARGIN_PX);
    let chrome = PlatformChrome::for_mode(TargetOs::Linux, GuiThemeMode::Dark, false, false);
    let qg_plan = build_quick_glance_window_plan_with_insets(
        QuickGlanceTarget {
            server: OverlayDisplayServer::Wayland,
            anchor: None,
            display_bounds: display,
            display_id: None,
            peer_count: 3,
            target_os: TargetOs::Linux,
            chrome,
            wayland_layer_shell: true,
        },
        qg_top,
    );
    assert!(
        qg_plan.target_bounds.origin.y >= hud_plan.target_bounds.bottom(),
        "Quick-Glance must sit below TopRight HUD without overlap: hud={:?} qg={:?}",
        hud_plan.target_bounds,
        qg_plan.target_bounds
    );

    // Reverse open order: HUD opened while Quick-Glance already occupies TopRight shifts left cleanly.
    let qg_first = build_quick_glance_window_plan_with_insets(
        QuickGlanceTarget {
            server: OverlayDisplayServer::Wayland,
            anchor: None,
            display_bounds: display,
            display_id: None,
            peer_count: 3,
            target_os: TargetOs::Linux,
            chrome,
            wayland_layer_shell: true,
        },
        toolbar_clearance,
    );
    let hud_side = build_overlay_window_plan_with_insets(
        OverlayDisplayServer::Wayland,
        HudCorner::TopRight,
        display,
        None,
        toolbar_clearance,
        px(QUICK_GLANCE_WIDTH_PX + QUICK_GLANCE_MARGIN_PX + 8.0),
    )
    .expect("side HUD plan");
    assert!(
        hud_side.target_bounds.right() <= qg_first.target_bounds.origin.x,
        "HUD opened beside Quick-Glance must not overlap it: hud={:?} qg={:?}",
        hud_side.target_bounds,
        qg_first.target_bounds
    );
}

#[test]
fn gui_07_hud_frame_exposes_accessible_status_label() -> gpui::Result<()> {
    let (view, mut vcx) =
        open_multi_host_gui(2, Density::Comfortable, size(px(1280.0), px(800.0)))?;
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::open_hud_in_window);
    });
    let expected_label = vcx.read_entity(&view, |gui, _| {
        hud_a11y_label(&baro_gui::hud::build_hud_readout(&gui.state.active_view()))
    });
    assert!(expected_label.starts_with("Gaming HUD · win-gaming"));
    let tree = a11y_tree(&mut vcx);
    assert!(
        a11y_nodes(&tree).into_iter().any(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Status")
                && n.pointer("/aria/label").and_then(serde_json::Value::as_str)
                    == Some(expected_label.as_str())
        }),
        "expected accessible HUD Status node {expected_label:?} in {tree}"
    );
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_08_redacted_report_modal_exposes_dialog_focus_body_and_export_status() -> gpui::Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("baro-gui-report-a11y-{stamp}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;

    let (view, mut vcx) =
        open_multi_host_gui(1, Density::Comfortable, size(px(1280.0), px(800.0)))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| gui.state.set_report_export_dir(dir.clone()));
    });
    vcx.simulate_keystrokes("r");
    let tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_a11y_node(&tree),
        Some((
            String::from("Dialog"),
            String::from("Redacted incident report")
        )),
        "Report modal must have Dialog role and initial focus: {tree}"
    );
    let nodes = a11y_nodes(&tree);
    assert!(
        nodes.iter().any(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Status")
                && n.pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| s.contains("Strict redaction active"))
        }),
        "expected named report status node"
    );
    assert!(
        nodes.iter().any(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Label")
                && n.pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| s.contains("Coverage:"))
        }),
        "expected report summary body lines in a11y tree"
    );

    // Export updates the accessible Status node with the export confirmation.
    vcx.simulate_keystrokes("x");
    let exported_tree = a11y_tree(&mut vcx);
    assert!(
        a11y_nodes(&exported_tree).into_iter().any(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Status")
                && n.pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| s.contains("Exported ") && s.contains("bytes locally"))
        }),
        "expected export confirmation in report Status node"
    );

    close_gui(vcx);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_09_daemon_settings_exposes_named_status_and_single_validation_error() -> gpui::Result<()> {
    let (_, mut vcx) = open_multi_host_gui(1, Density::Comfortable, size(px(1280.0), px(800.0)))?;
    vcx.simulate_keystrokes("ctrl-,");
    let open_tree = a11y_tree(&mut vcx);
    let open_nodes = a11y_nodes(&open_tree);
    assert!(
        open_nodes.iter().any(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Status")
                && n.pointer("/aria/label").and_then(serde_json::Value::as_str)
                    == Some("Local daemon · Running")
        }),
        "Daemon status node must expose non-empty aria label"
    );
    assert!(
        !open_nodes.iter().any(|n| {
            n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Status")
                && n.pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .is_empty()
        }),
        "Daemon settings must not emit empty-name Status nodes"
    );

    // Clear `1000`, type `5`, submit `enter` -> error exposed ONCE as a named Alert (no duplicate).
    vcx.simulate_keystrokes("backspace backspace backspace backspace 5 enter");
    let err_tree = a11y_tree(&mut vcx);
    let err_nodes = a11y_nodes(&err_tree);
    let err_text = "Sampling interval must be at least 50 ms";
    let matching_nodes: Vec<_> = err_nodes
        .iter()
        .filter(|n| {
            n.pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.contains(err_text))
                || n.pointer("/aria/value")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| s.contains(err_text))
        })
        .collect();
    assert_eq!(
        matching_nodes.len(),
        1,
        "Validation error must appear exactly once, not duplicated: {matching_nodes:?}"
    );
    let err_node = matching_nodes.first().expect("validation error node");
    assert_eq!(
        err_node
            .pointer("/aria/role")
            .and_then(serde_json::Value::as_str),
        Some("Alert")
    );
    assert_eq!(
        err_node
            .pointer("/aria/label")
            .and_then(serde_json::Value::as_str),
        Some(err_text)
    );
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_10_inspector_a11y_and_expanded_workspace_tab_ring() -> gpui::Result<()> {
    let (_, mut vcx) = open_multi_host_gui(1, Density::Comfortable, size(px(1440.0), px(900.0)))?;
    vcx.simulate_keystrokes("enter");
    let tree = a11y_tree(&mut vcx);
    let nodes = a11y_nodes(&tree);

    assert!(nodes.iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Region")
            && n.pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.starts_with("Workload inspector · "))
    }));
    assert!(nodes.iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Heading")
            && n.pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.contains("train_eval.py"))
    }));
    assert!(nodes.iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Label")
            && n.pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.starts_with("Directory "))
    }));
    assert!(nodes.iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Label")
            && n.pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.contains("CPU ·"))
    }));
    assert!(nodes.iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("List")
            && n.pointer("/aria/label").and_then(serde_json::Value::as_str) == Some("Process tree")
    }));
    assert!(nodes.iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("ListItem")
            && n.pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.contains("train_eval.py"))
    }));

    let mut visited = HashSet::new();
    for _ in 0..40 {
        vcx.simulate_keystrokes("tab");
        let step_tree = a11y_tree(&mut vcx);
        if let Some(focused) = focused_a11y_node(&step_tree) {
            visited.insert(focused);
        }
    }

    for (role, label_part) in [
        ("Button", "Sidebar"),
        ("RadioButton", "linux-ml"),
        ("RadioButton", "Default"),
        ("Button", "Preview lenses"),
        ("Button", "Peak spike"),
        ("Button", "Pause"),
        ("ListBoxOption", "train_eval.py"),
        ("Button", "Close"),
    ] {
        assert!(
            visited
                .iter()
                .any(|(r, l)| r == role && l.contains(label_part)),
            "expected ({role}, *{label_part}*) in Tab ring; visited: {visited:?}"
        );
    }
    close_gui(vcx);
    Ok(())
}

#[test]
fn gui_11_auto_collapsed_sidebar_renders_toolbar_host_switcher_and_picker() -> gpui::Result<()> {
    // 1. Narrow viewport (<= 800px) auto-collapses sidebar and exposes toolbar host switcher.
    let (view, mut vcx) = open_multi_host_gui(1, Density::Comfortable, size(px(760.0), px(600.0)))?;
    assert!(vcx.debug_bounds("toggle-rail-btn").is_none());
    let switcher = vcx
        .debug_bounds("baro-toolbar-host-switcher")
        .expect("toolbar host switcher button");
    let toolbar = vcx.debug_bounds("baro-toolbar").expect("toolbar bounds");
    assert!(switcher.top() >= toolbar.top() && switcher.bottom() <= toolbar.bottom());

    let tree = a11y_tree(&mut vcx);
    assert!(a11y_nodes(&tree).into_iter().any(|n| {
        n.pointer("/aria/role").and_then(serde_json::Value::as_str) == Some("Button")
            && n.pointer("/aria/label").and_then(serde_json::Value::as_str)
                == Some("Switch host · linux-ml")
    }));

    vcx.simulate_click(switcher.center(), Modifiers::none());
    assert!(vcx.debug_bounds("baro-host-choice-0").is_some());
    assert!(vcx.debug_bounds("baro-host-choice-2").is_some());
    let win_choice = vcx
        .debug_bounds("baro-host-choice-2")
        .expect("win-gaming choice");
    vcx.simulate_click(win_choice.center(), Modifiers::none());
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_view().host_label.to_owned()),
        "win-gaming"
    );
    close_gui(vcx);

    // 2. 2.0x text zoom at 1440x900 also auto-collapses sidebar and exposes toolbar host switcher.
    let (_, mut zoom_vcx) =
        open_multi_host_gui(1, Density::Comfortable, size(px(1440.0), px(900.0)))?;
    for _ in 0..8 {
        zoom_vcx.simulate_keystrokes("ctrl-=");
    }
    assert!(zoom_vcx.debug_bounds("toggle-rail-btn").is_none());
    assert!(
        zoom_vcx
            .debug_bounds("baro-toolbar-host-switcher")
            .is_some()
    );
    close_gui(zoom_vcx);
    Ok(())
}

#[test]
fn scroll_overflow_indicator_never_panics_on_tiny_or_non_finite_viewports() {
    for h in [0.0, 0.5, 10.0, 16.0, 16.5, 17.0, 20.0, 25.0, 26.0, 200.0] {
        if let Some((pad, track_h, thumb_y, thumb_h, _)) =
            scroll_thumb_geometry(h, 200.0, 120.0, 0.0)
        {
            assert!(thumb_h > 0.0 && thumb_h <= track_h + 1e-4);
            assert!(thumb_y >= pad && thumb_y + thumb_h <= pad + track_h + 1e-4);
        }
    }
    assert!(scroll_thumb_geometry(f32::NAN, 200.0, 120.0, 0.0).is_none());
    assert!(scroll_thumb_geometry(200.0, 200.0, 120.0, f32::NAN).is_some());
}
