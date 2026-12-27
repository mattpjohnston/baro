mod common;

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use baro_core::preferences::{
    AppearanceChoice, ClientPreferences, CursorEffect, DarkTheme, LightTheme, MotionStyle,
    TerminalColors, WindowDensity,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_tui::app::{AppState, InputMode, LoopAction, SettingsTab};
use baro_tui::client_prefs::{ClientPrefsCommand, ClientPrefsEvent, ClientPrefsField};
use baro_tui::theme::{ThemeKind, ThemePalette};
use common::{assert_no_box_corners, render_to_string};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "baro-prefs-cli-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("config"))?;
        Ok(Self { root })
    }

    fn prefs_path(&self) -> PathBuf {
        self.root.join("config/baro/preferences.json")
    }

    fn legacy_path(&self) -> PathBuf {
        self.root.join("config/baro/gui-preferences")
    }

    // REASON(2026-12-25): Black-box CLI integration test executes the built `baro` binary in an isolated sandbox.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> io::Result<Output> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_baro"));
        cmd.env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("BARO_HOSTS_PATH", self.root.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.root.join("lenses.json"))
            .env_remove("BARO_PREFS_PATH")
            .env_remove("BARO_GUI_PREFS_PATH");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.args(args).output()
    }

    fn ok_json(
        &self,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let out = self.run(args, extra_env)?;
        assert!(
            out.status.success(),
            "{args:?} failed ({:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{args:?} wrote unexpected stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn json_str<'a>(val: &'a Value, ptr: &str) -> Option<&'a str> {
    val.pointer(ptr).and_then(Value::as_str)
}

fn json_bool(val: &Value, ptr: &str) -> Option<bool> {
    val.pointer(ptr).and_then(Value::as_bool)
}

#[test]
fn prefs_cli_show_set_reset_and_text_output() -> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("crud")?;

    let initial = sb.ok_json(&["prefs", "show", "--json"], &[])?;
    assert_eq!(json_str(&initial, "/source"), Some("defaults"));
    assert_eq!(
        json_str(&initial, "/preferences/appearance"),
        Some("system")
    );
    assert_eq!(json_str(&initial, "/preferences/motion"), Some("snappy"));
    assert_eq!(
        json_str(&initial, "/preferences/window_density"),
        Some("comfortable")
    );
    assert_eq!(
        json_str(&initial, "/preferences/terminal_colors"),
        Some("inherit")
    );
    assert!(
        !sb.prefs_path().exists(),
        "baro prefs show must not create preferences.json"
    );

    let shared = sb.ok_json(
        &[
            "prefs",
            "set",
            "--appearance",
            "dark",
            "--light-theme",
            "daylight",
            "--dark-theme",
            "instrument",
            "--motion",
            "off",
            "--cursor-trail",
            "false",
            "--cursor-effect",
            "ripple",
            "--glass",
            "false",
            "--json",
        ],
        &[],
    )?;
    assert_eq!(json_str(&shared, "/source"), Some("file"));
    assert_eq!(json_str(&shared, "/preferences/appearance"), Some("dark"));
    assert_eq!(
        json_str(&shared, "/preferences/light_theme"),
        Some("daylight")
    );
    assert_eq!(
        json_str(&shared, "/preferences/dark_theme"),
        Some("instrument")
    );
    assert_eq!(json_str(&shared, "/preferences/motion"), Some("off"));
    assert_eq!(json_bool(&shared, "/preferences/cursor_trail"), Some(false));
    assert_eq!(
        json_str(&shared, "/preferences/cursor_effect"),
        Some("ripple")
    );
    assert_eq!(json_bool(&shared, "/preferences/glass"), Some(false));
    assert_eq!(
        json_str(&shared, "/preferences/window_density"),
        Some("comfortable")
    );
    assert_eq!(
        json_str(&shared, "/preferences/terminal_colors"),
        Some("inherit")
    );

    let reset = sb.ok_json(&["prefs", "reset", "--json"], &[])?;
    assert_eq!(json_str(&reset, "/preferences/appearance"), Some("system"));
    assert_eq!(json_str(&reset, "/preferences/motion"), Some("snappy"));
    assert_eq!(
        json_str(&reset, "/preferences/window_density"),
        Some("comfortable")
    );
    assert_eq!(
        json_str(&reset, "/preferences/terminal_colors"),
        Some("inherit")
    );
    Ok(())
}

#[test]
fn prefs_cli_keeps_window_density_and_terminal_colors_independent()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("independent")?;

    let _ = sb.ok_json(
        &[
            "prefs",
            "set",
            "--appearance",
            "dark",
            "--motion",
            "off",
            "--json",
        ],
        &[],
    )?;

    let after_density = sb.ok_json(&["prefs", "set", "--density", "compact", "--json"], &[])?;
    assert_eq!(
        json_str(&after_density, "/preferences/window_density"),
        Some("compact")
    );
    assert_eq!(
        json_str(&after_density, "/preferences/terminal_colors"),
        Some("inherit")
    );

    let after_tui = sb.ok_json(
        &["prefs", "set", "--terminal-colors", "daylight", "--json"],
        &[],
    )?;
    assert_eq!(
        json_str(&after_tui, "/preferences/window_density"),
        Some("compact")
    );
    assert_eq!(
        json_str(&after_tui, "/preferences/terminal_colors"),
        Some("daylight")
    );
    assert_eq!(
        json_str(&after_tui, "/preferences/appearance"),
        Some("dark")
    );

    let text_out = sb.run(&["prefs", "show"], &[])?;
    assert!(text_out.status.success());
    assert_eq!(text_out.stderr, b"");
    let text = String::from_utf8(text_out.stdout)?;
    assert!(text.contains("Appearance:         Dark"), "{text}");
    assert!(text.contains("Motion:             Off"), "{text}");
    assert!(text.contains("Window density (GUI):  Compact"), "{text}");
    assert!(text.contains("Terminal colors (TUI): Daylight"), "{text}");
    Ok(())
}

