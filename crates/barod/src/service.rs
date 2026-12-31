//! Per-user always-on background service definitions and lifecycle management for `barod`.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
#[cfg(any(target_os = "macos", windows))]
use std::time::Instant;

use serde::Serialize;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::client::resolve_barod_binary;

/// Systemd user unit name installed on Linux.
pub const SYSTEMD_UNIT_NAME: &str = "barod.service";
/// Packaged system-wide systemd user unit location installed by `.deb` and `.rpm` bundles.
pub const SYSTEMD_SYSTEM_UNIT_PATH: &str = "/usr/lib/systemd/user/barod.service";
/// `LaunchAgent` label installed on macOS.
pub const LAUNCHD_LABEL: &str = "com.github.mattpjohnston.barod";
/// Task Scheduler per-user logon task name registered on Windows.
pub const WINDOWS_TASK_NAME: &str = r"\Baro\barod";

const START_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Platform service manager backing always-on local `barod`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManagerKind {
    SystemdUser,
    LaunchdAgent,
    WindowsTask,
    Unsupported,
}

impl ServiceManagerKind {
    /// Human-readable label shown across CLI, TUI, and GUI.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SystemdUser => "systemd --user",
            Self::LaunchdAgent => "launchd LaunchAgent",
            Self::WindowsTask => "Task Scheduler",
            Self::Unsupported => "unsupported",
        }
    }

    /// Stable machine-readable identifier for JSON output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SystemdUser => "systemd_user",
            Self::LaunchdAgent => "launchd_agent",
            Self::WindowsTask => "windows_task",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Observed installation and runtime state of the per-user background service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    InstalledRunning,
    InstalledStopped,
    NotInstalled,
    Unavailable,
}

impl ServiceState {
    /// Stable machine-readable identifier for JSON output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstalledRunning => "installed_running",
            Self::InstalledStopped => "installed_stopped",
            Self::NotInstalled => "not_installed",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Snapshot of the local user-level background service status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceStatus {
    pub manager: ServiceManagerKind,
    pub state: ServiceState,
    pub unit_name: String,
    pub definition_path: Option<PathBuf>,
    pub enabled: bool,
    pub daemon_running: bool,
    pub linger_enabled: Option<bool>,
    pub detail: String,
}

impl ServiceStatus {
    /// Returns `true` when the service definition is installed and enabled.
    #[must_use]
    pub const fn is_installed(&self) -> bool {
        matches!(
            self.state,
            ServiceState::InstalledRunning | ServiceState::InstalledStopped
        )
    }

    /// Single-line summary shared by CLI, TUI, and GUI status displays.
    #[must_use]
    pub fn short_label(&self) -> String {
        match self.state {
            ServiceState::InstalledRunning => {
                format!("enabled ({}, running)", self.manager.label())
            }
            ServiceState::InstalledStopped => {
                format!("enabled ({}, stopped)", self.manager.label())
            }
            ServiceState::NotInstalled => String::from("not installed"),
            ServiceState::Unavailable => format!("unavailable ({})", self.manager.label()),
        }
    }
}

/// Structured result returned by [`install`] and [`uninstall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceActionReport {
    pub action: &'static str,
    pub changed: bool,
    pub status: ServiceStatus,
    pub note: Option<String>,
}

/// Snapshot of a file prior to an atomic replacement, supporting clean rollback on error.
#[derive(Debug)]
pub struct FileBackup {
    path: PathBuf,
    previous: Option<Vec<u8>>,
    #[cfg(unix)]
    previous_mode: Option<u32>,
    committed: bool,
}

impl FileBackup {
    /// Marks the replacement successful so dropping this guard keeps the new file.
    pub fn commit(mut self) {
        self.committed = true;
    }

    /// Restores the previous file contents (or removes the newly created file).
    pub fn restore(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        if let Some(ref bytes) = self.previous {
            let _ = fs::write(&self.path, bytes);
            #[cfg(unix)]
            if let Some(mode) = self.previous_mode {
                let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(mode));
            }
        } else {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for FileBackup {
    fn drop(&mut self) {
        if !self.committed {
            self.restore();
        }
    }
}

/// Rejects symlinks at `path` (non-existent paths pass).
///
/// # Errors
/// Returns `ErrorKind::InvalidInput` if `path` is a symlink, or any unexpected metadata error.
pub fn reject_if_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("refusing symlink path '{}'", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Atomically writes UTF-8 text to `path` after rejecting symlinks, returning a rollback guard.
///
/// # Errors
/// Returns an `io::Error` if `path` or its parent is a symlink or if writing/renaming fails.
pub fn write_text_atomic_checked(
    path: &Path,
    content: &str,
    unix_mode: u32,
) -> io::Result<FileBackup> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        reject_if_symlink(parent)?;
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    reject_if_symlink(path)?;

    let (previous, previous_mode) = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let bytes = fs::read(path)?;
            #[cfg(unix)]
            let mode = Some(meta.permissions().mode() & 0o777);
            #[cfg(not(unix))]
            let mode: Option<u32> = None;
            (Some(bytes), mode)
        }
        Ok(_) => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "service definition target is not a regular file: '{}'",
                    path.display()
                ),
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => (None, None),
        Err(err) => return Err(err),
    };
    #[cfg(not(unix))]
    let _ = (previous_mode, unix_mode);

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("barod.service");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(unix_mode))?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(FileBackup {
        path: path.to_path_buf(),
        previous,
        #[cfg(unix)]
        previous_mode,
        committed: false,
    })
}

