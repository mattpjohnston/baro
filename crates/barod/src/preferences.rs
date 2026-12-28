//! Shared edits to client presentation preferences, the local lens book, and the host registry.
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerOrigin};
use baro_core::preferences::ClientPreferences;
use baro_core::profiles::{LensBook, LensConfig, Profile, Trigger, unambiguous_legacy_host_key};
use baro_core::types::{HostId, Lens};

use crate::client::{
    config_dir, default_hosts_registry_path, load_host_registry, lock_config, save_config,
    update_lenses, update_lenses_io,
};
use crate::pairing::{AcceptInviteOutcome, PairHelperClient, sanitize_direct_addrs};

static CLIENT_PREFS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn reject_symlink(path: &Path) -> io::Result<Option<fs::Metadata>> {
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

pub(crate) fn lock_client_preferences(path: &Path) -> io::Result<fs::File> {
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
    Create {
        from: String,
        name: String,
    },
    CreateProfile(Profile),
    Replace {
        original: String,
        profile: Profile,
    },
    Move {
        name: String,
        position: usize,
    },
    SetHidden {
        name: String,
        hidden: bool,
    },
    Delete(String),
    Restore(String),
    /// Legacy bare-label host preference stored in `LensConfig::hosts`.
    Prefer {
        host: String,
        name: String,
    },
    /// Structured [`PeerOrigin::preference_key`] preference stored in `LensConfig::peer_hosts`.
    PreferPeer {
        key: String,
        name: String,
    },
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
    /// Enables an imported-inactive host so live clients may connect to it.
    Activate(String),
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
                    for preferred in config
                        .hosts
                        .values_mut()
                        .chain(config.peer_hosts.values_mut())
                        .filter(|v| same(v, &original))
                    {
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
                config
                    .peer_hosts
                    .retain(|_, preferred| !same(preferred, &name));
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
                if host.starts_with("registry:")
                    || host.starts_with("alias:")
                    || host.starts_with("adhoc:")
                {
                    return Err(format!(
                        "Structured peer key {host:?} must use LensEdit::PreferPeer"
                    ));
                }
                if same(&name, Lens::General.label()) {
                    config.clear_preference(&host)?;
                } else {
                    let preferred = resolve_preferred_lens_name(config, &name)?;
                    config.hosts.insert(host, preferred);
                }
            }
            Self::PreferPeer { key, name } => {
                if same(&name, Lens::General.label()) {
                    config.clear_peer_preference(&key)?;
                } else {
                    let preferred = resolve_preferred_lens_name(config, &name)?;
                    config.set_peer_preference(key, preferred)?;
                }
            }
        }
        Ok(())
    }
}

fn resolve_preferred_lens_name(config: &mut LensConfig, name: &str) -> Result<String, String> {
    if same(name, Lens::Auto.label()) {
        Ok(Lens::Auto.label().to_owned())
    } else {
        Ok(config.profile_mut(name)?.name.clone())
    }
}

fn clear_unambiguous_legacy_host_preference(
    config: &mut LensConfig,
    origin: &PeerOrigin,
    current_hosts: &HostRegistry,
) {
    if let Some(legacy) = unambiguous_legacy_host_key(origin, Some(current_hosts)) {
        config.hosts.remove(legacy);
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

/// Save-time guard ensuring a staged [`LensEdit::Prefer`] still resolves to the same peer
/// identity against the current `hosts.json` on disk before persisting to `lenses.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferTargetGuard {
    pub expected_hosts: HostRegistry,
    pub origin: PeerOrigin,
    pub display_label: String,
}

fn validate_prefer_target_guard(guard: &PreferTargetGuard) -> io::Result<HostRegistry> {
    let current_hosts = load_host_registry(&default_hosts_registry_path())?;
    let stale = match &guard.origin {
        PeerOrigin::Registry { key } => {
            let expected_entry = guard.expected_hosts.get(key.as_str());
            let current_entry = current_hosts.get(key.as_str());
            if expected_entry.is_some() {
                current_entry.is_none()
                    || current_entry != expected_entry
                    || (current_hosts != guard.expected_hosts
                        && guard.display_label != key.as_str())
                    || current_hosts.get(&guard.display_label)
                        != guard.expected_hosts.get(&guard.display_label)
            } else {
                current_entry.is_some() || current_hosts.get(&guard.display_label).is_some()
            }
        }
        PeerOrigin::Local => {
            !guard.display_label.eq_ignore_ascii_case("local")
                && current_hosts.get(&guard.display_label)
                    != guard.expected_hosts.get(&guard.display_label)
        }
        PeerOrigin::CliAlias { .. } | PeerOrigin::CliAdHoc { .. } => {
            current_hosts.get(&guard.display_label)
                != guard.expected_hosts.get(&guard.display_label)
        }
    };
    if stale {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            format!(
                "Host target '{}' changed in another client; reload and reconfirm before saving its preferred lens",
                guard.display_label
            ),
        ));
    }
    Ok(current_hosts)
}

