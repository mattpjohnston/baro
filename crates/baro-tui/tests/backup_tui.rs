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