/// Validates and converts an executable or log path to an absolute UTF-8 string without control chars.
fn validate_service_path_str(path: &Path) -> io::Result<String> {
    let raw = path
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path must be valid UTF-8"))?;
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path must be non-empty and free of control characters",
        ));
    }
    // Preserve POSIX absolute paths verbatim when systemd/launchd renderers are called on Windows.
    if raw.starts_with('/') {
        return Ok(raw.to_owned());
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::absolute(path)?
    };
    let abs_str = abs.to_str().ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidInput, "resolved path must be valid UTF-8")
    })?;
    Ok(abs_str.to_owned())
}

/// Escapes one `ExecStart=` argument for systemd unit syntax.
#[must_use]
pub fn escape_systemd_exec_arg(raw: &str) -> String {
    let simple = !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b':' | b'+' | b'-')
        });
    if simple {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("$$"),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Escapes text for XML elements (macOS `LaunchAgent` plist and Windows Task Scheduler XML).
#[must_use]
pub fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Renders the Linux `systemd --user` unit file for `exec_path`.
///
/// # Errors
/// Returns `ErrorKind::InvalidInput` if `exec_path` contains control chars or invalid UTF-8.
pub fn render_systemd_unit(exec_path: &Path) -> io::Result<String> {
    let abs = validate_service_path_str(exec_path)?;
    let escaped = escape_systemd_exec_arg(&abs);
    Ok(format!(
        "[Unit]\n\
         Description=Baro local system telemetry daemon\n\
         Documentation=https://github.com/mattpjohnston/baro\n\
         After=default.target\n\
         StartLimitIntervalSec=60\n\
         StartLimitBurst=5\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={escaped}\n\
         Restart=on-failure\n\
         RestartSec=2s\n\
         TimeoutStopSec=15s\n\
         KillMode=process\n\
         NoNewPrivileges=yes\n\
         UMask=0077\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    ))
}

/// Renders the macOS `launchd` `LaunchAgent` plist for `exec_path` and `log_path`.
///
/// # Errors
/// Returns `ErrorKind::InvalidInput` if either path contains control chars or invalid UTF-8.
pub fn render_launchd_plist(exec_path: &Path, log_path: &Path) -> io::Result<String> {
    let exec_xml = escape_xml(&validate_service_path_str(exec_path)?);
    let log_xml = escape_xml(&validate_service_path_str(log_path)?);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LAUNCHD_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{exec_xml}</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>KeepAlive</key>\n\
         \t<dict>\n\
         \t\t<key>SuccessfulExit</key>\n\
         \t\t<false/>\n\
         \t</dict>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Background</string>\n\
         \t<key>ThrottleInterval</key>\n\
         \t<integer>5</integer>\n\
         \t<key>ExitTimeOut</key>\n\
         \t<integer>15</integer>\n\
         \t<key>StandardErrorPath</key>\n\
         \t<string>{log_xml}</string>\n\
         </dict>\n\
         </plist>\n"
    ))
}

/// Renders the Windows Task Scheduler per-user logon task XML (`LogonTrigger`, `LeastPrivilege`).
///
/// # Errors
/// Returns `ErrorKind::InvalidInput` if `exec_path`, `args`, or `user_id` contains control chars or invalid UTF-8.
pub fn render_windows_task_xml(
    exec_path: &Path,
    args: Option<&str>,
    user_id: Option<&str>,
) -> io::Result<String> {
    let raw_exec = exec_path
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path must be valid UTF-8"))?;
    if raw_exec.is_empty() || raw_exec.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path must be non-empty and free of control characters",
        ));
    }
    let exec_xml = escape_xml(raw_exec);
    let args_line = match args.filter(|s| !s.is_empty()) {
        Some(a) => {
            if a.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "task arguments must be free of control characters",
                ));
            }
            format!("      <Arguments>{}</Arguments>\n", escape_xml(a))
        }
        None => String::new(),
    };
    let (trigger_user_line, principal_user_line) =
        match user_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(uid) => {
                if uid.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "task user id must be free of control characters",
                    ));
                }
                let escaped = escape_xml(uid);
                (
                    format!("      <UserId>{escaped}</UserId>\n"),
                    format!("      <UserId>{escaped}</UserId>\n"),
                )
            }
            None => (String::new(), String::new()),
        };
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Baro local system telemetry daemon</Description>
    <URI>{WINDOWS_TASK_NAME}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
{trigger_user_line}    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
{principal_user_line}      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exec_xml}</Command>
{args_line}    </Exec>
  </Actions>