/// # Errors
/// Returns `WouldBlock` for a stale book, or an error for invalid edits or storage failures.
pub fn save_lens(expected: &LensBook, edit: LensEdit) -> io::Result<LensBook> {
    update_lenses(Some(expected), |config| edit.apply(config))
}

/// Saves a lens edit while optionally validating a staged host preference target against the
/// current `hosts.json` registry on disk.
///
/// Lock ordering invariant: when `prefer_guard` is present, acquires `hosts.lock` BEFORE
/// `lenses.lock` and holds `hosts.lock` across both host-target validation and committing
/// `lenses.json`, preventing concurrent host mutations from racing between validation and commit.
///
/// # Errors
/// Returns `WouldBlock` when either `lenses.json` or the guarded host target changed in another
/// client, or an error for invalid edits or storage failures.
pub fn save_lens_checked(
    expected: &LensBook,
    edit: LensEdit,
    prefer_guard: Option<&PreferTargetGuard>,
) -> io::Result<LensBook> {
    save_lens_checked_impl(expected, edit, prefer_guard, || {})
}

fn save_lens_checked_impl(
    expected: &LensBook,
    edit: LensEdit,
    prefer_guard: Option<&PreferTargetGuard>,
    before_commit: impl FnOnce(),
) -> io::Result<LensBook> {
    let _hosts_lock = if prefer_guard.is_some() {
        Some(lock_config(&default_hosts_registry_path(), "hosts.lock")?)
    } else {
        None
    };
    crate::client::update_lenses_io_with_commit_hook(
        Some(expected),
        |config| apply_checked_lens_edit(config, edit, prefer_guard),
        before_commit,
    )
}

fn apply_checked_lens_edit(
    config: &mut LensConfig,
    edit: LensEdit,
    prefer_guard: Option<&PreferTargetGuard>,
) -> io::Result<()> {
    let is_peer_prefer = matches!(edit, LensEdit::PreferPeer { .. });
    let current_hosts = if let Some(guard) = prefer_guard {
        Some(validate_prefer_target_guard(guard)?)
    } else {
        None
    };
    edit.apply(config).map_err(io::Error::other)?;
    if let (Some(guard), Some(current_hosts)) = (prefer_guard, current_hosts)
        && is_peer_prefer
    {
        clear_unambiguous_legacy_host_preference(config, &guard.origin, &current_hosts);
    }
    Ok(())
}

/// Persists a CLI `baro lenses prefer --local <name>` binding strictly for the physical local
/// machine ([`PeerOrigin::Local`]) under `hosts.lock -> lenses.lock` ordering, even when
/// `hosts.json` contains a saved host named `"local"`.
///
/// # Errors
/// Returns an error for unknown lenses, malformed config files, or storage I/O failures.
pub fn prefer_lens_for_cli_local(name: &str) -> io::Result<LensBook> {
    let hosts_path = default_hosts_registry_path();
    let _hosts_lock = lock_config(&hosts_path, "hosts.lock")?;
    let current_hosts = load_host_registry(&hosts_path)?;
    save_cli_peer_preference(&PeerOrigin::Local, &current_hosts, name)
}