#[test]
fn prefs_cli_legacy_fallback_and_baro_gui_prefs_path_compat()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("legacy")?;
    fs::create_dir_all(sb.root.join("config/baro"))?;
    let legacy_body = "motion=Natural\ncursor_trail=true\ncursor_effect=Ripple\nappearance=Light\ndensity=Compact\n";
    fs::write(sb.legacy_path(), legacy_body)?;

    // Read-only fallback from gui-preferences when preferences.json does not exist yet.
    let migrated = sb.ok_json(&["prefs", "show", "--json"], &[])?;
    assert_eq!(json_str(&migrated, "/source"), Some("legacy_fallback"));
    assert_eq!(json_str(&migrated, "/preferences/motion"), Some("natural"));
    assert_eq!(
        json_str(&migrated, "/preferences/cursor_effect"),
        Some("ripple")
    );
    assert_eq!(
        json_str(&migrated, "/preferences/appearance"),
        Some("light")
    );
    assert_eq!(
        json_str(&migrated, "/preferences/window_density"),
        Some("compact")
    );
    assert_eq!(
        json_str(&migrated, "/preferences/terminal_colors"),
        Some("inherit")
    );
    assert!(!sb.prefs_path().exists());

    // Saving migrates into preferences.json without modifying legacy gui-preferences.
    let updated = sb.ok_json(
        &["prefs", "set", "--terminal-colors", "dark", "--json"],
        &[],
    )?;
    assert_eq!(json_str(&updated, "/source"), Some("file"));
    assert_eq!(json_str(&updated, "/preferences/motion"), Some("natural"));
    assert_eq!(
        json_str(&updated, "/preferences/terminal_colors"),
        Some("dark")
    );
    assert!(sb.prefs_path().is_file());
    assert_eq!(fs::read_to_string(sb.legacy_path())?, legacy_body);

    // BARO_GUI_PREFS_PATH override honors legacy key=value files regardless of extension (including .json).
    for filename in ["custom-gui-preferences", "legacy-override.json"] {
        let explicit_path = sb.root.join(filename);
        fs::write(&explicit_path, "motion=Off\ncursor_effect=Ripple\n")?;
        let explicit_str = explicit_path.display().to_string();
        let shown = sb.ok_json(
            &["prefs", "show", "--json"],
            &[("BARO_GUI_PREFS_PATH", &explicit_str)],
        )?;
        assert_eq!(
            json_str(&shown, "/config_path"),
            Some(explicit_str.as_str())
        );
        assert_eq!(json_str(&shown, "/preferences/motion"), Some("off"));
        assert_eq!(
            json_str(&shown, "/preferences/cursor_effect"),
            Some("ripple")
        );

        let saved = sb.ok_json(
            &["prefs", "set", "--appearance", "dark", "--json"],
            &[("BARO_GUI_PREFS_PATH", &explicit_str)],
        )?;
        assert_eq!(json_str(&saved, "/preferences/appearance"), Some("dark"));
        assert_eq!(json_str(&saved, "/preferences/motion"), Some("off"));
    }
    Ok(())
}

#[test]
fn prefs_cli_exit_codes_and_malformed_file_preservation() -> Result<(), Box<dyn std::error::Error>>
{
    let sb = Sandbox::new("errors")?;

    // Usage errors return exit code 2, empty stdout, and actionable stderr.
    for bad_args in [
        &["prefs", "set"][..],
        &["prefs", "set", "--appearance", "neon"],
        &["prefs", "set", "--motion", "turbo"],
        &["prefs", "set", "--density", "huge"],
        &["prefs", "set", "--terminal-colors", "solarized"],
        &["-S", "lab", "prefs", "show"],
        &["--host", "lab", "prefs", "reset"],
    ] {
        let out = sb.run(bad_args, &[])?;
        assert_eq!(out.status.code(), Some(2), "{bad_args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{bad_args:?} wrote stdout");
        assert!(!out.stderr.is_empty(), "{bad_args:?} missing stderr");
    }

    // Malformed preferences.json (including duplicate keys and non-object roots) fails with
    // exit code 1 and is preserved intact.
    fs::create_dir_all(sb.root.join("config/baro"))?;
    for broken in [
        "{broken",
        "[]",
        r#"{"version":99}"#,
        r#"{"version":2,"version":1}"#,
        r#"{"appearance":"light","appearance":"dark"}"#,
        r#"{"unknown":1}"#,
    ] {
        fs::write(sb.prefs_path(), broken)?;
        for cmd in [
            &["prefs", "show"][..],
            &["prefs", "show", "--json"],
            &["prefs", "set", "--appearance", "dark"],
            &["prefs", "reset"],
        ] {
            let out = sb.run(cmd, &[])?;
            assert_eq!(out.status.code(), Some(1), "{cmd:?} on {broken:?}: {out:?}");
            assert!(out.stdout.is_empty(), "{cmd:?} wrote stdout");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("preferences.json"),
                "{cmd:?} missing path in stderr: {stderr}"
            );
            assert_eq!(fs::read_to_string(sb.prefs_path())?, broken);
        }
    }
    Ok(())
}

