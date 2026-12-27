//! Shared edits to client presentation preferences, the local lens book, and the host registry.
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::preferences::ClientPreferences;
use baro_core::profiles::{LensBook, LensConfig, Profile, Trigger};
use baro_core::types::{HostId, Lens};

use crate::client::{
    config_dir, default_hosts_registry_path, load_host_registry, lock_config, save_config,
    update_lenses,
};
use crate::pairing::{AcceptInviteOutcome, PairHelperClient, sanitize_direct_addrs};

static CLIENT_PREFS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn reject_symlink(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "{}: refusing to access symbolic link; replace it with a regular file",
                        path.display()
                    ),
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("{}: {err}", path.display()),
        )),
    }
}

fn lock_client_preferences(path: &Path) -> io::Result<fs::File> {
    let _ = reject_symlink(path)?;
    let lock_path = append_path_suffix(path, ".lock");
    let _ = reject_symlink(&lock_path)?;
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut opts = fs::File::options();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let lock = opts.open(&lock_path)?;
    if !lock.metadata()?.file_type().is_file() {
        return Err(io::Error::other(format!(
            "{}: lock path must be a regular file",
            lock_path.display()
        )));
    }
    lock.lock()?;
    Ok(lock)
}

fn save_client_preferences_atomic(path: &Path, value: &ClientPreferences) -> io::Result<()> {
    let existing_meta = reject_symlink(path)?;
    if existing_meta
        .as_ref()
        .is_some_and(|meta| !meta.file_type().is_file())
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("{}: refusing to replace non-regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    let target_mode = {
        use std::os::unix::fs::PermissionsExt as _;
        existing_meta
            .as_ref()
            .map_or(0o600, |meta| meta.permissions().mode() & 0o777)
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let json = value
        .to_json_pretty()
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    let seq = CLIENT_PREFS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = append_path_suffix(path, &format!(".{}.{}.tmp", std::process::id(), seq));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let write_result = writeln!(file, "{json}").and_then(|()| file.sync_all());
    #[cfg(unix)]
    let write_result = write_result.and_then(|()| {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(target_mode))
    });
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = reject_symlink(path).and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Resolved persistence target for shared [`ClientPreferences`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientPreferencesTarget {
    /// Primary preferences file path.
    pub path: PathBuf,
    /// Optional read-only legacy `<config_dir>/gui-preferences` fallback when `path` does not exist.
    pub legacy_fallback: Option<PathBuf>,
    /// Whether `path` itself accepts legacy `key=value` text (true for `BARO_GUI_PREFS_PATH`,
    /// false for canonical `preferences.json` and `BARO_PREFS_PATH`).
    pub allow_legacy_primary: bool,
}

impl ClientPreferencesTarget {
    /// Strict canonical JSON target (rejects legacy `key=value` text in `path`).
    #[must_use]
    pub const fn canonical(path: PathBuf, legacy_fallback: Option<PathBuf>) -> Self {
        Self {
            path,
            legacy_fallback,
            allow_legacy_primary: false,
        }
    }

    /// Legacy-compatible override target (`BARO_GUI_PREFS_PATH`): accepts either canonical JSON
    /// or strict legacy `key=value` text regardless of filename extension.
    #[must_use]
    pub const fn legacy_override(path: PathBuf) -> Self {
        Self {
            path,
            legacy_fallback: None,
            allow_legacy_primary: true,
        }
    }
}

/// Provenance of a loaded [`ClientPreferences`] value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferencesSource {
    /// Loaded from the canonical `preferences.json` (or explicit `BARO_GUI_PREFS_PATH`).
    File(PathBuf),
    /// Loaded read-only from legacy `<config_dir>/gui-preferences` because `preferences.json` does not exist yet.
    LegacyFallback(PathBuf),
    /// Neither file exists yet; built-in defaults apply without writing to disk.
    Defaults,
}

impl PreferencesSource {
    #[must_use]
    pub const fn cli_tag(&self) -> &'static str {
        match self {
            Self::File(_) => "file",
            Self::LegacyFallback(_) => "legacy_fallback",
            Self::Defaults => "defaults",
        }
    }

    #[must_use]
    pub fn legacy_path(&self) -> Option<&Path> {
        match self {
            Self::LegacyFallback(path) => Some(path.as_path()),
            Self::File(_) | Self::Defaults => None,
        }
    }
}

