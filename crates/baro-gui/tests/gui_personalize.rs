//! Drives the appearance and motion panel through real clicks and keys.

#[cfg(debug_assertions)]
use baro_gui::personalize::CursorEffect;
use baro_gui::personalize::{
    AppearanceChoice, DarkTheme, LightTheme, MotionStyle, Personalization,
};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, GuiPrefsFlushOutcome, TelemetrySource, demo_multi_host_collectors,
    preseed_demo_multi,
};
#[cfg(debug_assertions)]
use gpui::Modifiers;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

fn open_view_with_size(
    window_size: gpui::Size<gpui::Pixels>,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 40);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(window_size, |window, cx| {
        BaroGuiView::new(state, source, window, cx)
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    // Allow GPUI's TestScheduler to receive real OS-thread Waker wakeups from GuiPrefsWorker.
    vcx.background_executor.allow_parking();
    vcx.refresh()?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

fn open_view() -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    open_view_with_size(size(px(1280.0), px(1000.0)))
}

/// Clicks a rendered element; false when the selector is not on screen (debug bounds only).
#[cfg(debug_assertions)]
fn click(vcx: &mut VisualTestContext, selector: &'static str) -> bool {
    let Some(bounds) = vcx.debug_bounds(selector) else {
        return false;
    };
    vcx.simulate_click(bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    true
}

/// Dispatches a real mouse double-click (`click_count == 2`) on a rendered selector (debug bounds).
#[cfg(debug_assertions)]
fn double_click(vcx: &mut VisualTestContext, selector: &'static str) -> bool {
    let Some(bounds) = vcx.debug_bounds(selector) else {
        return false;
    };
    let center = bounds.center();
    vcx.simulate_event(gpui::MouseDownEvent {
        position: center,
        button: gpui::MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    vcx.simulate_event(gpui::MouseUpEvent {
        position: center,
        button: gpui::MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
    });
    vcx.run_until_parked();
    true
}

/// Opens the Preferences dialog via its GPUI action and waits for initial I/O to settle.
fn open_prefs_dialog(view: &Entity<BaroGuiView>, vcx: &mut VisualTestContext) -> gpui::Result<()> {
    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.simulate_accessibility_activation();
    vcx.refresh()?;
    vcx.run_until_parked();
    assert!(settle_prefs(view, vcx));
    Ok(())
}

/// Checks whether the AccessKit tree exposes a node with the given ARIA role and exact label.
fn has_a11y_node(vcx: &mut VisualTestContext, expected_role: &str, expected_label: &str) -> bool {
    vcx.simulate_accessibility_activation();
    let _ = vcx.refresh();
    vcx.run_until_parked();
    parse_a11y_nodes(vcx).iter().any(|node| {
        node.pointer("/aria/role")
            .and_then(serde_json::Value::as_str)
            == Some(expected_role)
            && node
                .pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                == Some(expected_label)
    })
}

/// Navigates the Preferences dialog keyboard Tab ring until the AccessKit focus lands on
/// `(expected_role, expected_label)`, then activates it with `Enter` (works in debug and release).
fn activate_prefs_control_by_a11y(
    vcx: &mut VisualTestContext,
    expected_role: &str,
    expected_label: &str,
) -> gpui::Result<()> {
    vcx.simulate_accessibility_activation();
    vcx.refresh()?;
    vcx.run_until_parked();
    let mut found = false;
    for _ in 0..32 {
        let raw = vcx
            .update(|window, _| window.debug_a11y_tree_json())
            .unwrap_or_default();
        if let Ok(root) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(focus_id) = root.get("gpui_focus").and_then(serde_json::Value::as_str)
            && let Some(node) = root.get("nodes").and_then(|n| n.get(focus_id))
            && node
                .pointer("/aria/role")
                .and_then(serde_json::Value::as_str)
                == Some(expected_role)
            && node
                .pointer("/aria/label")
                .and_then(serde_json::Value::as_str)
                == Some(expected_label)
        {
            found = true;
            break;
        }
        vcx.simulate_keystrokes("tab");
        vcx.refresh()?;
        vcx.run_until_parked();
    }
    assert!(
        found,
        "could not focus prefs control ({expected_role}, {expected_label:?}) via keyboard Tab ring"
    );
    activate_focused_key(vcx, "enter")
}

/// Waits for the dedicated preferences OS worker thread to drain and apply all UI events.
fn settle_prefs(view: &Entity<BaroGuiView>, vcx: &mut VisualTestContext) -> bool {
    let timeout = std::time::Duration::from_secs(5);
    for _ in 0..8 {
        if !vcx.read_entity(view, |v, _| v.wait_preferences_idle_blocking(timeout)) {
            return false;
        }
        let drained = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
        vcx.run_until_parked();
        let busy = vcx.read_entity(view, |v, _| v.preferences_io_in_flight());
        if !busy && !drained {
            return true;
        }
    }
    !vcx.read_entity(view, |v, _| v.preferences_io_in_flight())
}

#[cfg(debug_assertions)]
#[test]
fn toolbar_is_compact_and_appearance_panel_applies_and_saves_choices() {
    let dir = std::env::temp_dir().join(format!("baro-gui-prefs-{}", std::process::id()));
    let path = dir.join("gui-preferences");
    let (view, mut vcx) = open_view().expect("demo view");
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| gui.set_preferences_path(Some(set_path), false));
    });

    for gone in ["toggle-density-btn", "toggle-theme-btn", "toggle-hud-btn"] {
        assert!(vcx.debug_bounds(gone).is_none(), "{gone} left the toolbar");
    }
    assert!(vcx.debug_bounds("open-palette-btn").is_some());

    assert!(click(&mut vcx, "open-prefs-btn"), "open-prefs-btn");
    assert!(vcx.debug_bounds("baro-prefs-modal").is_some());

    assert!(
        click(&mut vcx, "prefs-density-compact"),
        "prefs-density-compact"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.density),
        Density::Compact
    );

    assert!(
        click(&mut vcx, "prefs-appearance-light"),
        "prefs-appearance-light"
    );
    assert!(
        click(&mut vcx, "prefs-light-daylight"),
        "prefs-light-daylight"
    );
    let (mode, prefs) = vcx.read_entity(&view, |v, _| (v.state.theme_mode, v.personalization()));
    assert_eq!(mode, GuiThemeMode::Daylight);
    assert_eq!(prefs.appearance, AppearanceChoice::Light);
    assert_eq!(prefs.light_theme, LightTheme::Daylight);

    assert!(click(&mut vcx, "prefs-glass"), "prefs-glass");
    assert!(!vcx.read_entity(&view, |v, _| v.personalization().glass));

    // Turning motion off disables the cursor effect choice.
    assert!(click(&mut vcx, "prefs-motion-off"), "prefs-motion-off");
    assert!(
        click(&mut vcx, "prefs-effect-ripple"),
        "prefs-effect-ripple"
    );
    let prefs = vcx.read_entity(&view, |v, _| v.personalization());
    assert_eq!(prefs.motion, MotionStyle::Off);
    assert_eq!(prefs.cursor_effect, CursorEffect::Wake);
    assert!(settle_prefs(&view, &mut vcx));

    assert_eq!(
        Personalization::load(&path),
        prefs,
        "every change is saved locally"
    );

    vcx.simulate_keystrokes("escape");
    assert!(vcx.debug_bounds("baro-prefs-modal").is_none());

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(debug_assertions)]
#[test]
fn changing_motion_after_using_shortcuts_keeps_the_current_theme_and_density() {
    let (view, mut vcx) = open_view().expect("open demo window");
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), None, false);
        });
    });
    vcx.simulate_keystrokes("d t");
    vcx.run_until_parked();
    let chosen = vcx.read_entity(&view, |gui, _| (gui.state.theme_mode, gui.state.density));
    assert_ne!(chosen.0, GuiThemeMode::Native);
    assert_eq!(chosen.1, Density::Compact);
    assert!(click(&mut vcx, "open-prefs-btn"));
    assert!(click(&mut vcx, "prefs-motion-off"));
    assert_eq!(
        vcx.read_entity(&view, |gui, _| (gui.state.theme_mode, gui.state.density)),
        chosen
    );
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
}