</Task>
"#
    ))
}

/// Validates and stabilizes a resolved `barod` executable path for persistent service registration.
///
/// Rejects ephemeral `AppImage` mount paths and avoids pinning Homebrew `/Cellar/<version>/` paths.
///
/// # Errors
/// Returns `ErrorKind::Unsupported` if running from an ephemeral `AppImage` mount.
pub fn stabilize_service_exec_path(
    candidate: &Path,
    canonical: Option<&Path>,
    in_appimage_env: bool,
) -> io::Result<PathBuf> {
    let cand_str = candidate.to_string_lossy();
    let canon_str = canonical.map(|p| p.to_string_lossy());
    if in_appimage_env
        || cand_str.contains("/.mount_")
        || canon_str.as_ref().is_some_and(|s| s.contains("/.mount_"))
    {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "cannot register an ephemeral AppImage mount path as a background service; install via .deb, .rpm, Homebrew, or install.sh first",
        ));
    }
    if let Some(canon) = canonical
        && let Some((prefix, _rest)) = canon.to_string_lossy().split_once("/Cellar/")
    {
        if candidate.is_absolute() && !cand_str.contains("/Cellar/") {
            return Ok(candidate.to_path_buf());
        }
        let bin_name = canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("barod");
        let opt_bin = PathBuf::from(prefix).join("opt/baro/bin").join(bin_name);
        if opt_bin.is_file() {
            return Ok(opt_bin);
        }
        let brew_bin = PathBuf::from(prefix).join("bin").join(bin_name);
        if brew_bin.is_file() {
            return Ok(brew_bin);
        }
        return Ok(candidate.to_path_buf());
    }
    Ok(canonical.unwrap_or(candidate).to_path_buf())
}

/// Resolves the active `barod` executable path for service registration and verifies it is a regular file.
///
/// # Errors
/// Returns an `io::Error` if the binary cannot be found, is not a regular file, or runs from an `AppImage`.
pub fn resolve_service_barod_binary() -> io::Result<PathBuf> {
    let candidate = resolve_barod_binary();
    if !candidate.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("could not locate barod binary at '{}'", candidate.display()),
        ));
    }
    let in_appimage = std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty())
        || std::env::var_os("APPDIR").is_some_and(|v| !v.is_empty());
    let canonical = fs::canonicalize(&candidate).ok();
    stabilize_service_exec_path(&candidate, canonical.as_deref(), in_appimage)
}

/// Renders the current platform's service definition for `exec_path` (`baro server install --print`).
///
/// # Errors
/// Returns an `io::Error` if `exec_path` is invalid for the platform definition format.
pub fn render_service_definition(exec_path: &Path) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        render_systemd_unit(exec_path)
    }
    #[cfg(target_os = "macos")]
    {
        render_launchd_plist(exec_path, &macos_log_path())
    }
    #[cfg(windows)]
    {
        let (cmd, args) = windows_task_command(exec_path);
        let user = windows::resolve_windows_user_id()
            .unwrap_or_else(|_| String::from(r"%USERDOMAIN%\%USERNAME%"));
        render_windows_task_xml(&cmd, args, Some(&user))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = exec_path;
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "background service definitions are unsupported on this platform",
        ))
    }
}

/// Queries the current platform's user-level background service status.
#[must_use]
pub fn status() -> ServiceStatus {
    #[cfg(target_os = "linux")]
    {
        linux::status()
    }
    #[cfg(target_os = "macos")]
    {
        macos::status()
    }
    #[cfg(windows)]
    {
        windows::status()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        ServiceStatus {
            manager: ServiceManagerKind::Unsupported,
            state: ServiceState::Unavailable,
            unit_name: String::from("barod"),
            definition_path: None,
            enabled: false,
            daemon_running: crate::settings::active().is_ok(),
            linger_enabled: None,
            detail: String::from("Background service integration is unsupported on this OS."),
        }
    }
}

/// Installs, enables, and starts the per-user `barod` background service.
///
/// # Errors
/// Returns an `io::Error` if the service manager is unavailable, configuration is invalid, or activation fails.
pub fn install() -> io::Result<ServiceActionReport> {
    #[cfg(target_os = "linux")]
    {
        linux::install()
    }
    #[cfg(target_os = "macos")]
    {
        macos::install()
    }
    #[cfg(windows)]
    {
        windows::install()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "background service installation is unsupported on this OS",
        ))
    }
}

