mod common;

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::hosts::PeerStatus;
use baro_core::settings::DaemonSettings;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::HostId;
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::settings::{
    ActiveDaemonState, ConfirmDaemonAction, PendingSettingsOp, SettingsCommand, SettingsEvent,
    SettingsField,
};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::client::PeerUpdate;
use common::{assert_no_box_corners, render_to_string};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn multi_peer_state_on_remote() -> Result<AppState, Box<dyn std::error::Error>> {
    let mut local_sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut remote_sim = SimCollector::with_scenario(19, SimScenario::AgentsMemory);
    let local_frames = local_sim.preseed_history(30);
    let mut remote_frames = remote_sim.preseed_history(20);
    let remote_id = HostId::new("linux-ml")?;
    for frame in &mut remote_frames {
        frame.host.id = remote_id.clone();
    }

    let mut state = AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                remote_id,
                PeerStatus::Connected {
                    rtt_ms: Some(4),
                    transport: String::from("tcp"),
                },
            ),
        ],
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: local_frames,
        status: PeerStatus::Local,
    });
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: remote_frames,
        status: PeerStatus::Connected {
            rtt_ms: Some(4),
            transport: String::from("tcp"),
        },
    });
    Ok(state)
}

fn open_and_seed_settings(state: &mut AppState, saved: DaemonSettings, active: ActiveDaemonState) {
    state.settings.open();
    state.input_mode = InputMode::Settings;
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Refresh {
            overwrite_draft: true,
        })
    );
    state.apply_settings_event(SettingsEvent::Refreshed {
        saved: Ok(saved),
        active,
        overwrite_draft: true,
    });
}

fn replace_focused_digits(state: &mut AppState, digits: &str) {
    state.handle_key(ctrl('u'));
    for ch in digits.chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
}

#[test]
fn settings_editor_58_col_peer_help_inline_validation_and_escape_cancel()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_state_on_remote()?;

    let narrow_normal = render_to_string(&state, 58, 20);
    assert_no_box_corners(&narrow_normal);
    assert!(narrow_normal.contains("[,] Settings"), "{narrow_normal}");

    // `s` remains peak-spike navigation, not Settings.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('s'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Normal);

    // `?` opens discoverable Help, and `,` jumps directly to Settings.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('?'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::Help);
    let help_view = render_to_string(&state, 58, 20);
    assert_no_box_corners(&help_view);
    assert!(help_view.contains("Keyboard controls"), "{help_view}");
    assert!(help_view.contains("Local daemon settings"), "{help_view}");

    let defaults = DaemonSettings::default();
    open_and_seed_settings(&mut state, defaults, ActiveDaemonState::Running(defaults));

    let loaded_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&loaded_58);
    assert!(loaded_58.contains("local daemon"), "{loaded_58}");
    assert!(loaded_58.contains("viewing peer: linux-ml"), "{loaded_58}");
    assert!(loaded_58.contains("Saved:  1000 ms"), "{loaded_58}");
    assert!(loaded_58.contains("Active: 1000 ms"), "{loaded_58}");
    assert!(loaded_58.contains("15m 0s"), "{loaded_58}");
    assert!(loaded_58.contains("30 frames inspectable"), "{loaded_58}");
    assert!(loaded_58.contains("[s] Start"), "{loaded_58}");
    assert!(loaded_58.contains("[x] Stop"), "{loaded_58}");
    assert!(loaded_58.contains("[r] Restart"), "{loaded_58}");
    assert!(loaded_58.contains("[g] Reload"), "{loaded_58}");

    // Invalid drafts remain visible inline and refuse to save.
    replace_focused_digits(&mut state, "49");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_settings_command(), None);
    assert_eq!(state.settings.tick_draft, "49");
    let invalid_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&invalid_58);
    assert!(invalid_58.contains("49"), "{invalid_58}");
    assert!(invalid_58.contains("at least 50 ms"), "{invalid_58}");

    state.handle_key(key(KeyCode::Tab));
    assert_eq!(state.settings.focused, SettingsField::HistoryFrames);
    replace_focused_digits(&mut state, "0");
    let invalid_both = render_to_string(&state, 58, 20);
    assert!(
        invalid_both.contains("at least one frame"),
        "{invalid_both}"
    );

    // Escape discards invalid draft and restores prior peer selection.
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.active_host_label(), Some("linux-ml"));
    Ok(())
}

