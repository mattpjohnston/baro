use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use baro_core::profiles::Trigger;
use barod::client::{
    default_hosts_registry_path, load_host_registry, load_lenses, save_host_registry,
};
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

    // Edits and renames never enable an imported host; only Activate does.
    let mut imported = updated;
    imported.mark_inactive("studio");
    save_host_registry(path, &imported)?;
    let icon_edit = HostEdit::Save {
        original: Some("studio".into()),
        label: "studio".into(),
        endpoints: vec![ssh.into(), tcp.into()],
        icon: Some("laptop".into()),
    };
    let edited = save_host(&imported, icon_edit)?;
    assert!(edited.is_inactive("studio"), "icon edit");
    let rerouted = save_host(&edited, host(Some("studio"), "studio", &[tcp]))?;
    assert!(rerouted.is_inactive("studio"), "endpoint edit");
    let renamed = save_host(&rerouted, host(Some("studio"), "den", &[tcp]))?;
    assert!(renamed.is_inactive("den"), "rename");
    assert!(!renamed.is_inactive("studio") && !renamed.is_inactive("other"));
    assert_eq!(load_host_registry(path)?, renamed);
    let updated = save_host(&renamed, HostEdit::Activate("den".into()))?;
    assert!(!updated.is_inactive("den"));

    let remaining = save_host(&updated, HostEdit::Remove("den".into()))?;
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
        ClientPreferencesTarget, edit_client_preferences_at, load_client_preferences_at,
        load_client_preferences_for, save_client_preferences_at, save_client_preferences_for,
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

    let custom_target = ClientPreferencesTarget::legacy_override(dir.join("custom-gui-prefs.json"));
    fs::write(
        &custom_target.path,
        "motion=Off\ncursor_trail=true\ncursor_effect=Ripple\n",
    )?;
    let loaded_custom = load_client_preferences_for(&custom_target)?;
    assert_eq!(loaded_custom.motion, MotionStyle::Off);
    assert_eq!(loaded_custom.cursor_effect, CursorEffect::Ripple);
    let saved_custom = save_client_preferences_for(
        &custom_target,
        &loaded_custom,
        &ClientPreferences {
            appearance: AppearanceChoice::Dark,
            ..loaded_custom
        },
    )?;
    assert_eq!(saved_custom.appearance, AppearanceChoice::Dark);
    assert_eq!(load_client_preferences_for(&custom_target)?, saved_custom);

    let dir_target = dir.join("dir-target");
    fs::create_dir(&dir_target)?;
    assert!(save_client_preferences_at(&dir_target, None, &updated, &competing).is_err());
    Ok(())
}