/// Disables, stops, and removes the per-user `barod` background service definition.
///
/// # Errors
/// Returns an `io::Error` if disabling or removing the service fails.
pub fn uninstall() -> io::Result<ServiceActionReport> {
    #[cfg(target_os = "linux")]
    {
        linux::uninstall()
    }
    #[cfg(target_os = "macos")]
    {
        macos::uninstall()
    }
    #[cfg(windows)]
    {
        windows::uninstall()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "background service removal is unsupported on this OS",
        ))
    }
}

/// Starts the supervised service when installed and enabled; returns `None` otherwise.
pub(crate) fn try_start_via_service() -> Option<io::Result<()>> {
    #[cfg(target_os = "linux")]
    {
        linux::try_control_via_service("start")
    }
    #[cfg(target_os = "macos")]
    {
        macos::try_start_via_service()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Restarts the supervised service when installed and enabled; returns `None` otherwise.
pub(crate) fn try_restart_via_service() -> Option<io::Result<()>> {
    #[cfg(target_os = "linux")]
    {
        linux::try_control_via_service("restart")
    }
    #[cfg(target_os = "macos")]
    {
        macos::try_restart_via_service()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[cfg(any(target_os = "macos", windows))]
fn wait_for_daemon_active(timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if crate::settings::active().is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "service started but local barod did not become reachable within 5s",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
// REASON(2026-12-31): Per-user service lifecycle invokes native OS service controllers strictly inside barod.
#[allow(clippy::disallowed_types)]
fn run_service_cmd(program: &str, args: &[&str]) -> io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(args).stdin(std::process::Stdio::null()).output()
}

#[cfg(target_os = "macos")]
fn macos_log_path() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    home.join("Library/Logs/Baro/barod.log")
}

#[cfg(windows)]
fn windows_task_command(barod_exec: &Path) -> (PathBuf, Option<&'static str>) {
    if let Some(dir) = barod_exec.parent() {
        let gui = dir.join("baro-gui.exe");
        if gui.is_file() {
            return (gui, Some("--ensure-daemon"));
        }
    }
    (barod_exec.to_path_buf(), None)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::io::{self, ErrorKind};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::{
        FileBackup, START_WAIT_TIMEOUT, SYSTEMD_SYSTEM_UNIT_PATH, SYSTEMD_UNIT_NAME,
        ServiceActionReport, ServiceManagerKind, ServiceState, ServiceStatus, reject_if_symlink,
        render_systemd_unit, resolve_service_barod_binary, run_service_cmd,
        write_text_atomic_checked,
    };

    fn user_unit_path() -> Option<PathBuf> {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Some(
                PathBuf::from(xdg)
                    .join("systemd/user")
                    .join(SYSTEMD_UNIT_NAME),
            );
        }
        std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| {
            PathBuf::from(h)
                .join(".config/systemd/user")
                .join(SYSTEMD_UNIT_NAME)
        })
    }

    fn check_linger_enabled() -> Option<bool> {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .ok()?;
        if user.is_empty() || user.contains('/') || user.contains('\0') {
            return None;
        }
        Some(Path::new("/var/lib/systemd/linger").join(user).is_file())
    }

    fn systemctl_user_available() -> bool {
        run_service_cmd("systemctl", &["--user", "show-environment"])
            .is_ok_and(|out| out.status.success())
    }

    fn active_unit_path() -> Option<PathBuf> {
        if let Some(user) = user_unit_path()
            && user.exists()
        {
            return Some(user);
        }
        let sys = PathBuf::from(SYSTEMD_SYSTEM_UNIT_PATH);
        sys.exists().then_some(sys)
    }

    pub(super) fn status() -> ServiceStatus {
        let daemon_running = crate::settings::active().is_ok();
        let linger_enabled = check_linger_enabled();
        let def_path = active_unit_path();
        if !systemctl_user_available() {
            return ServiceStatus {
                manager: ServiceManagerKind::SystemdUser,
                state: ServiceState::Unavailable,
                unit_name: String::from(SYSTEMD_UNIT_NAME),
                definition_path: def_path,
                enabled: false,
                daemon_running,
                linger_enabled,
                detail: String::from("systemd user session bus is unavailable."),
            };
        }
        let enabled_out =
            run_service_cmd("systemctl", &["--user", "is-enabled", SYSTEMD_UNIT_NAME]);
        let enabled_txt = enabled_out
            .as_ref()
            .ok()
            .map_or_default(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        let enabled = matches!(
            enabled_txt.as_str(),
            "enabled" | "enabled-runtime" | "static"
        );
        let active_out = run_service_cmd("systemctl", &["--user", "is-active", SYSTEMD_UNIT_NAME]);
        let unit_active = active_out.is_ok_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "active"
        });
        let (state, detail) = if enabled && unit_active {
            (
                ServiceState::InstalledRunning,
                String::from("systemd user unit enabled and active."),
            )
        } else if enabled {
            (
                ServiceState::InstalledStopped,
                String::from("systemd user unit enabled (currently stopped)."),
            )
        } else {
            (
                ServiceState::NotInstalled,
                String::from("systemd user service is not enabled."),
            )
        };
        ServiceStatus {
            manager: ServiceManagerKind::SystemdUser,
            state,
            unit_name: String::from(SYSTEMD_UNIT_NAME),
            definition_path: def_path,
            enabled,
            daemon_running,
            linger_enabled,
            detail,
        }
    }

    fn is_unit_active() -> bool {
        run_service_cmd("systemctl", &["--user", "is-active", SYSTEMD_UNIT_NAME]).is_ok_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "active"
        })
    }

    fn wait_for_unit_and_daemon(timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if is_unit_active() && crate::settings::active().is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "systemd unit did not become active and reachable within 5s",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn run_systemctl_checked(args: &[&str]) -> io::Result<()> {
        let out = run_service_cmd("systemctl", args)?;
        if out.status.success() {
            return Ok(());
        }
        Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }

    pub(super) fn try_control_via_service(verb: &str) -> Option<io::Result<()>> {
        let cur = status();
        if !cur.enabled || cur.manager != ServiceManagerKind::SystemdUser {
            return None;
        }
        let unit_active = is_unit_active();
        if !unit_active && crate::settings::active().is_ok() {
            // Stop an unmanaged ad-hoc daemon on the default socket so the unit does not hit AddrInUse.
            if let Err(err) =
                crate::client::stop_local_daemon(&crate::server::default_socket_path())
            {
                return Some(Err(err));
            }
        }
        if let Err(err) = run_systemctl_checked(&["--user", verb, SYSTEMD_UNIT_NAME]) {
            return Some(Err(io::Error::other(format!(
                "systemctl --user {verb} {SYSTEMD_UNIT_NAME} failed: {err}"
            ))));
        }
        Some(wait_for_unit_and_daemon(START_WAIT_TIMEOUT))
    }

    fn prepare_linux_unit_backup(exec: &Path, user_path: &Path) -> io::Result<Option<FileBackup>> {
        let sys_unit = Path::new(SYSTEMD_SYSTEM_UNIT_PATH);
        let use_system_unit = exec == Path::new("/usr/bin/barod") && sys_unit.is_file();
        if use_system_unit {
            reject_if_symlink(user_path)?;
            if user_path.exists() {
                let prev = fs::read(user_path)?;
                let mode = fs::metadata(user_path)?.permissions().mode() & 0o777;
                fs::remove_file(user_path)?;
                Ok(Some(FileBackup {
                    path: user_path.to_path_buf(),
                    previous: Some(prev),
                    previous_mode: Some(mode),
                    committed: false,
                }))
            } else {
                Ok(None)
            }
        } else {
            let unit_text = render_systemd_unit(exec)?;
            Ok(Some(write_text_atomic_checked(
                user_path, &unit_text, 0o644,
            )?))
        }
    }

    fn rollback_linux_install(
        backup: Option<FileBackup>,
        was_enabled: bool,
        was_unit_active: bool,
        had_adhoc_daemon: bool,
    ) {
        if !was_enabled {
            let _ = run_service_cmd(
                "systemctl",
                &["--user", "disable", "--now", SYSTEMD_UNIT_NAME],
            );
        }
        if let Some(mut guard) = backup {
            guard.restore();
        }
        let _ = run_service_cmd("systemctl", &["--user", "daemon-reload"]);
        if was_unit_active {
            let _ = run_service_cmd("systemctl", &["--user", "start", SYSTEMD_UNIT_NAME]);
        } else if had_adhoc_daemon {
            let _ = crate::client::ensure_local_daemon(&crate::server::default_socket_path(), true);
        }
    }

    pub(super) fn install() -> io::Result<ServiceActionReport> {
        let _ = crate::settings::load(&crate::settings::default_path())?;
        let exec = resolve_service_barod_binary()?;
        let env_check = run_service_cmd("systemctl", &["--user", "show-environment"])
            .map_err(|e| io::Error::other(format!("systemctl unavailable: {e}")))?;
        if !env_check.status.success() {
            let stderr = String::from_utf8_lossy(&env_check.stderr).trim().to_owned();
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                format!("systemd user session bus unavailable: {stderr}"),
            ));
        }

        let user_path = user_unit_path().ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                "cannot resolve systemd user unit directory (XDG_CONFIG_HOME/HOME unset)",
            )
        })?;
        let before = status();
        let was_enabled = before.enabled;
        let was_unit_active = before.state == ServiceState::InstalledRunning;
        let had_adhoc_daemon = !was_unit_active && crate::settings::active().is_ok();
        let backup = prepare_linux_unit_backup(&exec, &user_path)?;

        let activate = (|| -> io::Result<()> {
            run_systemctl_checked(&["--user", "daemon-reload"])?;
            if was_unit_active {
                run_systemctl_checked(&["--user", "enable", SYSTEMD_UNIT_NAME])?;
                run_systemctl_checked(&["--user", "restart", SYSTEMD_UNIT_NAME])?;
            } else {
                if had_adhoc_daemon {
                    crate::client::stop_local_daemon(&crate::server::default_socket_path())?;
                }
                run_systemctl_checked(&["--user", "enable", "--now", SYSTEMD_UNIT_NAME])?;
            }
            wait_for_unit_and_daemon(START_WAIT_TIMEOUT)
        })();

        if let Err(err) = activate {
            rollback_linux_install(backup, was_enabled, was_unit_active, had_adhoc_daemon);
            return Err(err);
        }
        if let Some(guard) = backup {
            guard.commit();
        }
        let after = status();
        let note = (after.linger_enabled == Some(false)).then(|| {
            String::from(
                "For continuous collection while logged out, run: loginctl enable-linger \"$USER\"",
            )
        });
        Ok(ServiceActionReport {
            action: "install",
            changed: true,
            status: after,
            note,
        })
    }

    pub(super) fn uninstall() -> io::Result<ServiceActionReport> {
        let before = status();
        let user_path = user_unit_path();
        let user_file_existed = match user_path.as_ref() {
            Some(p) => {
                reject_if_symlink(p)?;
                p.exists()
            }
            None => false,
        };
        let had_service = before.enabled || user_file_existed;
        let mut changed = had_service;
        if had_service && systemctl_user_available() {
            let out = run_service_cmd(
                "systemctl",
                &["--user", "disable", "--now", SYSTEMD_UNIT_NAME],
            )?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
                let missing = stderr.contains("not exist")
                    || stderr.contains("not loaded")
                    || stderr.contains("no such file");
                if !missing {
                    return Err(io::Error::other(
                        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                    ));
                }
            }
        }
        if let Some(ref p) = user_path
            && p.exists()
        {
            fs::remove_file(p)?;
            changed = true;
        }
        if had_service && systemctl_user_available() {
            let _ = run_service_cmd("systemctl", &["--user", "daemon-reload"]);
        }
        if had_service && crate::settings::active().is_ok() {
            crate::client::stop_local_daemon(&crate::server::default_socket_path())?;
            changed = true;
        }
        Ok(ServiceActionReport {
            action: "uninstall",
            changed,
            status: status(),
            note: None,
        })
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::fs;
    use std::io::{self, ErrorKind};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::{
        LAUNCHD_LABEL, START_WAIT_TIMEOUT, ServiceActionReport, ServiceManagerKind, ServiceState,
        ServiceStatus, macos_log_path, reject_if_symlink, render_launchd_plist,
        resolve_service_barod_binary, run_service_cmd, wait_for_daemon_active,
        write_text_atomic_checked,
    };

    fn plist_path() -> Option<PathBuf> {
        std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| {
            PathBuf::from(h)
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist"))
        })
    }

    fn domain() -> String {
        format!("gui/{}", rustix::process::getuid().as_raw())
    }

    fn service_target() -> String {
        format!("{}/{LAUNCHD_LABEL}", domain())
    }

    pub(super) fn status() -> ServiceStatus {
        let daemon_running = crate::settings::active().is_ok();
        let def_path = plist_path();
        let exists = def_path.as_ref().is_some_and(|p| p.is_file());
        let target = service_target();
        let loaded =
            run_service_cmd("launchctl", &["print", &target]).is_ok_and(|out| out.status.success());
        let (state, detail) = if exists && loaded && daemon_running {
            (
                ServiceState::InstalledRunning,
                String::from("launchd LaunchAgent loaded."),
            )
        } else if exists && loaded {
            (
                ServiceState::InstalledStopped,
                String::from("launchd LaunchAgent loaded (daemon not reachable)."),
            )
        } else if exists {
            (
                ServiceState::InstalledStopped,
                String::from("launchd LaunchAgent plist installed (not loaded)."),
            )
        } else {
            (
                ServiceState::NotInstalled,
                String::from("launchd LaunchAgent is not installed."),
            )
        };
        ServiceStatus {
            manager: ServiceManagerKind::LaunchdAgent,
            state,
            unit_name: String::from(LAUNCHD_LABEL),
            definition_path: def_path,
            enabled: exists,
            daemon_running,
            linger_enabled: None,
            detail,
        }
    }

    fn wait_for_unloaded(target: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let loaded = run_service_cmd("launchctl", &["print", target])
                .is_ok_and(|out| out.status.success());
            if !loaded {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn job_has_pid(target: &str) -> bool {
        run_service_cmd("launchctl", &["print", target]).is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("pid = ")
        })
    }

    fn control_via_launchd(restart: bool) -> Option<io::Result<()>> {
        let cur = status();
        if !cur.enabled {
            return None;
        }
        let target = service_target();
        let loaded =
            run_service_cmd("launchctl", &["print", &target]).is_ok_and(|out| out.status.success());
        if !loaded {
            return None;
        }
        if !job_has_pid(&target)
            && crate::settings::active().is_ok()
            && let Err(err) =
                crate::client::stop_local_daemon(&crate::server::default_socket_path())
        {
            return Some(Err(err));
        }
        let prev_instance = if restart {
            crate::client::probe_endpoints(&[baro_core::hosts::Endpoint::Unix(
                crate::server::default_socket_path(),
            )])
            .ok()
            .and_then(|p| p.instance_id)
        } else {
            None
        };
        let args: &[&str] = if restart {
            &["kickstart", "-k", &target]
        } else {
            &["kickstart", &target]
        };
        let out = match run_service_cmd("launchctl", args) {
            Ok(o) => o,
            Err(err) => return Some(Err(err)),
        };
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Some(Err(io::Error::other(format!(
                "launchctl kickstart failed: {msg}"
            ))));
        }
        if let Some(prev) = prev_instance {
            let deadline = Instant::now() + START_WAIT_TIMEOUT;
            loop {
                if let Ok(p) = crate::client::probe_endpoints(&[baro_core::hosts::Endpoint::Unix(
                    crate::server::default_socket_path(),
                )]) && p.instance_id != Some(prev)
                {
                    return Some(Ok(()));
                }
                if Instant::now() >= deadline {
                    return Some(Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "restarted launchd job did not come up with a new instance within 5s",
                    )));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Some(wait_for_daemon_active(START_WAIT_TIMEOUT))
    }

    pub(super) fn try_start_via_service() -> Option<io::Result<()>> {
        control_via_launchd(false)
    }

    pub(super) fn try_restart_via_service() -> Option<io::Result<()>> {
        control_via_launchd(true)
    }

    pub(super) fn install() -> io::Result<ServiceActionReport> {
        let _ = crate::settings::load(&crate::settings::default_path())?;
        let exec = resolve_service_barod_binary()?;
        let path = plist_path().ok_or_else(|| {
            io::Error::new(ErrorKind::NotFound, "HOME environment variable is unset")
        })?;
        let log_path = macos_log_path();
        if let Some(log_dir) = log_path.parent() {
            reject_if_symlink(log_dir)?;
            fs::create_dir_all(log_dir)?;
            fs::set_permissions(log_dir, fs::Permissions::from_mode(0o700))?;
        }
        let before = status();
        let had_adhoc_daemon =
            before.state != ServiceState::InstalledRunning && crate::settings::active().is_ok();
        let content = render_launchd_plist(&exec, &log_path)?;
        let mut backup = write_text_atomic_checked(&path, &content, 0o644)?;
        let dom = domain();
        let target = service_target();
        let plist_str = path.to_str().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "LaunchAgent path must be UTF-8")
        })?;

        let activate = (|| -> io::Result<()> {
            let _ = run_service_cmd("launchctl", &["bootout", &target]);
            wait_for_unloaded(&target, Duration::from_secs(1));
            if had_adhoc_daemon {
                crate::client::stop_local_daemon(&crate::server::default_socket_path())?;
            }
            let _ = run_service_cmd("launchctl", &["enable", &target]);
            let boot = run_service_cmd("launchctl", &["bootstrap", &dom, plist_str])?;
            if !boot.status.success() {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&boot.stderr).trim().to_owned(),
                ));
            }
            wait_for_daemon_active(START_WAIT_TIMEOUT)
        })();

        if let Err(err) = activate {
            let _ = run_service_cmd("launchctl", &["bootout", &target]);
            wait_for_unloaded(&target, Duration::from_secs(1));
            backup.restore();
            if before.enabled && before.state == ServiceState::InstalledRunning {
                let _ = run_service_cmd("launchctl", &["bootstrap", &dom, plist_str]);
            } else if had_adhoc_daemon {
                let _ =
                    crate::client::ensure_local_daemon(&crate::server::default_socket_path(), true);
            }
            return Err(err);
        }
        backup.commit();
        Ok(ServiceActionReport {
            action: "install",
            changed: true,
            status: status(),
            note: None,
        })
    }

    pub(super) fn uninstall() -> io::Result<ServiceActionReport> {
        let target = service_target();
        let path = plist_path();
        let file_existed = match path.as_ref() {
            Some(p) => {
                reject_if_symlink(p)?;
                p.exists()
            }
            None => false,
        };
        let loaded =
            run_service_cmd("launchctl", &["print", &target]).is_ok_and(|out| out.status.success());
        let had_service = file_existed || loaded;
        if loaded {
            let _ = run_service_cmd("launchctl", &["bootout", &target]);
        }
        let mut changed = had_service;
        if let Some(ref p) = path
            && p.exists()
        {
            fs::remove_file(p)?;
            changed = true;
        }
        if had_service && crate::settings::active().is_ok() {
            crate::client::stop_local_daemon(&crate::server::default_socket_path())?;
            changed = true;
        }
        Ok(ServiceActionReport {
            action: "uninstall",
            changed,
            status: status(),
            note: None,
        })
    }
}

