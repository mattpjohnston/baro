//! Keyboard backup and restore flow in the TUI at narrow `58x24` (`#32`).

mod common;

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::backup::ExportSelection;
use baro_core::sim::{SimCollector, SimScenario};
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::backup_ui::{BackupBannerKind, BackupMode, BackupView};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::backup::{SettingsPaths, export_to_file};
use barod::preferences::ClientPreferencesTarget;
use common::{assert_no_box_corners, render_to_string};

struct ConfigDir(PathBuf);

impl ConfigDir {
    fn new(tag: &str) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "baro-backup-tui-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn paths(&self) -> SettingsPaths {
        SettingsPaths {
            preferences: ClientPreferencesTarget::canonical(self.0.join("preferences.json"), None),
            lenses: self.0.join("lenses.json"),
            hosts: self.0.join("hosts.json"),
        }
    }

    fn contents(&self) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> = fs::read_dir(&self.0)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().contains(".lock"))
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read(e.path()).unwrap_or_default(),
                )
            })
            .collect();
        out.sort();
        out
    }
}

impl Drop for ConfigDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn press(state: &mut AppState, code: KeyCode) -> LoopAction {
    state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn demo_state(dir: &ConfigDir) -> AppState {
    let mut sim = SimCollector::with_scenario(3, SimScenario::AgentsMemory);
    let mut state = AppState::with_history(
        sim.preseed_history(12),
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.backup_ui.paths = dir.paths();
    state
}

fn assert_narrow_frame(rendered: &str) {
    assert_no_box_corners(rendered);
    for line in rendered.lines() {
        assert!(
            line.chars().count() <= 58,
            "line wider than 58 columns: {line:?}"
        );
        assert!(
            !line
                .split_whitespace()
                .any(|w| w.len() > 3 && w.chars().all(|c| c.is_ascii_uppercase())),
            "ALL-CAPS label in: {line:?}"
        );
    }
    assert!(
        rendered.contains('─'),
        "hairline dividers expected:\n{rendered}"
    );
}

#[test]
fn export_writes_a_backup_and_asks_before_replacing() -> Result<(), Box<dyn std::error::Error>> {
    let source = ConfigDir::new("source")?;
    fs::write(source.0.join("preferences.json"), r#"{"motion":"natural"}"#)?;
    fs::write(
        source.0.join("hosts.json"),
        r#"{"hosts":[{"label":"lab","endpoints":[{"Tcp":{"host":"10.1.2.3","port":7878}}],"icon":null}]}"#,
    )?;
    let backup_file = source.0.join("out.json");

    let mut state = demo_state(&source);
    assert_eq!(press(&mut state, KeyCode::Char('b')), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Backup);
    let form = render_to_string(&state, 58, 24);
    assert_narrow_frame(&form);
    for needle in [
        "Back up settings",
        "Export",
        "Preferences",
        "Saved hosts",
        "lab",
        "Never included",
    ] {
        assert!(form.contains(needle), "missing {needle:?}:\n{form}");
    }

    state.backup_ui.path = backup_file.display().to_string();
    press(&mut state, KeyCode::Enter);
    assert!(backup_file.exists(), "{:?}", state.backup_ui.banner);
    assert!(matches!(
        state.backup_ui.banner,
        Some((BackupBannerKind::Success, _))
    ));
    press(&mut state, KeyCode::Enter);
    assert!(
        matches!(&state.backup_ui.banner, Some((BackupBannerKind::Info, text)) if text.contains("replace")),
        "existing files need a second Enter"
    );
    assert_eq!(press(&mut state, KeyCode::Esc), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::Normal);
    Ok(())
}

#[test]
fn restore_previews_conflicts_and_needs_confirmation() -> Result<(), Box<dyn std::error::Error>> {
    let source = ConfigDir::new("restore-src")?;
    fs::write(source.0.join("preferences.json"), r#"{"motion":"natural"}"#)?;
    fs::write(
        source.0.join("hosts.json"),
        r#"{"hosts":[{"label":"lab","endpoints":[{"Tcp":{"host":"10.1.2.3","port":7878}}],"icon":null}]}"#,
    )?;
    let backup_file = source.0.join("out.json");
    export_to_file(
        &source.paths(),
        &ExportSelection::default(),
        &backup_file,
        false,
    )?;

    // A second machine with a customized local preference.
    let target = ConfigDir::new("target")?;
    fs::write(target.0.join("preferences.json"), r#"{"motion":"off"}"#)?;
    let before = target.contents();
    let mut state = demo_state(&target);
    press(&mut state, KeyCode::Char('b'));
    press(&mut state, KeyCode::Char(' '));
    assert_eq!(state.backup_ui.mode, BackupMode::Restore);
    // Type the path by keyboard: Tab to the file row, Ctrl+U clears it.
    press(&mut state, KeyCode::Tab);
    state.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(state.backup_ui.path, "");
    for ch in backup_file.display().to_string().chars() {
        press(&mut state, KeyCode::Char(ch));
    }
    assert_eq!(state.backup_ui.path, backup_file.display().to_string());
    press(&mut state, KeyCode::Enter);
    let loaded = render_to_string(&state, 58, 24);
    assert_narrow_frame(&loaded);
    assert!(
        loaded.contains("On conflict") && loaded.contains("lab"),
        "{loaded}"
    );

    press(&mut state, KeyCode::Enter);
    assert_eq!(state.backup_ui.view, BackupView::Preview { scroll: 0 });
    let preview = render_to_string(&state, 58, 24);
    assert_narrow_frame(&preview);
    for needle in [
        "Restore preview",
        "Conflict motion",
        "Blocked",
        "[y] Restore",
    ] {
        assert!(preview.contains(needle), "missing {needle:?}:\n{preview}");
    }

    press(&mut state, KeyCode::Char('y'));
    assert!(
        matches!(&state.backup_ui.banner, Some((BackupBannerKind::Error, text)) if text.contains("Not restored"))
    );
    assert_eq!(
        target.contents(),
        before,
        "a blocked restore writes nothing"
    );

    // Cancel from the preview: nothing changes.
    press(&mut state, KeyCode::Esc);
    assert_eq!(state.backup_ui.view, BackupView::Form);
    press(&mut state, KeyCode::Esc);
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(target.contents(), before, "cancel leaves files intact");

    // Reopen (the flow remembers restore mode), preview with "keep local values", confirm.
    press(&mut state, KeyCode::Char('b'));
    assert_eq!(state.backup_ui.mode, BackupMode::Restore);
    state.backup_ui.path = backup_file.display().to_string();
    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::Enter);
    press(&mut state, KeyCode::Char('p'));
    let skip = render_to_string(&state, 58, 24);
    assert!(
        skip.contains("skip") && skip.contains("keeps local"),
        "{skip}"
    );
    press(&mut state, KeyCode::Char('y'));
    assert!(
        matches!(&state.backup_ui.banner, Some((BackupBannerKind::Success, text)) if text.contains("hosts.json")),
        "{:?}",
        state.backup_ui.banner
    );
    let prefs = fs::read_to_string(target.0.join("preferences.json"))?;
    assert!(
        prefs.contains("\"off\""),
        "skip keeps the local motion: {prefs}"
    );
    assert!(fs::read_to_string(target.0.join("hosts.json"))?.contains("10.1.2.3"));
    Ok(())
}

#[test]
fn invalid_backup_reports_error_without_leaving_the_flow() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = ConfigDir::new("invalid")?;
    let bad = dir.0.join("bad.json");
    fs::write(&bad, r#"{"schema":"baro.settings_backup.v7"}"#)?;
    let mut state = demo_state(&dir);
    press(&mut state, KeyCode::Char('b'));
    press(&mut state, KeyCode::Char(' '));
    state.backup_ui.path = bad.display().to_string();
    press(&mut state, KeyCode::Enter);
    assert!(
        matches!(&state.backup_ui.banner, Some((BackupBannerKind::Error, text)) if text.contains("unsupported backup version"))
    );
    let rendered = render_to_string(&state, 58, 24);
    assert_narrow_frame(&rendered);
    assert!(rendered.contains("unsupported backup"), "{rendered}");
    assert_eq!(state.input_mode, InputMode::Backup);
    Ok(())
}

#[test]
fn interactive_export_excludes_host_added_concurrently_after_open()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = ConfigDir::new("concurrent-host")?;
    fs::write(
        dir.0.join("hosts.json"),
        r#"{"hosts":[{"label":"reviewed","endpoints":[{"Tcp":{"host":"10.1.2.3","port":7878}}],"icon":null}]}"#,
    )?;
    let backup_file = dir.0.join("out.json");
    let mut state = demo_state(&dir);
    press(&mut state, KeyCode::Char('b'));
    // Another client adds a host while the export form is open.
    fs::write(
        dir.0.join("hosts.json"),
        r#"{"hosts":[{"label":"reviewed","endpoints":[{"Tcp":{"host":"10.1.2.3","port":7878}}],"icon":null},{"label":"unreviewed","endpoints":[{"Tcp":{"host":"10.9.9.9","port":7878}}],"icon":null}]}"#,
    )?;
    state.backup_ui.path = backup_file.display().to_string();
    press(&mut state, KeyCode::Enter);
    let exported = fs::read_to_string(&backup_file)?;
    assert!(exported.contains("reviewed"));
    assert!(
        !exported.contains("unreviewed"),
        "concurrently added host must not be exported silently: {exported}"
    );
    Ok(())
}

#[test]
fn live_reload_never_connects_to_restored_host_until_activated()
-> Result<(), Box<dyn std::error::Error>> {
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use baro_tui::host_manager::{HostCommand, HostEvent};
    use barod::client::{LiveSessionConfig, MultiHostManager, load_host_registry};
    use barod::preferences::HostEdit;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let dir = ConfigDir::new("live-inactive")?;
    let backup_file = dir.0.join("incoming.json");
    fs::write(
        &backup_file,
        format!(
            r#"{{"schema":"baro.settings_backup.v1","created_at_ms":1,"app_version":"0.1.0","source_os":"linux","hosts":[{{"label":"peer-x","endpoints":["tcp://127.0.0.1:{port}"]}}]}}"#
        ),
    )?;

    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let initial_plan = session
        .build_initial_plan(&load_host_registry(&dir.0.join("hosts.json"))?.active_registry())?;
    let mut manager = MultiHostManager::start_plan(&initial_plan);
    let mut state = AppState::with_peers(
        initial_plan.initial_slots.clone(),
        initial_plan.active_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&initial_plan);
    state.backup_ui.paths = dir.paths();

    press(&mut state, KeyCode::Char('b'));
    press(&mut state, KeyCode::Char(' '));
    state.backup_ui.path = backup_file.display().to_string();
    for code in [
        KeyCode::Enter,
        KeyCode::Enter,
        KeyCode::Char('y'),
        KeyCode::Esc,
    ] {
        press(&mut state, code);
    }

    let restored_reg = load_host_registry(&dir.0.join("hosts.json"))?;
    assert!(restored_reg.is_inactive("peer-x"));
    state.apply_external_prefs_batch(
        Some(HostEvent::ExternalUpdated(Ok(restored_reg.clone()))),
        None,
        Some((&mut manager, &session)),
    );
    thread::sleep(Duration::from_millis(250));
    assert!(matches!(listener.accept(), Err(ref err) if err.kind() == io::ErrorKind::WouldBlock));

    press(&mut state, KeyCode::Char('h'));
    press(&mut state, KeyCode::Char('m'));
    assert!(matches!(
        state.take_host_command(),
        Some(HostCommand::Reload)
    ));
    state.apply_external_prefs_batch(
        Some(HostEvent::Reloaded(Ok(restored_reg.clone()))),
        None,
        Some((&mut manager, &session)),
    );
    let rendered = render_to_string(&state, 80, 24);
    assert!(
        rendered.contains("peer-x") && rendered.contains("inactive"),
        "{rendered}"
    );
    press(&mut state, KeyCode::Char('c'));
    assert!(matches!(
        state.take_host_command(),
        Some(HostCommand::Save { edit: HostEdit::Activate(ref label), .. }) if label == "peer-x"
    ));

    let mut active_reg = restored_reg;
    active_reg.activate("peer-x");
    state.apply_external_prefs_batch(
        Some(HostEvent::Saved {
            registry: active_reg,
            focus_label: Some(String::from("peer-x")),
            summary: String::from("Enabled host 'peer-x'."),
        }),
        None,
        Some((&mut manager, &session)),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut connected = false;
    while Instant::now() < deadline {
        if listener.accept().is_ok() {
            connected = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(connected, "explicit activation must connect the host");
    Ok(())
}
