//! Sibling-only `baro-gui` resolution, launch argument construction, and control-pipe lifecycle.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baro_core::hosts::PeerOrigin;

use crate::control::{
    ControlPeerOrigin, TrayControlCommand, TrayControlStatus, decode_control_status,
    encode_control_command, read_bounded_line,
};
use crate::model::TrayPeerItem;

/// Optional override pointing directly at an absolute, regular, non-symlink `baro-gui` binary.
pub const GUI_BIN_ENV: &str = "BARO_TRAY_GUI_BIN";

const GRACEFUL_QUIT_TIMEOUT: Duration = Duration::from_millis(2_000);
#[cfg(unix)]
const SIGTERM_FALLBACK_TIMEOUT: Duration = Duration::from_millis(500);
const GRACEFUL_STOP_POLL: Duration = Duration::from_millis(25);

/// Forwarded CLI configuration applied when launching `baro-gui --no-tray` on demand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
// REASON(2026-12-31): Maps directly to independent baro-tray CLI flags forwarded to baro-gui.
#[allow(clippy::struct_excessive_bools)]
pub struct GuiLaunchConfig {
    pub demo: bool,
    pub demo_multi_host: bool,
    pub demo_scenario: Option<String>,
    pub no_autostart: bool,
    pub host: Option<String>,
    pub peers: Vec<String>,
    pub tick_ms: Option<u64>,
    pub theme: Option<String>,
    pub density: Option<String>,
    pub hud_corner: Option<String>,
}

/// Resolves the `baro-gui` executable strictly from `override_bin` or as a sibling of `cur_exe`.
///
/// Refuses `$PATH` fallback and rejects relative or symlink `BARO_TRAY_GUI_BIN` overrides so an
/// ambient helper never executes an untrusted binary.
///
/// # Errors
/// Returns an `io::Error` if `override_bin` is relative, a symlink, or non-regular, or if no
/// sibling `baro-gui` binary exists next to `cur_exe` (or its canonical symlink target).
pub fn resolve_gui_binary_from(
    cur_exe: &Path,
    override_bin: Option<&OsStr>,
) -> io::Result<PathBuf> {
    if let Some(raw) = override_bin
        && !raw.is_empty()
    {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{GUI_BIN_ENV} must be an absolute path: {}", path.display()),
            ));
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "{GUI_BIN_ENV} must point to a regular non-symlink file: {}",
                    path.display()
                ),
            ));
        }
        return Ok(path);
    }

    let exe_name = if cfg!(windows) {
        "baro-gui.exe"
    } else {
        "baro-gui"
    };

    if let Some(dir) = cur_exe.parent() {
        let sibling = dir.join(exe_name);
        if is_regular_or_file(&sibling) {
            return Ok(sibling);
        }
    }
    if let Ok(canon) = fs::canonicalize(cur_exe)
        && let Some(dir) = canon.parent()
    {
        let sibling = dir.join(exe_name);
        if is_regular_or_file(&sibling) {
            return Ok(sibling);
        }
    }

    Err(io::Error::new(
        ErrorKind::NotFound,
        format!(
            "sibling '{exe_name}' executable not found beside '{}' (set {GUI_BIN_ENV} to override)",
            cur_exe.display()
        ),
    ))
}

fn is_regular_or_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Resolves the `baro-gui` binary for the current `baro-tray` process.
///
/// # Errors
/// Returns an `io::Error` if `current_exe()` or [`resolve_gui_binary_from`] fails.
pub fn resolve_gui_binary() -> io::Result<PathBuf> {
    let cur = std::env::current_exe()?;
    resolve_gui_binary_from(&cur, std::env::var_os(GUI_BIN_ENV).as_deref())
}