/// Loaded [`ClientPreferences`] paired with the resolved config path and source metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedClientPreferences {
    pub preferences: ClientPreferences,
    pub path: PathBuf,
    pub source: PreferencesSource,
}

/// Resolves the canonical shared client preferences persistence target from environment and config dir.
///
/// Honors `BARO_PREFS_PATH` (strict JSON), then `BARO_GUI_PREFS_PATH` (accepts legacy `key=value`
/// text regardless of filename extension for backward compatibility), otherwise
/// `<config_dir>/preferences.json` (strict JSON) with read-only fallback to
/// `<config_dir>/gui-preferences`.
#[must_use]
pub fn default_client_preferences_target() -> ClientPreferencesTarget {
    if let Some(explicit) = std::env::var_os("BARO_PREFS_PATH").filter(|v| !v.is_empty()) {
        return ClientPreferencesTarget::canonical(PathBuf::from(explicit), None);
    }
    if let Some(explicit) = std::env::var_os("BARO_GUI_PREFS_PATH").filter(|v| !v.is_empty()) {
        return ClientPreferencesTarget::legacy_override(PathBuf::from(explicit));
    }
    let dir = config_dir();
    ClientPreferencesTarget::canonical(
        dir.join("preferences.json"),
        Some(dir.join("gui-preferences")),
    )
}

/// Canonical persistence path for shared client preferences.
///
/// Honors `BARO_PREFS_PATH`, then `BARO_GUI_PREFS_PATH` (for backward compatibility with
/// existing scripts, tests, and desktop users), otherwise `<config_dir>/preferences.json`.
#[must_use]
pub fn default_client_preferences_path() -> PathBuf {
    default_client_preferences_target().path
}

/// Read-only legacy migration fallback path (`<config_dir>/gui-preferences`) when no explicit
/// path override env var is active.
#[must_use]
pub fn legacy_gui_preferences_path() -> Option<PathBuf> {
    default_client_preferences_target().legacy_fallback
}

fn parse_client_preferences_file(
    path: &Path,
    allow_legacy_text: bool,
) -> io::Result<ClientPreferences> {
    let Some(meta) = reject_symlink(path)? else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("{}: not found", path.display()),
        ));
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{}: preferences path must be a regular file",
                path.display()
            ),
        ));
    }
    let raw = fs::read_to_string(path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            err
        } else {
            io::Error::new(err.kind(), format!("{}: {err}", path.display()))
        }
    })?;
    let trimmed = raw.trim_start();
    let parsed = if !allow_legacy_text || trimmed.starts_with('{') {
        ClientPreferences::from_json_str(&raw)
    } else {
        ClientPreferences::parse_legacy_gui_text(&raw)
    };
    parsed.map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{}: {err}. Repair this file or move it aside to use defaults",
                path.display()
            ),
        )
    })
}

/// Loads shared client preferences from `target` without creating files on disk.
///
/// Rejects symlinks (live or dangling), non-regular files, and malformed files without falling
/// back to legacy files or defaults.
///
/// # Errors
/// Reports symlinks, unreadable files, or malformed files with `InvalidData` / I/O errors.
pub fn load_client_preferences_with_source_for(
    target: &ClientPreferencesTarget,
) -> io::Result<LoadedClientPreferences> {
    match parse_client_preferences_file(&target.path, target.allow_legacy_primary) {
        Ok(preferences) => Ok(LoadedClientPreferences {
            preferences,
            path: target.path.clone(),
            source: PreferencesSource::File(target.path.clone()),
        }),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if let Some(legacy) = &target.legacy_fallback {
                match parse_client_preferences_file(legacy, true) {
                    Ok(preferences) => {
                        return Ok(LoadedClientPreferences {
                            preferences,
                            path: target.path.clone(),
                            source: PreferencesSource::LegacyFallback(legacy.clone()),
                        });
                    }
                    Err(legacy_err) if legacy_err.kind() == ErrorKind::NotFound => {}
                    Err(legacy_err) => return Err(legacy_err),
                }
            }
            Ok(LoadedClientPreferences {
                preferences: ClientPreferences::default(),
                path: target.path.clone(),
                source: PreferencesSource::Defaults,
            })
        }
        Err(err) => Err(err),
    }
}