#[test]
fn tui_client_prefs_58_col_keyboard_preview_and_escape_cancel() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(20);
    let initial = ClientPreferences {
        window_density: WindowDensity::Compact,
        ..ClientPreferences::default()
    };
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    assert_eq!(
        state.handle_key(key(KeyCode::Char(','))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Settings);
    assert_eq!(state.settings_tab, SettingsTab::Daemon);
    let _ = state.take_settings_command();
    state.apply_settings_event(baro_tui::settings::SettingsEvent::Refreshed {
        saved: Ok(baro_core::settings::DaemonSettings::default()),
        active: baro_tui::settings::ActiveDaemonState::Running(
            baro_core::settings::DaemonSettings::default(),
        ),
        overwrite_draft: true,
    });
    assert_eq!(
        state.handle_key(key(KeyCode::Char('p'))),
        LoopAction::Redraw
    );
    assert_eq!(state.settings_tab, SettingsTab::Preferences);
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Reload {
            overwrite_draft: false
        })
    );

    for (w, h) in [(58, 20), (58, 24), (80, 24), (40, 12)] {
        let screen = render_to_string(&state, w, h);
        assert_no_box_corners(&screen);
        assert!(screen.contains("baro"), "{w}x{h}: {screen}");
    }
    let screen_58 = render_to_string(&state, 58, 20);
    assert!(screen_58.contains("Client preferences"), "{screen_58}");
    assert!(screen_58.contains("Appearance"), "{screen_58}");
    assert!(screen_58.contains("Terminal colors"), "{screen_58}");
    assert!(screen_58.contains("GUI density: Compact"), "{screen_58}");

    state.handle_key(key(KeyCode::Right));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Light);
    assert_eq!(state.palette, ThemePalette::from_kind(ThemeKind::Inherit));

    for _ in 0..7 {
        state.handle_key(key(KeyCode::Down));
    }
    assert_eq!(state.client_prefs.focused, ClientPrefsField::TerminalColors);
    state.handle_key(key(KeyCode::Right));
    state.handle_key(key(KeyCode::Right));
    assert_eq!(
        state.client_prefs.draft.terminal_colors,
        TerminalColors::Daylight
    );
    assert_eq!(state.palette, ThemePalette::from_kind(ThemeKind::Daylight));

    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.palette, ThemePalette::from_kind(ThemeKind::Inherit));
    assert_eq!(state.client_prefs.draft, initial);
}

#[test]
fn tui_client_prefs_58_col_save_conflict_reset_and_malformed_guard() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(20);
    let initial = ClientPreferences {
        window_density: WindowDensity::Compact,
        ..ClientPreferences::default()
    };
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    state.handle_key(key(KeyCode::Char('a')));
    assert_eq!(state.input_mode, InputMode::Settings);
    assert_eq!(state.settings_tab, SettingsTab::Preferences);
    let _ = state.take_client_prefs_command();

    state.client_prefs.focused = ClientPrefsField::Motion;
    state.handle_key(key(KeyCode::Left));
    assert_eq!(state.client_prefs.draft.motion, MotionStyle::Off);

    state.client_prefs.focused = ClientPrefsField::TerminalColors;
    state.handle_key(key(KeyCode::Right));
    assert_eq!(
        state.client_prefs.draft.terminal_colors,
        TerminalColors::Dark
    );

    state.handle_key(key(KeyCode::Enter));
    let expected_updated = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        window_density: WindowDensity::Compact,
        ..initial
    };
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save {
            expected: initial,
            updated: expected_updated,
        })
    );

    let external_latest = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        window_density: WindowDensity::Comfortable,
        ..initial
    };
    state.apply_client_prefs_event(ClientPrefsEvent::SaveConflict {
        message: String::from("Preferences changed in another client"),
        latest: Ok(external_latest),
    });
    assert!(state.client_prefs.conflict);
    assert_eq!(state.client_prefs.draft.motion, MotionStyle::Off);
    assert_eq!(
        state.client_prefs.draft.terminal_colors,
        TerminalColors::Dark
    );
    assert_eq!(
        state.client_prefs.draft.window_density,
        WindowDensity::Comfortable,
        "conflict resolution preserves TUI draft while adopting latest independent GUI density"
    );

    let conflict_58 = render_to_string(&state, 58, 22);
    assert_no_box_corners(&conflict_58);
    assert!(conflict_58.contains("Conflict:"), "{conflict_58}");

    state.handle_key(key(KeyCode::Enter));
    let resolved_save = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        window_density: WindowDensity::Comfortable,
        ..initial
    };
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save {
            expected: external_latest,
            updated: resolved_save,
        })
    );
    state.apply_client_prefs_event(ClientPrefsEvent::Saved(resolved_save));
    assert!(!state.client_prefs.conflict);
    assert_eq!(state.palette, ThemePalette::from_kind(ThemeKind::Dark));

    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(ClientPreferences {
        window_density: WindowDensity::Compact,
        ..resolved_save
    })));
    state.handle_key(key(KeyCode::Char('d')));
    assert_eq!(state.client_prefs.draft.motion, MotionStyle::Snappy);
    assert_eq!(
        state.client_prefs.draft.terminal_colors,
        TerminalColors::Inherit
    );
    assert_eq!(
        state.client_prefs.draft.window_density,
        WindowDensity::Compact
    );

    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Err(String::from(
        "preferences.json: syntax error",
    ))));
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_client_prefs_command(), None);
    let err_58 = render_to_string(&state, 58, 22);
    assert!(err_58.contains("unreadable preferences.json"), "{err_58}");
}

#[test]
fn tui_external_update_respects_cli_theme_override_and_preserves_dirty_draft() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark))
        .with_client_preferences(Ok(ClientPreferences::default()), true);

    // One-run `--theme dark` override must not be clobbered by external preferences.json edits.
    let ext = ClientPreferences {
        appearance: AppearanceChoice::Light,
        light_theme: LightTheme::Daylight,
        dark_theme: DarkTheme::Instrument,
        motion: MotionStyle::Natural,
        cursor_trail: false,
        cursor_effect: CursorEffect::Ripple,
        glass: false,
        window_density: WindowDensity::Compact,
        terminal_colors: TerminalColors::Daylight,
    };
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(ext)));
    assert_eq!(state.client_prefs.saved, Some(ext));
    assert_eq!(
        state.palette,
        ThemePalette::from_kind(ThemeKind::Dark),
        "CLI --theme override stays pinned for this session"
    );

    // When user holds an unsaved draft, external updates preserve that draft.
    state.open_client_preferences();
    let _ = state.take_client_prefs_command();
    state.handle_key(key(KeyCode::Right));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Dark);

    let ext2 = ClientPreferences {
        motion: MotionStyle::Off,
        ..ext
    };
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(ext2)));
    assert!(state.client_prefs.external_changed);
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Dark);
    assert_eq!(state.client_prefs.draft.motion, MotionStyle::Natural);
}