/// Builds the argument list passed when spawning `baro-gui` from `baro-tray`.
///
/// Always includes `--no-tray` and `--tray-control-stdin` so `baro-gui` suppresses duplicate tray
/// icons and accepts focus, HUD toggle, host switch, and graceful quit commands over stdin.
#[must_use]
pub fn build_gui_launch_args(
    cfg: &GuiLaunchConfig,
    active_peer: Option<&TrayPeerItem>,
    with_hud: bool,
) -> Vec<String> {
    let mut args = vec![
        String::from("--no-tray"),
        String::from("--tray-control-stdin"),
    ];

    if with_hud {
        args.push(String::from("--hud"));
        if let Some(corner) = cfg.hud_corner.as_deref() {
            args.push(String::from("--hud-corner"));
            args.push(corner.to_owned());
        }
    }

    if cfg.demo_multi_host {
        args.push(String::from("--demo-multi-host"));
    } else if cfg.demo {
        args.push(String::from("--demo"));
        if let Some(scenario) = cfg.demo_scenario.as_deref() {
            args.push(String::from("--demo-scenario"));
            args.push(scenario.to_owned());
        }
    } else {
        if cfg.no_autostart {
            args.push(String::from("--no-autostart"));
        }
        for peer in &cfg.peers {
            args.push(String::from("--peer"));
            args.push(peer.clone());
        }
    }

    if !cfg.demo {
        let host_override = active_peer.and_then(|peer| match &peer.origin {
            PeerOrigin::Local => None,
            PeerOrigin::Registry { key } => Some(key.as_str().to_owned()),
            PeerOrigin::CliAlias { label } => Some(label.as_str().to_owned()),
            PeerOrigin::CliAdHoc { endpoints } => endpoints
                .first()
                .map(std::string::ToString::to_string)
                .or_else(|| cfg.host.clone()),
        });
        if let Some(host) = host_override.or_else(|| {
            if active_peer.is_none() {
                cfg.host.clone()
            } else {
                None
            }
        }) {
            args.push(String::from("-S"));
            args.push(host);
        }
    }

    if let Some(tick_ms) = cfg.tick_ms {
        args.push(String::from("--tick-ms"));
        args.push(tick_ms.to_string());
    }
    if let Some(theme) = cfg.theme.as_deref() {
        args.push(String::from("--theme"));
        args.push(theme.to_owned());
    }
    if let Some(density) = cfg.density.as_deref() {
        args.push(String::from("--density"));
        args.push(density.to_owned());
    }

    args
}

struct TrackedGuiChild {
    child: Child,
    stdin: Option<ChildStdin>,
    status_rx: mpsc::Receiver<bool>,
    reader_thread: Option<JoinHandle<()>>,
    hud_active: bool,
}

impl TrackedGuiChild {
    fn send_command(&mut self, cmd: &TrayControlCommand) -> bool {
        let Ok(line) = encode_control_command(cmd) else {
            return false;
        };
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        stdin.write_all(line.as_bytes()).is_ok() && stdin.flush().is_ok()
    }

    fn drain_status(&mut self) {
        while let Ok(active) = self.status_rx.try_recv() {
            self.hud_active = active;
        }
    }

    fn join_reader(&mut self) {
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

impl std::fmt::Debug for TrackedGuiChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackedGuiChild")
            .field("pid", &self.child.id())
            .field("hud_active", &self.hud_active)
            .finish_non_exhaustive()
    }
}

/// Manages at most one on-demand sibling `baro-gui --no-tray --tray-control-stdin` child process.
#[derive(Debug)]
pub struct GuiLauncher {
    config: GuiLaunchConfig,
    gui_bin: PathBuf,
    active_child: Option<TrackedGuiChild>,
}

impl GuiLauncher {
    /// Creates a launcher targeting the validated `gui_bin` executable.
    #[must_use]
    pub const fn new(gui_bin: PathBuf, config: GuiLaunchConfig) -> Self {
        Self {
            config,
            gui_bin,
            active_child: None,
        }
    }

    /// Returns whether the child process currently reports the HUD overlay open.
    #[must_use]
    pub const fn hud_active(&self) -> bool {
        matches!(
            self.active_child,
            Some(TrackedGuiChild {
                hud_active: true,
                ..
            })
        )
    }