#[test]
fn settings_editor_58_col_save_reset_and_confirmed_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_state_on_remote()?;
    let defaults = DaemonSettings::default();
    let edited = DaemonSettings::new(500, 120)?;
    open_and_seed_settings(&mut state, defaults, ActiveDaemonState::Running(defaults));

    replace_focused_digits(&mut state, "01000");
    state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(
        state.settings.confirm_action,
        Some(ConfirmDaemonAction::Restart)
    );
    state.handle_key(key(KeyCode::Esc));
    replace_focused_digits(&mut state, "500");
    state.handle_key(key(KeyCode::Tab));
    replace_focused_digits(&mut state, "120");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Save {
            expected: defaults,
            updated: edited,
        })
    );

    state.apply_settings_event(SettingsEvent::Saved {
        saved: edited,
        active: ActiveDaemonState::Running(defaults),
    });
    assert!(state.settings.restart_required());
    let pending_restart = render_to_string(&state, 58, 20);
    assert!(
        pending_restart.contains("Saved:  500 ms"),
        "{pending_restart}"
    );
    assert!(
        pending_restart.contains("Active: 1000 ms"),
        "{pending_restart}"
    );
    assert!(
        pending_restart.contains("Restart required"),
        "{pending_restart}"
    );

    // Pressing `r` requires confirmation with a buffered-history loss warning.
    state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(
        state.settings.confirm_action,
        Some(ConfirmDaemonAction::Restart)
    );
    assert_eq!(state.take_settings_command(), None);
    let confirm_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&confirm_58);
    assert!(
        confirm_58.contains("Confirm local daemon restart"),
        "{confirm_58}"
    );
    assert!(
        confirm_58.contains("buffered in-memory history"),
        "{confirm_58}"
    );

    // Digits under open confirmation must not mutate drafts.
    state.handle_key(key(KeyCode::Char('9')));
    assert_eq!(state.settings.tick_draft, "500");
    assert_eq!(state.settings.frames_draft, "120");

    state.handle_key(key(KeyCode::Char('n')));
    assert_eq!(state.settings.confirm_action, None);
    assert_eq!(state.take_settings_command(), None);

    state.handle_key(key(KeyCode::Char('r')));
    state.handle_key(key(KeyCode::Char('y')));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Restart { expected: edited })
    );
    state.apply_settings_event(SettingsEvent::Restarted { active: edited });
    assert!(!state.settings.restart_required());
    assert_eq!(state.active_host_index(), 1);

    // Reset to defaults loads 1000 / 900 and saves cleanly on Enter.
    state.handle_key(key(KeyCode::Char('d')));
    assert_eq!(state.settings.tick_draft, "1000");
    assert_eq!(state.settings.frames_draft, "900");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Save {
            expected: edited,
            updated: defaults,
        })
    );

    let tiny = render_to_string(&state, 40, 12);
    assert_no_box_corners(&tiny);
    assert!(tiny.contains("baro"), "{tiny}");
    Ok(())
}