/// Loads shared client preferences strictly as canonical JSON from `path` with optional read-only
/// `legacy_fallback`.
///
/// Never creates files on disk and never falls back to legacy or defaults when `path` exists
/// (including symlinks) but is unreadable or malformed.
///
/// # Errors
/// Reports symlinks, unreadable files, or malformed files with `InvalidData` / I/O errors.
pub fn load_client_preferences_with_source_at(
    path: &Path,
    legacy_fallback: Option<&Path>,
) -> io::Result<LoadedClientPreferences> {
    let target = ClientPreferencesTarget::canonical(
        path.to_path_buf(),
        legacy_fallback.map(Path::to_path_buf),
    );
    load_client_preferences_with_source_for(&target)
}

/// Loads shared client preferences from the default config target (and read-only legacy fallback).
///
/// # Errors
/// Reports symlinks, unreadable files, or malformed preference files without substituting defaults.
pub fn load_client_preferences_with_source() -> io::Result<LoadedClientPreferences> {
    load_client_preferences_with_source_for(&default_client_preferences_target())
}

/// Loads shared client preferences from `target`.
///
/// # Errors
/// Reports symlinks, unreadable files, or malformed preference files without substituting defaults.
pub fn load_client_preferences_for(
    target: &ClientPreferencesTarget,
) -> io::Result<ClientPreferences> {
    load_client_preferences_with_source_for(target).map(|loaded| loaded.preferences)
}

/// Loads shared client preferences strictly as canonical JSON from `path` with optional read-only
/// `legacy_fallback`.
///
/// # Errors
/// Reports symlinks, unreadable files, or malformed preference files without substituting defaults.
pub fn load_client_preferences_at(
    path: &Path,
    legacy_fallback: Option<&Path>,
) -> io::Result<ClientPreferences> {
    load_client_preferences_with_source_at(path, legacy_fallback).map(|loaded| loaded.preferences)
}

/// Loads shared client preferences from the default config target.
///
/// # Errors
/// Reports symlinks, unreadable files, or malformed preference files without substituting defaults.
pub fn load_client_preferences() -> io::Result<ClientPreferences> {
    load_client_preferences_with_source().map(|loaded| loaded.preferences)
}

/// Atomically saves shared client preferences to `target` with compare-and-swap conflict detection.
///
/// Rejects symlinks before locking, preserves the last valid file on conflict (`WouldBlock`),
/// malformed disk state (`InvalidData`), or failed write, and leaves `legacy_fallback` untouched.
///
/// # Errors
/// Returns `WouldBlock` on concurrent modification, `InvalidData` on a symlink or malformed
/// existing file, or an I/O error if locking or atomic replacement fails.
pub fn save_client_preferences_for(
    target: &ClientPreferencesTarget,
    expected: &ClientPreferences,
    updated: &ClientPreferences,
) -> io::Result<ClientPreferences> {
    let _lock = lock_client_preferences(&target.path)?;
    let current = load_client_preferences_for(target)?;
    check_current(&current, expected, "Preferences")?;
    save_client_preferences_atomic(&target.path, updated)?;
    Ok(*updated)
}

/// Atomically saves shared client preferences strictly as canonical JSON to `path` with
/// compare-and-swap conflict detection.
///
/// # Errors
/// Returns `WouldBlock` on concurrent modification, `InvalidData` on a symlink or malformed
/// existing file, or an I/O error if locking or atomic replacement fails.
pub fn save_client_preferences_at(
    path: &Path,
    legacy_fallback: Option<&Path>,
    expected: &ClientPreferences,
    updated: &ClientPreferences,
) -> io::Result<ClientPreferences> {
    let target = ClientPreferencesTarget::canonical(
        path.to_path_buf(),
        legacy_fallback.map(Path::to_path_buf),
    );
    save_client_preferences_for(&target, expected, updated)
}

