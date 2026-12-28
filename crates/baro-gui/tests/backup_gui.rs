//! Settings backup and restore dialog driven through real keys against sandboxed settings files.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use baro_core::backup::{BackupSection, ConflictPolicy};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::profiles::Profile;
use baro_core::sim::SimCollector;
use baro_core::types::{HostId, Lens};
use baro_gui::backup_modal::{BackupControl, BackupMode, BackupTone};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use barod::backup::{SettingsPaths, read_backup_file};
use barod::preferences::ClientPreferencesTarget;
use gpui::{
    AppContext as _, ClipboardItem, Entity, Modifiers, TestAppContext, VisualTestContext, px, size,
};

const SANDBOX_ENV: &str = "BARO_GUI_BACKUP_SANDBOX";

/// The window's lens, host and preferences watchers read env-only paths, so the scenario runs in
/// a child process whose environment points every settings file at an isolated temp directory.
// REASON(2026-12-28): env-only storage paths need a child test process; `set_var` is unsafe.
#[expect(clippy::disallowed_types)]
fn run_child(test: &str) {
    let dir = std::env::temp_dir().join(format!("baro-gui-backup-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(std::fs::create_dir_all(&dir).is_ok());
    let status = std::process::Command::new(std::env::current_exe().unwrap_or_default())
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(SANDBOX_ENV, &dir)
        .env("BARO_PREFS_PATH", dir.join("preferences.json"))
        .env("BARO_LENSES_PATH", dir.join("lenses.json"))
        .env("BARO_HOSTS_PATH", dir.join("hosts.json"))
        .status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "child scenario {test} failed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn status(vcx: &mut VisualTestContext, view: &Entity<BaroGuiView>) -> (BackupTone, String) {
    vcx.read_entity(view, |v, _| v.backup.status.clone())
        .unwrap_or((BackupTone::Info, String::new()))
}

fn tab_to(vcx: &mut VisualTestContext, view: &Entity<BaroGuiView>, target: BackupControl) {
    for _ in 0..32 {
        if vcx.read_entity(view, |v, _| v.backup.focused()) == target {
            return;
        }
        vcx.simulate_keystrokes("tab");
    }
    assert_eq!(vcx.read_entity(view, |v, _| v.backup.focused()), target);
}

fn seed_sandbox(dir: &Path) -> Result<SettingsPaths, Box<dyn std::error::Error>> {
    let prefs_path = dir.join("preferences.json");
    let hosts_path = dir.join("hosts.json");
    let lenses_path = dir.join("lenses.json");
    std::fs::write(
        &prefs_path,
        "{\n  \"motion\": \"natural\",\n  \"window_density\": \"compact\"\n}\n",
    )?;
    barod::client::save_host_registry(
        &hosts_path,
        &HostRegistry {
            hosts: vec![HostEntry {
                label: HostId::new("lab")?,
                endpoints: vec![Endpoint::parse("tcp://127.0.0.1:9")?],
                icon: None,
            }],
            ..HostRegistry::default()
        },
    )?;
    barod::client::edit_lenses(|config| {
        let mut render = Profile::preset(Lens::General);
        render.name = String::from("Render");
        config.profiles.push(render);
        Ok(())
    })?;
    Ok(SettingsPaths {
        preferences: ClientPreferencesTarget::canonical(prefs_path, None),
        lenses: lenses_path,
        hosts: hosts_path,
    })
}

#[test]
fn export_then_restore_round_trip_through_the_dialog() {
    run_child("export_restore_child");
}

#[test]
#[ignore = "run by export_then_restore_round_trip_through_the_dialog with sandboxed storage"]
fn export_restore_child() -> Result<(), Box<dyn std::error::Error>> {
    let dir = PathBuf::from(std::env::var_os(SANDBOX_ENV).ok_or("sandbox env missing")?);
    let sandbox_paths = seed_sandbox(&dir)?;
    let file = dir.join("exports").join("settings.json");
    std::fs::create_dir_all(dir.join("exports"))?;

    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 30);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 60_000,
        last_tick: std::time::Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1180.0), px(820.0)), |window, cx| {
        let mut gui = BaroGuiView::new(state, source, window, cx);
        gui.set_preferences_path(Some(dir.join("preferences.json")), false);
        gui.backup.paths = sandbox_paths;
        gui
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();

    verify_export_step(&mut vcx, &view, &file)?;
    verify_restore_and_manage(&mut vcx, &view, &dir)?;

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}