#[test]
fn tui_daemon_tab_from_prefs_always_targets_current_active_host() {
    use baro_core::hosts::{Endpoint, PeerStatus};
    use baro_core::settings::DaemonSettings;
    use baro_core::types::HostId;
    use baro_tui::settings::{ActiveDaemonState, SettingsEvent, SettingsTarget};

    let local_id = HostId::new("local").expect("local id");
    let remote_id = HostId::new("remote-tcp").expect("remote id");
    let mut state = AppState::with_peers(
        vec![
            (local_id, PeerStatus::Local),
            (
                remote_id,
                PeerStatus::Connected {
                    rtt_ms: Some(4),
                    transport: String::from("tcp"),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Inherit),
    )
    .with_peer_endpoints(vec![
        Vec::new(),
        vec![Endpoint::Tcp {
            host: String::from("10.0.0.9"),
            port: 47621,
        }],
    ]);

    // Session 1 on host A (`local`): open daemon settings, load saved settings, then close.
    state.handle_key(key(KeyCode::Char(',')));
    assert_eq!(state.settings.target, SettingsTarget::Local);
    let _ = state.take_settings_command();
    state.apply_settings_event(SettingsEvent::Refreshed {
        saved: Ok(DaemonSettings::default()),
        active: ActiveDaemonState::Running(DaemonSettings::default()),
        overwrite_draft: true,
    });
    assert!(state.settings.saved.is_some());
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);

    // Switch to host B (`remote-tcp`), open Client Preferences (`a`), then switch to Daemon (`p`).
    state.handle_key(key(KeyCode::Tab));
    assert_eq!(state.active_host_index(), 1);
    state.handle_key(key(KeyCode::Char('a')));
    assert_eq!(state.input_mode, InputMode::Settings);
    assert_eq!(state.settings_tab, SettingsTab::Preferences);
    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(state.settings_tab, SettingsTab::Daemon);
    assert!(
        matches!(
            &state.settings.target,
            SettingsTarget::UnsupportedRemote { label, .. } if label == "remote-tcp"
        ),
        "Daemon tab must bind to active host B instead of retaining host A: {:?}",
        state.settings.target
    );
    state.handle_key(key(KeyCode::Esc));

    // Switch back to host A (`local`), enter via `a` -> `p`, edit a draft, toggle `p` -> `p`
    // within the same session, and verify both target and unsaved daemon draft are preserved.
    state.handle_key(key(KeyCode::Tab));
    assert_eq!(state.active_host_index(), 0);
    state.handle_key(key(KeyCode::Char('a')));
    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(state.settings.target, SettingsTarget::Local);
    let _ = state.take_settings_command();
    state.apply_settings_event(SettingsEvent::Refreshed {
        saved: Ok(DaemonSettings::default()),
        active: ActiveDaemonState::Running(DaemonSettings::default()),
        overwrite_draft: true,
    });
    state.handle_key(key(KeyCode::Backspace));
    state.handle_key(key(KeyCode::Char('5')));
    let edited_tick = state.settings.tick_draft.clone();
    assert_ne!(edited_tick, DaemonSettings::default().tick_ms().to_string());
    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(state.settings_tab, SettingsTab::Preferences);
    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(state.settings_tab, SettingsTab::Daemon);
    assert_eq!(state.settings.target, SettingsTarget::Local);
    assert_eq!(
        state.settings.tick_draft, edited_tick,
        "tab switching within the same Settings session must preserve daemon draft"
    );
}

#[test]
fn tui_malformed_file_recovery_preserves_dirty_reset_and_recovers_clean_nondefault() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let non_default = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Dark,
        window_density: WindowDensity::Compact,
        ..ClientPreferences::default()
    };

    // Case A: clean non-default draft stays clean through a transient read error, blocks writes
    // while unreadable, and auto-recovers once the file becomes valid again.
    let mut clean =
        AppState::with_history(frames.clone(), ThemePalette::from_kind(ThemeKind::Dark))
            .with_client_preferences(Ok(non_default), false);
    clean.open_client_preferences();
    let _ = clean.take_client_prefs_command();
    clean.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Err(String::from(
        "syntax error",
    ))));
    assert!(!clean.client_prefs.is_dirty());
    assert!(clean.client_prefs.load_error.is_some());
    assert_eq!(clean.client_prefs.saved, Some(non_default));
    clean.handle_key(key(KeyCode::Enter));
    assert_eq!(
        clean.take_client_prefs_command(),
        None,
        "writes must be prohibited while load_error is active"
    );

    let repaired = ClientPreferences {
        motion: MotionStyle::Natural,
        terminal_colors: TerminalColors::Daylight,
        ..non_default
    };
    clean.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(repaired)));
    assert!(clean.client_prefs.load_error.is_none());
    assert!(clean.client_prefs.banner.is_none());
    assert_eq!(clean.client_prefs.saved, Some(repaired));
    assert_eq!(clean.client_prefs.draft, repaired);
    assert_eq!(clean.palette, ThemePalette::from_kind(ThemeKind::Daylight));

    // Case B: unsaved reset-to-defaults draft remains dirty and preserved across corruption + recovery.
    let mut dirty = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark))
        .with_client_preferences(Ok(non_default), false);
    dirty.open_client_preferences();
    let _ = dirty.take_client_prefs_command();
    dirty.handle_key(key(KeyCode::Char('d')));
    let reset_draft = non_default.reset_tui_defaults();
    assert_eq!(dirty.client_prefs.draft, reset_draft);
    assert!(dirty.client_prefs.is_dirty());

    dirty.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Err(String::from(
        "syntax error",
    ))));
    assert!(dirty.client_prefs.is_dirty());
    dirty.handle_key(key(KeyCode::Enter));
    assert_eq!(
        dirty.take_client_prefs_command(),
        None,
        "dirty reset draft must not save while preferences.json is unreadable"
    );

    dirty.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(non_default)));
    assert!(dirty.client_prefs.load_error.is_none());
    assert_eq!(
        dirty.client_prefs.draft, reset_draft,
        "unsaved reset-to-defaults draft must not be discarded on recovery"
    );
    assert!(dirty.client_prefs.is_dirty());
    dirty.handle_key(key(KeyCode::Enter));
    assert_eq!(
        dirty.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save {
            expected: non_default,
            updated: reset_draft,
        })
    );
}