/// Atomically saves shared client preferences to the default target with conflict detection.
///
/// # Errors
/// Returns `WouldBlock` on conflict, `InvalidData` on a symlink or malformed file, or an I/O error.
pub fn save_client_preferences(
    expected: &ClientPreferences,
    updated: &ClientPreferences,
) -> io::Result<ClientPreferences> {
    save_client_preferences_for(&default_client_preferences_target(), expected, updated)
}

/// Atomically edits shared client preferences at `target` while holding the writer lock.
///
/// # Errors
/// Returns `WouldBlock` if `expected` does not match the file on disk, `InvalidData` on a symlink
/// or malformed existing file, or an I/O / validation error without altering the existing file.
pub fn edit_client_preferences_for(
    target: &ClientPreferencesTarget,
    expected: Option<&ClientPreferences>,
    edit: impl FnOnce(&mut ClientPreferences) -> Result<(), String>,
) -> io::Result<ClientPreferences> {
    let _lock = lock_client_preferences(&target.path)?;
    let mut current = load_client_preferences_for(target)?;
    if let Some(expected) = expected {
        check_current(&current, expected, "Preferences")?;
    }
    edit(&mut current).map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
    save_client_preferences_atomic(&target.path, &current)?;
    Ok(current)
}

/// Atomically edits shared client preferences at `path` while holding the writer lock.
///
/// # Errors
/// Returns `WouldBlock` if `expected` does not match the file on disk, `InvalidData` on a symlink
/// or malformed existing file, or an I/O / validation error without altering the existing file.
pub fn edit_client_preferences_at(
    path: &Path,
    legacy_fallback: Option<&Path>,
    expected: Option<&ClientPreferences>,
    edit: impl FnOnce(&mut ClientPreferences) -> Result<(), String>,
) -> io::Result<ClientPreferences> {
    let target = ClientPreferencesTarget::canonical(
        path.to_path_buf(),
        legacy_fallback.map(Path::to_path_buf),
    );
    edit_client_preferences_for(&target, expected, edit)
}

