//! File I/O for portable settings backups (`baro.settings_backup.v1`): private export writes and
//! an all-or-nothing restore across `preferences.json`, `lenses.json` and `hosts.json`.
//!
//! Restore only reads and writes local files. It never opens a socket, starts a peer or contacts
//! a remote daemon, so an imported host stays inert until the user connects to it.

use std::fs;
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use baro_core::backup::{
    BackupError, BackupMeta, ConflictPolicy, CurrentSettings, ExportReport, ExportSelection,
    MAX_BACKUP_BYTES, PortableBackupDiff, RestorePlan, RestoreSelection, SettingsBackup,
    build_backup, plan_restore,
};

use crate::client::{
    default_hosts_registry_path, lenses_path, load_host_registry, load_lenses_from, lock_config,
};
use crate::preferences::{
    ClientPreferencesTarget, append_path_suffix, default_client_preferences_target,
    load_client_preferences_for, lock_client_preferences, reject_symlink,
};

static BACKUP_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The three local files a backup can restore into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsPaths {
    pub preferences: ClientPreferencesTarget,
    pub lenses: PathBuf,
    pub hosts: PathBuf,
}

impl SettingsPaths {
    /// Resolves the same paths every client uses (honoring `BARO_PREFS_PATH`,
    /// `BARO_LENSES_PATH`, `BARO_HOSTS_PATH` and `XDG_CONFIG_HOME`).
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            preferences: default_client_preferences_target(),
            lenses: lenses_path(),
            hosts: default_hosts_registry_path(),
        }
    }
}

/// Loads the local settings a backup is exported from or compared against.
///
/// # Errors
/// Reports unreadable or malformed settings files without substituting defaults.
pub fn load_current(paths: &SettingsPaths) -> io::Result<CurrentSettings> {
    Ok(CurrentSettings {
        preferences: load_client_preferences_for(&paths.preferences)?,
        lenses: load_lenses_from(&paths.lenses)?,
        hosts: load_host_registry(&paths.hosts)?,
    })
}

/// Suggested backup location shown by the interactive clients (`~/baro-settings-backup.json`).
#[must_use]
pub fn default_backup_path() -> PathBuf {
    const NAME: &str = "baro-settings-backup.json";
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map_or_else(
            || PathBuf::from(NAME),
            |home| PathBuf::from(home).join(NAME),
        )
}

/// Interprets a typed path, expanding a leading `~/` to the home directory.
#[must_use]
pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

/// Why an export did not produce a file.
#[derive(Debug)]
pub enum ExportError {
    /// The file exists; ask before replacing it.
    Exists(PathBuf),
    /// Local settings could not be read.
    Io(io::Error),
    /// The backup file could not be written.
    Write(BackupExportError),
    /// The selection was invalid.
    Invalid(BackupError),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exists(path) => write!(f, "{}: file exists", path.display()),
            Self::Io(err) => write!(f, "{err}"),
            Self::Write(err) => write!(f, "{err}"),
            Self::Invalid(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ExportError {}

/// Why writing a backup file failed.
#[derive(Debug)]
pub enum BackupExportError {
    /// The filesystem cannot create a hard link, so a new file cannot be published without
    /// risking an overwrite. The only failure clients may offer to retry with `replace`.
    ExclusiveUnsupported(io::Error),
    /// Any other failure, whatever its [`ErrorKind`].
    Io(io::Error),
}

impl From<io::Error> for BackupExportError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl std::fmt::Display for BackupExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExclusiveUnsupported(err) | Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for BackupExportError {}

/// Reads local settings, builds an allowlisted backup and writes it privately to `file`.
///
/// # Errors
/// Returns [`ExportError::Exists`] when `file` exists and `replace` is false, otherwise the read,
/// selection or write failure. A failed export never alters an existing file.
pub fn export_to_file(
    paths: &SettingsPaths,
    selection: &ExportSelection,
    file: &Path,
    replace: bool,
) -> Result<ExportReport, ExportError> {
    let current = load_current(paths).map_err(ExportError::Io)?;
    let (backup, report) =
        build_backup(&current, selection, export_meta()).map_err(ExportError::Invalid)?;
    write_backup_file(file, &backup, replace).map_err(|err| match err {
        BackupExportError::Io(io) if !replace && io.kind() == ErrorKind::AlreadyExists => {
            ExportError::Exists(file.to_path_buf())
        }
        err => ExportError::Write(err),
    })?;
    Ok(report)
}

/// A restore preview together with the settings snapshot it was computed against, which
/// [`restore`] rechecks before writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreview {
    pub current: CurrentSettings,
    pub plan: RestorePlan,
}

/// Previews restoring `backup` into the local settings without writing anything.
///
/// # Errors
/// Returns [`BackupFileError::Io`] when local settings cannot be read and
/// [`BackupFileError::Invalid`] when the selection does not match the backup.
pub fn preview_backup(
    paths: &SettingsPaths,
    backup: &SettingsBackup,
    selection: &RestoreSelection,
    policy: ConflictPolicy,
) -> Result<RestorePreview, BackupFileError> {
    let current = load_current(paths).map_err(BackupFileError::Io)?;
    let plan =
        plan_restore(backup, &current, selection, policy).map_err(BackupFileError::Invalid)?;
    Ok(RestorePreview { current, plan })
}

/// Metadata stamped into a new export.
#[must_use]
pub fn export_meta() -> BackupMeta {
    let created_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    BackupMeta {
        created_at_ms,
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        source_os: std::env::consts::OS.to_owned(),
    }
}

/// Failure reading a backup file: either I/O or an invalid document.
#[derive(Debug)]
pub enum BackupFileError {
    Io(io::Error),
    Invalid(BackupError),
}

impl std::fmt::Display for BackupFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::Invalid(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for BackupFileError {}

/// Reads and validates a backup file (at most [`MAX_BACKUP_BYTES`]).
///
/// # Errors
/// Returns [`BackupFileError::Io`] when the file is missing, not a regular file or unreadable, and
/// [`BackupFileError::Invalid`] for oversized, malformed or incompatible contents.
pub fn read_backup_file(path: &Path) -> Result<SettingsBackup, BackupFileError> {
    let with_path =
        |err: io::Error| io::Error::new(err.kind(), format!("{}: {err}", path.display()));
    let meta = fs::metadata(path).map_err(|err| BackupFileError::Io(with_path(err)))?;
    if !meta.is_file() {
        return Err(BackupFileError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{}: backup path must be a regular file", path.display()),
        )));
    }
    let limit = u64::try_from(MAX_BACKUP_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|err| BackupFileError::Io(with_path(err)))?;
    if bytes.len() > MAX_BACKUP_BYTES {
        return Err(BackupFileError::Invalid(BackupError::TooLarge {
            bytes: usize::try_from(meta.len()).unwrap_or(usize::MAX),
        }));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        BackupFileError::Invalid(BackupError::Malformed(String::from(
            "file is not UTF-8 text",
        )))
    })?;
    SettingsBackup::from_json_str(&text).map_err(BackupFileError::Invalid)
}