#[test]
fn settings_editor_handles_save_and_restart_conflicts_preserving_draft()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_state_on_remote()?;
    let defaults = DaemonSettings::default();
    let external = DaemonSettings::new(250, 900)?;
    let local_edit = DaemonSettings::new(500, 600)?;

    open_and_seed_settings(&mut state, defaults, ActiveDaemonState::Running(defaults));
    replace_focused_digits(&mut state, "500");
    state.handle_key(key(KeyCode::Tab));
    replace_focused_digits(&mut state, "600");
    state.handle_key(key(KeyCode::Enter));
    let _ = state.take_settings_command();

    state.apply_settings_event(SettingsEvent::SaveConflict {
        message: String::from("daemon settings changed in another client"),
        latest_saved: Ok(external),
        active: ActiveDaemonState::Running(defaults),
    });

    assert!(state.settings.conflict);
    assert_eq!(state.settings.tick_draft, "500");
    assert_eq!(state.settings.frames_draft, "600");
    assert_eq!(state.settings.saved, Some(external));
    let conflict_view = render_to_string(&state, 80, 24);
    assert!(conflict_view.contains("Conflict:"), "{conflict_view}");
    assert!(conflict_view.contains("250 ms"), "{conflict_view}");

    state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(state.settings.confirm_action, None);

    state.handle_key(key(KeyCode::Enter));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Save {
            expected: external,
            updated: local_edit,
        })
    );
    state.apply_settings_event(SettingsEvent::Saved {
        saved: local_edit,
        active: ActiveDaemonState::Running(defaults),
    });
    assert!(!state.settings.conflict);

    state.handle_key(key(KeyCode::Char('r')));
    state.handle_key(key(KeyCode::Char('y')));
    let _ = state.take_settings_command();
    state.apply_settings_event(SettingsEvent::RestartConflict {
        message: String::from("daemon settings changed in another client"),
        latest_saved: Ok(external),
        active: ActiveDaemonState::Running(defaults),
    });
    assert!(state.settings.conflict);
    assert_eq!(state.settings.confirm_action, None);
    assert_eq!(state.settings.saved, Some(external));

    state.handle_key(key(KeyCode::Char('g')));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Refresh {
            overwrite_draft: true,
        })
    );
    Ok(())
}

#[test]
fn demo_mode_disallows_real_service_edits_and_restart() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(20);
    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark))
        .with_demo_mode(true);

    state.handle_key(key(KeyCode::Char(',')));
    assert_eq!(state.input_mode, InputMode::Settings);
    assert_eq!(state.take_settings_command(), None);

    for ev in [
        key(KeyCode::Backspace),
        key(KeyCode::Char('5')),
        key(KeyCode::Enter),
        key(KeyCode::Char('d')),
        key(KeyCode::Char('s')),
        key(KeyCode::Char('x')),
        key(KeyCode::Char('r')),
        key(KeyCode::Char('y')),
        key(KeyCode::Char('g')),
    ] {
        state.handle_key(ev);
        assert_eq!(state.take_settings_command(), None);
        assert_eq!(state.settings.confirm_action, None);
    }
    assert_eq!(state.settings.tick_draft, "1000");
    assert_eq!(state.settings.frames_draft, "900");

    let view = render_to_string(&state, 58, 20);
    assert_no_box_corners(&view);
    assert!(view.contains("demo mode"), "{view}");
    assert!(view.contains("read-only"), "{view}");
}

#[cfg(unix)]
struct DirCleanup(PathBuf);

#[cfg(unix)]
impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
const PTY_DRIVER: &str = r#"
import codecs, fcntl, os, pty, re, select, struct, subprocess, sys, termios, time

baro_bin = sys.argv[1]
mode = sys.argv[2]
peer_arg = sys.argv[3] if len(sys.argv) > 3 else ""

master, slave = pty.openpty()
ROWS, COLS = 22, 58
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))

if mode == "live":
    cmd = [baro_bin, "--no-autostart", "--peer", peer_arg, "-S", "peer-node"]
elif mode == "bad-config":
    cmd = [baro_bin]
else:
    cmd = [baro_bin, "--demo-multi-host"]

def attach_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