fn verify_export_step(
    vcx: &mut VisualTestContext,
    view: &Entity<BaroGuiView>,
    file: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // Command Palette opens the dialog in export mode with saved hosts listed.
    vcx.simulate_keystrokes("ctrl-k b a c k space u p space o r enter");
    let (open, mode, hosts, focused) = vcx.read_entity(view, |v, _| {
        (
            v.backup.open,
            v.backup.mode,
            v.backup.hosts.clone(),
            v.backup.focused(),
        )
    });
    assert!(open, "palette entry opens the backup dialog");
    assert_eq!(mode, BackupMode::Export);
    assert_eq!(hosts, vec![(String::from("lab"), true)]);
    assert_eq!(focused, BackupControl::Mode);
    for selector in [
        "baro-backup-dialog",
        "baro-backup-status",
        "baro-backup-path",
        "backup-section-hosts",
        "backup-host-0",
        "backup-primary-btn",
        "backup-cancel-btn",
    ] {
        assert!(vcx.debug_bounds(selector).is_some(), "{selector} renders");
    }

    // Tab / Shift-Tab navigation, path editing, and Space checkbox toggle work.
    vcx.simulate_keystrokes("tab shift-tab tab");
    assert_eq!(
        vcx.read_entity(view, |v, _| v.backup.focused()),
        BackupControl::Path
    );
    vcx.simulate_keystrokes("ctrl-u");
    vcx.write_to_clipboard(ClipboardItem::new_string(file.display().to_string()));
    vcx.simulate_keystrokes("ctrl-v x backspace");
    assert_eq!(
        vcx.read_entity(view, |v, _| v.backup.path.clone()),
        file.display().to_string()
    );

    // Clicking a section checkbox toggles it off and back on.
    let hosts_box = vcx
        .debug_bounds("backup-section-hosts")
        .ok_or("hosts checkbox bounds")?;
    vcx.simulate_click(hosts_box.center(), Modifiers::none());
    assert!(!vcx.read_entity(view, |v, _| {
        v.backup.sections.contains(BackupSection::Hosts)
    }));
    vcx.simulate_keystrokes("space");
    assert!(vcx.read_entity(view, |v, _| {
        v.backup.sections.contains(BackupSection::Hosts)
    }));

    // Enter exports; a second export asks before replacing, a third Enter replaces.
    vcx.simulate_keystrokes("enter");
    let (tone, text) = status(vcx, view);
    assert_eq!(tone, BackupTone::Success, "{text}");
    let exported = read_backup_file(file)?;
    assert_eq!(exported.hosts().len(), 1);
    vcx.simulate_keystrokes("enter");
    assert_eq!(status(vcx, view).0, BackupTone::Info);
    assert_eq!(
        vcx.read_entity(view, |v, _| v.backup.primary_label()),
        "Replace file"
    );
    vcx.simulate_keystrokes("enter");
    assert_eq!(status(vcx, view).0, BackupTone::Success);
    Ok(())
}

