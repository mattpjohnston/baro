//! Per-user local daemon settings. Remote peer selection never changes this target.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use baro_core::hosts::Endpoint;
use baro_core::settings::DaemonSettings;

use crate::client::{
    config_dir, ensure_local_daemon, lock_config, probe_endpoints, save_config, stop_local_daemon,
};
use crate::server::default_socket_path;

#[must_use]
pub fn default_path() -> PathBuf {
    config_dir().join("daemon.json")
}

/// # Errors
/// Reports unreadable or malformed settings without substituting defaults.
pub fn load(path: &Path) -> io::Result<DaemonSettings> {
    crate::client::load_config(path)
}

fn check_current(path: &Path, expected: DaemonSettings) -> io::Result<fs::File> {
    let lock = lock_config(path, "lock")?;
    if load(path)? != expected {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "daemon settings changed in another client, reload before continuing",
        ));
    }
    Ok(lock)
}

/// # Errors
/// Returns an `InvalidInput` error if `updated` exceeds write limits, a conflict if another
/// editor changed the file, or an I/O error.
pub fn save(path: &Path, expected: DaemonSettings, updated: DaemonSettings) -> io::Result<()> {
    updated
        .validate_write()
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    let _lock = check_current(path, expected)?;
    save_config(path, &updated)
}

/// Reads the local daemon without starting it or falling back to a collector.
///
/// # Errors
/// Reports an unavailable daemon or invalid response.
pub fn active() -> io::Result<DaemonSettings> {
    #[cfg(unix)]
    let endpoint = Endpoint::Unix(default_socket_path());
    #[cfg(not(unix))]
    let endpoint = Endpoint::parse(&format!("tcp://{}", crate::server::default_tcp_addr()))
        .map_err(io::Error::other)?;
    let probe = probe_endpoints(&[endpoint]).map_err(io::Error::other)?;
    DaemonSettings::new(probe.tick_ms, probe.history_capacity)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Starts the local daemon if needed and reports its actual settings.
///
/// # Errors
/// Reports a stale settings file, startup failure or an unavailable daemon.
pub fn start(expected: DaemonSettings) -> io::Result<DaemonSettings> {
    let _lock = check_current(&default_path(), expected)?;
    if let Some(res) = crate::service::try_start_via_service() {
        res?;
    } else {
        ensure_local_daemon(&default_socket_path(), true)?;
    }
    active()
}

/// Stops only the default local daemon, discarding its in-memory history.
///
/// # Errors
/// Reports a competing edit or a failure to confirm shutdown.
pub fn stop() -> io::Result<()> {
    let _lock = lock_config(&default_path(), "lock")?;
    stop_local_daemon(&default_socket_path()).map(|_| ())
}

/// Restarts only the default local daemon, discarding its in-memory history.
///
/// # Errors
/// Reports stale settings, a stopped daemon, startup failure or different live values.
pub fn restart(expected: DaemonSettings) -> io::Result<DaemonSettings> {
    let _lock = check_current(&default_path(), expected)?;
    let socket = default_socket_path();
    active()?;
    if let Some(res) = crate::service::try_restart_via_service() {
        res?;
    } else {
        stop_local_daemon(&socket)?;
        ensure_local_daemon(&socket, true)
            .map_err(|e| io::Error::other(format!("daemon stopped but could not restart: {e}")))?;
    }
    let observed = active()?;
    if observed != expected {
        return Err(io::Error::other(
            "restarted daemon did not apply the saved settings",
        ));
    }
    Ok(observed)
}