#[test]
fn tui_canceling_dirty_draft_adopts_latest_external_update() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    state.open_client_preferences();
    let _ = state.take_client_prefs_command();
    // Make a dirty edit to Appearance.
    state.handle_key(key(KeyCode::Right));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Light);
    assert!(state.client_prefs.is_dirty());

    // Another client updates preferences.json including TUI terminal_colors = Daylight.
    let ext = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Daylight,
        ..initial
    };
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(ext)));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Light);
    assert_eq!(state.client_prefs.latest_external, Some(ext));
    assert_eq!(state.palette, ThemePalette::from_kind(ThemeKind::Inherit));

    // Pressing Escape cancels the dirty draft and immediately adopts the latest external preferences.
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.client_prefs.saved, Some(ext));
    assert_eq!(state.client_prefs.draft, ext);
    assert_eq!(state.client_prefs.latest_external, None);
    assert_eq!(
        state.palette,
        ThemePalette::from_kind(ThemeKind::Daylight),
        "cancelling a dirty draft must apply the latest external terminal_colors immediately"
    );
}

#[test]
fn tui_40x12_compact_layout_keeps_conflict_recovery_and_footer_shortcuts_visible() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    state.open_client_preferences();
    let _ = state.take_client_prefs_command();

    let normal_40x12 = render_to_string(&state, 40, 12);
    assert_no_box_corners(&normal_40x12);
    for needle in ["[Enter]Save", "[g]Load", "[p]Dmn", "[Esc]"] {
        assert!(
            normal_40x12.contains(needle),
            "40x12 normal footer missing {needle:?}:\n{normal_40x12}"
        );
    }

    // Trigger a conflict and assert full recovery instructions + footer shortcuts fit at 40x12.
    state.handle_key(key(KeyCode::Right));
    state.apply_client_prefs_event(ClientPrefsEvent::SaveConflict {
        message: String::from("Preferences changed in another client"),
        latest: Ok(ClientPreferences {
            motion: MotionStyle::Off,
            ..initial
        }),
    });
    let conflict_40x12 = render_to_string(&state, 40, 12);
    assert_no_box_corners(&conflict_40x12);
    for needle in [
        "Conflict:",
        "[Enter]",
        "save over latest",
        "[g]",
        "reload",
        "[Enter]Save",
        "[g]Reload",
        "[p]Daemon",
        "[Esc]",
    ] {
        assert!(
            conflict_40x12.contains(needle),
            "40x12 conflict view missing {needle:?}:\n{conflict_40x12}"
        );
    }

    // Malformed-file error state at 40x12 also retains unreadable indicator and recovery footer.
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Err(String::from(
        "syntax error",
    ))));
    let error_40x12 = render_to_string(&state, 40, 12);
    assert_no_box_corners(&error_40x12);
    for needle in ["unreadable", "[g]Reload", "[p]Daemon", "[Esc]"] {
        assert!(
            error_40x12.contains(needle),
            "40x12 error view missing {needle:?}:\n{error_40x12}"
        );
    }
}

#[test]
fn tui_conflict_recovery_restores_conflict_banner_after_transient_read_error() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let competing = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    state.open_client_preferences();
    let _ = state.take_client_prefs_command();
    state.handle_key(key(KeyCode::Right));
    state.apply_client_prefs_event(ClientPrefsEvent::SaveConflict {
        message: String::from("Preferences changed in another client"),
        latest: Ok(competing),
    });
    assert!(state.client_prefs.conflict);
    assert_eq!(state.client_prefs.saved, Some(competing));

    // Transient unreadable file replaces banner and blocks writes.
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Err(String::from(
        "syntax error",
    ))));
    assert!(state.client_prefs.load_error.is_some());
    assert!(
        state
            .client_prefs
            .banner
            .as_ref()
            .is_some_and(|b| b.text.contains("unreadable"))
    );

    // Same baseline recovers on disk: load_error clears AND conflict warning banner is restored.
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(competing)));
    assert!(state.client_prefs.load_error.is_none());
    assert!(state.client_prefs.conflict);
    let banner = state
        .client_prefs
        .banner
        .as_ref()
        .map_or("", |b| b.text.as_str());
    assert!(
        banner.contains("Conflict:") && banner.contains("[Enter] save over latest"),
        "expected restored conflict banner after recovery, got {banner:?}"
    );
    assert!(!banner.contains("unreadable"), "{banner:?}");
}

#[test]
fn tui_closing_settings_from_daemon_tab_cancels_prefs_draft_and_resyncs_palette() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    // Repro: `a -> l -> p -> Esc -> a` must discard the cancelled draft and accept external edits.
    state.handle_key(key(KeyCode::Char('a')));
    let _ = state.take_client_prefs_command();
    state.handle_key(key(KeyCode::Char('l')));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Light);
    assert!(state.client_prefs.is_dirty());

    let ext = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Daylight,
        ..initial
    };
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(ext)));
    assert_eq!(state.client_prefs.latest_external, Some(ext));

    // Switch to Daemon tab, then close Settings via Escape.
    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(state.settings_tab, SettingsTab::Daemon);
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert!(!state.client_prefs.is_dirty());
    assert_eq!(state.client_prefs.saved, Some(ext));
    assert_eq!(state.client_prefs.draft, ext);
    assert_eq!(
        state.palette,
        ThemePalette::from_kind(ThemeKind::Daylight),
        "closing Settings from Daemon tab must cancel prefs draft and resync palette"
    );

    // Reopening `a` shows clean state and allows subsequent external updates cleanly.
    state.handle_key(key(KeyCode::Char('a')));
    let screen = render_to_string(&state, 58, 22);
    assert!(!screen.contains("Unsaved changes"), "{screen}");
    let ext2 = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        ..ext
    };
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(ext2)));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Dark);
}