/// Resolves a CLI `baro lenses prefer <host> <name>` target using the shared
/// [`PeerOrigin::preference_key`] mapping under strict `hosts.lock -> lenses.lock` ordering.
///
/// Matches saved entries in `hosts.json` (producing `registry:<key>`), maps `"local"` (when not in
/// `hosts.json`) to [`PeerOrigin::Local`] (`"local"`), and maps all other host labels (including
/// `"LOCAL"`, `"mac-studio"`, and not-yet-added host names) to `registry:<host>` inside
/// `LensConfig::peer_hosts`. Also clears any matching static legacy entry in `LensConfig::hosts`
/// via the shared [`unambiguous_legacy_host_key`] helper without touching runtime collision aliases.
///
/// # Errors
/// Returns an error for invalid host labels, unknown lenses, malformed config files, or storage I/O failures.
pub fn prefer_lens_for_cli_host(host: &str, name: &str) -> io::Result<LensBook> {
    if host.trim() != host || HostId::new(host).is_err() {
        return Err(io::Error::other(format!("Invalid host label {host:?}")));
    }
    let hosts_path = default_hosts_registry_path();
    let _hosts_lock = lock_config(&hosts_path, "hosts.lock")?;
    let current_hosts = load_host_registry(&hosts_path)?;
    let origin = if let Some(entry) = current_hosts.get(host) {
        PeerOrigin::Registry {
            key: entry.label.clone(),
        }
    } else if host == "local" {
        PeerOrigin::Local
    } else {
        PeerOrigin::Registry {
            key: HostId::new(host).map_err(io::Error::other)?,
        }
    };
    save_cli_peer_preference(&origin, &current_hosts, name)
}

fn save_cli_peer_preference(
    origin: &PeerOrigin,
    current_hosts: &HostRegistry,
    name: &str,
) -> io::Result<LensBook> {
    let storage_key = origin.preference_key();
    update_lenses_io(None, |config| {
        LensEdit::PreferPeer {
            key: storage_key.clone(),
            name: name.to_owned(),
        }
        .apply(config)
        .map_err(io::Error::other)?;
        clear_unambiguous_legacy_host_preference(config, origin, current_hosts);
        Ok(())
    })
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
                if let Some(ref icon_val) = icon
                    && icon_val.chars().any(char::is_control)
                {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "Host icon cannot contain control characters",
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
                    let label = entry.label.as_str().to_owned();
                    *current = entry;
                    // Only `Activate` enables a host, so an edit or rename keeps it inactive.
                    if registry.activate(&original) {
                        registry.mark_inactive(&label);
                    }
                } else {
                    registry.hosts.push(entry);
                }
            }
            Self::Remove(label) => {
                if !registry.remove(&label) {
                    return Err(missing_host(&label));
                }
            }
            Self::Activate(label) => {
                if registry.get(&label).is_none() {
                    return Err(missing_host(&label));
                }
                registry.activate(&label);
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
    save_host_impl(expected, edit, || {})
}