    /// Returns whether any tracked `baro-gui` child process is currently alive.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.active_child.is_some()
    }

    /// Reaps any exited child and returns `true` if `hud_active` changed.
    pub fn reap_exited(&mut self) -> bool {
        let was_hud = self.hud_active();
        let exited = match self.active_child.as_mut() {
            Some(tracked) => !matches!(tracked.child.try_wait(), Ok(None)),
            None => false,
        };
        if exited && let Some(mut tracked) = self.active_child.take() {
            drop(tracked.stdin.take());
            tracked.join_reader();
        }
        was_hud != self.hud_active()
    }

    /// Reaps exited children and drains reported HUD status events, returning `true` if changed.
    pub fn poll_status(&mut self) -> bool {
        let was_hud = self.hud_active();
        let _ = self.reap_exited();
        if let Some(tracked) = self.active_child.as_mut() {
            tracked.drain_status();
        }
        was_hud != self.hud_active()
    }

    /// Opens or focuses the main `baro-gui` window without spawning a duplicate child.
    ///
    /// # Errors
    /// Returns an `io::Error` if spawning the sibling executable fails.
    pub fn launch_main(&mut self, active_peer: Option<&TrayPeerItem>) -> io::Result<()> {
        let _ = self.poll_status();
        if let Some(tracked) = self.active_child.as_mut() {
            if tracked.send_command(&TrayControlCommand::OpenMainWindow) {
                return Ok(());
            }
            self.stop_child_gracefully();
        }
        self.spawn(active_peer, false)
    }

    /// Toggles the Gaming HUD overlay on the running `baro-gui` child without closing its main
    /// window, or spawns `baro-gui --hud` if no child is alive.
    ///
    /// # Errors
    /// Returns an `io::Error` if spawning the sibling executable fails.
    pub fn toggle_hud(&mut self, active_peer: Option<&TrayPeerItem>) -> io::Result<()> {
        let _ = self.poll_status();
        if let Some(tracked) = self.active_child.as_mut() {
            if tracked.send_command(&TrayControlCommand::ToggleHudOverlay) {
                return Ok(());
            }
            self.stop_child_gracefully();
        }
        self.spawn(active_peer, true)
    }

    /// Forwards a tray host selection to the running `baro-gui` child, if one is active.
    pub fn select_host(&mut self, origin: &PeerOrigin) {
        let _ = self.poll_status();
        if let Some(tracked) = self.active_child.as_mut() {
            let cmd = TrayControlCommand::SelectHost {
                origin: ControlPeerOrigin::from(origin),
            };
            let _ = tracked.send_command(&cmd);
        }
    }

    /// Requests a graceful flush-and-quit over stdin before falling back to signals/kill.
    pub fn stop_child_gracefully(&mut self) {
        let Some(mut tracked) = self.active_child.take() else {
            return;
        };
        if !matches!(tracked.child.try_wait(), Ok(None)) {
            drop(tracked.stdin.take());
            tracked.join_reader();
            return;
        }
        let sent_quit = tracked.send_command(&TrayControlCommand::Quit);
        drop(tracked.stdin.take());
        if sent_quit && wait_for_exit(&mut tracked.child, GRACEFUL_QUIT_TIMEOUT) {
            tracked.join_reader();
            return;
        }
        #[cfg(unix)]
        {
            if let Ok(raw_pid) = i32::try_from(tracked.child.id())
                && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
            if wait_for_exit(&mut tracked.child, SIGTERM_FALLBACK_TIMEOUT) {
                tracked.join_reader();
                return;
            }
        }
        let _ = tracked.child.kill();
        let _ = tracked.child.wait();
        tracked.join_reader();
    }

    fn spawn(&mut self, active_peer: Option<&TrayPeerItem>, with_hud: bool) -> io::Result<()> {
        let args = build_gui_launch_args(&self.config, active_peer, with_hud);
        let mut child = spawn_gui_command(&self.gui_bin, &args)?;
        let stdin = child.stdin.take();
        let (status_tx, status_rx) = mpsc::channel();
        let reader_thread = child
            .stdout
            .take()
            .map(|stdout| spawn_status_reader(stdout, status_tx));
        self.active_child = Some(TrackedGuiChild {
            child,
            stdin,
            status_rx,
            reader_thread,
            hud_active: with_hud,
        });
        Ok(())
    }
}

impl Drop for GuiLauncher {
    fn drop(&mut self) {
        self.stop_child_gracefully();
    }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return true;
        }
        thread::sleep(GRACEFUL_STOP_POLL);
    }
    !matches!(child.try_wait(), Ok(None))
}

fn spawn_status_reader(stdout: ChildStdout, tx: mpsc::Sender<bool>) -> JoinHandle<()> {
    thread::Builder::new()
        .name(String::from("baro-tray-gui-ctl"))
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(maybe_line)) = read_bounded_line(&mut reader) {
                let Some(line) = maybe_line else {
                    continue;
                };
                if let Ok(TrayControlStatus::HudActive { active }) = decode_control_status(&line)
                    && tx.send(active).is_err()
                {
                    break;
                }
            }
        })
        .unwrap_or_else(|_| thread::spawn(|| {}))
}