#[test]
fn client_preferences_handles_lock_suffix_paths_without_aliasing() -> io::Result<()> {
    use baro_core::preferences::{AppearanceChoice, ClientPreferences, MotionStyle};
    use barod::preferences::{
        edit_client_preferences_at, load_client_preferences_at, save_client_preferences_at,
    };

    let dir = std::env::temp_dir().join(format!("baro-client-prefs-lock-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    let path = dir.join("custom.lock");
    let first = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        ..ClientPreferences::default()
    };
    let saved = save_client_preferences_at(&path, None, &ClientPreferences::default(), &first)?;
    assert_eq!(saved, first);
    assert_eq!(load_client_preferences_at(&path, None)?, first);
    assert!(
        dir.join("custom.lock.lock").is_file(),
        "writer lock must append .lock instead of replacing the .lock extension"
    );

    let edited = edit_client_preferences_at(&path, None, Some(&first), |prefs| {
        prefs.motion = MotionStyle::Off;
        Ok(())
    })?;
    assert_eq!(edited.appearance, AppearanceChoice::Dark);
    assert_eq!(edited.motion, MotionStyle::Off);
    assert_eq!(load_client_preferences_at(&path, None)?, edited);
    Ok(())
}

#[cfg(unix)]
#[test]
fn client_preferences_rejects_symlinks_and_preserves_restrictive_unix_permissions() -> io::Result<()>
{
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use baro_core::preferences::{AppearanceChoice, ClientPreferences, MotionStyle};
    use barod::preferences::{
        edit_client_preferences_at, load_client_preferences_at, save_client_preferences_at,
    };

    let dir = std::env::temp_dir().join(format!("baro-client-prefs-unix-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    // Newly created preferences.json uses owner-only 0o600 permissions, and atomic replacement
    // preserves 0o600 rather than broadening to 0o644 under umask 022.
    let prefs_path = dir.join("preferences.json");
    let first = ClientPreferences {
        appearance: AppearanceChoice::Dark,
        ..ClientPreferences::default()
    };
    save_client_preferences_at(&prefs_path, None, &ClientPreferences::default(), &first)?;
    let created_mode = fs::symlink_metadata(&prefs_path)?.permissions().mode() & 0o777;
    assert_eq!(created_mode, 0o600, "new preferences.json must be 0o600");

    fs::set_permissions(&prefs_path, fs::Permissions::from_mode(0o600))?;
    let second = ClientPreferences {
        motion: MotionStyle::Off,
        ..first
    };
    save_client_preferences_at(&prefs_path, None, &first, &second)?;
    let replaced_mode = fs::symlink_metadata(&prefs_path)?.permissions().mode() & 0o777;
    assert_eq!(
        replaced_mode, 0o600,
        "atomic save must preserve 0o600 permissions on replacement"
    );

    // Live symlink: rejected on load, save, and edit without following or replacing it.
    let target_bytes = fs::read(&prefs_path)?;
    let live_link = dir.join("live-link.json");
    symlink(&prefs_path, &live_link)?;
    assert_eq!(
        load_client_preferences_at(&live_link, None)
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(
        save_client_preferences_at(&live_link, None, &second, &first)
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(
        edit_client_preferences_at(&live_link, None, None, |p| {
            p.motion = MotionStyle::Snappy;
            Ok(())
        })
        .err()
        .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert!(
        fs::symlink_metadata(&live_link)?.file_type().is_symlink(),
        "live symlink must not be replaced"
    );
    assert!(
        !dir.join("live-link.json.lock").exists(),
        "symlink rejection must happen before creating lock files"
    );
    assert_eq!(fs::read(&prefs_path)?, target_bytes);

    // Dangling symlink: rejected as InvalidData (never treated as missing/defaults or replaced).
    let legacy_path = dir.join("gui-preferences");
    fs::write(&legacy_path, "motion=Natural\n")?;
    let dangling_link = dir.join("dangling.json");
    symlink(dir.join("does-not-exist.json"), &dangling_link)?;
    assert_eq!(
        load_client_preferences_at(&dangling_link, Some(&legacy_path))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(
        save_client_preferences_at(&dangling_link, Some(&legacy_path), &first, &second)
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert!(
        fs::symlink_metadata(&dangling_link)?
            .file_type()
            .is_symlink(),
        "dangling symlink must remain intact"
    );

    // Symlink at legacy_fallback is also rejected when primary does not exist.
    let missing_primary = dir.join("missing-primary.json");
    let legacy_link = dir.join("legacy-link");
    symlink(&legacy_path, &legacy_link)?;
    assert_eq!(
        load_client_preferences_at(&missing_primary, Some(&legacy_link))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    Ok(())
}

#[test]
// REASON(2026-12-25): Default preference path env overrides (`XDG_CONFIG_HOME` / `BARO_GUI_PREFS_PATH` / `BARO_PREFS_PATH`) are process-wide.
#[expect(clippy::disallowed_types)]
fn client_preferences_env_path_resolution_honors_baro_gui_prefs_path() -> io::Result<()> {
    use baro_core::preferences::{CursorEffect, MotionStyle};
    use barod::preferences::{
        default_client_preferences_path, default_client_preferences_target,
        legacy_gui_preferences_path, load_client_preferences,
    };

    if let Some(mode) = std::env::var_os("BARO_CLIENT_PREFS_ENV_TEST") {
        let mode = mode.to_string_lossy();
        let expected_root = PathBuf::from(
            std::env::var_os("BARO_CLIENT_PREFS_TEST_ROOT")
                .ok_or_else(|| io::Error::other("missing test root"))?,
        );
        if mode == "default" {
            let target = default_client_preferences_target();
            assert_eq!(target.path, expected_root.join("baro/preferences.json"));
            assert_eq!(
                target.legacy_fallback,
                Some(expected_root.join("baro/gui-preferences"))
            );
            assert!(!target.allow_legacy_primary);
            assert_eq!(
                default_client_preferences_path(),
                expected_root.join("baro/preferences.json")
            );
            assert_eq!(
                legacy_gui_preferences_path(),
                Some(expected_root.join("baro/gui-preferences"))
            );
        } else if mode == "gui_override_json" {
            let target = default_client_preferences_target();
            assert_eq!(target.path, expected_root.join("override-legacy.json"));
            assert_eq!(target.legacy_fallback, None);
            assert!(
                target.allow_legacy_primary,
                "BARO_GUI_PREFS_PATH must allow legacy key=value text even when ending in .json"
            );
            let loaded = load_client_preferences()?;
            assert_eq!(loaded.motion, MotionStyle::Off);
            assert_eq!(loaded.cursor_effect, CursorEffect::Ripple);
        } else if mode == "prefs_override_strict" {
            let target = default_client_preferences_target();
            assert_eq!(target.path, expected_root.join("strict-prefs"));
            assert_eq!(target.legacy_fallback, None);
            assert!(!target.allow_legacy_primary);
            assert_eq!(
                load_client_preferences().err().map(|e| e.kind()),
                Some(ErrorKind::InvalidData)
            );
        }
        return Ok(());
    }

    let dir = std::env::temp_dir().join(format!("baro-prefs-env-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    let legacy_json_override = dir.join("override-legacy.json");
    fs::write(&legacy_json_override, "motion=Off\ncursor_effect=Ripple\n")?;
    let strict_override = dir.join("strict-prefs");
    fs::write(&strict_override, "motion=Off\n")?;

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

    let gui_override_out = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "client_preferences_env_path_resolution_honors_baro_gui_prefs_path",
        ])
        .env("BARO_CLIENT_PREFS_ENV_TEST", "gui_override_json")
        .env("BARO_CLIENT_PREFS_TEST_ROOT", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env_remove("BARO_PREFS_PATH")
        .env("BARO_GUI_PREFS_PATH", &legacy_json_override)
        .output()?;
    assert!(gui_override_out.status.success(), "{gui_override_out:?}");

    let strict_override_out = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "client_preferences_env_path_resolution_honors_baro_gui_prefs_path",
        ])
        .env("BARO_CLIENT_PREFS_ENV_TEST", "prefs_override_strict")
        .env("BARO_CLIENT_PREFS_TEST_ROOT", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env("BARO_PREFS_PATH", &strict_override)
        .env_remove("BARO_GUI_PREFS_PATH")
        .output()?;
    assert!(
        strict_override_out.status.success(),
        "{strict_override_out:?}"
    );
    Ok(())
}

#[test]
fn unrelated_daemon_and_hosts_configs_keep_legacy_lock_names_and_symlink_compat() -> io::Result<()>
{
    use baro_core::settings::DaemonSettings;

    let dir = std::env::temp_dir().join(format!("baro-unrelated-cfg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let _guard = Sandbox(dir.clone());

    let daemon_path = dir.join("daemon.json");
    let updated = DaemonSettings::new(500, 1_200).map_err(io::Error::other)?;
    barod::settings::save(&daemon_path, DaemonSettings::default(), updated)?;
    assert_eq!(barod::settings::load(&daemon_path)?, updated);
    assert!(
        dir.join("daemon.lock").is_file(),
        "daemon settings must keep existing daemon.lock filename for upgrade compatibility"
    );
    assert!(
        !dir.join("daemon.json.lock").exists(),
        "daemon settings must not switch to daemon.json.lock"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let real_daemon = dir.join("dotfiles-daemon.json");
        fs::write(&real_daemon, fs::read(&daemon_path)?)?;
        let symlinked_daemon = dir.join("linked-daemon.json");
        symlink(&real_daemon, &symlinked_daemon)?;
        assert_eq!(
            barod::settings::load(&symlinked_daemon)?,
            updated,
            "dotfile-managed symlinked daemon.json must continue loading cleanly"
        );

        let real_hosts = dir.join("dotfiles-hosts.json");
        fs::write(&real_hosts, "{ \"hosts\": [] }\n")?;
        let symlinked_hosts = dir.join("linked-hosts.json");
        symlink(&real_hosts, &symlinked_hosts)?;
        assert!(
            load_host_registry(&symlinked_hosts)?.list().is_empty(),
            "dotfile-managed symlinked hosts.json must continue loading cleanly"
        );
    }
    Ok(())
}