fn verify_restore_and_manage(
    vcx: &mut VisualTestContext,
    view: &Entity<BaroGuiView>,
    dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // Local settings drift: host and custom lens removed; preferences changed to Comfortable/off.
    std::fs::write(
        dir.join("preferences.json"),
        "{\n  \"motion\": \"off\",\n  \"window_density\": \"comfortable\"\n}\n",
    )?;
    std::fs::write(dir.join("hosts.json"), "{\"hosts\":[]}\n")?;
    std::fs::remove_file(dir.join("lenses.json"))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.reload_external_preferences_now(cx);
            gui.poll_external_client_preferences(cx);
        });
    });
    assert_eq!(
        vcx.read_entity(view, |v, _| v.state.density),
        Density::Comfortable
    );
    assert!(!vcx.read_entity(view, |v, _| {
        v.state.lenses.visible().any(|name| name == "Render")
    }));

    // Switch to restore with Space on Mode, then load and preview.
    tab_to(vcx, view, BackupControl::Mode);
    vcx.simulate_keystrokes("space");
    assert_eq!(
        vcx.read_entity(view, |v, _| v.backup.mode),
        BackupMode::Restore
    );
    vcx.simulate_keystrokes("enter");
    assert!(
        vcx.read_entity(view, |v, _| v.backup.is_loaded()
            && v.backup.sections.contains(BackupSection::Hosts)),
        "{:?}",
        status(vcx, view)
    );
    vcx.simulate_keystrokes("enter");
    let (blocked, included_hosts, conflicts) = vcx
        .read_entity(view, |v, _| {
            v.backup
                .preview_diff()
                .map(|d| (d.is_blocked(), d.included_hosts.len(), d.counts.conflicts))
        })
        .ok_or("preview shown")?;
    assert!(blocked && conflicts > 0 && included_hosts == 1);
    assert!(vcx.debug_bounds("baro-backup-preview").is_some());

    // Stop-on-conflict blocks restore and leaves files untouched; Esc cancels the preview only.
    let before = std::fs::read(dir.join("preferences.json"))?;
    vcx.simulate_keystrokes("enter");
    assert_eq!(status(vcx, view).0, BackupTone::Error);
    assert_eq!(std::fs::read(dir.join("preferences.json"))?, before);
    vcx.simulate_keystrokes("escape");
    assert!(vcx.read_entity(view, |v, _| v.backup.open
        && v.backup.preview_diff().is_none()));

    // Switch conflict policy to Overwrite, preview, and restore.
    tab_to(vcx, view, BackupControl::Policy);
    vcx.simulate_keystrokes("left");
    assert_eq!(
        vcx.read_entity(view, |v, _| v.backup.policy),
        ConflictPolicy::Overwrite
    );
    vcx.simulate_keystrokes("enter");
    assert!(vcx.read_entity(view, |v, _| {
        v.backup.preview_diff().is_some_and(|d| !d.is_blocked())
    }));
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    let (tone, text) = status(vcx, view);
    assert_eq!(tone, BackupTone::Success, "{text}");
    assert!(std::fs::read_to_string(dir.join("hosts.json"))?.contains("lab"));
    assert!(std::fs::read_to_string(dir.join("preferences.json"))?.contains("natural"));
    // Both restored lenses and restored client preferences reload into the live window.
    assert!(vcx.read_entity(view, |v, _| {
        v.state.lenses.visible().any(|name| name == "Render") && v.state.density == Density::Compact
    }));

    // Esc closes the dialog; Manage sheet offers the same dialog via B or header button.
    vcx.simulate_keystrokes("escape");
    assert!(!vcx.read_entity(view, |v, _| v.backup.open));
    assert!(vcx.debug_bounds("baro-backup-dialog").is_none());
    // Restored host is marked inactive until explicitly activated in Manage hosts.
    let restored_hosts = barod::client::load_host_registry(&dir.join("hosts.json"))?;
    assert!(restored_hosts.is_inactive("lab"));
    vcx.simulate_keystrokes("ctrl-shift-m");
    assert!(vcx.debug_bounds("management-Backup").is_some());
    vcx.simulate_keystrokes("b");
    assert!(vcx.read_entity(view, |v, _| v.backup.open));
    assert!(vcx.debug_bounds("baro-management").is_none());
    vcx.simulate_keystrokes("escape");
    Ok(())
}

