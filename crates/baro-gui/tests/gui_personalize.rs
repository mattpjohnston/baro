//! Drives the appearance and motion panel through real clicks and keys.

use baro_gui::personalize::{
    AppearanceChoice, CursorEffect, LightTheme, MotionStyle, Personalization,
};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

fn open_view() -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 40);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: std::time::Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1280.0), px(1000.0)), |window, cx| {
        BaroGuiView::new(state, source, window, cx)
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

/// Clicks a rendered element; false when the selector is not on screen.
fn click(vcx: &mut VisualTestContext, selector: &'static str) -> bool {
    let Some(bounds) = vcx.debug_bounds(selector) else {
        return false;
    };
    vcx.simulate_click(bounds.center(), Modifiers::none());
    vcx.run_until_parked();
    true
}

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
    cx.simulate_keystrokes("tab tab enter");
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
    assert!(click(&mut vcx, "open-prefs-btn"));
    assert!(click(&mut vcx, "prefs-motion-natural"));
    assert!(click(&mut vcx, "prefs-density-comfortable"));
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
    assert!(click(&mut vcx, "prefs-reset-btn"));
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

    assert!(click(&mut vcx, "open-prefs-btn"));

    // Another client modifies preferences.json before GUI saves.
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &external).expect("competing save");
    let disk_before = std::fs::read(&path).expect("read competing bytes");

    assert!(click(&mut vcx, "prefs-appearance-light"));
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
    assert!(click(&mut vcx, "prefs-motion-natural"));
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
    assert!(click(&mut vcx, "prefs-save-over-btn"));
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
    let after_overwrite = load_client_preferences_at(&path, None).expect("load overwritten");
    assert_eq!(after_overwrite.appearance, AppearanceChoice::Light);
    assert_eq!(after_overwrite.motion, MotionStyle::Natural);
    assert_eq!(after_overwrite.terminal_colors, TerminalColors::Dark);

    // Corrupt preferences.json on disk; GUI edits must not clobber the malformed bytes.
    std::fs::write(&path, "{broken").expect("write malformed");
    assert!(click(&mut vcx, "prefs-motion-off"));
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
    assert!(click(&mut vcx, "open-prefs-btn"));
    assert!(click(&mut vcx, "prefs-appearance-light"));
    assert!(
        vcx.read_entity(&view, |v, _| v.preferences_error().is_some()),
        "failed write must surface an error banner"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light
    );
    assert!(
        vcx.debug_bounds("prefs-retry-save-btn").is_some(),
        "failed write must offer an explicit Retry save action"
    );

    // Polling a readable file after a failed write must NOT clear the error or revert session edits.
    let polled = vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences));
    assert!(
        !polled,
        "poll must not overwrite unsaved failed-write edits"
    );
    vcx.simulate_keystrokes("escape");
    assert!(click(&mut vcx, "open-prefs-btn"));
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
    assert!(click(&mut vcx, "prefs-motion-off"));
    assert_eq!(
        vcx.read_entity(&view, |v, _| (
            v.personalization().appearance,
            v.personalization().motion
        )),
        (AppearanceChoice::Light, MotionStyle::Off)
    );

    // Remove the lock-path directory obstruction and explicitly retry save.
    std::fs::remove_dir(&lock_path).expect("remove lock path obstruction");
    assert!(click(&mut vcx, "prefs-retry-save-btn"));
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

fn hold_writer_lock_on_thread(
    lock_path: std::path::PathBuf,
) -> std::io::Result<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)> {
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
        let Ok(_guard) = open_res else {
            let _ = locked_tx.send(false);
            return;
        };
        let _ = locked_tx.send(true);
        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
    });
    match locked_rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(true) => Ok((release_tx, holder)),
        _ => Err(std::io::Error::other(
            "background lock holder failed to acquire lock",
        )),
    }
}