#[cfg(debug_assertions)]
#[test]
fn short_lens_lists_still_fill_the_sidebar_and_offer_an_in_place_preview() {
    let (view, mut vcx) = open_view().expect("open demo");
    let rail = vcx.debug_bounds("baro-left-rail").expect("sidebar");
    assert!(rail.bottom() >= px(999.0), "{rail:?}");
    assert!(click(&mut vcx, "rail-preview"));
    assert!(vcx.read_entity(&view, |gui, _| matches!(
        gui.state.panel,
        Some(baro_gui::state::Panel::Lenses { .. })
    )));
    vcx.simulate_keystrokes("down escape");
    assert!(vcx.read_entity(&view, |gui, _| gui.state.panel.is_none()));
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
}

#[test]
fn getting_started_exposes_accessible_commands_and_a_safe_example() -> gpui::Result<()> {
    let (view, mut cx) = open_view()?;
    cx.simulate_accessibility_activation();
    cx.dispatch_action(baro_gui::actions::GettingStarted);
    cx.run_until_parked();
    let tree = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap_or_default();
    assert!(
        tree.contains("Getting started") && tree.contains("Show an example stall"),
        "{tree}"
    );
    cx.simulate_keystrokes("e");
    let example = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap_or_default();
    assert!(
        example.contains("Example stall") && example.contains("train_eval.py"),
        "{example}"
    );
    view.read_with(&cx, |gui, _| {
        assert!(!gui.state.is_scrubbed());
        assert_eq!(gui.state.pinned_time(), None);
        assert!(gui.state.changes().is_none());
    });
    cx.simulate_keystrokes("escape v");
    let preview = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap_or_default();
    assert!(preview.contains("Preview lenses"), "{preview}");
    Ok(())
}