/// Atomically edits shared client preferences at the default target while holding the writer lock.
///
/// # Errors
/// Reports symlinks, malformed existing files, validation failures, or I/O failures without overwriting.
pub fn edit_client_preferences(
    edit: impl FnOnce(&mut ClientPreferences) -> Result<(), String>,
) -> io::Result<ClientPreferences> {
    edit_client_preferences_for(&default_client_preferences_target(), None, edit)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensEdit {
    Create { from: String, name: String },
    CreateProfile(Profile),
    Replace { original: String, profile: Profile },
    Move { name: String, position: usize },
    SetHidden { name: String, hidden: bool },
    Delete(String),
    Restore(String),
    Prefer { host: String, name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEdit {
    Save {
        original: Option<String>,
        label: String,
        endpoints: Vec<String>,
        icon: Option<String>,
    },
    Remove(String),
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl LensEdit {
    /// Applies one operation to a draft. Validate the complete draft with `LensBook::try_from`.
    ///
    /// # Errors
    /// Reports an unknown lens or an invalid position.
    pub fn apply(self, config: &mut LensConfig) -> Result<(), String> {
        match self {
            Self::Create { from, name } => {
                let mut p = if same(&from, Lens::General.label()) {
                    Profile::preset(Lens::General)
                } else {
                    config.profile_mut(&from)?.clone()
                };
                p.name = name;
                p.hidden = false;
                // A copy should never silently take over the source's Auto rule.
                p.when = Trigger::Never;
                config.profiles.push(p);
            }
            Self::CreateProfile(profile) => config.profiles.push(profile),
            Self::Replace { original, profile } => {
                let existing = config.profile_mut(&original)?;
                let renamed = existing.name != profile.name;
                *existing = profile;
                if renamed {
                    let new_name = existing.name.clone();
                    for preferred in config.hosts.values_mut().filter(|v| same(v, &original)) {
                        preferred.clone_from(&new_name);
                    }
                }
            }
            Self::Move { name, position } => {
                let i = config.profile_index(&name)?;
                if position == 0 || position > config.profiles.len() {
                    return Err(format!("Position must be 1–{}", config.profiles.len()));
                }
                let p = config.profiles.remove(i);
                config.profiles.insert(position - 1, p);
            }
            Self::SetHidden { name, hidden } => {
                if same(&name, Lens::Auto.label()) {
                    config.hide_auto = hidden;
                } else {
                    config.profile_mut(&name)?.hidden = hidden;
                }
            }
            Self::Delete(name) => {
                let i = config.profile_index(&name)?;
                config.profiles.remove(i);
                config.hosts.retain(|_, preferred| !same(preferred, &name));
            }
            Self::Restore(name) => {
                let preset = LensConfig::default()
                    .profiles
                    .into_iter()
                    .find(|p| same(&p.name, &name))
                    .ok_or_else(|| format!("Unknown preset {name:?}"))?;
                config.profiles.push(preset);
            }
            Self::Prefer { host, name } => {
                if same(&name, Lens::General.label()) {
                    config.clear_preference(&host)?;
                } else {
                    let preferred = if same(&name, Lens::Auto.label()) {
                        Lens::Auto.label().to_owned()
                    } else {
                        config.profile_mut(&name)?.name.clone()
                    };
                    config.hosts.insert(host, preferred);
                }
            }
        }
        Ok(())
    }
}

/// Validates an edit without accessing storage.
///
/// # Errors
/// Reports an unknown lens, invalid operation or invalid resulting book.
pub fn preview_lens(book: &LensBook, edit: &LensEdit) -> Result<LensBook, String> {
    let mut config = book.config().clone();
    edit.clone().apply(&mut config)?;
    LensBook::try_from(config)
}

pub(crate) fn check_current<T: PartialEq>(current: &T, expected: &T, name: &str) -> io::Result<()> {
    if current != expected {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            format!("{name} changed in another client, reload before continuing"),
        ));
    }
    Ok(())
}

/// # Errors
/// Returns `WouldBlock` for a stale book, or an error for invalid edits or storage failures.
pub fn save_lens(expected: &LensBook, edit: LensEdit) -> io::Result<LensBook> {
    update_lenses(Some(expected), |config| edit.apply(config))
}

impl HostEdit {
    fn apply(self, registry: &mut HostRegistry) -> io::Result<()> {
        match self {
            Self::Save {
                original,
                label,
                endpoints,
                icon,
            } => {
                let label = HostId::new(label).map_err(io::Error::other)?;
                if original.as_deref() != Some(label.as_str())
                    && registry.get(label.as_str()).is_some()
                {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("host `{}` already exists", label.as_str()),
                    ));
                }
                if endpoints.is_empty() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "Provide at least one endpoint",
                    ));
                }
                let endpoints = endpoints
                    .iter()
                    .map(|raw| Endpoint::parse(raw))
                    .collect::<Result<_, _>>()
                    .map_err(io::Error::other)?;
                let entry = HostEntry {
                    label,
                    endpoints,
                    icon,
                };
                if let Some(original) = original {
                    let current = registry
                        .hosts
                        .iter_mut()
                        .find(|h| h.label.as_str() == original)
                        .ok_or_else(|| missing_host(&original))?;
                    *current = entry;
                } else {
                    registry.hosts.push(entry);
                }
            }
            Self::Remove(label) => {
                if !registry.remove(&label) {
                    return Err(missing_host(&label));
                }
            }
        }
        Ok(())
    }
}

fn missing_host(label: &str) -> io::Error {
    io::Error::new(ErrorKind::NotFound, format!("host `{label}` not found"))
}

/// # Errors
/// Returns `WouldBlock` for a stale registry, or an error for invalid edits or storage failures.
pub fn save_host(expected: &HostRegistry, edit: HostEdit) -> io::Result<HostRegistry> {
    edit_hosts(|current| {
        check_current(current, expected, "Hosts")?;
        Ok(edit)
    })
}