fn save_host_impl(
    expected: &HostRegistry,
    edit: HostEdit,
    on_contended: impl FnOnce(),
) -> io::Result<HostRegistry> {
    edit_hosts_impl(on_contended, |current| {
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
    edit_hosts_impl(|| {}, edit)
}

fn edit_hosts_impl(
    on_contended: impl FnOnce(),
    edit: impl FnOnce(&HostRegistry) -> io::Result<HostEdit>,
) -> io::Result<HostRegistry> {
    let path = default_hosts_registry_path();
    let _lock = crate::client::lock_config_with_contention_hook(&path, "hosts.lock", on_contended)?;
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

#[cfg(test)]
mod prefer_guard_lock_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    // REASON(2026-12-26): Spawns self in an isolated subprocess so process-wide BARO_HOSTS_PATH/BARO_LENSES_PATH env vars do not affect sibling tests.
    #[expect(clippy::disallowed_types)]
    fn save_lens_checked_holds_hosts_lock_across_validation_and_lens_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        if std::env::var_os("BARO_PREF_LOCK_TEST_CHILD").is_some() {
            return run_prefer_lock_child();
        }
        let dir = std::env::temp_dir().join(format!("baro-pref-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let _cleanup = DirGuard(dir.clone());
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "preferences::prefer_guard_lock_tests::save_lens_checked_holds_hosts_lock_across_validation_and_lens_commit",
                "--nocapture",
            ])
            .env("BARO_PREF_LOCK_TEST_CHILD", "1")
            .env("BARO_HOSTS_PATH", dir.join("hosts.json"))
            .env("BARO_LENSES_PATH", dir.join("lenses.json"))
            .output()?;
        assert!(
            output.status.success(),
            "child lock test failed ({:?}):\nSTDOUT:\n{}\nSTDERR:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn run_prefer_lock_child() -> Result<(), Box<dyn std::error::Error>> {
        let hosts_path = default_hosts_registry_path();
        let initial_hosts = save_host(
            &HostRegistry::default(),
            HostEdit::Save {
                original: None,
                label: String::from("local"),
                endpoints: vec![String::from("tcp://10.0.0.1:47621")],
                icon: None,
            },
        )?;
        let initial_lenses = crate::client::load_lenses()?;
        let guard = PreferTargetGuard {
            expected_hosts: initial_hosts.clone(),
            origin: PeerOrigin::Registry {
                key: HostId::new("local")?,
            },
            display_label: String::from("local-2"),
        };

        // 1. Thread 1 acquires `hosts.lock`, then `lenses.lock`, validates `guard`, builds the
        //    validated `LensBook`, and pauses right inside the persistence commit boundary (just
        //    before `save_config` writes `lenses.json`). A concurrent `save_host` observes real
        //    `WouldBlock` contention at `hosts.lock` entry and must block until commit finishes.
        let (commit_boundary_tx, commit_boundary_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let lenses_t1 = initial_lenses.clone();
        let guard_t1 = guard.clone();
        let t1 = thread::spawn(move || {
            save_lens_checked_impl(
                &lenses_t1,
                LensEdit::PreferPeer {
                    key: String::from("registry:local"),
                    name: String::from("Compute"),
                },
                Some(&guard_t1),
                || {
                    let _ = commit_boundary_tx.send(());
                    let _ = release_rx.recv_timeout(Duration::from_secs(3));
                },
            )
        });

        commit_boundary_rx.recv_timeout(Duration::from_secs(3))?;
        // Prove via non-blocking `try_lock` that BOTH `hosts.lock` and `lenses.lock` remain held
        // right at the `save_config` persistence commit boundary.
        let lenses_path = crate::client::lenses_path();
        assert!(
            crate::client::try_lock_config(&hosts_path, "hosts.lock")?.is_none(),
            "hosts.lock must stay held through the lenses.json commit boundary"
        );
        assert!(
            crate::client::try_lock_config(&lenses_path, "lenses.lock")?.is_none(),
            "lenses.lock must stay held through the lenses.json commit boundary"
        );

        let (t2_contended_tx, t2_contended_rx) = mpsc::channel::<()>();
        let (host_done_tx, host_done_rx) = mpsc::channel::<io::Result<HostRegistry>>();
        let hosts_t2 = initial_hosts.clone();
        let t2 = thread::spawn(move || {
            let res = save_host_impl(
                &hosts_t2,
                HostEdit::Save {
                    original: None,
                    label: String::from("local-2"),
                    endpoints: vec![String::from("tcp://10.0.0.2:47621")],
                    icon: None,
                },
                || {
                    let _ = t2_contended_tx.send(());
                },
            );
            let _ = host_done_tx.send(res);
        });

        // Deterministically synchronizes right after Thread 2 observes `WouldBlock` on `hosts.lock`.
        t2_contended_rx.recv_timeout(Duration::from_secs(3))?;
        assert!(
            crate::client::try_lock_config(&hosts_path, "hosts.lock")?.is_none(),
            "hosts.lock must remain contended while save_lens_checked has not committed yet"
        );
        assert!(
            matches!(host_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "concurrent save_host must remain blocked on hosts.lock until save_lens_checked finishes"
        );
        assert!(
            load_host_registry(&hosts_path)?.get("local-2").is_none(),
            "hosts.json must remain unchanged until save_lens_checked releases hosts.lock"
        );

        release_tx.send(())?;
        let committed_lenses = t1.join().map_err(|_| "t1 panicked")??;
        let committed_hosts = host_done_rx.recv_timeout(Duration::from_secs(3))??;
        t2.join().map_err(|_| "t2 panicked")?;
        assert_committed_lock_results(
            &hosts_path,
            &lenses_path,
            &committed_lenses,
            &committed_hosts,
        )?;
        assert_stale_guard_rejected(&committed_lenses, &guard)?;
        assert_alias_named_registry_local_isolated(&committed_lenses, committed_hosts)
    }

    fn assert_committed_lock_results(
        hosts_path: &Path,
        lenses_path: &Path,
        committed_lenses: &LensBook,
        committed_hosts: &HostRegistry,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert!(
            crate::client::try_lock_config(hosts_path, "hosts.lock")?.is_some(),
            "hosts.lock must be released once both writers finish"
        );
        assert!(
            crate::client::try_lock_config(lenses_path, "lenses.lock")?.is_some(),
            "lenses.lock must be released once both writers finish"
        );
        assert_eq!(
            committed_lenses
                .config()
                .peer_hosts
                .get("registry:local")
                .map(String::as_str),
            Some("Compute")
        );
        assert!(
            committed_lenses.config().hosts.is_empty(),
            "peer_hosts write must never pollute legacy hosts map"
        );
        assert!(committed_hosts.get("local-2").is_some());
        Ok(())
    }

    fn assert_stale_guard_rejected(
        committed_lenses: &LensBook,
        guard: &PreferTargetGuard,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 2. Once `local-2` is on disk, a stale guard expecting `initial_hosts` is rejected with
        //    `WouldBlock` while holding `hosts.lock`.
        let stale_err = save_lens_checked(
            committed_lenses,
            LensEdit::PreferPeer {
                key: String::from("registry:local"),
                name: String::from("Gaming"),
            },
            Some(guard),
        )
        .err()
        .ok_or("expected stale guard rejection")?;
        assert_eq!(stale_err.kind(), ErrorKind::WouldBlock);
        Ok(())
    }

    fn assert_alias_named_registry_local_isolated(
        committed_lenses: &LensBook,
        committed_hosts: HostRegistry,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 3. An alias literally named `registry:local` must NEITHER inherit NOR delete saved
        //    `local`'s `peer_hosts["registry:local"] -> Compute` preference on read, save, or clear.
        let alias_origin = PeerOrigin::CliAlias {
            label: HostId::new("registry:local")?,
        };
        assert_eq!(
            committed_lenses.preferred_name_for_origin(&alias_origin, Some(&committed_hosts)),
            None
        );
        let alias_key = alias_origin.preference_key();
        assert_eq!(alias_key, "alias:registry:local");
        let alias_guard = PreferTargetGuard {
            expected_hosts: committed_hosts,
            origin: alias_origin,
            display_label: String::from("registry:local"),
        };
        let after_alias_set = save_lens_checked(
            committed_lenses,
            LensEdit::PreferPeer {
                key: alias_key.clone(),
                name: String::from("Gaming"),
            },
            Some(&alias_guard),
        )?;
        assert_eq!(
            after_alias_set
                .config()
                .peer_hosts
                .get("registry:local")
                .map(String::as_str),
            Some("Compute")
        );
        assert_eq!(
            after_alias_set
                .config()
                .peer_hosts
                .get(&alias_key)
                .map(String::as_str),
            Some("Gaming")
        );
        let after_alias_clear = save_lens_checked(
            &after_alias_set,
            LensEdit::PreferPeer {
                key: alias_key.clone(),
                name: String::from("Default"),
            },
            Some(&alias_guard),
        )?;
        assert_eq!(
            after_alias_clear
                .config()
                .peer_hosts
                .get("registry:local")
                .map(String::as_str),
            Some("Compute"),
            "clearing alias named `registry:local` must not delete saved `local`'s preference"
        );
        assert!(
            !after_alias_clear
                .config()
                .peer_hosts
                .contains_key(&alias_key)
        );
        assert!(after_alias_clear.config().hosts.is_empty());
        Ok(())
    }
}