#[test]
fn appearance_allows_keyboard_selection_and_returns_focus_to_workspace() -> gpui::Result<()> {
    let (view, mut cx) = open_view()?;
    cx.dispatch_action(baro_gui::personalize::OpenPreferences);
    cx.simulate_keystrokes("tab tab tab enter");
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter")?,
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(&cx, |gui, _| gui.personalization().motion),
        MotionStyle::Natural
    );
    cx.simulate_keystrokes("escape v down enter");
    assert_eq!(view.read_with(&cx, |gui, _| gui.state.lens), 1);
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn manage_opens_from_toolbar_and_keeps_drafts_out_of_the_workspace() -> gpui::Result<()> {
    let (view, mut cx) = open_view()?;
    cx.simulate_accessibility_activation();
    assert!(click(&mut cx, "manage-btn"));
    assert!(click(&mut cx, "management-New"));
    cx.simulate_keystrokes("z enter");
    assert!(cx.debug_bounds("management-Save").is_some());
    cx.simulate_keystrokes("escape escape tab");
    assert!(click(&mut cx, "management-New"));
    cx.simulate_keystrokes("a tab enter");
    let tree = cx
        .update(|w, _| w.debug_a11y_tree_json())
        .unwrap_or_default();
    assert!(tree.contains("Add host"), "{tree}");
    cx.simulate_keystrokes("escape escape");
    assert!(cx.debug_bounds("baro-management").is_none());
    assert_eq!(cx.read_entity(&view, |gui, _| gui.state.lens), 0);
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn manage_hosts_pair_and_grants_renders_cleanly_and_restores_focus() -> gpui::Result<()> {
    let (view, mut cx) = open_view()?;
    cx.simulate_accessibility_activation();
    assert!(click(&mut cx, "manage-btn"));
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(click(&mut cx, "management-PairOpenPanel"));
    cx.run_until_parked();

    let tree = cx
        .update(|w, _| w.debug_a11y_tree_json())
        .unwrap_or_default();
    assert!(
        tree.contains("Pair & access grants"),
        "expected Pair & access grants dialog in a11y tree: {tree}"
    );

    // Escape backs out of Pair & access grants to Hosts list, second Escape closes sheet
    // and restores keyboard focus to the workspace!
    cx.simulate_keystrokes("escape escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("baro-management").is_none());
    cx.simulate_keystrokes("v down enter");
    cx.run_until_parked();
    assert_eq!(cx.read_entity(&view, |gui, _| gui.state.lens), 1);
    Ok(())
}

#[test]
fn gui_client_preferences_live_reload_keeps_terminal_colors_independent() -> gpui::Result<()> {
    use baro_core::preferences::{ClientPreferences, TerminalColors, WindowDensity};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!("baro-gui-live-prefs-{}-1", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // External CLI/TUI save updates shared preferences + independent terminal_colors.
    let external = ClientPreferences {
        appearance: AppearanceChoice::Light,
        light_theme: LightTheme::Daylight,
        motion: MotionStyle::Off,
        window_density: WindowDensity::Compact,
        terminal_colors: TerminalColors::Daylight,
        ..ClientPreferences::default()
    };
    save_client_preferences_at(&path, None, &ClientPreferences::default(), &external)
        .expect("external save");

    let reloaded =
        vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences));
    assert!(reloaded, "GUI must detect external edit without relaunch");
    vcx.run_until_parked();

    let (mode, density, prefs) = vcx.read_entity(&view, |v, _| {
        (v.state.theme_mode, v.state.density, v.personalization())
    });
    assert_eq!(mode, GuiThemeMode::Daylight);
    assert_eq!(density, Density::Compact);
    assert_eq!(prefs.motion, MotionStyle::Off);

    // GUI edit persists shared + GUI density while preserving TUI terminal_colors independently.
    open_prefs_dialog(&view, &mut vcx)?;
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Natural")?;
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Comfortable")?;
    assert!(settle_prefs(&view, &mut vcx));
    let on_disk = load_client_preferences_at(&path, None).expect("load after GUI edit");
    assert_eq!(on_disk.motion, MotionStyle::Natural);
    assert_eq!(on_disk.window_density, WindowDensity::Comfortable);
    assert_eq!(
        on_disk.terminal_colors,
        TerminalColors::Daylight,
        "GUI edits must keep TUI terminal_colors independent"
    );

    // External TUI-only terminal_colors change updates baseline without altering GUI theme or density.
    let tui_only = ClientPreferences {
        terminal_colors: TerminalColors::Dark,
        ..on_disk
    };
    save_client_preferences_at(&path, None, &on_disk, &tui_only).expect("tui-only save");
    let baseline_updated =
        vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences));
    assert!(baseline_updated);
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.state.theme_mode,
            v.state.density,
            v.saved_client_preferences()
        )),
        (GuiThemeMode::Daylight, Density::Comfortable, Some(tui_only))
    );

    // Reset defaults resets shared + GUI density while preserving TUI terminal_colors.
    activate_prefs_control_by_a11y(&mut vcx, "Button", "Reset defaults")?;
    assert!(settle_prefs(&view, &mut vcx));
    let after_reset = load_client_preferences_at(&path, None).expect("load after reset");
    assert_eq!(after_reset.appearance, AppearanceChoice::System);
    assert_eq!(after_reset.motion, MotionStyle::Snappy);
    assert_eq!(after_reset.window_density, WindowDensity::Comfortable);
    assert_eq!(after_reset.terminal_colors, TerminalColors::Dark);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_client_preferences_preserves_unsaved_edit_on_conflict_and_malformed_file() -> gpui::Result<()>
{
    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir =
        std::env::temp_dir().join(format!("baro-gui-conflict-prefs-{}-2", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    open_prefs_dialog(&view, &mut vcx)?;

    // Another client modifies preferences.json before GUI saves.
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &external).expect("competing save");
    let disk_before = std::fs::read(&path).expect("read competing bytes");

    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Light")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light,
        "unsaved GUI edit must be preserved in memory on conflict"
    );
    assert_eq!(
        std::fs::read(&path).expect("read disk after conflict"),
        disk_before,
        "conflicting save must preserve the last valid file on disk"
    );

    // Ordinary edits while a conflict is active must NOT auto-save over competing disk edits.
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Natural")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(
        vcx.read_entity(&view, |v, _| v.preferences_conflict()),
        "ordinary edits must keep conflict state active until explicit Save over disk or Reload"
    );
    assert_eq!(
        std::fs::read(&path).expect("read disk after second edit during conflict"),
        disk_before,
        "ordinary edit during conflict must never overwrite competing disk changes"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.personalization().appearance,
            v.personalization().motion
        )),
        (AppearanceChoice::Light, MotionStyle::Natural),
        "both unsaved GUI edits must remain in memory while waiting for conflict resolution"
    );

    // Explicit Save over disk writes all preserved GUI edits while keeping disk terminal_colors.
    activate_prefs_control_by_a11y(&mut vcx, "Button", "Save over disk")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    let after_overwrite = load_client_preferences_at(&path, None).expect("load overwritten");
    assert_eq!(after_overwrite.appearance, AppearanceChoice::Light);
    assert_eq!(after_overwrite.motion, MotionStyle::Natural);
    assert_eq!(after_overwrite.terminal_colors, TerminalColors::Dark);

    // Corrupt preferences.json on disk; GUI edits must not clobber the malformed bytes.
    std::fs::write(&path, "{broken").expect("write malformed");
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Off")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert_eq!(
        std::fs::read_to_string(&path).expect("read malformed"),
        "{broken",
        "malformed preferences.json must never be overwritten"
    );
    assert!(vcx.read_entity(&view, |v, _| v.preferences_error().is_some()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().motion),
        MotionStyle::Off,
        "session edit still applies in memory while malformed file is preserved"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_failed_write_preserves_unsaved_edits_across_polls_until_retry_or_reload() -> gpui::Result<()>
{
    use baro_core::preferences::ClientPreferences;
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    struct DirGuard(std::path::PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-failed-write-prefs-{}-3",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let _guard = DirGuard(dir.clone());
    let path = dir.join("preferences.json");
    let lock_path = dir.join("preferences.json.lock");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Replace the lock file with a directory so locking deterministically fails (even as root)
    // while preferences.json itself remains readable.
    let _ = std::fs::remove_file(&lock_path);
    std::fs::create_dir(&lock_path).expect("obstruct lock path with directory");
    open_prefs_dialog(&view, &mut vcx)?;
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Light")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(
        vcx.read_entity(&view, |v, _| v.preferences_error().is_some()),
        "failed write must surface an error banner"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light
    );
    #[cfg(debug_assertions)]
    assert!(
        vcx.debug_bounds("prefs-retry-save-btn").is_some(),
        "failed write must offer an explicit Retry save action"
    );
    assert!(
        has_a11y_node(&mut vcx, "Button", "Retry save"),
        "failed write must expose an accessible Retry save action"
    );

    // Polling a readable file after a failed write must NOT clear the error or revert session edits.
    let polled = vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences));
    assert!(
        !polled,
        "poll must not overwrite unsaved failed-write edits"
    );
    vcx.simulate_keystrokes("escape");
    open_prefs_dialog(&view, &mut vcx)?;
    assert!(
        vcx.read_entity(&view, |v, _| v.preferences_error().is_some()),
        "reopening preferences must preserve failed-write error state"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light,
        "unsaved edit must survive polling and reopening until retry or reload"
    );

    // Additional session edits remain in memory without clearing failure state.
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Off")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.personalization().appearance,
            v.personalization().motion
        )),
        (AppearanceChoice::Light, MotionStyle::Off)
    );

    // Remove the lock-path directory obstruction and explicitly retry save.
    std::fs::remove_dir(&lock_path).expect("remove lock path obstruction");
    activate_prefs_control_by_a11y(&mut vcx, "Button", "Retry save")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(
        vcx.read_entity(&view, |v, _| v.preferences_error().is_none()),
        "explicit Retry save must clear write-failed state on success"
    );
    let saved = load_client_preferences_at(&path, None).expect("load after retry save");
    assert_eq!(saved.appearance, AppearanceChoice::Light);
    assert_eq!(saved.motion, MotionStyle::Off);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}

struct WriterLockGuard {
    held: std::sync::Arc<std::sync::atomic::AtomicBool>,
    release_tx: Option<std::sync::mpsc::Sender<()>>,
    holder: Option<std::thread::JoinHandle<()>>,
}

