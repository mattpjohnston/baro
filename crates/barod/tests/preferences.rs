use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use baro_core::profiles::Trigger;
use barod::client::{default_hosts_registry_path, load_host_registry, load_lenses};
use barod::preferences::{HostEdit, LensEdit, preview_lens, save_host, save_lens};

struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
// REASON(2026-12-19): The public save APIs use process-wide config paths. Isolate them in a child.
#[expect(clippy::disallowed_types)]
fn preference_edits_preserve_saved_data() -> io::Result<()> {
    if let Some(root) = std::env::var_os("BARO_PREFERENCES_TEST_ROOT") {
        let root = PathBuf::from(root);
        assert_eq!(default_hosts_registry_path(), root.join("hosts.json"));
        assert_eq!(
            std::env::var_os("BARO_LENSES_PATH"),
            Some(root.join("lenses.json").into())
        );
        check_lenses(&root.join("lenses.json"))?;
        return check_hosts(&root.join("hosts.json"));
    }

    let dir = std::env::temp_dir().join(format!("baro-preferences-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let root = Sandbox(dir);
    let result = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "preference_edits_preserve_saved_data"])
        .env("BARO_PREFERENCES_TEST_ROOT", &root.0)
        .env("BARO_HOSTS_PATH", root.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", root.0.join("lenses.json"))
        .output()?;
    assert!(result.status.success(), "{result:?}");
    assert!(root.0.join("hosts.json").is_file());
    assert!(root.0.join("lenses.json").is_file());
    Ok(())
}

fn check_lenses(path: &Path) -> io::Result<()> {
    let initial = load_lenses()?;
    let create = LensEdit::Create {
        from: "Gaming".into(),
        name: "Play".into(),
    };
    let preview = preview_lens(&initial, &create).map_err(io::Error::other)?;
    assert!(!path.exists());
    let mut profile = preview
        .config()
        .profiles
        .last()
        .ok_or_else(|| io::Error::other("missing new profile"))?
        .clone();
    assert_eq!(profile.name, "Play");
    assert_eq!(profile.when, Trigger::Never);
    assert_eq!(save_lens(&initial, create)?, preview);
    let preferred = save_lens(
        &preview,
        LensEdit::Prefer {
            host: "lab".into(),
            name: "Play".into(),
        },
    )?;
    profile.name = "Arcade".into();
    profile.filter = "game".into();
    let rename = LensEdit::Replace {
        original: "play".into(),
        profile: profile.clone(),
    };
    let bytes = fs::read(path)?;
    assert_eq!(
        save_lens(&preview, rename.clone()).err().map(|e| e.kind()),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(path)?, bytes);
    let renamed = save_lens(&preferred, rename)?;
    assert_eq!(renamed.label(renamed.preferred("lab")), "Arcade");
    assert_eq!(renamed.config().profiles.last(), Some(&profile));
    assert_eq!(load_lenses()?, renamed);

    let bytes = fs::read(path)?;
    profile.memory_warning = 82;
    for invalid in [
        LensEdit::Replace {
            original: "Arcade".into(),
            profile,
        },
        LensEdit::Move {
            name: "Gaming".into(),
            position: 0,
        },
        LensEdit::Delete("Default".into()),
        LensEdit::Restore("Gaming".into()),
        LensEdit::Prefer {
            host: " ".into(),
            name: "Default".into(),
        },
    ] {
        assert!(preview_lens(&renamed, &invalid).is_err());
        assert!(save_lens(&renamed, invalid).is_err());
        assert_eq!(fs::read(path)?, bytes);
    }
    fs::write(path, "{broken")?;
    assert_eq!(
        save_lens(&renamed, LensEdit::Delete("Arcade".into()))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(path)?, b"{broken");
    Ok(())
}

fn check_hosts(path: &Path) -> io::Result<()> {
    let initial = load_host_registry(path)?;
    let host = |original: Option<&str>, label: &str, endpoints: &[&str]| HostEdit::Save {
        original: original.map(str::to_owned),
        label: label.into(),
        endpoints: endpoints.iter().map(|s| (*s).to_owned()).collect(),
        icon: Some("server".into()),
    };
    let tcp = "tcp://127.0.0.1:1234";
    let ssh = "ssh://lab";
    let first = save_host(&initial, host(None, "lab", &[tcp, ssh]))?;
    let both = save_host(&first, host(None, "other", &[tcp]))?;
    let bytes = fs::read(path)?;
    assert_eq!(
        save_host(&first, HostEdit::Remove("lab".into()))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(path)?, bytes);
    for invalid in [
        host(None, "lab", &[tcp]),
        host(Some("lab"), "other", &[ssh]),
        host(Some("missing"), "new", &[tcp]),
        host(Some("lab"), "lab", &[]),
        host(Some("lab"), "lab", &[tcp, "tcp://bad:0"]),
        host(None, " ", &[tcp]),
        HostEdit::Remove("missing".into()),
    ] {
        assert!(save_host(&both, invalid).is_err());
        assert_eq!(fs::read(path)?, bytes);
    }
    let updated = save_host(&both, host(Some("lab"), "studio", &[ssh, tcp]))?;
    assert_eq!(load_host_registry(path)?, updated);
    assert_eq!(updated.get("other"), both.get("other"));
    assert!(updated.get("lab").is_none());
    let studio = updated
        .list()
        .first()
        .ok_or_else(|| io::Error::other("missing first host"))?;
    assert_eq!(studio.label.as_str(), "studio");
    assert_eq!(studio.icon.as_deref(), Some("server"));
    assert_eq!(
        studio
            .endpoints
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [ssh, tcp]
    );
    let remaining = save_host(&updated, HostEdit::Remove("studio".into()))?;
    assert_eq!(remaining.list().len(), 1);
    assert_eq!(remaining.get("other"), both.get("other"));
    assert_eq!(load_host_registry(path)?, remaining);

    fs::write(path, "{broken")?;
    assert_eq!(
        save_host(&remaining, HostEdit::Remove("other".into()))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(path)?, b"{broken");
    Ok(())
}

#[test]
fn client_preferences_atomic_save_conflicts_and_legacy_fallback() -> io::Result<()> {
    use baro_core::preferences::{
        AppearanceChoice, ClientPreferences, CursorEffect, DarkTheme, LightTheme, MotionStyle,
        TerminalColors, WindowDensity,
    };
    use barod::preferences::{
        PreferencesSource, load_client_preferences_with_source_at, save_client_preferences_at,
    };

    let dir = std::env::temp_dir().join(format!("baro-client-prefs-1-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    let prefs_path = dir.join("preferences.json");
    let legacy_path = dir.join("gui-preferences");

    let initial = load_client_preferences_with_source_at(&prefs_path, Some(&legacy_path))?;
    assert_eq!(initial.preferences, ClientPreferences::default());
    assert_eq!(initial.source, PreferencesSource::Defaults);
    assert!(!prefs_path.exists());
    assert!(!legacy_path.exists());

    let legacy_content = "motion=Natural\ncursor_trail=false\ncursor_effect=Ripple\nappearance=Light\nlight_theme=Daylight\ndark_theme=Instrument\ndensity=Compact\nglass=false\n";
    fs::write(&legacy_path, legacy_content)?;
    let migrated = load_client_preferences_with_source_at(&prefs_path, Some(&legacy_path))?;
    assert_eq!(
        migrated.source,
        PreferencesSource::LegacyFallback(legacy_path.clone())
    );
    assert_eq!(migrated.preferences.motion, MotionStyle::Natural);
    assert!(!migrated.preferences.cursor_trail);
    assert_eq!(migrated.preferences.cursor_effect, CursorEffect::Ripple);
    assert_eq!(migrated.preferences.appearance, AppearanceChoice::Light);
    assert_eq!(migrated.preferences.light_theme, LightTheme::Daylight);
    assert_eq!(migrated.preferences.dark_theme, DarkTheme::Instrument);
    assert_eq!(migrated.preferences.window_density, WindowDensity::Compact);
    assert!(!migrated.preferences.glass);
    assert_eq!(
        migrated.preferences.terminal_colors,
        TerminalColors::Inherit
    );
    assert!(
        !prefs_path.exists(),
        "read-only fallback must not materialize preferences.json"
    );

    let mut updated = migrated.preferences;
    updated.terminal_colors = TerminalColors::Daylight;
    let saved = save_client_preferences_at(
        &prefs_path,
        Some(&legacy_path),
        &migrated.preferences,
        &updated,
    )?;
    assert_eq!(saved, updated);
    assert!(prefs_path.is_file());
    assert_eq!(fs::read_to_string(&legacy_path)?, legacy_content);
    let reloaded = load_client_preferences_with_source_at(&prefs_path, Some(&legacy_path))?;
    assert_eq!(reloaded.source, PreferencesSource::File(prefs_path.clone()));
    assert_eq!(reloaded.preferences, updated);

    let valid_bytes = fs::read(&prefs_path)?;
    let mut competing = updated;
    competing.motion = MotionStyle::Off;
    let conflict = save_client_preferences_at(
        &prefs_path,
        Some(&legacy_path),
        &migrated.preferences,
        &competing,
    );
    assert_eq!(
        conflict.err().map(|e| e.kind()),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(&prefs_path)?, valid_bytes);
    Ok(())
}

#[test]
fn client_preferences_preserves_malformed_files_and_supports_legacy_custom_path() -> io::Result<()>
{
    use baro_core::preferences::{AppearanceChoice, ClientPreferences, CursorEffect, MotionStyle};
    use barod::preferences::{
        edit_client_preferences_at, load_client_preferences_at, save_client_preferences_at,
    };

    let dir = std::env::temp_dir().join(format!("baro-client-prefs-2-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    let prefs_path = dir.join("preferences.json");
    let legacy_path = dir.join("gui-preferences");
    fs::write(&legacy_path, "motion=Natural\n")?;

    let updated = ClientPreferences::default();
    let competing = ClientPreferences {
        motion: MotionStyle::Off,
        ..updated
    };

    for broken in [
        "{broken",
        r#"{"appearance":"neon"}"#,
        r#"{"unknown":true}"#,
        r#"{"version":9}"#,
        "motion=Off\n",
        "",
    ] {
        fs::write(&prefs_path, broken)?;
        assert_eq!(
            load_client_preferences_at(&prefs_path, Some(&legacy_path))
                .err()
                .map(|e| e.kind()),
            Some(ErrorKind::InvalidData),
            "expected InvalidData for {broken:?}"
        );
        assert_eq!(
            save_client_preferences_at(&prefs_path, Some(&legacy_path), &updated, &competing)
                .err()
                .map(|e| e.kind()),
            Some(ErrorKind::InvalidData)
        );
        assert_eq!(
            edit_client_preferences_at(&prefs_path, Some(&legacy_path), None, |p| {
                p.motion = MotionStyle::Off;
                Ok(())
            })
            .err()
            .map(|e| e.kind()),
            Some(ErrorKind::InvalidData)
        );
        assert_eq!(fs::read_to_string(&prefs_path)?, broken);
    }

    let custom_path = dir.join("custom-gui-prefs");
    fs::write(
        &custom_path,
        "motion=Off\ncursor_trail=true\ncursor_effect=Ripple\n",
    )?;
    let loaded_custom = load_client_preferences_at(&custom_path, None)?;
    assert_eq!(loaded_custom.motion, MotionStyle::Off);
    assert_eq!(loaded_custom.cursor_effect, CursorEffect::Ripple);
    let saved_custom = save_client_preferences_at(
        &custom_path,
        None,
        &loaded_custom,
        &ClientPreferences {
            appearance: AppearanceChoice::Dark,
            ..loaded_custom
        },
    )?;
    assert_eq!(saved_custom.appearance, AppearanceChoice::Dark);
    assert_eq!(
        load_client_preferences_at(&custom_path, None)?,
        saved_custom
    );

    let dir_target = dir.join("dir-target");
    fs::create_dir(&dir_target)?;
    assert!(save_client_preferences_at(&dir_target, None, &updated, &competing).is_err());
    Ok(())
}

#[test]
// REASON(2026-12-25): Default preference path env overrides (`XDG_CONFIG_HOME` / `BARO_GUI_PREFS_PATH`) are process-wide.
#[expect(clippy::disallowed_types)]
fn client_preferences_env_path_resolution_honors_baro_gui_prefs_path() -> io::Result<()> {
    use barod::preferences::{default_client_preferences_path, legacy_gui_preferences_path};

    if let Some(mode) = std::env::var_os("BARO_CLIENT_PREFS_ENV_TEST") {
        let mode = mode.to_string_lossy();
        let expected_root = PathBuf::from(
            std::env::var_os("BARO_CLIENT_PREFS_TEST_ROOT")
                .ok_or_else(|| io::Error::other("missing test root"))?,
        );
        if mode == "default" {
            assert_eq!(
                default_client_preferences_path(),
                expected_root.join("baro/preferences.json")
            );
            assert_eq!(
                legacy_gui_preferences_path(),
                Some(expected_root.join("baro/gui-preferences"))
            );
        } else if mode == "gui_override" {
            assert_eq!(
                default_client_preferences_path(),
                expected_root.join("override-prefs")
            );
            assert_eq!(legacy_gui_preferences_path(), None);
        }
        return Ok(());
    }

    let dir = std::env::temp_dir().join(format!("baro-prefs-env-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    let default_out = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "client_preferences_env_path_resolution_honors_baro_gui_prefs_path",
        ])
        .env("BARO_CLIENT_PREFS_ENV_TEST", "default")
        .env("BARO_CLIENT_PREFS_TEST_ROOT", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env_remove("BARO_PREFS_PATH")
        .env_remove("BARO_GUI_PREFS_PATH")
        .output()?;
    assert!(default_out.status.success(), "{default_out:?}");

    let override_out = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "client_preferences_env_path_resolution_honors_baro_gui_prefs_path",
        ])
        .env("BARO_CLIENT_PREFS_ENV_TEST", "gui_override")
        .env("BARO_CLIENT_PREFS_TEST_ROOT", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env_remove("BARO_PREFS_PATH")
        .env("BARO_GUI_PREFS_PATH", dir.join("override-prefs"))
        .output()?;
    assert!(override_out.status.success(), "{override_out:?}");
    Ok(())
}