#[test]
fn gui_live_reload_keeps_restored_host_offline_until_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::time::Duration;

    use barod::client::{LiveSessionConfig, MultiHostManager};

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();

    let dir = std::env::temp_dir().join(format!("baro-gui-inactive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let paths = SettingsPaths {
        preferences: ClientPreferencesTarget::canonical(dir.join("preferences.json"), None),
        lenses: dir.join("lenses.json"),
        hosts: dir.join("hosts.json"),
    };
    let backup_file = dir.join("hosts-backup.json");
    std::fs::write(
        &backup_file,
        format!(
            r#"{{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"0.1.0","source_os":"linux","hosts":[{{"label":"gui-peer","endpoints":["tcp://127.0.0.1:{port}"]}}]}}"#
        ),
    )?;

    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let empty_reg = HostRegistry::default();
    let plan = session.build_initial_plan(&empty_reg)?;
    let manager = MultiHostManager::start_plan(&plan);
    let state = GuiState::with_peers(
        plan.initial_slots.clone(),
        plan.active_idx,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan);

    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1120.0), px(700.0)), |window, cx| {
        let mut view = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
        view.set_live_session(session.clone(), empty_reg.clone());
        view.backup.paths = paths.clone();
        view
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();

    vcx.update(|_, cx| view.update(cx, BaroGuiView::open_settings_backup));
    vcx.simulate_keystrokes("space");
    vcx.update(|_, cx| {
        view.update(cx, |v, _| v.backup.path = backup_file.display().to_string());
    });
    vcx.simulate_keystrokes("enter");
    vcx.simulate_keystrokes("enter");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();

    let restored_reg = barod::client::load_host_registry(&paths.hosts)?;
    assert!(restored_reg.is_inactive("gui-peer"));
    vcx.update(|_, cx| {
        view.update(cx, |v, _| {
            v.apply_external_preferences(Ok(v.state.lenses.clone()), Ok(restored_reg.clone()));
        });
    });
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        matches!(listener.accept(), Err(ref err) if err.kind() == ErrorKind::WouldBlock),
        "GUI live reload must never auto-connect an imported-inactive host"
    );

    let mut active_reg = restored_reg;
    active_reg.activate("gui-peer");
    assert!(!active_reg.is_inactive("gui-peer"));
    vcx.update(|_, cx| {
        view.update(cx, |v, _| {
            v.apply_external_preferences(Ok(v.state.lenses.clone()), Ok(active_reg.clone()));
        });
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut connected = false;
    while std::time::Instant::now() < deadline {
        if listener.accept().is_ok() {
            connected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        connected,
        "explicitly activating an imported host should connect it on live reload"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn refreshing_the_preview_keeps_the_focused_checkbox_in_view()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("baro-gui-preview-focus-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let hosts: Vec<String> = (0..24)
        .map(|n| format!(r#"{{"label":"peer-{n}","endpoints":["tcp://127.0.0.1:9"]}}"#))
        .collect();
    let backup_file = dir.join("hosts-backup.json");
    std::fs::write(
        &backup_file,
        format!(
            r#"{{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"0.1.0","source_os":"linux","hosts":[{}]}}"#,
            hosts.join(",")
        ),
    )?;

    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(900.0), px(480.0)), |window, cx| {
        let mut view = BaroGuiView::new(
            GuiState::new(GuiThemeMode::Dark, Density::Comfortable),
            TelemetrySource::DemoSingle {
                sim: SimCollector::new(7),
                tick_ms: 60_000,
                last_tick: std::time::Instant::now(),
            },
            window,
            cx,
        );
        view.backup.paths = SettingsPaths {
            preferences: ClientPreferencesTarget::canonical(dir.join("preferences.json"), None),
            lenses: dir.join("lenses.json"),
            hosts: dir.join("hosts.json"),
        };
        view
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();
    vcx.update(|_, cx| view.update(cx, BaroGuiView::open_settings_backup));
    vcx.simulate_keystrokes("space");
    vcx.update(|_, cx| {
        view.update(cx, |v, _| v.backup.path = backup_file.display().to_string());
    });
    vcx.simulate_keystrokes("enter enter");
    let in_view = |vcx: &mut VisualTestContext, selector: &'static str| {
        vcx.refresh().ok()?;
        vcx.run_until_parked();
        let form = vcx.debug_bounds("baro-backup-form")?;
        let item = vcx.debug_bounds(selector)?;
        Some(item.top() >= form.top() && item.bottom() <= form.bottom())
    };
    assert_eq!(
        in_view(&mut vcx, "backup-host-0"),
        Some(false),
        "entering the preview scrolls down to it"
    );

    tab_to(&mut vcx, &view, BackupControl::Host(0));
    assert_eq!(in_view(&mut vcx, "backup-host-0"), Some(true));
    vcx.simulate_keystrokes("space");
    let (selected, previewed) = vcx.read_entity(&view, |v, _| {
        (
            v.backup.hosts.first().map(|(_, on)| *on),
            v.backup.preview_diff().map(|d| d.included_hosts.len()),
        )
    });
    assert_eq!((selected, previewed), (Some(false), Some(23)));
    assert_eq!(
        in_view(&mut vcx, "backup-host-0"),
        Some(true),
        "toggling must not jump away from the focused checkbox"
    );

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn offline_report_viewer_never_opens_backup() -> gpui::Result<()> {
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1120.0), px(700.0)), |window, cx| {
        BaroGuiView::new(
            GuiState::new(GuiThemeMode::Dark, Density::Comfortable),
            TelemetrySource::OfflineReport,
            window,
            cx,
        )
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();

    assert!(vcx.read_entity(&view, |v, _| v.is_offline_report_mode()));
    vcx.update(|_, cx| view.update(cx, BaroGuiView::open_settings_backup));
    vcx.simulate_keystrokes("ctrl-k b a c k enter ctrl-shift-m b");
    assert!(!vcx.read_entity(&view, |v, _| v.backup.open));
    assert!(vcx.debug_bounds("baro-backup-dialog").is_none());

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}