impl WriterLockGuard {
    fn is_held(&self) -> bool {
        self.held.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn release(mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.holder.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WriterLockGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.holder.take() {
            let _ = handle.join();
        }
    }
}

fn hold_writer_lock_on_thread(lock_path: std::path::PathBuf) -> std::io::Result<WriterLockGuard> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let held = Arc::new(AtomicBool::new(false));
    let bg_held = Arc::clone(&held);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let open_res = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .and_then(|lock_file| lock_file.lock().map(|()| lock_file));
        let Ok(guard) = open_res else {
            let _ = locked_tx.send(false);
            return;
        };
        bg_held.store(true, Ordering::SeqCst);
        let _ = locked_tx.send(true);
        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(30));
        bg_held.store(false, Ordering::SeqCst);
        drop(guard);
    });
    match locked_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(true) => Ok(WriterLockGuard {
            held,
            release_tx: Some(release_tx),
            holder: Some(holder),
        }),
        _ => Err(std::io::Error::other(
            "background lock holder failed to acquire lock",
        )),
    }
}

#[test]
fn gui_preferences_save_runs_off_ui_thread_when_writer_lock_is_held() -> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::ClientPreferences;
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!("baro-gui-async-lock-{}-5", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    let lock_path = dir.join("preferences.json.lock");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });
    open_prefs_dialog(&view, &mut vcx)?;

    // Hold the writer lock on a real background OS thread until explicitly released.
    let lock_guard = hold_writer_lock_on_thread(lock_path).expect("hold writer lock");

    // First edit enters the dedicated OS worker thread and genuinely blocks on the OS file lock.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(
        vcx.read_entity(&view, |v, _| v
            .wait_for_preferences_save_entered(Duration::from_secs(5))),
        "worker thread must enter its disk save attempt while writer lock is held"
    );

    // While the worker thread is genuinely blocked on flock, the UI completes a follow-up edit
    // and full GPUI render BEFORE the lock is released, and bounded quit flush returns false.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.motion = MotionStyle::Natural, cx);
        });
    });
    vcx.refresh()?;
    assert!(
        lock_guard.is_held(),
        "UI edit and render must complete while writer lock is still actively held"
    );
    assert!(vcx.read_entity(&view, |v, _| v.preferences_save_in_flight()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.personalization().appearance,
            v.personalization().motion
        )),
        (AppearanceChoice::Light, MotionStyle::Natural)
    );
    assert!(
        !vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)),
        "poll must not overwrite an in-flight preferences save"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v
            .flush_preferences_blocking(Duration::from_millis(80))),
        GuiPrefsFlushOutcome::TimedOut,
        "bounded quit flush must return TimedOut when writer lock remains held"
    );
    assert!(lock_guard.is_held());

    // Release the lock and flush directly on the worker Condvar WITHOUT running GPUI foreground
    // turns first: both Save 1 and coalesced Save 2 must finish directly on the worker thread!
    lock_guard.release();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v
            .flush_preferences_blocking(Duration::from_secs(5))),
        GuiPrefsFlushOutcome::Clean,
        "synchronous worker quit flush must complete both queued saves without foreground round-trips"
    );
    let saved = load_client_preferences_at(&path, None).expect("load after worker flush");
    assert_eq!(saved.appearance, AppearanceChoice::Light);
    assert_eq!(saved.motion, MotionStyle::Natural);
    assert!(settle_prefs(&view, &mut vcx));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_save_in_flight()));

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_serialized_io_preserves_edit_made_during_inflight_reload_and_queues_reload_behind_save()
-> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!("baro-gui-serial-io-{}-6", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    let lock_path = dir.join("preferences.json.lock");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Hold writer lock so Save 1 blocks deterministically while we queue Reload + a field edit.
    let lock_guard = hold_writer_lock_on_thread(lock_path).expect("hold writer lock");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.glass = false, cx);
        });
    });
    assert!(
        vcx.read_entity(&view, |v, _| v
            .wait_for_preferences_save_entered(Duration::from_secs(5))),
        "Save 1 must be blocked on writer lock before queueing Reload"
    );

    // Queue Reload behind Save 1, then edit ONLY Appearance while Reload is queued/in flight.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.reload_client_preferences(cx);
            assert!(
                gui.preferences_save_in_flight(),
                "Reload must queue behind in-flight Save instead of resetting Save state"
            );
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });

    // External client updates motion = Off and terminal_colors = Dark on disk before lock release.
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    std::fs::write(
        &path,
        external.to_json_pretty().expect("serialize external"),
    )
    .expect("write external json");

    lock_guard.release();
    assert!(settle_prefs(&view, &mut vcx));

    // Only the field edited during Reload (appearance = Light) overlays Reload's fresh baseline;
    // unrelated external edits (motion = Off, glass = true, terminal_colors = Dark) stay intact!
    let in_mem = vcx.read_entity(&view, |v, _| v.personalization());
    assert_eq!(in_mem.appearance, AppearanceChoice::Light);
    assert_eq!(in_mem.motion, MotionStyle::Off);
    assert!(in_mem.glass);
    let after = load_client_preferences_at(&path, None).expect("load merged reload+edit");
    assert_eq!(after.appearance, AppearanceChoice::Light);
    assert_eq!(after.motion, MotionStyle::Off);
    assert!(after.glass);
    assert_eq!(after.terminal_colors, TerminalColors::Dark);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_double_click_save_over_disk_never_overwrites_newer_conflict_baseline() -> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-double-save-over-{}-7",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    let lock_path = dir.join("preferences.json.lock");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    open_prefs_dialog(&view, &mut vcx)?;

    // External advances A -> B1 after modal opened; GUI edit conflicts against B1.
    let b1 = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &b1).expect("save B1");
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Light")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.saved_client_preferences()),
        Some(b1)
    );
    let epoch_b1 = vcx.read_entity(&view, |v, _| v.preferences_conflict_epoch());

    // Another client advances B1 -> B2 before user confirms overwrite of B1.
    let b2 = ClientPreferences {
        glass: false,
        terminal_colors: TerminalColors::Dark,
        ..b1
    };
    save_client_preferences_at(&path, None, &b1, &b2).expect("save B2");

    // Ordering A: hold lock so click 1 (B1) is in flight when click 2 fires BEFORE Conflict(B2).
    let lock_guard = hold_writer_lock_on_thread(lock_path).expect("hold writer lock");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.save_over_client_preferences_conflict_for(b1, epoch_b1, cx);
        });
    });
    assert!(
        vcx.read_entity(&view, |v, _| v
            .wait_for_preferences_save_entered(Duration::from_secs(5))),
        "first Save over disk attempt must enter worker before click 2"
    );
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.save_over_client_preferences_conflict_for(b1, epoch_b1, cx);
        });
    });

    lock_guard.release();
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.saved_client_preferences()),
        Some(b2)
    );
    assert_ne!(
        vcx.read_entity(&view, |v, _| v.preferences_conflict_epoch()),
        epoch_b1
    );
    assert_eq!(
        load_client_preferences_at(&path, None).expect("disk must remain B2 after ordering A"),
        b2
    );

    // Ordering B: Conflict(B2) already arrived before stale click 2 fires with captured (B1, epoch_b1),
    // AND a rapid double-click (click_count == 2) on prefs-save-over-btn must also be ignored!
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.save_over_client_preferences_conflict_for(b1, epoch_b1, cx);
        });
    });
    #[cfg(debug_assertions)]
    assert!(double_click(&mut vcx, "prefs-save-over-btn"));
    assert!(has_a11y_node(&mut vcx, "Button", "Save over disk"));
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        load_client_preferences_at(&path, None).expect("disk must remain B2 after ordering B"),
        b2
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_quit_flush_during_inflight_reload_persists_dirty_edits_and_reports_outcomes()
-> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-reload-quit-flush-{}-8",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    let lock_path = dir.join("preferences.json.lock");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // External writes motion = Off + terminal_colors = Dark; start Reload, edit Appearance
    // while Reload is in flight, and immediately quit-flush with ZERO GPUI foreground pump!
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &external).expect("external update");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.reload_client_preferences(cx);
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    let outcome = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(5))
    });
    assert_eq!(
        outcome,
        GuiPrefsFlushOutcome::Clean,
        "quit flush during in-flight Reload must merge and persist dirty edit directly on worker"
    );
    let saved = load_client_preferences_at(&path, None).expect("load after quit flush");
    assert_eq!(saved.appearance, AppearanceChoice::Light);
    assert_eq!(saved.motion, MotionStyle::Off);
    assert_eq!(saved.terminal_colors, TerminalColors::Dark);
    assert!(settle_prefs(&view, &mut vcx));

    // Conflict outcome is reported by flush_preferences_blocking instead of Clean.
    let competing = ClientPreferences {
        glass: false,
        ..saved
    };
    save_client_preferences_at(&path, None, &saved, &competing).expect("competing edit");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.motion = MotionStyle::Natural, cx);
        });
    });
    let conflict_out = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(5))
    });
    assert!(
        matches!(conflict_out, GuiPrefsFlushOutcome::Conflict(_)),
        "expected Conflict flush outcome, got {conflict_out:?}"
    );
    assert!(conflict_out.warning_message().is_some());
    assert!(settle_prefs(&view, &mut vcx));

    // WriteFailed outcome (directory obstructing lock path) is reported by flush_preferences_blocking.
    let _ = std::fs::remove_file(&lock_path);
    std::fs::create_dir(&lock_path).expect("obstruct lock path");
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
    });
    let failed_out = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(5))
    });
    assert!(
        matches!(failed_out, GuiPrefsFlushOutcome::Failed(_)),
        "expected Failed flush outcome, got {failed_out:?}"
    );
    assert!(failed_out.warning_message().is_some());

    let _ = std::fs::remove_dir(&lock_path);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn activate_focused_key(vcx: &mut VisualTestContext, key: &'static str) -> gpui::Result<()> {
    vcx.simulate_keystrokes(key);
    vcx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse(key)?,
    });
    vcx.run_until_parked();
    Ok(())
}

