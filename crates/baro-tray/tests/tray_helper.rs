//! Black-box integration tests for the `baro-tray` CLI and `GuiLauncher`.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use baro_tray::lock::{TRAY_LOCK_ENV, TrayInstanceLock};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn test_dir(name: &str) -> Result<PathBuf, std::io::Error> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "baro-tray-it-{name}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn baro_tray_bin() -> &'static str {
    env!("CARGO_BIN_EXE_baro-tray")
}

// REASON(2026-12-31): Black-box integration tests spawn the built baro-tray executable.
#[allow(clippy::disallowed_types)]
fn run_tray_cmd(
    args: &[&str],
    lock_path: Option<&std::path::Path>,
) -> Result<std::process::Output, std::io::Error> {
    let mut cmd = std::process::Command::new(baro_tray_bin());
    cmd.args(args);
    if let Some(path) = lock_path {
        cmd.env(TRAY_LOCK_ENV, path);
    }
    cmd.output()
}

#[test]
fn cli_version_help_status_and_single_instance_lock() -> TestResult {
    let dir = test_dir("cli")?;
    let lock_path = dir.join("baro-tray.lock");

    let ver = run_tray_cmd(&["--version"], None)?;
    assert!(
        ver.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ver.stderr)
    );
    let ver_str = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_str.trim().starts_with("baro-tray "),
        "unexpected version output: {ver_str:?}"
    );

    let help = run_tray_cmd(&["--help"], None)?;
    assert!(help.status.success());
    let help_str = String::from_utf8_lossy(&help.stdout);
    assert!(help_str.contains("--status") && help_str.contains("--tray-readout"));

    let cold_status = run_tray_cmd(&["--status", "--json"], Some(&lock_path))?;
    assert_eq!(cold_status.status.code(), Some(1));
    let cold_json: serde_json::Value = serde_json::from_slice(&cold_status.stdout)?;
    assert_eq!(
        cold_json
            .get("running")
            .and_then(serde_json::Value::as_bool),
        Some(false)
    );
    assert!(!lock_path.exists(), "--status must not create lockfile");

    let _held = TrayInstanceLock::acquire(&lock_path)?;
    let held_status = run_tray_cmd(&["--status", "--json"], Some(&lock_path))?;
    assert_eq!(held_status.status.code(), Some(0));
    let held_json: serde_json::Value = serde_json::from_slice(&held_status.stdout)?;
    assert_eq!(
        held_json
            .get("running")
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );

    let dup = run_tray_cmd(&["--demo"], Some(&lock_path))?;
    assert_eq!(dup.status.code(), Some(1));
    let dup_err = String::from_utf8_lossy(&dup.stderr);
    assert!(
        dup_err.contains("already running"),
        "expected already running message, got: {dup_err:?}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
mod unix_launcher_tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use baro_core::hosts::{PeerOrigin, PeerStatus};
    use baro_core::types::HostId;
    use baro_tray::launcher::{GuiLaunchConfig, GuiLauncher};
    use baro_tray::model::{TrayEvent, TrayMenuCommand, TrayReadoutMode};
    use baro_tray::runtime::{TrayState, handle_tray_event};

    use super::{TestResult, test_dir};

    fn write_stub_gui(path: &Path, log_dir: &Path, exit_immediately: bool) -> std::io::Result<()> {
        let sleep_cmd = if exit_immediately {
            "exit 0"
        } else {
            "exec sleep 30"
        };
        let script = format!(
            "#!/bin/sh\nout=\"{}/run.$$\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"$out\"; done\n{sleep_cmd}\n",
            log_dir.display()
        );
        fs::write(path, script)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    }

    fn read_runs(log_dir: &Path) -> std::io::Result<Vec<Vec<String>>> {
        let mut entries: Vec<_> = fs::read_dir(log_dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        entries.sort();
        let mut runs = Vec::with_capacity(entries.len());
        for path in entries {
            runs.push(
                fs::read_to_string(path)?
                    .lines()
                    .map(str::to_owned)
                    .collect(),
            );
        }
        Ok(runs)
    }

    fn wait_for_runs(log_dir: &Path, expected: usize) -> std::io::Result<Vec<Vec<String>>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let runs = read_runs(log_dir)?;
            if runs.len() >= expected || Instant::now() >= deadline {
                return Ok(runs);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn gui_launcher_deduplicates_toggles_hud_and_stops_on_quit() -> TestResult {
        let dir = test_dir("launcher-hud")?;
        let log_dir = dir.join("runs");
        fs::create_dir_all(&log_dir)?;

        let stub_stay = dir.join("baro-gui");
        write_stub_gui(&stub_stay, &log_dir, false)?;

        let cfg = GuiLaunchConfig {
            no_autostart: true,
            host: Some(String::from("gpu-box")),
            hud_corner: Some(String::from("bottom-right")),
            ..GuiLaunchConfig::default()
        };
        let mut state = TrayState::new(
            vec![(
                HostId::new("gpu-box")?,
                PeerOrigin::Registry {
                    key: HostId::new("gpu-box")?,
                },
                PeerStatus::Local,
            )],
            0,
            TrayReadoutMode::Off,
            true,
        );
        let active_peer = state.active_peer_item();

        let mut launcher = GuiLauncher::new(stub_stay, cfg);
        launcher.launch_main(active_peer.as_ref())?;
        assert!(launcher.is_running());
        assert!(!launcher.hud_active());
        assert_eq!(
            wait_for_runs(&log_dir, 1)?,
            vec![vec!["--no-tray", "--no-autostart", "-S", "gpu-box"]]
        );

        launcher.launch_main(active_peer.as_ref())?;
        launcher.toggle_hud(active_peer.as_ref())?;
        thread::sleep(Duration::from_millis(80));
        assert_eq!(read_runs(&log_dir)?.len(), 1);
        assert!(launcher.is_running() && !launcher.hud_active());

        let keep_running = handle_tray_event(
            &mut state,
            &mut launcher,
            TrayEvent::MenuAction(TrayMenuCommand::Quit),
        );
        assert!(!keep_running);
        assert!(!launcher.is_running() && !launcher.hud_active());

        assert!(handle_tray_event(
            &mut state,
            &mut launcher,
            TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay),
        ));
        assert!(launcher.is_running() && launcher.hud_active());
        let runs = wait_for_runs(&log_dir, 2)?;
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().any(|args| args
            == &[
                "--no-tray",
                "--hud",
                "--hud-corner",
                "bottom-right",
                "--no-autostart",
                "-S",
                "gpu-box",
            ]));

        assert!(handle_tray_event(
            &mut state,
            &mut launcher,
            TrayEvent::MenuAction(TrayMenuCommand::ToggleHudOverlay),
        ));
        assert!(!launcher.is_running() && !launcher.hud_active());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn gui_launcher_reaps_exited_child_and_allows_relaunch() -> TestResult {
        let dir = test_dir("launcher-exit")?;
        let exit_logs = dir.join("exit-runs");
        fs::create_dir_all(&exit_logs)?;
        let stub_exit = dir.join("baro-gui-exit");
        write_stub_gui(&stub_exit, &exit_logs, true)?;

        let mut exit_launcher = GuiLauncher::new(
            stub_exit,
            GuiLaunchConfig {
                demo: true,
                ..GuiLaunchConfig::default()
            },
        );
        exit_launcher.launch_main(None)?;
        let _ = wait_for_runs(&exit_logs, 1)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while exit_launcher.is_running() && Instant::now() < deadline {
            let _ = exit_launcher.reap_exited();
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!exit_launcher.is_running());

        exit_launcher.launch_main(None)?;
        assert_eq!(wait_for_runs(&exit_logs, 2)?.len(), 2);
        exit_launcher.stop_child_gracefully();

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