/// Writes `contents` to a new private temporary sibling of `path` and syncs it.
fn write_temp_sibling(path: &Path, mut contents: impl io::Read, mode: u32) -> io::Result<PathBuf> {
    let seq = BACKUP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = append_path_suffix(path, &format!(".{}.{seq}.restore.tmp", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = opts.open(&tmp)?;
    let result = io::copy(&mut contents, &mut file).and_then(|_| file.sync_all());
    #[cfg(unix)]
    let result = result.and_then(|()| {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(mode))
    });
    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(tmp)
}

/// Renames `tmp` over `path`, refusing a symlink that appeared in the meantime.
fn commit_temp(tmp: &Path, path: &Path) -> io::Result<()> {
    reject_symlink(path).and_then(|_| fs::rename(tmp, path))
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = parent_dir(path);
    #[cfg(unix)]
    {
        fs::File::open(parent)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = fs::metadata(parent)?;
        Ok(())
    }
}

fn already_exists_err(path: &Path) -> io::Error {
    io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "{}: file exists; choose another path or replace it",
            path.display()
        ),
    )
}

/// Filesystem calls that publish a backup, replaceable so tests can make them fail.
struct PublishOps {
    hard_link: fn(&Path, &Path) -> io::Result<()>,
    sync_parent: fn(&Path) -> io::Result<()>,
}

const PUBLISH_OPS: PublishOps = PublishOps {
    hard_link: |tmp, path| fs::hard_link(tmp, path),
    sync_parent,
};