proc = None
try:
    proc = subprocess.Popen(
        cmd,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=attach_ctty,
    )
    os.close(slave)
    slave = None

    grid = [[" "] * COLS for _ in range(ROWS)]
    row = col = 0
    pending = ""
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    TOKEN = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])|\x1b[^\[]|\x1b\[[0-9;?]*$|\x1b$|(.)", re.S)

    def feed(chunk):
        global row, col, pending
        text, pending = pending + decoder.decode(chunk), ""
        for token in TOKEN.finditer(text):
            args, command, char = token.groups()
            if command == "H":
                parts = (args or "1;1").split(";")
                row = max(0, int(parts[0] or "1") - 1)
                col = max(0, int(parts[1] if len(parts) > 1 and parts[1] else "1") - 1)
            elif command == "J":
                mode_j = int((args or "0").split(";")[0] or "0")
                if mode_j == 0:
                    if row < ROWS:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    for r in range(row + 1, ROWS):
                        grid[r][:] = [" "] * COLS
                elif mode_j == 1:
                    for r in range(0, min(row, ROWS)):
                        grid[r][:] = [" "] * COLS
                    if row < ROWS:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                elif mode_j in (2, 3):
                    for line in grid:
                        line[:] = [" "] * COLS
            elif command == "K":
                mode_k = int((args or "0").split(";")[0] or "0")
                if row < ROWS:
                    if mode_k == 0:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    elif mode_k == 1:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                    elif mode_k == 2:
                        grid[row][:] = [" "] * COLS
            elif command == "C":
                col += int((args or "1").split(";")[0] or "1")
            elif char is not None:
                if row < ROWS and col < COLS and char.isprintable():
                    grid[row][col] = char
                    col += 1
            elif command is None and token.end() == len(text):
                pending = token.group()

    def screen():
        return "\n".join("".join(line) for line in grid)

    def pump(timeout=0.05):
        r, _, _ = select.select([master], [], [], timeout)
        if not r:
            return False
        try:
            chunk = os.read(master, 4096)
        except OSError:
            return False
        if not chunk:
            return False
        feed(chunk)
        return True

    def wait_for(text, shown=True, timeout=15.0):
        deadline = time.monotonic() + timeout
        while (text in screen()) != shown:
            if time.monotonic() > deadline:
                sys.exit(f"timed out waiting for {text!r} shown={shown}:\n{screen()}")
            pump(0.05)

    def send(data, text, shown=True):
        os.write(master, data)
        wait_for(text, shown)

    def wait_exit(timeout=10.0):
        deadline = time.monotonic() + timeout
        while proc.poll() is None:
            pump(0.05)
            if time.monotonic() > deadline:
                sys.exit("timed out waiting for baro to exit")
        while pump(0.05):
            pass
        return proc.wait()

    snapshots = []
    def capture():
        snapshots.append(screen())

    wait_for("Quit")
    if mode == "bad-config":
        wait_for("daemon.json")
        capture()
        os.write(master, b"q")
    elif mode == "live":
        send(b",", "Unsupported")
        capture()
        os.write(master, b"\x15250")
        send(b"\x1b", "Unsupported", shown=False)
        before_tab = screen()
        os.write(master, b"\t")
        deadline = time.monotonic() + 15.0
        while screen() == before_tab:
            if time.monotonic() > deadline:
                sys.exit(f"timed out waiting for host switch:\n{screen()}")
            pump(0.05)
        send(b",", "[s] Start")
        wait_for("[x] Stop")
        wait_for("Saved:  1000 ms")
        capture()
        send(b"\x15250", "250")
        send(b"\x1b", "[s] Start", shown=False)
        send(b",", "Saved:  1000 ms")
        send(b"\x15500\r", "Saved.")
        capture()
        send(b"r", "Confirm local daemon restart")
        wait_for("buffered in-memory history")
        capture()
        send(b"n", "Confirm local daemon restart", shown=False)
        send(b"\x1b", "[s] Start", shown=False)
        os.write(master, b"q")
    else:
        send(b",", "Demo mode")
        capture()
        os.write(master, b"\x15500\rry")
        send(b"\x1b", "Demo mode", shown=False)
        os.write(master, b"q")

    rc = wait_exit(timeout=10.0)
    sys.stdout.write("\n".join(snapshots))
    sys.exit(rc)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5)
    for fd in (slave, master):
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
"#;

#[cfg(unix)]
// REASON(2026-12-18): Drives the real `baro` binary inside an isolated 58-column PTY for black-box TUI verification.
#[expect(clippy::disallowed_types)]
fn run_pty_58(
    mode: &str,
    peer_arg: Option<&str>,
    cfg_dir: &std::path::Path,
    sandbox: &std::path::Path,
) -> io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new("python3");
    cmd.arg("-c")
        .arg(PTY_DRIVER)
        .arg(env!("CARGO_BIN_EXE_baro"))
        .arg(mode);
    if let Some(peer) = peer_arg {
        cmd.arg(peer);
    }
    cmd.env("XDG_CONFIG_HOME", cfg_dir)
        .env("XDG_RUNTIME_DIR", sandbox)
        .env("BARO_HOSTS_PATH", sandbox.join("hosts.json"))
        .env("BARO_LENSES_PATH", sandbox.join("lenses.json"))
        .env("TERM", "xterm-256color")
        .output()
}