#[test]
fn tui_passive_open_refresh_does_not_unlock_pending_save() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    // Open queues passive refresh (`overwrite_draft: false`) without locking the editor.
    state.handle_key(key(KeyCode::Char('a')));
    assert!(!state.client_prefs.pending);
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Reload {
            overwrite_draft: false
        })
    );

    // User immediately edits Appearance -> Light and presses Enter to queue Save.
    state.handle_key(key(KeyCode::Char('l')));
    state.handle_key(key(KeyCode::Enter));
    assert!(state.client_prefs.pending);
    let expected_saved = ClientPreferences {
        appearance: AppearanceChoice::Light,
        ..initial
    };
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save {
            expected: initial,
            updated: expected_saved,
        })
    );

    // Earlier passive open refresh finishes while Save is still in flight: MUST NOT clear `pending`.
    state.apply_client_prefs_event(ClientPrefsEvent::Reloaded {
        result: Ok(initial),
        overwrite_draft: false,
    });
    assert!(
        state.client_prefs.pending,
        "passive open refresh must not unlock an in-flight save"
    );

    // Keystrokes remain ignored while Save is still in flight so edits cannot be lost on Saved.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('l'))),
        LoopAction::Ignore
    );
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Light);

    // Authoritative Save completion unlocks editor and commits the saved state.
    state.apply_client_prefs_event(ClientPrefsEvent::Saved(expected_saved));
    assert!(!state.client_prefs.pending);
    assert_eq!(state.client_prefs.saved, Some(expected_saved));
    assert_eq!(state.client_prefs.draft, expected_saved);
}

#[test]
fn tui_reload_key_keeps_conflict_flag_when_reload_fails_and_labels_header_reloading() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let competing = ClientPreferences {
        motion: MotionStyle::Off,
        ..initial
    };
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    state.open_client_preferences();
    let _ = state.take_client_prefs_command();
    state.handle_key(key(KeyCode::Char('l')));
    state.apply_client_prefs_event(ClientPrefsEvent::SaveConflict {
        message: String::from("Preferences changed in another client"),
        latest: Ok(competing),
    });
    assert!(state.client_prefs.conflict);

    // Press `g` to reload while disk is unreadable: header shows "reloading…", conflict stays true.
    state.handle_key(key(KeyCode::Char('g')));
    assert!(state.client_prefs.pending);
    assert!(
        state.client_prefs.conflict,
        "pressing [g] must not clear conflict before reload succeeds"
    );
    let reloading_header = render_to_string(&state, 58, 20);
    assert!(
        reloading_header.contains("reloading…") && !reloading_header.contains("saving…"),
        "expected 'reloading…' header while explicit reload is pending:\n{reloading_header}"
    );
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Reload {
            overwrite_draft: true
        })
    );

    // Reload fails on unreadable file: conflict must remain intact.
    state.apply_client_prefs_event(ClientPrefsEvent::Reloaded {
        result: Err(String::from("syntax error")),
        overwrite_draft: true,
    });
    assert!(!state.client_prefs.pending);
    assert!(state.client_prefs.conflict);
    assert!(state.client_prefs.load_error.is_some());

    // File recovers to the competing baseline: conflict warning banner is preserved intact.
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(competing)));
    assert!(state.client_prefs.load_error.is_none());
    assert!(state.client_prefs.conflict);
    let banner = state
        .client_prefs
        .banner
        .as_ref()
        .map_or("", |b| b.text.as_str());
    assert!(
        banner.contains("Conflict:") && banner.contains("[Enter] save over latest"),
        "expected conflict warning intact after failed [g] reload + recovery, got {banner:?}"
    );
}

#[test]
fn tui_passive_refresh_during_pending_save_retained_for_escape_cancel_and_header_says_saving() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let initial = ClientPreferences::default();
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(initial), false);

    state.handle_key(key(KeyCode::Char('a')));
    assert_eq!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Reload {
            overwrite_draft: false
        })
    );

    // Quick edit + Enter queues Save and paints "saving…" in the header.
    state.handle_key(key(KeyCode::Char('l')));
    state.handle_key(key(KeyCode::Enter));
    assert!(state.client_prefs.pending);
    let saving_header = render_to_string(&state, 58, 20);
    assert!(
        saving_header.contains("saving…") && !saving_header.contains("reloading…"),
        "expected 'saving…' header while Save is pending:\n{saving_header}"
    );
    let _ = state.take_client_prefs_command();

    // Earlier passive refresh returns newer external preferences while Save is still in flight.
    let ext = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Daylight,
        ..initial
    };
    state.apply_client_prefs_event(ClientPrefsEvent::Reloaded {
        result: Ok(ext),
        overwrite_draft: false,
    });
    assert!(
        state.client_prefs.pending,
        "passive refresh must keep Save pending"
    );
    assert_eq!(
        state.client_prefs.latest_external,
        Some(ext),
        "passive refresh during pending Save must retain latest_external"
    );

    // Save fails before reading disk (e.g. lock failure), then user presses Escape.
    state.apply_client_prefs_event(ClientPrefsEvent::SaveFailed(String::from(
        "lock path obstructed",
    )));
    assert!(!state.client_prefs.pending);
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.client_prefs.saved, Some(ext));
    assert_eq!(state.client_prefs.draft, ext);
    assert_eq!(
        state.palette,
        ThemePalette::from_kind(ThemeKind::Daylight),
        "Escape after SaveFailed must adopt passive-refresh external preferences and update palette"
    );
}