#[test]
fn gui_conflict_recovery_and_reset_buttons_work_via_keyboard() -> gpui::Result<()> {
    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!("baro-gui-kbd-conflict-{}-9", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Trigger conflict: external writes motion = Off + terminal_colors = Dark; GUI edits appearance.
    let ext1 = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &ext1).expect("ext1");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));

    // Open preferences via keyboard action, Shift+Tab 3 times to `prefs-save-over-btn`, press Enter.
    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab shift-tab shift-tab");
    activate_focused_key(&mut vcx, "enter")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    let after_save_over = load_client_preferences_at(&path, None).expect("after kbd save over");
    assert_eq!(after_save_over.appearance, AppearanceChoice::Light);
    assert_eq!(after_save_over.terminal_colors, TerminalColors::Dark);

    // Close modal, trigger second conflict, reopen, Shift+Tab 2 times to `prefs-reload-btn`, press Space.
    vcx.simulate_keystrokes("escape");
    let ext2 = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        motion: MotionStyle::Off,
        ..after_save_over
    };
    save_client_preferences_at(&path, None, &after_save_over, &ext2).expect("ext2");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.glass = false, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));

    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab shift-tab");
    activate_focused_key(&mut vcx, "space")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Dark
    );

    // Close and reopen, Shift+Tab once to `prefs-reset-btn`, press Enter to reset defaults.
    vcx.simulate_keystrokes("escape");
    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab");
    activate_focused_key(&mut vcx, "enter")?;
    assert!(settle_prefs(&view, &mut vcx));
    let after_reset = load_client_preferences_at(&path, None).expect("after kbd reset");
    assert_eq!(after_reset.appearance, AppearanceChoice::System);
    assert_eq!(after_reset.motion, MotionStyle::Snappy);
    assert_eq!(after_reset.terminal_colors, TerminalColors::Dark);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_cli_theme_override_persists_only_explicitly_edited_fields() -> gpui::Result<()> {
    use baro_core::preferences::{ClientPreferences, DarkTheme};
    use baro_gui::personalize::{CliPreferenceOverrides, ClientPreferencesInit};
    use barod::preferences::{
        ClientPreferencesTarget, load_client_preferences_at, save_client_preferences_at,
    };

    let dir = std::env::temp_dir().join(format!("baro-gui-cli-ovr-{}-4", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let mut active = Personalization::from(initial);
    active.choose_theme(GuiThemeMode::Dark);
    let (view, mut vcx) = open_view()?;
    let target = ClientPreferencesTarget::canonical(path.clone(), None);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_client_preferences(ClientPreferencesInit {
                active,
                saved: Some(initial),
                target: Some(target),
                load_error: None,
                cli_overrides: CliPreferenceOverrides::for_theme(GuiThemeMode::Dark),
                reduce_motion: false,
            });
        });
    });

    // Editing only Light theme while launched with `--theme dark` must persist light_theme
    // without leaking the one-run dark appearance or Instrument dark palette to disk.
    open_prefs_dialog(&view, &mut vcx)?;
    activate_prefs_control_by_a11y(&mut vcx, "RadioButton", "Light theme Daylight")?;
    assert!(settle_prefs(&view, &mut vcx));

    let on_disk = load_client_preferences_at(&path, None).expect("load after light theme edit");
    assert_eq!(on_disk.light_theme, LightTheme::Daylight);
    assert_eq!(
        on_disk.appearance,
        AppearanceChoice::System,
        "one-run --theme dark appearance must not be persisted when editing light_theme"
    );
    assert_eq!(
        on_disk.dark_theme,
        DarkTheme::Native,
        "one-run --theme dark palette must not be persisted when editing light_theme"
    );

    // Active window keeps the one-run `--theme dark` override while adopting external motion edits.
    let in_mem = vcx.read_entity(&view, |v, _| v.personalization());
    assert_eq!(in_mem.appearance, AppearanceChoice::Dark);
    assert_eq!(in_mem.dark_theme, DarkTheme::Instrument);
    assert_eq!(in_mem.light_theme, LightTheme::Daylight);

    let external_motion = ClientPreferences {
        motion: MotionStyle::Off,
        ..on_disk
    };
    save_client_preferences_at(&path, None, &on_disk, &external_motion).expect("external motion");
    assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)));
    let after_poll = vcx.read_entity(&view, |v, _| v.personalization());
    assert_eq!(after_poll.motion, MotionStyle::Off);
    assert_eq!(after_poll.appearance, AppearanceChoice::Dark);
    assert_eq!(after_poll.dark_theme, DarkTheme::Instrument);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_held_enter_across_conflict_epoch_change_never_overwrites_newer_baseline() -> gpui::Result<()>
{
    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!("baro-gui-held-enter-{}-10", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Trigger Conflict(B1) at epoch 1 and open the modal via keyboard.
    let b1 = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &b1).expect("save B1");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    let epoch_b1 = vcx.read_entity(&view, |v, _| v.preferences_conflict_epoch());

    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab shift-tab shift-tab");
    // Press Enter DOWN under epoch 1 without releasing yet.
    vcx.simulate_keystrokes("enter");

    // Before Enter is released, disk moves to B2 and Conflict(B2) renders under epoch 2!
    let b2 = ClientPreferences {
        glass: false,
        terminal_colors: TerminalColors::Dark,
        ..b1
    };
    save_client_preferences_at(&path, None, &b1, &b2).expect("save B2");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.save_over_client_preferences_conflict_for(b1, epoch_b1, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.saved_client_preferences()),
        Some(b2)
    );
    assert_ne!(
        vcx.read_entity(&view, |v, _| v.preferences_conflict_epoch()),
        epoch_b1
    );

    // Releasing the Enter key that was pressed down under epoch 1 must NEVER overwrite B2!
    vcx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter")?,
    });
    vcx.run_until_parked();
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        load_client_preferences_at(&path, None).expect("disk must stay B2"),
        b2
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_quit_flush_reports_foreground_unreadable_file_edits_without_worker() -> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::ClientPreferences;
    use barod::preferences::save_client_preferences_at;

    let dir = std::env::temp_dir().join(format!("baro-gui-fg-flush-{}-11", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    std::fs::write(&path, "{broken").expect("write malformed");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Startup ReadError with NO unsaved edits flushes Clean (nothing lost on exit).
    assert_eq!(
        vcx.read_entity(&view, |v, _| v
            .flush_preferences_blocking(Duration::from_secs(1))),
        GuiPrefsFlushOutcome::Clean
    );

    // Editing while file is unreadable flags unsaved edits in foreground state without spawning
    // a worker save; quit flush must report Failed instead of Clean!
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    let failed = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(1))
    });
    assert!(
        matches!(failed, GuiPrefsFlushOutcome::Failed(_)),
        "expected foreground ReadError with unsaved edits to flush Failed, got {failed:?}"
    );
    assert!(failed.warning_message().is_some());

    // Opening the modal exposes the ReadError explanation via LiveStatusRegion (`Alert`) in a11y JSON.
    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.simulate_accessibility_activation();
    vcx.refresh()?;
    vcx.run_until_parked();
    assert_rendered_prefs_live_node(
        &mut vcx,
        "prefs-error-banner",
        "Alert",
        "Repair this file or move it aside",
    );

    // Repairing the file on disk while unsaved edits remain transitions foreground state to
    // Conflict on poll; quit flush must report Conflict instead of Clean!
    let valid = ClientPreferences::default();
    std::fs::remove_file(&path).expect("remove malformed");
    save_client_preferences_at(&path, None, &valid, &valid).expect("write valid");
    assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)));
    let conflict = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(1))
    });
    assert!(
        matches!(conflict, GuiPrefsFlushOutcome::Conflict(_)),
        "expected recovered foreground conflict to flush Conflict, got {conflict:?}"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn assert_scrolled_in_modal_viewport(
    vcx: &mut VisualTestContext,
    selector: &'static str,
    context: &str,
) -> gpui::Result<()> {
    vcx.refresh()?;
    vcx.run_until_parked();
    #[cfg(debug_assertions)]
    {
        let modal = vcx.debug_bounds("baro-prefs-modal");
        let control = vcx.debug_bounds(selector);
        assert!(modal.is_some(), "baro-prefs-modal bounds ({context})");
        assert!(control.is_some(), "{selector} bounds ({context})");
        if let (Some(modal), Some(control)) = (modal, control) {
            assert!(
                control.top() >= modal.top() && control.bottom() <= modal.bottom(),
                "{selector} must stay inside modal viewport ({context}): control={control:?} modal={modal:?}"
            );
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = (selector, context);
    Ok(())
}

fn assert_initial_reset_below_modal_fold(vcx: &mut VisualTestContext) {
    #[cfg(debug_assertions)]
    {
        let modal_bounds = vcx.debug_bounds("baro-prefs-modal");
        let initial_reset = vcx.debug_bounds("prefs-reset-btn");
        let initial_recovery = vcx.debug_bounds("prefs-save-over-btn");
        assert!(modal_bounds.is_some(), "baro-prefs-modal bounds");
        assert!(initial_reset.is_some(), "prefs-reset-btn bounds");
        assert!(initial_recovery.is_some(), "prefs-save-over-btn bounds");
        if let (Some(modal_bounds), Some(initial_reset), Some(initial_recovery)) =
            (modal_bounds, initial_reset, initial_recovery)
        {
            assert!(
                initial_reset.top() >= modal_bounds.top()
                    && initial_reset.bottom() <= modal_bounds.bottom(),
                "pinned footer Reset defaults must stay visible inside 420px modal: reset={initial_reset:?} modal={modal_bounds:?}"
            );
            assert!(
                initial_recovery.bottom() > modal_bounds.bottom(),
                "420px window must require scrolling to reveal bottom recovery buttons: recovery={initial_recovery:?} modal={modal_bounds:?}"
            );
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = vcx;
}

fn parse_a11y_nodes(vcx: &mut VisualTestContext) -> Vec<serde_json::Value> {
    let raw = vcx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap_or_default();
    let parsed: Option<serde_json::Value> = serde_json::from_str(&raw).ok();
    parsed
        .and_then(|root| root.get("nodes")?.as_object().cloned())
        .map_or_default(|nodes| nodes.into_values().collect())
}

fn assert_distinct_swatch_a11y_names(vcx: &mut VisualTestContext) -> gpui::Result<()> {
    vcx.simulate_accessibility_activation();
    vcx.refresh()?;
    vcx.run_until_parked();
    let nodes = parse_a11y_nodes(vcx);
    for expected_label in [
        "Light theme Native",
        "Light theme Daylight",
        "Dark theme Native",
        "Dark theme Instrument",
    ] {
        let matched = nodes.iter().any(|node| {
            node.pointer("/aria/role")
                .and_then(serde_json::Value::as_str)
                == Some("RadioButton")
                && node
                    .pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    == Some(expected_label)
        });
        assert!(
            matched,
            "missing RadioButton a11y node with distinct polarity label {expected_label:?}"
        );
    }
    Ok(())
}

fn assert_rendered_prefs_live_node(
    vcx: &mut VisualTestContext,
    element_id: &'static str,
    expected_role: &str,
    expected_substr: &str,
) {
    #[cfg(debug_assertions)]
    assert!(
        vcx.debug_bounds(element_id).is_some(),
        "missing rendered bounds for {element_id}"
    );
    let nodes = parse_a11y_nodes(vcx);
    let matched = nodes.iter().any(|node| {
        let role_ok = node
            .pointer("/aria/role")
            .and_then(serde_json::Value::as_str)
            == Some(expected_role);
        let label = node
            .pointer("/aria/label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let value = node
            .pointer("/aria/value")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        role_ok && label.contains(expected_substr) && value.contains(expected_substr)
    });
    assert!(
        matched,
        "missing {expected_role} a11y node ({element_id}) exposing label and value containing {expected_substr:?}"
    );
}

fn open_420px_conflict_modal(
    path: &std::path::Path,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::save_client_preferences_at;

    let initial = ClientPreferences::default();
    save_client_preferences_at(path, None, &initial, &initial)?;
    let (view, mut vcx) = open_view_with_size(size(px(1280.0), px(420.0)))?;
    let set_path = path.to_path_buf();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    save_client_preferences_at(path, None, &initial, &external)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    vcx.dispatch_action(baro_gui::personalize::OpenPreferences);
    vcx.refresh()?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

#[test]
fn gui_scrollable_prefs_modal_scrolls_focused_recovery_and_reset_controls_into_view()
-> gpui::Result<()> {
    use barod::preferences::load_client_preferences_at;

    let dir = std::env::temp_dir().join(format!("baro-gui-scroll-420-{}-12", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("preferences.json");

    let (view, mut vcx) = open_420px_conflict_modal(&path)?;

    assert_initial_reset_below_modal_fold(&mut vcx);

    assert_distinct_swatch_a11y_names(&mut vcx)?;
    assert_rendered_prefs_live_node(
        &mut vcx,
        "prefs-error-banner",
        "Alert",
        "Preferences changed in another client",
    );

    // Shift+Tab focuses `prefs-reset-btn`, then `prefs-save-over-btn`, scrolling both into view.
    vcx.simulate_keystrokes("shift-tab");
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-reset-btn", "after shift-tab")?;

    vcx.simulate_keystrokes("shift-tab shift-tab");
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-save-over-btn", "after shift-tab")?;
    activate_focused_key(&mut vcx, "enter")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        load_client_preferences_at(&path, None)
            .expect("saved")
            .appearance,
        AppearanceChoice::Light
    );

    // Clear Save-over-disk notice via a normal edit so the modal starts notice-free, then activate
    // Reset defaults and verify the Reset notice appears AND focused Reset stays visible.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.glass = false, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    vcx.refresh()?;
    vcx.run_until_parked();
    assert!(vcx.read_entity(&view, |v, _| v.preferences_notice().is_none()));
    #[cfg(debug_assertions)]
    assert!(vcx.debug_bounds("prefs-notice").is_none());
    assert!(
        !parse_a11y_nodes(&mut vcx).iter().any(|node| {
            node.pointer("/aria/role")
                .and_then(serde_json::Value::as_str)
                == Some("Status")
        }),
        "notice-free prefs modal must not expose a Status a11y node"
    );

    vcx.simulate_keystrokes("shift-tab");
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-reset-btn", "notice-free before reset")?;
    activate_focused_key(&mut vcx, "enter")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-reset-btn", "after notice insertion")?;
    assert_rendered_prefs_live_node(
        &mut vcx,
        "prefs-notice",
        "Status",
        "Reset shared and desktop preferences to defaults (terminal colors kept).",
    );
    assert_eq!(
        load_client_preferences_at(&path, None)
            .expect("reset saved")
            .appearance,
        AppearanceChoice::System
    );

    vcx.simulate_resize(size(px(1280.0), px(320.0)));
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-reset-btn", "after 320px resize")?;

    vcx.simulate_keystrokes("shift-tab shift-tab shift-tab shift-tab");
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-dark-instrument", "theme swatch focus")?;
    activate_focused_key(&mut vcx, "space")?;
    assert!(settle_prefs(&view, &mut vcx));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().dark_theme),
        DarkTheme::Instrument
    );

    vcx.simulate_keystrokes("tab tab tab tab tab");
    assert_scrolled_in_modal_viewport(&mut vcx, "prefs-close-btn", "Done button focus")?;
    activate_focused_key(&mut vcx, "enter")?;
    vcx.refresh()?;
    vcx.run_until_parked();
    #[cfg(debug_assertions)]
    assert!(vcx.debug_bounds("baro-prefs-modal").is_none());
    assert!(
        !parse_a11y_nodes(&mut vcx).iter().any(|node| {
            node.pointer("/aria/role")
                .and_then(serde_json::Value::as_str)
                == Some("Dialog")
                && node
                    .pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    == Some("Appearance and motion")
        }),
        "Done button must dismiss the Appearance and motion dialog"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_late_edit_after_failed_reload_flushes_failed_without_pumping_events() -> gpui::Result<()> {
    use std::time::Duration;

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-late-reload-fail-{}-13",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    std::fs::write(&path, "{broken").expect("write malformed");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Request Reload on an unreadable file and wait for the worker thread to finish WITHOUT
    // pumping GPUI foreground events so Reloaded(Err) has not been processed yet.
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::reload_client_preferences);
    });
    assert!(vcx.read_entity(&view, |v, _| {
        v.wait_preferences_idle_blocking(Duration::from_secs(2))
    }));

    // Perform an edit before GPUI processes Reloaded(Err), then immediately flush as on quit.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    let outcome = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(1))
    });
    assert!(
        matches!(outcome, GuiPrefsFlushOutcome::Failed(_)),
        "late edit after failed reload must flush Failed without pumping foreground events, got {outcome:?}"
    );
    assert!(outcome.warning_message().is_some());

    // Also verify when foreground started Synced (valid file became malformed before Reload):
    // foreground still holds Synced, so the worker itself must report Failed on quit flush.
    let valid = baro_core::preferences::ClientPreferences::default();
    std::fs::remove_file(&path).expect("remove malformed");
    barod::preferences::save_client_preferences_at(&path, None, &valid, &valid)
        .expect("seed valid");
    let set_path2 = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path2), false);
        });
    });
    assert!(vcx.read_entity(&view, |v, _| v.preferences_error().is_none()));
    std::fs::write(&path, "{broken-after-valid").expect("corrupt valid file");
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::reload_client_preferences);
    });
    assert!(vcx.read_entity(&view, |v, _| {
        v.wait_preferences_idle_blocking(Duration::from_secs(2))
    }));
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Dark, cx);
        });
    });
    // Foreground has not pumped Reloaded(Err) yet so it still sees no error.
    assert!(vcx.read_entity(&view, |v, _| v.preferences_error().is_none()));
    let worker_failed = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(1))
    });
    assert!(
        matches!(worker_failed, GuiPrefsFlushOutcome::Failed(_)),
        "worker itself must flush Failed for late edit after failed reload even while foreground is Synced, got {worker_failed:?}"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_quit_flush_returns_clean_after_worker_recovery_before_foreground_drains_saved()
-> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::ClientPreferences;
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir =
        std::env::temp_dir().join(format!("baro-gui-recovery-flush-{}-14", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Part A: Conflict -> Save over disk -> wait for worker idle WITHOUT pumping Saved event.
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &external).expect("external edit");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));

    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
    });
    assert!(vcx.read_entity(&view, |v, _| {
        v.wait_preferences_idle_blocking(Duration::from_secs(2))
    }));
    // Foreground has not drained Saved yet, so it still shows the stale Conflict state.
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v
            .flush_preferences_blocking(Duration::from_secs(1))),
        GuiPrefsFlushOutcome::Clean,
        "completed worker Save over disk must flush Clean even before foreground drains Saved"
    );
    assert_eq!(
        load_client_preferences_at(&path, None)
            .expect("saved over conflict")
            .appearance,
        AppearanceChoice::Light
    );

    // Drain Saved so foreground enters clean state, then test Part B: WriteFailed -> Retry save.
    assert!(settle_prefs(&view, &mut vcx));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));

    let lock_path = dir.join("preferences.json.lock");
    let _ = std::fs::remove_file(&lock_path);
    std::fs::create_dir(&lock_path).expect("obstruct lock path");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Dark, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_error().is_some()));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));

    std::fs::remove_dir(&lock_path).expect("clear lock obstruction");
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
    });
    assert!(vcx.read_entity(&view, |v, _| {
        v.wait_preferences_idle_blocking(Duration::from_secs(2))
    }));
    // Foreground still holds stale WriteFailed before draining Saved.
    assert!(vcx.read_entity(&view, |v, _| v.preferences_error().is_some()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v
            .flush_preferences_blocking(Duration::from_secs(1))),
        GuiPrefsFlushOutcome::Clean,
        "completed worker Retry save must flush Clean even before foreground drains Saved"
    );
    assert_eq!(
        load_client_preferences_at(&path, None)
            .expect("retry saved")
            .appearance,
        AppearanceChoice::Dark
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_superseded_reload_then_malformed_reload_reports_failed_both_orderings() -> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::ClientPreferences;
    use barod::preferences::save_client_preferences_at;

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-superseded-reload-{}-15",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };

    // Conflict -> Reload A (Ok, not drained) -> file breaks -> Reload B (Err).
    // BOTH immediate flush (without draining events) AND draining events then flushing must report Failed.
    for drain_first in [false, true] {
        save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");
        let (view, mut vcx) = open_view()?;
        let set_path = path.clone();
        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.set_personalization(Personalization::default(), Some(set_path), false);
            });
        });

        save_client_preferences_at(&path, None, &initial, &external).expect("external conflict");
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
            });
        });
        assert!(settle_prefs(&view, &mut vcx));
        assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));

        vcx.update(|_, cx| {
            view.update(cx, BaroGuiView::reload_client_preferences);
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_preferences_idle_blocking(Duration::from_secs(2))
        }));

        std::fs::write(&path, "{broken-reload-b").expect("corrupt before reload B");
        vcx.update(|_, cx| {
            view.update(cx, BaroGuiView::reload_client_preferences);
        });
        if drain_first {
            assert!(vcx.read_entity(&view, |v, _| {
                v.wait_preferences_idle_blocking(Duration::from_secs(2))
            }));
            let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
        }
        // When !drain_first, flush_preferences_blocking runs immediately while Reload B may still
        // be in flight, proving has_pending_persistence waits for replacement Reload B and returns Failed.
        let outcome = vcx.read_entity(&view, |v, _| {
            v.flush_preferences_blocking(Duration::from_secs(2))
        });
        assert!(
            matches!(outcome, GuiPrefsFlushOutcome::Failed(_)),
            "superseded Reload A followed by malformed Reload B must flush Failed (drain_first={drain_first}), got {outcome:?}"
        );

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_file(&path);
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_late_edit_after_malformed_reload_replaces_stale_conflict() -> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::ClientPreferences;
    use barod::preferences::save_client_preferences_at;

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-conflict-late-edit-{}-16",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");

    let initial = ClientPreferences::default();
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &initial).expect("seed initial");
    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });
    save_client_preferences_at(&path, None, &initial, &external).expect("external conflict");
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));

    std::fs::write(&path, "{broken-after-conflict").expect("corrupt after conflict");
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::reload_client_preferences);
    });
    assert!(vcx.read_entity(&view, |v, _| {
        v.wait_preferences_idle_blocking(Duration::from_secs(2))
    }));
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Dark, cx);
        });
    });
    let outcome = vcx.read_entity(&view, |v, _| {
        v.flush_preferences_blocking(Duration::from_secs(1))
    });
    assert!(
        matches!(outcome, GuiPrefsFlushOutcome::Failed(_)),
        "late edit after malformed reload must replace stale Conflict with Failed, got {outcome:?}"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_superseding_failed_reload_preserves_unsaved_edits_across_file_recovery_poll()
-> gpui::Result<()> {
    use std::time::Duration;

    use baro_core::preferences::ClientPreferences;
    use barod::preferences::save_client_preferences_at;

    let dir = std::env::temp_dir().join(format!(
        "baro-gui-supersede-unsaved-{}-17",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("preferences.json");
    std::fs::write(&path, "{broken-initial").expect("write malformed");

    let (view, mut vcx) = open_view()?;
    let set_path = path.clone();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.set_personalization(Personalization::default(), Some(set_path), false);
        });
    });

    // Request Reload A, edit during Reload A, then supersede with Reload B before A drains.
    vcx.update(|_, cx| {
        view.update(cx, BaroGuiView::reload_client_preferences);
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
        view.update(cx, BaroGuiView::reload_client_preferences);
    });
    assert!(settle_prefs(&view, &mut vcx));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light
    );
    assert!(
        matches!(
            vcx.read_entity(&view, |v, _| {
                v.flush_preferences_blocking(Duration::from_secs(1))
            }),
            GuiPrefsFlushOutcome::Failed(_)
        ),
        "unsaved edit from superseded Reload A must remain unsaved after Reload B fails"
    );

    // Once the file recovers on disk and automatic polling runs, the session edit must NOT be
    // silently replaced — foreground must keep Appearance = Light and surface a Conflict.
    let recovered = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        ..ClientPreferences::default()
    };
    std::fs::remove_file(&path).expect("remove malformed");
    save_client_preferences_at(&path, None, &ClientPreferences::default(), &recovered)
        .expect("write valid recovered");
    assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light,
        "recovered file poll must never silently discard unsaved edits from superseded Reload A"
    );
    assert!(
        vcx.read_entity(&view, |v, _| v.preferences_conflict()),
        "recovered file poll with retained unsaved edits must transition to Conflict"
    );
    assert!(
        matches!(
            vcx.read_entity(&view, |v, _| {
                v.flush_preferences_blocking(Duration::from_secs(1))
            }),
            GuiPrefsFlushOutcome::Conflict(_)
        ),
        "quit flush after recovery poll transitions to Conflict must report Conflict instead of stale Failed"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
