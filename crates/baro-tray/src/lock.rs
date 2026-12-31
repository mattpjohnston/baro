//! Single-instance advisory lock guarding `baro-tray` and suppressing duplicate `baro-gui` trays.

use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[cfg(not(unix))]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Environment variable overriding the default `baro-tray` single-instance lockfile path.
pub const TRAY_LOCK_ENV: &str = "BARO_TRAY_LOCK_PATH";

const LOCK_ACQUIRE_RETRIES: u8 = 3;
const LOCK_ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(15);

/// Errors returned when acquiring [`TrayInstanceLock`].
#[derive(Debug)]
pub enum TrayLockError {
    AlreadyRunning(PathBuf),
    Io(io::Error),
}

impl fmt::Display for TrayLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning(path) => {
                write!(
                    f,
                    "baro-tray is already running (lock held: {})",
                    path.display()
                )
            }
            Self::Io(err) => write!(f, "tray lock error: {err}"),
        }
    }
}

impl std::error::Error for TrayLockError {}

impl From<io::Error> for TrayLockError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Exclusive kernel advisory lock held for the lifetime of a `baro-tray` process.
///
/// The lock file is intentionally never unlinked on drop to prevent the classic `flock`
/// unlink race between concurrently starting instances.
#[derive(Debug)]
pub struct TrayInstanceLock {
    _file: File,
    path: PathBuf,
}

impl TrayInstanceLock {
    /// Acquires the exclusive single-instance lock at `path`, rejecting symlinks.
    ///
    /// # Errors
    /// Returns [`TrayLockError::AlreadyRunning`] if another live `baro-tray` holds the lock, or
    /// [`TrayLockError::Io`] if parent/path validation or locking fails.
    pub fn acquire(path: &Path) -> Result<Self, TrayLockError> {
        ensure_safe_parent_dir(path)?;
        let file = open_lock_file_for_acquire(path)?;

        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("tray lock path is not a regular file: {}", path.display()),
            )
            .into());
        }
        #[cfg(unix)]
        {
            let perms = file.metadata()?.permissions();
            if perms.mode() & 0o077 != 0 {
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
        }

        for attempt in 0..=LOCK_ACQUIRE_RETRIES {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        _file: file,
                        path: path.to_path_buf(),
                    });
                }
                Err(TryLockError::WouldBlock) if attempt < LOCK_ACQUIRE_RETRIES => {
                    thread::sleep(LOCK_ACQUIRE_RETRY_DELAY);
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(TrayLockError::AlreadyRunning(path.to_path_buf()));
                }
                Err(TryLockError::Error(err)) => return Err(TrayLockError::Io(err)),
            }
        }
        Err(TrayLockError::AlreadyRunning(path.to_path_buf()))
    }

    /// Filesystem path of the held lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Returns the default `baro-tray` lockfile path (honoring non-empty `BARO_TRAY_LOCK_PATH`).
#[must_use]
pub fn default_tray_lock_path() -> PathBuf {
    if let Some(raw) = std::env::var_os(TRAY_LOCK_ENV)
        && !raw.is_empty()
    {
        return PathBuf::from(raw);
    }
    barod::server::default_socket_path().with_file_name("baro-tray.lock")
}

/// Returns `true` when another live process currently holds [`default_tray_lock_path`].
#[must_use]
pub fn is_tray_helper_running() -> bool {
    is_tray_helper_running_at(&default_tray_lock_path())
}

/// Probes whether another process holds the exclusive advisory lock at `path` without creating it.
#[must_use]
pub fn is_tray_helper_running_at(path: &Path) -> bool {
    let Ok(file) = open_lock_file_for_probe(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

#[cfg(unix)]
fn open_lock_file_for_acquire(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|err| {
        if err == rustix::io::Errno::LOOP {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("refusing symlink tray lock path: {}", path.display()),
            )
        } else {
            io::Error::from_raw_os_error(err.raw_os_error())
        }
    })?;
    Ok(File::from(fd))
}

#[cfg(not(unix))]
fn open_lock_file_for_acquire(path: &Path) -> io::Result<File> {
    reject_symlink_if_present(path)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(unix)]
fn open_lock_file_for_probe(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| io::Error::from_raw_os_error(err.raw_os_error()))?;
    Ok(File::from(fd))
}

#[cfg(not(unix))]
fn open_lock_file_for_probe(path: &Path) -> io::Result<File> {
    reject_symlink_if_present(path)?;
    OpenOptions::new().read(true).open(path)
}

#[cfg(not(unix))]
fn reject_symlink_if_present(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("refusing symlink tray lock path: {}", path.display()),
        )),
        Ok(meta) if !meta.is_file() => Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("tray lock path is not a regular file: {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn ensure_safe_parent_dir(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("refusing symlink tray lock parent: {}", parent.display()),
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("tray lock parent is not a directory: {}", parent.display()),
            ));
        }
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{TrayInstanceLock, TrayLockError, is_tray_helper_running_at};

    fn test_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "baro-tray-lock-{name}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn acquire_blocks_second_holder_and_probe_reports_without_creating() {
        let dir = test_dir("contention");
        let lock_path = dir.join("nested").join("baro-tray.lock");

        assert!(!is_tray_helper_running_at(&lock_path));
        assert!(
            !lock_path.exists(),
            "probe must not create missing lockfile"
        );

        let first = TrayInstanceLock::acquire(&lock_path).expect("first lock");
        assert!(is_tray_helper_running_at(&lock_path));
        let second = TrayInstanceLock::acquire(&lock_path);
        assert!(matches!(second, Err(TrayLockError::AlreadyRunning(_))));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&lock_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        drop(first);
        assert!(!is_tray_helper_running_at(&lock_path));
        let _reacquired = TrayInstanceLock::acquire(&lock_path).expect("reacquire after drop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn acquire_and_probe_reject_symlink_lock_and_parent() {
        let dir = test_dir("symlink");
        let target = dir.join("target");
        fs::write(&target, b"").expect("write target");
        let link = dir.join("baro-tray.lock");
        std::os::unix::fs::symlink(&target, &link).expect("symlink file");

        assert!(!is_tray_helper_running_at(&link));
        assert!(matches!(
            TrayInstanceLock::acquire(&link),
            Err(TrayLockError::Io(_))
        ));

        let real_dir = dir.join("real");
        fs::create_dir_all(&real_dir).expect("mkdir real");
        let dir_link = dir.join("parent-link");
        std::os::unix::fs::symlink(&real_dir, &dir_link).expect("symlink dir");
        assert!(matches!(
            TrayInstanceLock::acquire(&dir_link.join("baro-tray.lock")),
            Err(TrayLockError::Io(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