#[test]
fn tui_revert_a_b_a_during_pending_save_clears_stale_latest_external() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let baseline_a = ClientPreferences::default();
    let competing_b = ClientPreferences {
        motion: MotionStyle::Off,
        terminal_colors: TerminalColors::Daylight,
        ..baseline_a
    };
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Inherit))
        .with_client_preferences(Ok(baseline_a), false);

    state.handle_key(key(KeyCode::Char('a')));
    let _ = state.take_client_prefs_command();
    state.handle_key(key(KeyCode::Char('l')));
    state.handle_key(key(KeyCode::Enter));
    let _ = state.take_client_prefs_command();
    assert!(state.client_prefs.pending);

    // Disk advances A -> B while Save is pending, then reverts B -> A before Save fails.
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(competing_b)));
    assert_eq!(state.client_prefs.latest_external, Some(competing_b));
    assert!(state.client_prefs.pending);

    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(baseline_a)));
    assert_eq!(
        state.client_prefs.latest_external, None,
        "reverting disk back to baseline A during pending Save must clear stale latest_external"
    );
    assert!(!state.client_prefs.external_changed);
    assert!(state.client_prefs.pending);
    let header = render_to_string(&state, 58, 20);
    assert!(header.contains("saving…"), "{header}");

    // Also cover the passive Reloaded { overwrite_draft: false } path for B -> A revert.
    state.apply_client_prefs_event(ClientPrefsEvent::Reloaded {
        result: Ok(competing_b),
        overwrite_draft: false,
    });
    assert_eq!(state.client_prefs.latest_external, Some(competing_b));
    state.apply_client_prefs_event(ClientPrefsEvent::Reloaded {
        result: Ok(baseline_a),
        overwrite_draft: false,
    });
    assert_eq!(state.client_prefs.latest_external, None);
    assert!(state.client_prefs.pending);

    // Save fails and user cancels with Escape: active preferences and palette stay at A.
    state.apply_client_prefs_event(ClientPrefsEvent::SaveFailed(String::from(
        "lock path obstructed",
    )));
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.client_prefs.saved, Some(baseline_a));
    assert_eq!(state.client_prefs.draft, baseline_a);
    assert_eq!(state.palette, ThemePalette::from_kind(ThemeKind::Inherit));
}

#[cfg(unix)]
const PTY_PREFS_DRIVER: &str = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

baro_bin = sys.argv[1]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 58, 0, 0))

proc = subprocess.Popen(
    [baro_bin, "--demo"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
)
os.close(slave)

buf = bytearray()
def drain(duration):
    end = time.monotonic() + duration
    while time.monotonic() < end:
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 4096)
                if not chunk:
                    break
                buf.extend(chunk)
            except OSError:
                break

def send(data, pause=0.25):
    os.write(master, data)
    drain(pause)

deadline = time.monotonic() + 6
while b"Quit" not in buf and time.monotonic() < deadline:
    drain(0.1)

# Open Client preferences (`a`) in the 58-column split.
send(b"a", 0.35)

# Modify preferences externally via CLI while the TUI is running (no relaunch!).
subprocess.run(
    [
        baro_bin,
        "prefs",
        "set",
        "--appearance",
        "dark",
        "--motion",
        "off",
        "--terminal-colors",
        "daylight",
    ],
    check=True,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)

# Wait for live external reload to paint the new values in the running TUI.
reload_deadline = time.monotonic() + 4
while (b"Daylight" not in buf or b"Motion Off" not in buf) and time.monotonic() < reload_deadline:
    drain(0.1)

# Now edit Appearance from Dark -> System -> Light via keyboard (`l` twice) and save (`Enter`).
send(b"ll\r", 0.45)
send(b"\x1b", 0.25)
send(b"q", 0.3)

rc = proc.wait(timeout=5)
os.close(master)
sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

#[test]
fn tui_escape_during_pending_save_preserves_submitted_draft_on_conflict_and_failure() {
    use baro_core::preferences::{AppearanceChoice, ClientPreferences, MotionStyle, WindowDensity};
    use baro_tui::app::{AppState, InputMode, LoopAction};
    use baro_tui::client_prefs::{ClientPrefsCommand, ClientPrefsEvent, PrefsFlushOutcome};
    use baro_tui::theme::ThemeKind;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let initial = ClientPreferences::default();
    let mut state = AppState::new(ThemeKind::Inherit).with_client_preferences(Ok(initial), false);
    state.open_client_preferences();
    let _ = state.take_client_prefs_command();

    // Edit Appearance -> Light and submit Save (Enter), then press Esc while Save is still pending.
    let _ = state.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    assert_eq!(state.client_prefs.draft.appearance, AppearanceChoice::Light);
    let _ = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save { .. })
    ));
    assert!(state.client_prefs.has_pending_save());
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Normal);

    // SaveConflict arrives after Esc: must restore the submitted Light edit while adopting
    // latest independent GUI density and keeping unresolved conflict outcome for quit flush.
    let external = ClientPreferences {
        motion: MotionStyle::Off,
        window_density: WindowDensity::Compact,
        ..initial
    };
    state.apply_client_prefs_event(ClientPrefsEvent::SaveConflict {
        message: String::from("changed in another client"),
        latest: Ok(external),
    });
    assert!(state.client_prefs.conflict);
    assert_eq!(
        state.client_prefs.draft.appearance,
        AppearanceChoice::Light,
        "Esc during pending save must not destroy submitted draft when SaveConflict arrives"
    );
    assert_eq!(
        state.client_prefs.draft.window_density,
        WindowDensity::Compact,
        "independent GUI density from latest disk must still be adopted"
    );
    assert!(matches!(
        state.client_prefs.unresolved_save_outcome(),
        Some(PrefsFlushOutcome::Conflict(_))
    ));

    // Reopen, retry Save over latest (Enter), press Esc while pending, then deliver SaveFailed:
    // submitted draft must again survive and remain flagged for quit flush.
    state.open_client_preferences();
    let _ = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save { .. })
    ));
    let _ = state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    state.apply_client_prefs_event(ClientPrefsEvent::SaveFailed(String::from("disk full")));
    assert_eq!(
        state.client_prefs.draft.appearance,
        AppearanceChoice::Light,
        "Esc during pending save must not destroy submitted draft when SaveFailed arrives"
    );
    assert!(matches!(
        state.client_prefs.unresolved_save_outcome(),
        Some(PrefsFlushOutcome::Failed(_))
    ));
}