#[cfg(windows)]
mod windows {
    use std::fs;
    use std::io::{self, ErrorKind};
    use std::sync::atomic::Ordering;

    use super::{
        START_WAIT_TIMEOUT, ServiceActionReport, ServiceManagerKind, ServiceState, ServiceStatus,
        TMP_SEQ, WINDOWS_TASK_NAME, reject_if_symlink, render_windows_task_xml,
        resolve_service_barod_binary, run_service_cmd, wait_for_daemon_active,
        windows_task_command,
    };

    fn encode_utf16le_bom(text: &str) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(2 + text.len() * 2);
        bytes.extend_from_slice(&[0xFF, 0xFE]);
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    pub(super) fn status() -> ServiceStatus {
        let daemon_running = crate::settings::active().is_ok();
        let out = run_service_cmd("schtasks", &["/Query", "/TN", WINDOWS_TASK_NAME]);
        let (state, enabled, detail) = match out {
            Ok(o) if o.status.success() => (
                if daemon_running {
                    ServiceState::InstalledRunning
                } else {
                    ServiceState::InstalledStopped
                },
                true,
                String::from("Windows logon task registered."),
            ),
            Ok(_) => (
                ServiceState::NotInstalled,
                false,
                String::from("Windows logon task is not registered."),
            ),
            Err(err) => (
                ServiceState::Unavailable,
                false,
                format!("Task Scheduler unavailable: {err}"),
            ),
        };
        ServiceStatus {
            manager: ServiceManagerKind::WindowsTask,
            state,
            unit_name: String::from(WINDOWS_TASK_NAME),
            definition_path: None,
            enabled,
            daemon_running,
            linger_enabled: None,
            detail,
        }
    }