/// Derives a command from the latest registry while holding the writer lock.
///
/// # Errors
/// Reports failed reads, invalid edits or storage failures.
pub fn edit_hosts(
    edit: impl FnOnce(&HostRegistry) -> io::Result<HostEdit>,
) -> io::Result<HostRegistry> {
    let path = default_hosts_registry_path();
    let _lock = lock_config(&path, "hosts.lock")?;
    let mut current = load_host_registry(&path)?;
    edit(&current)?.apply(&mut current)?;
    save_config(&path, &current)?;
    Ok(current)
}

/// Builds an [`Endpoint::Pair`] from an accepted pairing invite without stamping the local
/// friendly label into `host_id`.
///
/// Places validated `extra_direct_addrs` ahead of `outcome.direct_addrs`, deduplicates, and caps
/// the list at [`MAX_PAIR_DIRECT_ADDRS`]. Prefers `client.config().relay_url` over
/// `outcome.relay_url`.
#[must_use]
pub fn build_paired_host_endpoint(
    client: &PairHelperClient,
    outcome: &AcceptInviteOutcome,
    extra_direct_addrs: &[String],
) -> Endpoint {
    let combined: Vec<String> = extra_direct_addrs
        .iter()
        .chain(outcome.direct_addrs.iter())
        .cloned()
        .collect();
    let direct_addrs = sanitize_direct_addrs(&combined);
    Endpoint::Pair {
        endpoint_id: outcome.host_endpoint_id.as_str().to_owned(),
        relay_url: client
            .config()
            .relay_url
            .clone()
            .or_else(|| outcome.relay_url.clone()),
        host_id: None,
        direct_addrs,
    }
}

/// Atomically saves an accepted `Endpoint::Pair` entry under a user-chosen `label` without
/// stamping `label` into `Endpoint::Pair.host_id`.
///
/// # Errors
/// Returns an `io::Error` if the lock, read, validation, or atomic rename fails.
pub fn save_accepted_pair_host_at(
    path: &std::path::Path,
    label: &HostId,
    endpoint: Endpoint,
) -> io::Result<HostRegistry> {
    endpoint
        .validate()
        .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err.to_string()))?;
    let _lock = lock_config(path, "hosts.lock")?;
    let mut current = load_host_registry(path)?;
    current.upsert_paired_label(label.clone(), endpoint);
    save_config(path, &current)?;
    Ok(current)
}

/// Atomically saves an accepted `Endpoint::Pair` entry into the default host registry under `hosts.lock`.
///
/// # Errors
/// Returns an `io::Error` if the lock, read, validation, or atomic rename fails.
pub fn save_accepted_pair_host(label: &HostId, endpoint: Endpoint) -> io::Result<HostRegistry> {
    save_accepted_pair_host_at(&default_hosts_registry_path(), label, endpoint)
}

/// Atomically upserts a paired `Endpoint::Pair` entry by stable `host_id` under `hosts.lock`.
///
/// # Errors
/// Returns an `io::Error` if the lock, read, validation, or atomic rename fails.
pub fn upsert_paired_host_at(
    path: &std::path::Path,
    stable_host_id: &HostId,
    endpoint: Endpoint,
) -> io::Result<HostRegistry> {
    endpoint
        .validate()
        .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err.to_string()))?;
    let _lock = lock_config(path, "hosts.lock")?;
    let mut current = load_host_registry(path)?;
    current.upsert_by_host_id(stable_host_id, stable_host_id.clone(), vec![endpoint], None);
    save_config(path, &current)?;
    Ok(current)
}

/// Atomically upserts a paired `Endpoint::Pair` entry into the default host registry under `hosts.lock`.
///
/// # Errors
/// Returns an `io::Error` if the lock, read, validation, or atomic rename fails.
pub fn upsert_paired_host(stable_host_id: &HostId, endpoint: Endpoint) -> io::Result<HostRegistry> {
    upsert_paired_host_at(&default_hosts_registry_path(), stable_host_id, endpoint)
}