#[test]
fn tui_escape_with_deferred_external_b_then_save_failed_raises_conflict_and_preserves_draft() {
    use baro_core::preferences::{AppearanceChoice, ClientPreferences, MotionStyle, WindowDensity};
    use baro_tui::app::{AppState, InputMode, LoopAction};
    use baro_tui::client_prefs::{ClientPrefsCommand, ClientPrefsEvent, PrefsFlushOutcome};
    use baro_tui::theme::ThemeKind;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let initial = ClientPreferences::default();
    let mut state = AppState::new(ThemeKind::Inherit).with_client_preferences(Ok(initial), false);
    state.open_client_preferences();
    let _ = state.take_client_prefs_command();

    // Baseline A -> edit Appearance = Light -> Enter (Save pending against A).
    let _ = state.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    let _ = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        state.take_client_prefs_command(),
        Some(ClientPrefsCommand::Save { expected, .. }) if expected == initial
    ));

    // Deferred external update B arrives while Save is pending, then user presses Esc
    // (promoting B to `self.saved`), and THEN SaveFailed arrives.
    let external_b = ClientPreferences {
        motion: MotionStyle::Off,
        window_density: WindowDensity::Compact,
        ..initial
    };
    state.apply_client_prefs_event(ClientPrefsEvent::ExternalUpdated(Ok(external_b)));
    assert_eq!(state.client_prefs.latest_external, Some(external_b));
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.client_prefs.saved, Some(external_b));

    state.apply_client_prefs_event(ClientPrefsEvent::SaveFailed(String::from("disk full")));
    assert!(
        state.client_prefs.conflict,
        "SaveFailed after Esc promoted external B must surface conflict instead of plain retry"
    );
    assert_eq!(state.client_prefs.saved, Some(external_b));
    assert_eq!(
        state.client_prefs.draft.appearance,
        AppearanceChoice::Light,
        "submitted draft must be preserved after SaveFailed"
    );
    assert_eq!(
        state.client_prefs.draft.window_density,
        WindowDensity::Compact,
        "independent GUI density from B must be preserved"
    );
    let banner_msg = state
        .client_prefs
        .banner
        .as_ref()
        .map_or("", |b| b.text.as_str());
    assert!(
        banner_msg.contains("Conflict") && banner_msg.contains("[g] reload"),
        "expected conflict confirmation banner, got: {banner_msg}"
    );
    assert!(matches!(
        state.client_prefs.unresolved_save_outcome(),
        Some(PrefsFlushOutcome::Failed(_))
    ));

    // Reopening Settings keeps conflict active (does not silently clear or overwrite B).
    state.open_client_preferences();
    assert!(state.client_prefs.conflict);
    assert!(state.take_client_prefs_command().is_none());
}

#[cfg(unix)]
#[test]
// REASON(2026-12-25): Drives the real `baro` TUI and CLI binaries inside an isolated 58-column PTY to verify live cross-client visibility without relaunching.
#[expect(clippy::disallowed_types)]
fn pty_58_column_tui_live_reloads_cli_edits_and_persists_keyboard_edits()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("pty-live")?;
    // Seed GUI window_density = compact so we also verify TUI saves keep it independent.
    let seeded = sb.ok_json(&["prefs", "set", "--density", "compact", "--json"], &[])?;
    assert_eq!(
        json_str(&seeded, "/preferences/window_density"),
        Some("compact")
    );

    let out = Command::new("python3")
        .arg("-c")
        .arg(PTY_PREFS_DRIVER)
        .arg(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_CONFIG_HOME", sb.root.join("config"))
        .env("XDG_RUNTIME_DIR", &sb.root)
        .env("BARO_HOSTS_PATH", sb.root.join("hosts.json"))
        .env("BARO_LENSES_PATH", sb.root.join("lenses.json"))
        .env_remove("BARO_PREFS_PATH")
        .env_remove("BARO_GUI_PREFS_PATH")
        .env("TERM", "xterm-256color")
        .output()?;

    assert!(
        out.status.success(),
        "58-col PTY failed ({:?}): {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let screen = String::from_utf8_lossy(&out.stdout);
    assert!(
        screen.contains("Client preferences"),
        "missing Client preferences header in 58-col PTY output"
    );
    assert!(
        screen.contains("Daylight") && screen.contains("Motion Off"),
        "running TUI did not live-reload CLI preference edits without relaunching"
    );
    assert!(
        screen.contains("GUI density: Compact"),
        "missing independent GUI density readout in 58-col PTY output"
    );

    // Verify CLI immediately observes the keyboard edit saved by the 58-column TUI,
    // with GUI window_density still preserved as compact.
    let after = sb.ok_json(&["prefs", "show", "--json"], &[])?;
    assert_eq!(json_str(&after, "/preferences/appearance"), Some("light"));
    assert_eq!(json_str(&after, "/preferences/motion"), Some("off"));
    assert_eq!(
        json_str(&after, "/preferences/terminal_colors"),
        Some("daylight")
    );
    assert_eq!(
        json_str(&after, "/preferences/window_density"),
        Some("compact")
    );
    Ok(())
}