/// Atomically publishes `tmp` at `path` only if `path` does not exist, preventing concurrent
/// writers without `--force` from clobbering each other. The caller removes `tmp` on failure.
fn publish_exclusive(tmp: &Path, path: &Path, ops: &PublishOps) -> Result<(), BackupExportError> {
    match (ops.hard_link)(tmp, path) {
        Ok(()) => {
            let _ = fs::remove_file(tmp);
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Err(already_exists_err(path).into()),
        Err(err) if err.kind() == ErrorKind::Unsupported => {
            Err(BackupExportError::ExclusiveUnsupported(io::Error::new(
                ErrorKind::Unsupported,
                format!(
                    "{}: atomic exclusive export without --force is unsupported on this filesystem; re-run with --force to replace safely",
                    path.display()
                ),
            )))
        }
        Err(err) => Err(io::Error::new(err.kind(), format!("{}: {err}", path.display())).into()),
    }
}

/// Checks that `path` is absent or a regular file, returning its current permission bits.
fn existing_regular_mode(path: &Path) -> io::Result<Option<u32>> {
    let Some(meta) = reject_symlink(path)? else {
        return Ok(None);
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("{}: refusing to replace a non-regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(Some(meta.permissions().mode() & 0o777))
    }
    #[cfg(not(unix))]
    Ok(Some(0o600))
}

/// Writes a backup with private permissions (`0600` on Unix) via temp file, sync and atomic
/// rename. Refuses symlinks and non-regular targets, and refuses to replace an existing file
/// unless `replace` is set. Replacing writers take turns on a sibling `.lock` file.
///
/// # Errors
/// Returns [`BackupExportError::ExclusiveUnsupported`] when the filesystem cannot publish a new
/// file exclusively. Otherwise returns [`BackupExportError::Io`] with `AlreadyExists` for an
/// existing file without `replace`, `InvalidData` for symlinks or non-regular targets, or the
/// underlying I/O error. A failed write leaves any previous file intact.
pub fn write_backup_file(
    path: &Path,
    backup: &SettingsBackup,
    replace: bool,
) -> Result<(), BackupExportError> {
    write_backup_file_with(path, backup, replace, &PUBLISH_OPS)
}

/// Rejects directory/trailing-separator paths and acquires a sibling `.lock` without ever
/// creating missing parent directories.
fn lock_export_target(path: &Path) -> io::Result<fs::File> {
    reject_directory_export_path(path)?;
    let Some(file_name) = path.file_name() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "{}: refusing to write backup to a directory path",
                path.display()
            ),
        ));
    };
    let mut lock_name = file_name.to_os_string();
    lock_name.push(".lock");
    let lock_path = parent_dir(path).join(lock_name);
    let _ = reject_symlink(&lock_path)?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let lock = opts.open(&lock_path)?;
    lock.lock()?;
    Ok(lock)
}

fn reject_directory_export_path(path: &Path) -> io::Result<()> {
    let raw = path.as_os_str().to_string_lossy();
    let ends_with_sep = raw.ends_with('/') || (cfg!(windows) && raw.ends_with('\\'));
    if ends_with_sep || path.file_name().is_none() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "{}: refusing to write backup to a directory path",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn write_backup_file_with(
    path: &Path,
    backup: &SettingsBackup,
    replace: bool,
    ops: &PublishOps,
) -> Result<(), BackupExportError> {
    let with_path =
        |err: io::Error| io::Error::new(err.kind(), format!("{}: {err}", path.display()));
    reject_directory_export_path(path)?;
    let bytes = backup
        .to_validated_json_bytes()
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    let mut existing_mode = existing_regular_mode(path)?;
    if existing_mode.is_some() && !replace {
        return Err(already_exists_err(path).into());
    }
    // Held until return, so a failing export cannot roll back over a newer successful one.
    let _lock = if replace {
        fs::metadata(parent_dir(path)).map_err(with_path)?;
        let lock = lock_export_target(path).map_err(with_path)?;
        existing_mode = existing_regular_mode(path)?;
        Some(lock)
    } else {
        None
    };
    let rollback = existing_mode
        .map(|mode| fs::File::open(path).and_then(|old| write_temp_sibling(path, old, mode)))
        .transpose()
        .map_err(with_path)?;
    let discard_rollback = || {
        if let Some(saved) = &rollback {
            let _ = fs::remove_file(saved);
        }
    };
    let tmp = write_temp_sibling(path, bytes.as_slice(), 0o600)
        .map_err(with_path)
        .inspect_err(|_| discard_rollback())?;
    let publish = if replace {
        commit_temp(&tmp, path).map_err(BackupExportError::from)
    } else {
        publish_exclusive(&tmp, path, ops)
    };
    if let Err(err) = publish {
        let _ = fs::remove_file(&tmp);
        discard_rollback();
        return Err(err);
    }
    if let Err(err) = (ops.sync_parent)(path) {
        if let Some(saved) = &rollback {
            commit_temp(saved, path).map_err(|undo| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "{}: {err}; the previous backup could not be put back ({undo}) and is saved at {}",
                        path.display(),
                        saved.display()
                    ),
                )
            })?;
            let _ = (ops.sync_parent)(path);
        }
        return Err(with_path(err).into());
    }
    discard_rollback();
    Ok(())
}

/// One settings file touched by restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsFile {
    Preferences,
    Lenses,
    Hosts,
}

impl SettingsFile {
    #[must_use]
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Preferences => "preferences.json",
            Self::Lenses => "lenses.json",
            Self::Hosts => "hosts.json",
        }
    }
}

/// Points in a restore where a hook may observe progress or abort (tests inject failures here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStep {
    /// About to stage the new contents of a file in a temporary sibling.
    Stage(SettingsFile),
    /// About to atomically replace a file with its staged contents.
    Commit(SettingsFile),
}