// REASON(2026-12-31): Decoupled baro-tray helper launches sibling baro-gui --no-tray on demand.
#[allow(clippy::disallowed_types)]
fn spawn_gui_command(gui_bin: &Path, args: &[String]) -> io::Result<Child> {
    std::process::Command::new(gui_bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use baro_core::hosts::{PeerOrigin, PeerStatus};
    use baro_core::types::{HealthState, HostId};

    use super::{GuiLaunchConfig, build_gui_launch_args, resolve_gui_binary_from};
    use crate::model::TrayPeerItem;

    fn test_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "baro-tray-launch-{name}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn resolve_gui_binary_uses_sibling_and_rejects_relative_or_symlink_override() {
        let dir = test_dir("resolve");
        let exe_name = if cfg!(windows) {
            "baro-gui.exe"
        } else {
            "baro-gui"
        };
        let tray_name = if cfg!(windows) {
            "baro-tray.exe"
        } else {
            "baro-tray"
        };

        let tray_bin = dir.join(tray_name);
        fs::write(&tray_bin, b"tray").expect("write tray");
        assert!(
            resolve_gui_binary_from(&tray_bin, None).is_err(),
            "missing sibling must fail closed without searching PATH"
        );
        assert!(
            resolve_gui_binary_from(&tray_bin, Some(OsStr::new("baro-gui"))).is_err(),
            "BARO_TRAY_GUI_BIN override must reject relative paths"
        );

        let gui_bin = dir.join(exe_name);
        fs::write(&gui_bin, b"gui").expect("write gui");
        assert_eq!(
            resolve_gui_binary_from(&tray_bin, None).expect("sibling"),
            gui_bin
        );
        assert_eq!(
            resolve_gui_binary_from(&tray_bin, Some(gui_bin.as_os_str())).expect("override"),
            gui_bin
        );

        #[cfg(unix)]
        {
            let link_bin = dir.join("baro-gui-link");
            std::os::unix::fs::symlink(&gui_bin, &link_bin).expect("symlink");
            assert!(
                resolve_gui_binary_from(&tray_bin, Some(link_bin.as_os_str())).is_err(),
                "BARO_TRAY_GUI_BIN override must reject symlinks"
            );

            let tray_link_dir = dir.join("links");
            fs::create_dir_all(&tray_link_dir).expect("mkdir links");
            let tray_link = tray_link_dir.join(tray_name);
            std::os::unix::fs::symlink(&tray_bin, &tray_link).expect("tray symlink");
            assert_eq!(
                resolve_gui_binary_from(&tray_link, None).expect("canonical sibling"),
                fs::canonicalize(&gui_bin).expect("canonical gui")
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_gui_launch_args_always_passes_no_tray_control_pipe_and_selected_host() {
        let cfg = GuiLaunchConfig {
            no_autostart: true,
            peers: vec![String::from("gpu=tcp://127.0.0.1:47621")],
            tick_ms: Some(2_000),
            theme: Some(String::from("daylight")),
            density: Some(String::from("compact")),
            hud_corner: Some(String::from("bottom-left")),
            ..GuiLaunchConfig::default()
        };
        let gpu = TrayPeerItem {
            host_idx: 1,
            label: String::from("gpu"),
            origin: PeerOrigin::Registry {
                key: HostId::new("gpu").expect("id"),
            },
            health: HealthState::Healthy,
            status: PeerStatus::Connected {
                rtt_ms: Some(1),
                transport: String::from("tcp"),
            },
            is_active: true,
        };
        let args = build_gui_launch_args(&cfg, Some(&gpu), true);
        assert_eq!(
            args,
            vec![
                "--no-tray",
                "--tray-control-stdin",
                "--hud",
                "--hud-corner",
                "bottom-left",
                "--no-autostart",
                "--peer",
                "gpu=tcp://127.0.0.1:47621",
                "-S",
                "gpu",
                "--tick-ms",
                "2000",
                "--theme",
                "daylight",
                "--density",
                "compact",
            ]
        );

        let demo_cfg = GuiLaunchConfig {
            demo: true,
            demo_scenario: Some(String::from("agents")),
            ..GuiLaunchConfig::default()
        };
        assert_eq!(
            build_gui_launch_args(&demo_cfg, None, false),
            vec![
                "--no-tray",
                "--tray-control-stdin",
                "--demo",
                "--demo-scenario",
                "agents"
            ]
        );

        let multi_cfg = GuiLaunchConfig {
            demo_multi_host: true,
            ..GuiLaunchConfig::default()
        };
        let local = TrayPeerItem {
            host_idx: 0,
            label: String::from("mbp-m4"),
            origin: PeerOrigin::Local,
            health: HealthState::Healthy,
            status: PeerStatus::Local,
            is_active: true,
        };
        assert_eq!(
            build_gui_launch_args(&multi_cfg, Some(&local), false),
            vec!["--no-tray", "--tray-control-stdin", "--demo-multi-host"]
        );
    }
}