#[cfg(unix)]
#[test]
fn pty_58_column_peer_edits_cancels_saves_and_guards_demo() -> Result<(), Box<dyn std::error::Error>>
{
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use barod::server::{DaemonConfig, DaemonServer};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let sandbox = std::env::temp_dir().join(format!(
        "baro-pty-settings-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let cfg_dir = sandbox.join("config");
    let demo_cfg = sandbox.join("demo-config");
    fs::create_dir_all(&cfg_dir)?;
    fs::create_dir_all(&demo_cfg)?;
    let _cleanup = DirCleanup(sandbox.clone());

    let local_server = DaemonServer::spawn(
        SimCollector::with_scenario(7, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let local_listener = local_server.serve_unix(&sandbox.join("baro/barod.sock"))?;
    let remote_server = DaemonServer::spawn(
        SimCollector::with_scenario(19, SimScenario::AgentsMemory),
        DaemonConfig::default(),
    )?;
    let (remote_addr, remote_listener) = remote_server.serve_tcp("127.0.0.1:0")?;
    let peer_arg = format!("peer-node=tcp://{remote_addr}");

    let live_out = run_pty_58("live", Some(&peer_arg), &cfg_dir, &sandbox)?;
    assert!(
        live_out.status.success(),
        "live 58-col PTY failed ({:?}): {}",
        live_out.status.code(),
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_screen = String::from_utf8_lossy(&live_out.stdout);
    assert!(
        live_screen.contains("Unsupported"),
        "missing unsupported transport guard for tcp peer in 58-col PTY output"
    );
    assert!(
        live_screen.contains("[s] Start") && live_screen.contains("[x] Stop"),
        "missing local start/stop controls in 58-col PTY output"
    );
    assert!(
        live_screen.contains("Confirm local daemon restart"),
        "missing restart confirmation in 58-col PTY output"
    );
    assert!(
        live_screen.contains("buffered in-memory history"),
        "missing history loss warning in 58-col PTY output"
    );
    assert_eq!(
        barod::settings::load(&cfg_dir.join("baro/daemon.json"))?,
        DaemonSettings::new(500, 900)?
    );

    let demo_out = run_pty_58("demo", None, &demo_cfg, &sandbox)?;
    assert!(demo_out.status.success(), "demo PTY failed");
    assert!(
        !demo_cfg.join("baro/daemon.json").exists(),
        "demo mode created daemon.json"
    );

    remote_server.shutdown();
    local_server.shutdown();
    remote_listener.join().expect("remote listener");
    local_listener.join().expect("local listener");

    let path = cfg_dir.join("baro/daemon.json");
    fs::write(&path, "{broken")?;
    let fallback = run_pty_58("bad-config", None, &cfg_dir, &sandbox)?;
    assert!(fallback.status.success());
    assert!(String::from_utf8_lossy(&fallback.stdout).contains("daemon.json"));
    assert_eq!(fs::read_to_string(path)?, "{broken");
    Ok(())
}

#[test]
fn settings_editor_stop_confirm_cancel_and_guards() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_state_on_remote()?;
    let defaults = DaemonSettings::default();
    open_and_seed_settings(&mut state, defaults, ActiveDaemonState::Running(defaults));

    replace_focused_digits(&mut state, "500");
    state.handle_key(key(KeyCode::Char('x')));
    assert_eq!(
        state.settings.confirm_action,
        Some(ConfirmDaemonAction::Stop)
    );
    assert_eq!(state.take_settings_command(), None);
    let stop_confirm_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&stop_confirm_58);
    assert!(
        stop_confirm_58.contains("Confirm local daemon stop"),
        "{stop_confirm_58}"
    );
    assert!(
        stop_confirm_58.contains("buffered in-memory history"),
        "{stop_confirm_58}"
    );
    assert!(
        stop_confirm_58.contains("this machine"),
        "{stop_confirm_58}"
    );

    state.handle_key(key(KeyCode::Char('9')));
    assert_eq!(state.settings.tick_draft, "500");

    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Settings);
    assert_eq!(state.settings.confirm_action, None);
    assert_eq!(state.settings.tick_draft, "500");
    assert_eq!(state.take_settings_command(), None);

    state.handle_key(key(KeyCode::Char('x')));
    state.handle_key(key(KeyCode::Char('n')));
    assert_eq!(state.settings.confirm_action, None);
    assert_eq!(state.take_settings_command(), None);

    state.handle_key(key(KeyCode::Char('x')));
    state.handle_key(key(KeyCode::Char('y')));
    assert_eq!(state.take_settings_command(), Some(SettingsCommand::Stop));
    assert_eq!(state.settings.pending_op, Some(PendingSettingsOp::Stopping));

    state.apply_settings_event(SettingsEvent::StopFailed {
        message: String::from("permission denied"),
        active: ActiveDaemonState::Running(defaults),
    });
    assert_eq!(state.settings.pending_op, None);
    assert_eq!(state.settings.active, ActiveDaemonState::Running(defaults));

    state.handle_key(key(KeyCode::Char('x')));
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_settings_command(), Some(SettingsCommand::Stop));
    state.apply_settings_event(SettingsEvent::Stopped);
    assert_eq!(state.settings.pending_op, None);
    assert!(matches!(
        state.settings.active,
        ActiveDaemonState::Offline(_)
    ));
    assert_eq!(state.settings.tick_draft, "500");
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.active_host_label(), Some("linux-ml"));

    state.handle_key(key(KeyCode::Char('x')));
    assert_eq!(state.settings.confirm_action, None);
    assert_eq!(state.take_settings_command(), None);
    Ok(())
}