/// Outcome of a successful restore.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RestoreReport {
    pub written: Vec<SettingsFile>,
    pub diff: PortableBackupDiff,
}

/// Why a restore did not complete. In every case the prior files are left byte-for-byte intact,
/// except when [`RestoreError::Failed`] reports `rolled_back: false`.
#[derive(Debug)]
pub enum RestoreError {
    /// Conflicts or missing lens references block the restore under the chosen policy.
    Blocked(String),
    /// Local settings changed after the preview; preview again before restoring.
    Stale,
    /// Reading, staging or committing failed.
    Failed {
        source: io::Error,
        rolled_back: bool,
        rollback_error: Option<String>,
    },
}

impl RestoreError {
    fn untouched(source: io::Error) -> Self {
        Self::Failed {
            source,
            rolled_back: true,
            rollback_error: None,
        }
    }
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Blocked(reason) => write!(f, "restore blocked: {reason}"),
            Self::Stale => f.write_str(
                "settings changed in another client since the preview; preview again before restoring",
            ),
            Self::Failed {
                source,
                rolled_back: true,
                ..
            } => write!(f, "restore failed; previous settings are unchanged: {source}"),
            Self::Failed {
                source,
                rollback_error,
                ..
            } => write!(
                f,
                "restore failed and rollback was incomplete: {source}; rollback: {}",
                rollback_error.as_deref().unwrap_or("unknown error")
            ),
        }
    }
}

impl std::error::Error for RestoreError {}

/// Applies a restore plan atomically. See [`restore_with_hook`].
///
/// # Errors
/// See [`restore_with_hook`].
pub fn restore(
    paths: &SettingsPaths,
    expected: &CurrentSettings,
    plan: &RestorePlan,
) -> Result<RestoreReport, RestoreError> {
    restore_with_hook(paths, expected, plan, &mut |_| Ok(()))
}

struct PendingWrite {
    file: SettingsFile,
    path: PathBuf,
    contents: Vec<u8>,
    original: Option<(Vec<u8>, u32)>,
    staged: Option<PathBuf>,
}

fn pretty_line(value: &impl serde::Serialize) -> io::Result<Vec<u8>> {
    let mut json = serde_json::to_string_pretty(value)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    json.push('\n');
    Ok(json.into_bytes())
}

/// Applies `plan` to the local settings files as one transaction.
///
/// Holds the `hosts`, `lenses` and `preferences` writer locks (in that order), rechecks that the
/// files still match `expected`, stages every new file beside its target, then renames them into
/// place. If staging fails nothing is replaced; if a later rename fails or `hook` aborts, every
/// file already replaced is restored from its in-memory original. Never opens a network connection.
///
/// # Errors
/// Returns [`RestoreError::Blocked`] for a blocked plan, [`RestoreError::Stale`] when settings
/// changed after the preview, or [`RestoreError::Failed`] for I/O failures or hook aborts.
pub fn restore_with_hook(
    paths: &SettingsPaths,
    expected: &CurrentSettings,
    plan: &RestorePlan,
    hook: &mut dyn FnMut(RestoreStep) -> io::Result<()>,
) -> Result<RestoreReport, RestoreError> {
    if let Some(reason) = plan.diff.blocked_reason() {
        return Err(RestoreError::Blocked(reason));
    }
    let report = |written| RestoreReport {
        written,
        diff: plan.diff.clone(),
    };
    if !plan.has_writes() {
        return Ok(report(Vec::new()));
    }
    let _hosts_lock = lock_config(&paths.hosts, "hosts.lock").map_err(RestoreError::untouched)?;
    let _lenses_lock =
        lock_config(&paths.lenses, "lenses.lock").map_err(RestoreError::untouched)?;
    let _prefs_lock =
        lock_client_preferences(&paths.preferences.path).map_err(RestoreError::untouched)?;
    let fresh = load_current(paths).map_err(RestoreError::untouched)?;
    if fresh != *expected {
        return Err(RestoreError::Stale);
    }

    let mut pending = Vec::with_capacity(3);
    if let Some(prefs) = &plan.preferences {
        let mut json = prefs.to_json_pretty().map_err(|err| {
            RestoreError::untouched(io::Error::new(ErrorKind::InvalidData, err.to_string()))
        })?;
        json.push('\n');
        pending.push((
            SettingsFile::Preferences,
            paths.preferences.path.clone(),
            json.into_bytes(),
        ));
    }
    if let Some(book) = &plan.lenses {
        let bytes = pretty_line(book).map_err(RestoreError::untouched)?;
        pending.push((SettingsFile::Lenses, paths.lenses.clone(), bytes));
    }
    if let Some(registry) = &plan.hosts {
        let bytes = pretty_line(registry).map_err(RestoreError::untouched)?;
        pending.push((SettingsFile::Hosts, paths.hosts.clone(), bytes));
    }

    let mut writes = Vec::with_capacity(pending.len());
    for (file, path, contents) in pending {
        let original = existing_regular_mode(&path)
            .and_then(|mode| match mode {
                Some(mode) => fs::read(&path).map(|bytes| Some((bytes, mode))),
                None => Ok(None),
            })
            .map_err(RestoreError::untouched)?;
        writes.push(PendingWrite {
            file,
            path,
            contents,
            original,
            staged: None,
        });
    }

    if let Err(err) = stage_all(&mut writes, hook) {
        discard_staged(&mut writes);
        return Err(RestoreError::untouched(err));
    }
    for idx in 0..writes.len() {
        let Some(write) = writes.get(idx) else {
            break;
        };
        let result = hook(RestoreStep::Commit(write.file)).and_then(|()| match &write.staged {
            Some(tmp) => commit_temp(tmp, &write.path),
            None => Err(io::Error::other("staged file missing")),
        });
        if let Err(err) = result {
            let path = write.path.display().to_string();
            discard_staged(&mut writes);
            let rollback = roll_back(writes.get(..idx).unwrap_or_default());
            return Err(RestoreError::Failed {
                source: io::Error::new(err.kind(), format!("{path}: {err}")),
                rolled_back: rollback.is_ok(),
                rollback_error: rollback.err(),
            });
        }
        if let Some(write) = writes.get_mut(idx) {
            write.staged = None;
        }
    }
    sync_committed_parents(&writes)?;
    Ok(report(writes.iter().map(|w| w.file).collect()))
}

