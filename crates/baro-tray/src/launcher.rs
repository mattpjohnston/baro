//! Sibling-only `baro-gui` resolution, launch argument construction, and child lifecycle tracking.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use baro_core::hosts::PeerOrigin;

use crate::model::TrayPeerItem;

/// Optional override pointing directly at a regular non-symlink `baro-gui` binary.
pub const GUI_BIN_ENV: &str = "BARO_TRAY_GUI_BIN";

const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_millis(1_500);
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
/// Refuses `$PATH` fallback so an ambient helper never executes an untrusted binary.
///
/// # Errors
/// Returns an `io::Error` if `override_bin` is a symlink/non-regular file or if no sibling
/// `baro-gui` binary exists next to `cur_exe` (or its canonical symlink target).
pub fn resolve_gui_binary_from(
    cur_exe: &Path,
    override_bin: Option<&OsStr>,
) -> io::Result<PathBuf> {
    if let Some(raw) = override_bin
        && !raw.is_empty()
    {
        let path = PathBuf::from(raw);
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
/// Always includes `--no-tray` so `baro-gui` never registers a second duplicate tray icon.
#[must_use]
pub fn build_gui_launch_args(
    cfg: &GuiLaunchConfig,
    active_peer: Option<&TrayPeerItem>,
    with_hud: bool,
) -> Vec<String> {
    let mut args = vec![String::from("--no-tray")];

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
    with_hud: bool,
}

/// Manages at most one on-demand sibling `baro-gui --no-tray` child process.
#[derive(Debug)]
pub struct GuiLauncher {
    config: GuiLaunchConfig,
    gui_bin: PathBuf,
    active_child: Option<TrackedGuiChild>,
}

impl std::fmt::Debug for TrackedGuiChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackedGuiChild")
            .field("pid", &self.child.id())
            .field("with_hud", &self.with_hud)
            .finish()
    }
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

    /// Returns whether a child started specifically in HUD overlay mode is currently running.
    #[must_use]
    pub const fn hud_active(&self) -> bool {
        matches!(
            self.active_child,
            Some(TrackedGuiChild { with_hud: true, .. })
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
        if exited {
            self.active_child = None;
        }
        was_hud != self.hud_active()
    }

    /// Launches the main `baro-gui --no-tray` window if no tracked child is currently alive.
    ///
    /// # Errors
    /// Returns an `io::Error` if spawning the sibling executable fails.
    pub fn launch_main(&mut self, active_peer: Option<&TrayPeerItem>) -> io::Result<()> {
        let _ = self.reap_exited();
        if self.active_child.is_some() {
            return Ok(());
        }
        self.spawn(active_peer, false)
    }

    /// Toggles an on-demand HUD-mode `baro-gui --no-tray --hud` instance without killing a user window.
    ///
    /// # Errors
    /// Returns an `io::Error` if spawning the sibling executable fails.
    pub fn toggle_hud(&mut self, active_peer: Option<&TrayPeerItem>) -> io::Result<()> {
        let _ = self.reap_exited();
        if let Some(tracked) = &self.active_child {
            if tracked.with_hud {
                self.stop_child_gracefully();
            }
            return Ok(());
        }
        self.spawn(active_peer, true)
    }

    /// Stops any tracked `baro-gui` child cleanly and reaps its exit status.
    pub fn stop_child_gracefully(&mut self) {
        let Some(mut tracked) = self.active_child.take() else {
            return;
        };
        if !matches!(tracked.child.try_wait(), Ok(None)) {
            return;
        }
        #[cfg(unix)]
        {
            if let Ok(raw_pid) = i32::try_from(tracked.child.id())
                && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
            let deadline = Instant::now() + GRACEFUL_STOP_TIMEOUT;
            while Instant::now() < deadline {
                if !matches!(tracked.child.try_wait(), Ok(None)) {
                    return;
                }
                thread::sleep(GRACEFUL_STOP_POLL);
            }
        }
        let _ = tracked.child.kill();
        let _ = tracked.child.wait();
    }

    fn spawn(&mut self, active_peer: Option<&TrayPeerItem>, with_hud: bool) -> io::Result<()> {
        let args = build_gui_launch_args(&self.config, active_peer, with_hud);
        let child = spawn_gui_command(&self.gui_bin, &args)?;
        self.active_child = Some(TrackedGuiChild { child, with_hud });
        Ok(())
    }
}

impl Drop for GuiLauncher {
    fn drop(&mut self) {
        self.stop_child_gracefully();
    }
}

// REASON(2026-12-31): Decoupled baro-tray helper launches sibling baro-gui --no-tray on demand.
#[allow(clippy::disallowed_types)]
fn spawn_gui_command(gui_bin: &Path, args: &[String]) -> io::Result<Child> {
    std::process::Command::new(gui_bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[cfg(test)]
mod tests {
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
    fn resolve_gui_binary_uses_sibling_and_rejects_override_symlink() {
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
                gui_bin
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_gui_launch_args_always_passes_no_tray_and_selected_host() {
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
            vec!["--no-tray", "--demo", "--demo-scenario", "agents"]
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
            vec!["--no-tray", "--demo-multi-host"]
        );
    }
}