#[test]
fn settings_editor_start_guards_conflicts_and_apply() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_state_on_remote()?;
    let defaults = DaemonSettings::default();
    let edited = DaemonSettings::new(500, 120)?;
    open_and_seed_settings(&mut state, defaults, ActiveDaemonState::Running(defaults));

    state.handle_key(key(KeyCode::Char('s')));
    assert_eq!(state.take_settings_command(), None);
    assert_eq!(state.settings.pending_op, None);

    state.apply_settings_event(SettingsEvent::Refreshed {
        saved: Ok(defaults),
        active: ActiveDaemonState::Offline(String::from("stopped")),
        overwrite_draft: true,
    });
    replace_focused_digits(&mut state, "500");
    state.handle_key(key(KeyCode::Char('s')));
    assert_eq!(state.take_settings_command(), None);

    state.handle_key(key(KeyCode::Tab));
    replace_focused_digits(&mut state, "120");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Save {
            expected: defaults,
            updated: edited,
        })
    );
    state.apply_settings_event(SettingsEvent::Saved {
        saved: edited,
        active: ActiveDaemonState::Offline(String::from("stopped")),
    });

    state.handle_key(key(KeyCode::Char('s')));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Start { expected: edited })
    );
    assert_eq!(state.settings.pending_op, Some(PendingSettingsOp::Starting));

    state.apply_settings_event(SettingsEvent::StartConflict {
        message: String::from("daemon settings changed in another client"),
        latest_saved: Ok(defaults),
        active: ActiveDaemonState::Offline(String::from("stopped")),
    });
    assert!(state.settings.conflict);
    assert_eq!(state.settings.pending_op, None);
    assert_eq!(state.settings.saved, Some(defaults));

    state.handle_key(key(KeyCode::Char('s')));
    assert_eq!(state.take_settings_command(), None);
    state.handle_key(key(KeyCode::Char('x')));
    assert_eq!(state.settings.confirm_action, None);
    assert_eq!(state.take_settings_command(), None);

    state.handle_key(key(KeyCode::Char('g')));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Refresh {
            overwrite_draft: true,
        })
    );
    state.apply_settings_event(SettingsEvent::Refreshed {
        saved: Ok(defaults),
        active: ActiveDaemonState::Offline(String::from("stopped")),
        overwrite_draft: true,
    });

    state.handle_key(key(KeyCode::Char('s')));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Start { expected: defaults })
    );
    state.apply_settings_event(SettingsEvent::StartFailed {
        message: String::from("socket unavailable"),
        active: ActiveDaemonState::Offline(String::from("stopped")),
    });
    assert_eq!(state.settings.pending_op, None);

    state.handle_key(key(KeyCode::Char('s')));
    assert_eq!(
        state.take_settings_command(),
        Some(SettingsCommand::Start { expected: defaults })
    );
    state.apply_settings_event(SettingsEvent::Started { active: defaults });
    assert_eq!(state.settings.pending_op, None);
    assert_eq!(state.settings.active, ActiveDaemonState::Running(defaults));
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.active_host_label(), Some("linux-ml"));
    Ok(())
}

