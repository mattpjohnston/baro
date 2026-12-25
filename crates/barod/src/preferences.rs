//! Shared edits to the local lens book and host registry.
use std::io::{self, ErrorKind};

use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::profiles::{LensBook, LensConfig, Profile, Trigger};
use baro_core::types::{HostId, Lens};

use crate::client::{
    default_hosts_registry_path, load_host_registry, lock_config, save_config, update_lenses,
};
use crate::pairing::{AcceptInviteOutcome, PairHelperClient, sanitize_direct_addrs};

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