#[test]
fn gui_preferences_save_runs_off_ui_thread_when_writer_lock_is_held() -> gpui::Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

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
    assert!(click(&mut vcx, "open-prefs-btn"));

    // Hold the writer lock on a real background OS thread until explicitly released.
    let (release_tx, holder) = hold_writer_lock_on_thread(lock_path).expect("hold writer lock");

    // Trigger GUI edits on the UI thread while the background thread still holds the OS lock:
    // returns immediately without freezing, marks save in flight, and coalesces follow-up edits.
    let started = Instant::now();
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "UI edit must not block on external writer lock"
    );
    assert!(vcx.read_entity(&view, |v, _| v.preferences_save_in_flight()));
    assert!(vcx.read_entity(&view, |v, _| v.has_pending_preferences_save()));
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light
    );

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.motion = MotionStyle::Natural, cx);
        });
    });
    assert!(
        !vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)),
        "poll must not overwrite an in-flight preferences save"
    );

    // Release the background lock thread and flush via the bounded quit-flush helper.
    let _ = release_tx.send(());
    let _ = holder.join();
    let flushed = Arc::new(AtomicBool::new(false));
    let flushed_clone = Arc::clone(&flushed);
    vcx.update(|_, cx| {
        let flush_task =
            BaroGuiView::flush_pending_preferences_save(&view, Duration::from_millis(1_500), cx);
        cx.spawn(async move |_| {
            flushed_clone.store(flush_task.await, Ordering::SeqCst);
        })
        .detach();
    });
    vcx.run_until_parked();
    vcx.background_executor
        .advance_clock(Duration::from_millis(40));
    vcx.run_until_parked();
    assert!(
        flushed.load(Ordering::SeqCst),
        "bounded quit flush must resolve cleanly once background save finishes"
    );
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_save_in_flight()));
    let saved = load_client_preferences_at(&path, None).expect("load after async save");
    assert_eq!(saved.appearance, AppearanceChoice::Light);
    assert_eq!(saved.motion, MotionStyle::Natural);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn gui_serialized_io_preserves_edit_made_during_inflight_reload_and_queues_reload_behind_save()
-> gpui::Result<()> {
    use baro_core::preferences::{ClientPreferences, TerminalColors};
    use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

    let dir = std::env::temp_dir().join(format!("baro-gui-serial-io-{}-6", std::process::id()));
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

    // External client updates disk with terminal_colors = Dark and motion = Off.
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        ..initial
    };
    save_client_preferences_at(&path, None, &initial, &external).expect("external update");

    // Start async Reload, then immediately edit Appearance -> Light BEFORE Reload completes.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.reload_client_preferences(cx);
            assert!(gui.preferences_io_in_flight());
            gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
        });
    });
    vcx.run_until_parked();

    // The edit made while Reload was in flight MUST be preserved and saved against the fresh baseline!
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.personalization().appearance),
        AppearanceChoice::Light,
        "edit made during in-flight Reload must not be discarded"
    );
    let after = load_client_preferences_at(&path, None).expect("load after reload+edit");
    assert_eq!(after.appearance, AppearanceChoice::Light);
    assert_eq!(
        after.terminal_colors,
        TerminalColors::Dark,
        "save queued after Reload must preserve fresh independent disk terminal_colors"
    );

    // Queueing Reload while a Save is in flight keeps the serialized lane active (never resets Save to Idle).
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.update_personalization(|p| p.motion = MotionStyle::Natural, cx);
            assert!(gui.preferences_save_in_flight());
            gui.reload_client_preferences(cx);
            assert!(
                gui.preferences_save_in_flight(),
                "Reload must queue behind in-flight Save instead of resetting Save state"
            );
        });
    });
    vcx.run_until_parked();
    assert!(!vcx.read_entity(&view, |v, _| v.preferences_io_in_flight()));
    assert_eq!(
        load_client_preferences_at(&path, None)
            .expect("load after save+reload")
            .motion,
        MotionStyle::Natural
    );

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
    assert!(click(&mut vcx, "open-prefs-btn"));
    assert!(click(&mut vcx, "prefs-light-daylight"));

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