#[test]
fn narrow_settings_keep_protocol_mismatch_and_controls_visible()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_state_on_remote()?;
    let saved = DaemonSettings::default();
    let mismatch = "protocol version mismatch (server v2, client v3)";
    open_and_seed_settings(
        &mut state,
        saved,
        ActiveDaemonState::Offline(format!(
            "collector I/O error: unix:///home/tester/runtime/baro/barod.sock: collector I/O error: {mismatch}"
        )),
    );
    let offline = render_to_string(&state, 58, 20);
    assert!(offline.contains(mismatch), "{offline}");
    state.apply_settings_event(SettingsEvent::Refreshed {
        saved: Ok(saved),
        active: ActiveDaemonState::Running(saved),
        overwrite_draft: true,
    });
    let running = render_to_string(&state, 58, 20);
    for label in ["Active:", "Draft:", "[s] Start"] {
        let row = |screen: &str| screen.lines().position(|line| line.contains(label));
        assert!(row(&offline).is_some(), "{offline}");
        assert_eq!(row(&offline), row(&running), "{label}");
    }
    Ok(())
}

fn remote_refresh_response(
    generation: u64,
    host_id: HostId,
    access_scope: baro_core::pairing::AccessScope,
    saved: Option<DaemonSettings>,
    active: DaemonSettings,
) -> baro_tui::settings::SettingsResponse {
    use baro_core::pairing::AccessScope;
    let editable = access_scope == AccessScope::RemoteConfig;
    baro_tui::settings::SettingsResponse {
        generation,
        event: SettingsEvent::RemoteRefreshed {
            meta: baro_tui::settings::RemoteSettingsMeta {
                host_id,
                access_scope,
                instance_id: editable.then_some(11),
                persistent_daemon: editable,
                can_edit: editable,
                can_restart: editable,
                read_only_reason: (!editable).then(|| String::from("read-only grant")),
            },
            saved,
            active: ActiveDaemonState::Running(active),
            overwrite_draft: true,
        },
    }
}

fn assert_unknown_outcome_survives_failed_reload(
    state: &mut AppState,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(state.settings.unknown_outcome);
    state.handle_key(key(KeyCode::Char('r')));
    assert!(state.take_settings_request().is_none());
    state.handle_key(key(KeyCode::Char('g')));
    let reload_req = state
        .take_settings_request()
        .ok_or("missing reload request")?;
    assert!(state.settings.unknown_outcome);
    state.apply_settings_response(baro_tui::settings::SettingsResponse {
        generation: reload_req.generation,
        event: SettingsEvent::RemoteFailed {
            message: String::from("offline"),
            active: None,
        },
    });
    assert!(state.settings.unknown_outcome);
    state.handle_key(key(KeyCode::Char('r')));
    assert!(state.take_settings_request().is_none());
    Ok(())
}

fn remote_test_state() -> Result<AppState, Box<dyn std::error::Error>> {
    use baro_core::hosts::Endpoint;
    let eid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let pair_ep = Endpoint::parse(&format!("pair://{eid}?host_id=lab-node"))?;
    let tcp_ep = Endpoint::parse("tcp://10.0.0.5:47621")?;
    Ok(AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("lab")?,
                PeerStatus::Connected {
                    rtt_ms: Some(12),
                    transport: String::from("pair"),
                },
            ),
            (
                HostId::new("tcp-box")?,
                PeerStatus::Connected {
                    rtt_ms: Some(3),
                    transport: String::from("tcp"),
                },
            ),
        ],
        2,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_peer_endpoints(vec![Vec::new(), vec![pair_ep], vec![tcp_ep]]))
}