fn sync_committed_parents(writes: &[PendingWrite]) -> Result<(), RestoreError> {
    for write in writes {
        if let Err(err) = sync_parent(&write.path) {
            let rollback = roll_back(writes);
            return Err(RestoreError::Failed {
                source: io::Error::new(err.kind(), format!("{}: {err}", write.path.display())),
                rolled_back: rollback.is_ok(),
                rollback_error: rollback.err(),
            });
        }
    }
    Ok(())
}

fn stage_all(
    writes: &mut [PendingWrite],
    hook: &mut dyn FnMut(RestoreStep) -> io::Result<()>,
) -> io::Result<()> {
    for write in writes {
        hook(RestoreStep::Stage(write.file))?;
        let mode = write.original.as_ref().map_or(0o600, |(_, mode)| *mode);
        let tmp =
            write_temp_sibling(&write.path, write.contents.as_slice(), mode).map_err(|err| {
                io::Error::new(err.kind(), format!("{}: {err}", write.path.display()))
            })?;
        write.staged = Some(tmp);
    }
    Ok(())
}

fn discard_staged(writes: &mut [PendingWrite]) {
    for write in writes {
        if let Some(tmp) = write.staged.take() {
            let _ = fs::remove_file(tmp);
        }
    }
}

/// Puts every already-replaced file back to its original bytes (or removes it if it did not exist).
fn roll_back(committed: &[PendingWrite]) -> Result<(), String> {
    let mut failures = Vec::new();
    for write in committed.iter().rev() {
        let result = match &write.original {
            Some((bytes, mode)) => write_temp_sibling(&write.path, bytes.as_slice(), *mode)
                .and_then(|tmp| {
                    commit_temp(&tmp, &write.path).inspect_err(|_| {
                        let _ = fs::remove_file(&tmp);
                    })
                }),
            None => fs::remove_file(&write.path),
        }
        .and_then(|()| sync_parent(&write.path));
        if let Err(err) = result {
            failures.push(format!("{}: {err}", write.path.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use baro_core::backup::{
        ConflictPolicy, ExportSelection, RestoreSelection, build_backup, plan_restore,
    };
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    use baro_core::preferences::{ClientPreferences, MotionStyle};
    use baro_core::profiles::{LensBook, LensConfig, Profile};
    use baro_core::types::{HostId, Lens};

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("barod-backup-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn paths_in(dir: &Path) -> SettingsPaths {
        SettingsPaths {
            preferences: ClientPreferencesTarget::canonical(dir.join("preferences.json"), None),
            lenses: dir.join("lenses.json"),
            hosts: dir.join("hosts.json"),
        }
    }

    fn source_settings() -> CurrentSettings {
        let mut config = LensConfig::default();
        let mut custom = Profile::preset(Lens::General);
        custom.name = String::from("Render");
        config.profiles.push(custom);
        config.peer_hosts =
            BTreeMap::from([(String::from("registry:lab"), String::from("Render"))]);
        CurrentSettings {
            preferences: ClientPreferences {
                motion: MotionStyle::Natural,
                ..ClientPreferences::default()
            },
            lenses: LensBook::try_from(config).unwrap(),
            hosts: HostRegistry {
                hosts: vec![HostEntry {
                    label: HostId::new("lab").unwrap(),
                    endpoints: vec![Endpoint::parse("tcp://127.0.0.1:9").unwrap()],
                    icon: None,
                }],
                ..HostRegistry::default()
            },
        }
    }

    fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .filter(|(name, _)| !name.contains(".lock"))
            .collect()
    }

    fn seed_local(dir: &Path) {
        fs::write(
            dir.join("preferences.json"),
            "{\n  \"motion\": \"off\"\n}\n",
        )
        .unwrap();
        // lenses.json intentionally absent: rollback must remove a file restore created.
        fs::write(dir.join("hosts.json"), "{\"hosts\":[]}\n").unwrap();
    }

    fn overwrite_plan(paths: &SettingsPaths) -> (CurrentSettings, RestorePlan) {
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        let current = load_current(paths).unwrap();
        let plan = plan_restore(
            &backup,
            &current,
            &RestoreSelection::everything_in(&backup),
            ConflictPolicy::Overwrite,
        )
        .unwrap();
        (current, plan)
    }

    #[test]
    fn export_is_private_and_refuses_symlinks_and_silent_replacement() {
        let dir = temp_dir("export");
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        let file = dir.join("settings.json");
        write_backup_file(&file, &backup, false).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(read_backup_file(&file).unwrap(), backup);

        let err = write_backup_file(&file, &backup, false).unwrap_err();
        assert!(matches!(err, BackupExportError::Io(io) if io.kind() == ErrorKind::AlreadyExists));
        write_backup_file(&file, &backup, true).unwrap();

        #[cfg(unix)]
        {
            let target = dir.join("elsewhere.json");
            fs::write(&target, "keep").unwrap();
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = write_backup_file(&link, &backup, true).unwrap_err();
            assert!(
                matches!(err, BackupExportError::Io(io) if io.kind() == ErrorKind::InvalidData)
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        }
        assert!(
            snapshot(&dir).keys().all(|name| !name.contains(".tmp")),
            "no temporary files may remain"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_rejects_directories_oversized_and_non_utf8_files() {
        let dir = temp_dir("read");
        assert!(matches!(
            read_backup_file(&dir),
            Err(BackupFileError::Io(_))
        ));
        let big = dir.join("big.json");
        fs::write(&big, vec![b' '; MAX_BACKUP_BYTES + 10]).unwrap();
        assert!(matches!(
            read_backup_file(&big),
            Err(BackupFileError::Invalid(BackupError::TooLarge { .. }))
        ));
        let binary = dir.join("binary.json");
        fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            read_backup_file(&binary),
            Err(BackupFileError::Invalid(BackupError::Malformed(_)))
        ));
        assert!(matches!(
            read_backup_file(&dir.join("missing.json")),
            Err(BackupFileError::Io(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn restore_writes_every_planned_file() {
        let dir = temp_dir("ok");
        seed_local(&dir);
        let paths = paths_in(&dir);
        let (current, plan) = overwrite_plan(&paths);
        let report = restore(&paths, &current, &plan).unwrap();
        assert_eq!(
            report.written,
            [
                SettingsFile::Preferences,
                SettingsFile::Lenses,
                SettingsFile::Hosts
            ]
        );
        let after = load_current(&paths).unwrap();
        assert_eq!(after.preferences.motion, MotionStyle::Natural);
        assert!(
            after
                .lenses
                .config()
                .profiles
                .iter()
                .any(|p| p.name == "Render")
        );
        assert!(after.hosts.get("lab").is_some());
        assert!(snapshot(&dir).keys().all(|name| !name.contains(".tmp")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn injected_failures_leave_prior_files_byte_for_byte_intact() {
        for failing in [
            RestoreStep::Stage(SettingsFile::Preferences),
            RestoreStep::Stage(SettingsFile::Hosts),
            RestoreStep::Commit(SettingsFile::Preferences),
            RestoreStep::Commit(SettingsFile::Lenses),
            RestoreStep::Commit(SettingsFile::Hosts),
        ] {
            let dir = temp_dir("inject");
            seed_local(&dir);
            let before = snapshot(&dir);
            let paths = paths_in(&dir);
            let (current, plan) = overwrite_plan(&paths);
            let mut hook = |step: RestoreStep| {
                if step == failing {
                    Err(io::Error::new(ErrorKind::Interrupted, "cancelled"))
                } else {
                    Ok(())
                }
            };
            let err = restore_with_hook(&paths, &current, &plan, &mut hook).unwrap_err();
            assert!(
                matches!(
                    err,
                    RestoreError::Failed {
                        rolled_back: true,
                        ..
                    }
                ),
                "{failing:?}: {err}"
            );
            assert!(err.to_string().contains("previous settings are unchanged"));
            assert_eq!(
                snapshot(&dir),
                before,
                "{failing:?} must leave files intact"
            );
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn restore_refuses_stale_previews_and_blocked_plans() {
        let dir = temp_dir("stale");
        seed_local(&dir);
        let paths = paths_in(&dir);
        let (current, plan) = overwrite_plan(&paths);
        fs::write(
            dir.join("preferences.json"),
            "{\n  \"motion\": \"snappy\"\n}\n",
        )
        .unwrap();
        let before = snapshot(&dir);
        assert!(matches!(
            restore(&paths, &current, &plan),
            Err(RestoreError::Stale)
        ));
        assert_eq!(snapshot(&dir), before);

        // A customized local value conflicts, so the default `fail` policy blocks.
        fs::write(
            dir.join("preferences.json"),
            "{\n  \"motion\": \"off\"\n}\n",
        )
        .unwrap();
        let before = snapshot(&dir);
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        let current = load_current(&paths).unwrap();
        let blocked = plan_restore(
            &backup,
            &current,
            &RestoreSelection::everything_in(&backup),
            ConflictPolicy::Fail,
        )
        .unwrap();
        assert!(matches!(
            restore(&paths, &current, &blocked),
            Err(RestoreError::Blocked(_))
        ));
        assert_eq!(snapshot(&dir), before);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_non_replacing_exports_never_clobber_each_other() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = temp_dir("race");
        let file = Arc::new(dir.join("shared.json"));
        let workers = 8usize;
        let barrier = Arc::new(Barrier::new(workers));
        let mut handles = Vec::with_capacity(workers);
        for idx in 0..workers {
            let file = Arc::clone(&file);
            let barrier = Arc::clone(&barrier);
            let mut settings = source_settings();
            settings.hosts.upsert(HostEntry {
                label: HostId::new(format!("worker-{idx}")).unwrap(),
                endpoints: vec![
                    Endpoint::parse(&format!("tcp://127.0.0.1:{}", 1000 + idx)).unwrap(),
                ],
                icon: None,
            });
            let (backup, _) =
                build_backup(&settings, &ExportSelection::default(), export_meta()).unwrap();
            handles.push(thread::spawn(move || {
                barrier.wait();
                (
                    idx,
                    backup.clone(),
                    write_backup_file(&file, &backup, false),
                )
            }));
        }
        let mut winners = Vec::new();
        let mut exists_errs = 0usize;
        for handle in handles {
            let (idx, backup, res) = handle.join().unwrap();
            match res {
                Ok(()) => winners.push((idx, backup)),
                Err(err) => {
                    assert!(
                        matches!(&err, BackupExportError::Io(io) if io.kind() == ErrorKind::AlreadyExists),
                        "unexpected write error on worker {idx}: {err}"
                    );
                    exists_errs += 1;
                }
            }
        }
        assert_eq!(winners.len(), 1, "exactly one concurrent writer must win");
        assert_eq!(exists_errs, workers - 1);
        let on_disk = read_backup_file(&file).unwrap();
        assert_eq!(on_disk, winners.first().unwrap().1);
        assert!(snapshot(&dir).keys().all(|name| !name.contains(".tmp")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_export_preserves_existing_backup_even_with_replace() {
        let dir = temp_dir("oversized-replace");
        let file = dir.join("backup.json");
        let valid_paths = paths_in(&dir);
        let valid = source_settings();
        let (valid_backup, _) =
            build_backup(&valid, &ExportSelection::default(), export_meta()).unwrap();
        write_backup_file(&file, &valid_backup, false).unwrap();
        let original_bytes = fs::read(&file).unwrap();

        let mut cfg = LensConfig::default();
        let huge_filter = "z".repeat(60_000);
        for idx in 0..20 {
            let mut profile = Profile::preset(Lens::General);
            profile.name = format!("Big {idx}");
            profile.filter.clone_from(&huge_filter);
            cfg.profiles.push(profile);
        }
        let huge_book = LensBook::try_from(cfg).unwrap();
        fs::write(
            &valid_paths.lenses,
            serde_json::to_string_pretty(&huge_book).unwrap(),
        )
        .unwrap();

        let err =
            export_to_file(&valid_paths, &ExportSelection::default(), &file, true).unwrap_err();
        assert!(matches!(
            err,
            ExportError::Invalid(BackupError::TooLarge { .. })
        ));
        assert_eq!(fs::read(&file).unwrap(), original_bytes);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_parent_sync_restores_the_replaced_backup() {
        let dir = temp_dir("sync-rollback");
        let file = dir.join("backup.json");
        fs::write(&file, "previous backup").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let before = snapshot(&dir);
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        let ops = PublishOps {
            sync_parent: |path| {
                let published = fs::read_to_string(path)?;
                Err(io::Error::other(if published == "previous backup" {
                    "sync failed after rollback"
                } else {
                    "sync failed after publish"
                }))
            },
            ..PUBLISH_OPS
        };
        let err = write_backup_file_with(&file, &backup, true, &ops).unwrap_err();
        assert!(
            err.to_string().contains("sync failed after publish"),
            "the new backup must have been published before the failure: {err}"
        );
        assert_eq!(
            snapshot(&dir),
            before,
            "previous backup restored, no strays"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }

        write_backup_file(&file, &backup, true).unwrap();
        assert_eq!(read_backup_file(&file).unwrap(), backup);
        assert_eq!(snapshot(&dir).len(), 1, "rollback copy removed on success");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failing_replacement_never_rolls_back_over_a_newer_export() {
        use std::sync::Mutex;
        use std::thread::{self, JoinHandle};
        use std::time::Duration;

        static NEWER: Mutex<Option<JoinHandle<bool>>> = Mutex::new(None);

        let dir = temp_dir("replace-race");
        let file = dir.join("backup.json");
        fs::write(&file, "previous backup").unwrap();
        let mut settings = source_settings();
        let selection = ExportSelection::default();
        let (failing, _) = build_backup(&settings, &selection, export_meta()).unwrap();
        settings.hosts = HostRegistry::default();
        let (newer, _) = build_backup(&settings, &selection, export_meta()).unwrap();
        assert_ne!(failing, newer);
        write_backup_file(&dir.join("newer.json"), &newer, false).unwrap();

        // The failing export starts the newer one between its publish and its rollback, giving it
        // time to finish early if nothing serializes them.
        let ops = PublishOps {
            sync_parent: |path| {
                let mut slot = NEWER.lock().unwrap();
                if slot.is_none() {
                    let path = path.to_path_buf();
                    let (done, finished) = std::sync::mpsc::channel();
                    *slot = Some(thread::spawn(move || {
                        let newer = read_backup_file(&path.with_file_name("newer.json")).unwrap();
                        let ok = write_backup_file(&path, &newer, true).is_ok();
                        let _ = done.send(());
                        ok
                    }));
                    let _ = finished.recv_timeout(Duration::from_millis(300));
                }
                Err(io::Error::other("sync failed"))
            },
            ..PUBLISH_OPS
        };
        write_backup_file_with(&file, &failing, true, &ops).unwrap_err();
        let handle = NEWER.lock().unwrap().take().unwrap();
        assert!(handle.join().unwrap(), "newer export succeeds");
        assert_eq!(read_backup_file(&file).unwrap(), newer);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn replacing_into_a_missing_directory_does_not_create_it() {
        let dir = temp_dir("missing-parent");
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        write_backup_file(&dir.join("typo/backup.json"), &backup, true).unwrap_err();
        assert!(!dir.join("typo").exists());
        write_backup_file(&dir.join("typo/"), &backup, true).unwrap_err();
        assert!(!dir.join("typo").exists());
        write_backup_file(&dir.join("typo/"), &backup, false).unwrap_err();
        assert!(!dir.join("typo").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unsupported_parent_sync_is_not_reported_as_exclusive_unsupported() {
        let dir = temp_dir("sync-unsupported");
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        let ops = PublishOps {
            sync_parent: |_| Err(ErrorKind::Unsupported.into()),
            ..PUBLISH_OPS
        };
        for replace in [false, true] {
            let err = write_backup_file_with(&dir.join("backup.json"), &backup, replace, &ops)
                .unwrap_err();
            assert!(
                matches!(&err, BackupExportError::Io(io) if io.kind() == ErrorKind::Unsupported),
                "{err:?}"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn exclusive_export_without_hard_links_writes_nothing_and_names_force() {
        let dir = temp_dir("no-hard-link");
        let file = dir.join("backup.json");
        let (backup, _) = build_backup(
            &source_settings(),
            &ExportSelection::default(),
            export_meta(),
        )
        .unwrap();
        let ops = PublishOps {
            hard_link: |_, _| Err(ErrorKind::Unsupported.into()),
            ..PUBLISH_OPS
        };
        let err = write_backup_file_with(&file, &backup, false, &ops).unwrap_err();
        assert!(matches!(err, BackupExportError::ExclusiveUnsupported(_)));
        assert!(err.to_string().contains("re-run with --force"), "{err}");
        assert!(snapshot(&dir).is_empty(), "no partial or temporary file");

        write_backup_file_with(&file, &backup, true, &ops).unwrap();
        assert_eq!(read_backup_file(&file).unwrap(), backup);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sync_parent_resolves_relative_filenames_to_current_directory() {
        // Relative filename has empty `parent()`; sync_parent must resolve it to "." cleanly.
        assert!(sync_parent(Path::new("relative-backup.json")).is_ok());
    }
}