    pub(super) fn resolve_windows_user_id() -> io::Result<String> {
        let user = std::env::var("USERNAME").map_err(|_| {
            io::Error::new(
                ErrorKind::NotFound,
                "USERNAME environment variable is unset",
            )
        })?;
        let trimmed = user.trim();
        if trimmed.is_empty() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "USERNAME environment variable is empty",
            ));
        }
        if let Ok(domain) = std::env::var("USERDOMAIN")
            && !domain.trim().is_empty()
        {
            return Ok(format!("{}\\{trimmed}", domain.trim()));
        }
        Ok(trimmed.to_owned())
    }

    pub(super) fn install() -> io::Result<ServiceActionReport> {
        let _ = crate::settings::load(&crate::settings::default_path())?;
        let exec = resolve_service_barod_binary()?;
        let (cmd, args) = windows_task_command(&exec);
        let user_id = resolve_windows_user_id()?;
        let xml = render_windows_task_xml(&cmd, args, Some(&user_id))?;
        let utf16_xml = xml.replacen("encoding=\"UTF-8\"", "encoding=\"UTF-16\"", 1);
        let dir = crate::client::config_dir();
        fs::create_dir_all(&dir)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_xml = dir.join(format!("barod-task-{}-{seq}.xml", std::process::id()));
        reject_if_symlink(&tmp_xml)?;
        fs::write(&tmp_xml, encode_utf16le_bom(&utf16_xml))?;
        let xml_str = tmp_xml.to_str().ok_or_else(|| {
            let _ = fs::remove_file(&tmp_xml);
            io::Error::new(ErrorKind::InvalidInput, "task XML path must be UTF-8")
        })?;
        let create = run_service_cmd(
            "schtasks",
            &["/Create", "/TN", WINDOWS_TASK_NAME, "/XML", xml_str, "/F"],
        );
        let _ = fs::remove_file(&tmp_xml);
        let out = create?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        crate::client::ensure_local_daemon(&crate::server::default_socket_path(), true)?;
        wait_for_daemon_active(START_WAIT_TIMEOUT)?;
        Ok(ServiceActionReport {
            action: "install",
            changed: true,
            status: status(),
            note: None,
        })
    }

    pub(super) fn uninstall() -> io::Result<ServiceActionReport> {
        let before = status();
        let had_task = before.enabled;
        let mut changed = had_task;
        if had_task {
            let del = run_service_cmd("schtasks", &["/Delete", "/TN", WINDOWS_TASK_NAME, "/F"])?;
            if !del.status.success() {
                let stderr = String::from_utf8_lossy(&del.stderr).trim().to_owned();
                let lower = stderr.to_lowercase();
                let missing = lower.contains("cannot find") || lower.contains("does not exist");
                if !missing {
                    return Err(io::Error::other(format!(
                        "schtasks /Delete {WINDOWS_TASK_NAME} failed: {stderr}"
                    )));
                }
                changed = false;
            }
        }
        if changed && crate::settings::active().is_ok() {
            crate::client::stop_local_daemon(&crate::server::default_socket_path())?;
        }
        Ok(ServiceActionReport {
            action: "uninstall",
            changed,
            status: status(),
            note: None,
        })
    }
}