#[test]
fn remote_settings_locks_target_gates_readonly_and_renders_58_col()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::pairing::AccessScope;
    use baro_tui::settings::{SettingsResponse, SettingsTarget};

    let mut state = remote_test_state()?;

    state.handle_key(key(KeyCode::Char(',')));
    assert!(state.settings.target.is_unsupported());
    assert!(state.take_settings_request().is_none());
    let unsup_screen = render_to_string(&state, 58, 22);
    assert!(unsup_screen.contains("tcp-box") && unsup_screen.contains("Unsupported"));
    assert_no_box_corners(&unsup_screen);
    state.handle_key(key(KeyCode::Esc));

    state.handle_key(key(KeyCode::Char('h')));
    state.host_picker_idx = 1;
    state.handle_key(key(KeyCode::Char('c')));
    assert_eq!(state.settings.target.label(), "lab");
    let req = state
        .take_settings_request()
        .expect("remote refresh request");
    let req_gen = req.generation;
    assert!(matches!(req.target, SettingsTarget::Remote { .. }));

    state.switch_host(0);
    assert_eq!(state.settings.target.label(), "lab");

    let initial = DaemonSettings::new(1000, 900)?;
    let updated = DaemonSettings::new(500, 120)?;
    let lab_id = HostId::new("lab-node")?;
    state.apply_settings_response(remote_refresh_response(
        req_gen.wrapping_sub(1),
        lab_id.clone(),
        AccessScope::RemoteConfig,
        Some(updated),
        updated,
    ));
    assert_eq!(state.settings.saved, None);

    state.apply_settings_response(remote_refresh_response(
        req_gen,
        lab_id.clone(),
        AccessScope::MonitoringReadOnly,
        None,
        initial,
    ));
    state.handle_key(key(KeyCode::Char('5')));
    assert!(state.take_settings_request().is_none());
    let ro_screen = render_to_string(&state, 58, 22);
    assert!(ro_screen.contains("Monitoring (read-only)"));
    assert!(!ro_screen.contains("[s] Start") && !ro_screen.contains("[x] Stop"));
    assert_no_box_corners(&ro_screen);

    state.apply_settings_response(remote_refresh_response(
        req_gen,
        lab_id,
        AccessScope::RemoteConfig,
        Some(initial),
        initial,
    ));
    replace_focused_digits(&mut state, "500");
    state.handle_key(key(KeyCode::Tab));
    replace_focused_digits(&mut state, "120");
    let auth_screen = render_to_string(&state, 58, 22);
    assert!(auth_screen.contains("Remote config") && auth_screen.contains("->"));
    assert!(!auth_screen.contains("[s] Start"));
    assert_no_box_corners(&auth_screen);

    state.handle_key(key(KeyCode::Enter));
    let save_req = state.take_settings_request().expect("save request");
    assert_eq!(
        save_req.command,
        SettingsCommand::Save {
            expected: initial,
            updated,
        }
    );
    state.apply_settings_response(SettingsResponse {
        generation: req_gen,
        event: SettingsEvent::RemoteUnknownOutcome {
            message: String::from("connection dropped"),
            reconciled: None,
        },
    });
    assert_unknown_outcome_survives_failed_reload(&mut state)
}

#[test]
fn host_manager_pair_view_toggles_open_scope_with_t() -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::pairing::AccessScope;
    use baro_tui::host_manager::{HostCommand, HostEvent, HostManagerView};
    use barod::pairing::{PairAvailability, PairingStatus};

    let mut state = multi_peer_state_on_remote()?;
    state.host_manager.open();
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::Reloaded(Ok(
        baro_core::hosts::HostRegistry::default(),
    )));
    state.input_mode = InputMode::HostManager;
    state.handle_key(key(KeyCode::Char('p')));
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::PairStatusLoaded(Ok(PairingStatus {
        availability: PairAvailability::Idle,
        policy_enabled: true,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: Vec::new(),
        pending_sessions: Vec::new(),
    })));
    assert!(matches!(
        &state.host_manager.view,
        HostManagerView::Pair(pair) if pair.open_scope == AccessScope::MonitoringReadOnly
    ));
    state.handle_key(key(KeyCode::Char('t')));
    let pair_screen = render_to_string(&state, 58, 22);
    assert!(pair_screen.contains("Remote config"), "{pair_screen}");
    assert_no_box_corners(&pair_screen);

    state.handle_key(key(KeyCode::Char('o')));
    assert_eq!(
        state.take_host_command(),
        Some(HostCommand::PairOpen {
            scope: AccessScope::RemoteConfig,
            ttl_secs: 300,
        })
    );
    Ok(())
}
