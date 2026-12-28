//! Portable settings backups (`baro.settings_backup.v1`) shared by the GUI, TUI and CLI.
//!
//! A backup carries an explicit allowlist: client presentation preferences, lens definitions,
//! per-host lens choices and user-selected saved hosts. Secrets, pairing keys, device trust
//! (`pair://` routes), access grants, daemon settings, telemetry and machine-local socket paths
//! (`unix://`) never enter a backup. A file that carries them is rejected rather than trimmed, so
//! importing can never smuggle in trust or reach a remote machine.
//!
//! Everything here is pure: parsing, validation, export assembly and the restore preview. File
//! I/O and the transactional write live in `barod::backup`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::hosts::{
    Endpoint, HostEntry, HostRegistry, PeerOrigin, is_reserved_preference_key,
    is_valid_peer_host_key,
};
use crate::preferences::ClientPreferences;
use crate::profiles::{LensBook, LensConfig, Profile, SortBy, unambiguous_legacy_host_key};
use crate::types::HostId;

/// Schema identifier written into every portable settings backup.
pub const SETTINGS_BACKUP_SCHEMA: &str = "baro.settings_backup.v1";
const SCHEMA_FAMILY_PREFIX: &str = "baro.settings_backup.";
/// Largest backup file accepted, in bytes.
pub const MAX_BACKUP_BYTES: usize = 1024 * 1024;
/// Largest number of saved hosts accepted in one backup.
pub const MAX_BACKUP_HOSTS: usize = 256;
const MAX_META_CHARS: usize = 64;

/// What a backup never contains, stated once for every interface.
pub const ALWAYS_EXCLUDED: &[&str] = &[
    "Daemon recording settings (daemon.json)",
    "Pairing keys and device trust (pair:// routes)",
    "Remote access grants and device policy",
    "Authentication tokens and secrets",
    "Machine-local sockets (unix://)",
    "Telemetry and recorded history",
];

/// [`ALWAYS_EXCLUDED`] as one short phrase for narrow layouts.
pub const ALWAYS_EXCLUDED_SHORT: &str = "daemon settings, pairing keys and pair:// trust, access grants, tokens, unix:// sockets and telemetry";

/// One allowlisted category of portable settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupSection {
    /// Shared client presentation preferences (`preferences.json`).
    Preferences,
    /// Lens definitions, visibility and order (`lenses.json` profiles).
    Lenses,
    /// Per-host preferred lens choices (`lenses.json` `hosts` and `peer_hosts`).
    HostPreferences,
    /// User-selected saved host entries (`hosts.json`), portable routes only.
    Hosts,
}

impl BackupSection {
    pub const ALL: [Self; 4] = [
        Self::Preferences,
        Self::Lenses,
        Self::HostPreferences,
        Self::Hosts,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preferences => "preferences",
            Self::Lenses => "lenses",
            Self::HostPreferences => "host_preferences",
            Self::Hosts => "hosts",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Preferences => "Preferences",
            Self::Lenses => "Lenses",
            Self::HostPreferences => "Per-host lens choices",
            Self::Hosts => "Saved hosts",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Preferences => "Appearance, themes, motion, density and terminal colors",
            Self::Lenses => "Lens definitions, visibility and order",
            Self::HostPreferences => "Which lens each host opens with",
            Self::Hosts => "Saved host labels with tcp:// and ssh:// routes",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Preferences => 1,
            Self::Lenses => 2,
            Self::HostPreferences => 4,
            Self::Hosts => 8,
        }
    }
}

impl fmt::Display for BackupSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BackupSection {
    type Err = BackupError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL
            .into_iter()
            .find(|section| section.as_str() == normalized)
            .ok_or_else(|| BackupError::UnknownSection(raw.trim().to_owned()))
    }
}

/// Small copyable set of [`BackupSection`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct SectionSet(u8);

impl SectionSet {
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn all() -> Self {
        Self(15)
    }

    #[must_use]
    pub const fn contains(self, section: BackupSection) -> bool {
        self.0 & section.bit() != 0
    }

    pub const fn insert(&mut self, section: BackupSection) {
        self.0 |= section.bit();
    }

    pub const fn remove(&mut self, section: BackupSection) {
        self.0 &= !section.bit();
    }

    pub const fn toggle(&mut self, section: BackupSection) {
        self.0 ^= section.bit();
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub fn iter(self) -> impl Iterator<Item = BackupSection> {
        BackupSection::ALL
            .into_iter()
            .filter(move |section| self.contains(*section))
    }

    /// Parses a comma-separated list such as `preferences,lenses` or `all`.
    ///
    /// # Errors
    /// Returns [`BackupError::UnknownSection`] for unknown names or [`BackupError::NothingSelected`]
    /// for an empty list.
    pub fn parse_list(raw: &str) -> Result<Self, BackupError> {
        let mut set = Self::empty();
        for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if part.eq_ignore_ascii_case("all") {
                set = Self::all();
            } else {
                set.insert(part.parse()?);
            }
        }
        if set.is_empty() {
            return Err(BackupError::NothingSelected);
        }
        Ok(set)
    }
}

impl FromIterator<BackupSection> for SectionSet {
    fn from_iter<I: IntoIterator<Item = BackupSection>>(iter: I) -> Self {
        let mut set = Self::empty();
        for section in iter {
            set.insert(section);
        }
        set
    }
}

impl Serialize for SectionSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

/// How restore treats an entry that differs from a customized local value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Refuse the whole restore while any conflict remains.
    #[default]
    Fail,
    /// Keep the local value for each conflict and restore everything else.
    Skip,
    /// Replace each conflicting local value with the backup's value.
    Overwrite,
}

impl ConflictPolicy {
    pub const ALL: [Self; 3] = [Self::Fail, Self::Skip, Self::Overwrite];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fail => "Stop on conflicts",
            Self::Skip => "Keep local values",
            Self::Overwrite => "Use backup values",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Fail => Self::Skip,
            Self::Skip => Self::Overwrite,
            Self::Overwrite => Self::Fail,
        }
    }
}

impl FromStr for ConflictPolicy {
    type Err = BackupError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|policy| policy.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| BackupError::UnknownPolicy(raw.trim().to_owned()))
    }
}

/// Structured failure for parsing, validating, exporting or previewing a backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupError {
    TooLarge {
        bytes: usize,
    },
    Malformed(String),
    IncompatibleSchema {
        found: String,
    },
    Empty,
    InvalidMetadata(String),
    DuplicateLens(String),
    InvalidLens(String),
    InvalidHostPreference {
        key: String,
        reason: String,
    },
    MissingLensReference {
        key: String,
        lens: String,
    },
    TooManyHosts {
        count: usize,
    },
    DuplicateHost(String),
    InvalidHost {
        label: String,
        reason: String,
    },
    InvalidEndpoint {
        host: String,
        index: usize,
        reason: String,
    },
    ExcludedEndpoint {
        host: String,
        scheme: &'static str,
    },
    UnknownHost(String),
    UnknownSection(String),
    UnknownPolicy(String),
    SectionNotInBackup(BackupSection),
    NothingSelected,
}

impl BackupError {
    /// Stable machine-readable code for JSON output and tests.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "too_large",
            Self::Malformed(_) => "malformed",
            Self::IncompatibleSchema { .. } => "incompatible_schema",
            Self::Empty => "empty",
            Self::InvalidMetadata(_) => "invalid_metadata",
            Self::DuplicateLens(_) => "duplicate_lens",
            Self::InvalidLens(_) => "invalid_lens",
            Self::InvalidHostPreference { .. } => "invalid_host_preference",
            Self::MissingLensReference { .. } => "missing_lens_reference",
            Self::TooManyHosts { .. } => "too_many_hosts",
            Self::DuplicateHost(_) => "duplicate_host",
            Self::InvalidHost { .. } => "invalid_host",
            Self::InvalidEndpoint { .. } => "invalid_endpoint",
            Self::ExcludedEndpoint { .. } => "excluded_endpoint",
            Self::UnknownHost(_) => "unknown_host",
            Self::UnknownSection(_) => "unknown_section",
            Self::UnknownPolicy(_) => "unknown_policy",
            Self::SectionNotInBackup(_) => "section_not_in_backup",
            Self::NothingSelected => "nothing_selected",
        }
    }
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes } => write!(
                f,
                "backup is {bytes} bytes; the limit is {MAX_BACKUP_BYTES} bytes"
            ),
            Self::Malformed(msg) => write!(f, "malformed backup: {msg}"),
            Self::IncompatibleSchema { found } if found.starts_with(SCHEMA_FAMILY_PREFIX) => {
                write!(
                    f,
                    "unsupported backup version `{found}`; this Baro reads `{SETTINGS_BACKUP_SCHEMA}`"
                )
            }
            Self::IncompatibleSchema { found } => write!(
                f,
                "not a Baro settings backup (schema `{found}`, expected `{SETTINGS_BACKUP_SCHEMA}`)"
            ),
            Self::Empty => f.write_str("backup contains no settings sections"),
            Self::InvalidMetadata(msg) => write!(f, "invalid backup metadata: {msg}"),
            Self::DuplicateLens(name) => write!(f, "duplicate lens `{name}` in backup"),
            Self::InvalidLens(msg) => write!(f, "invalid lens in backup: {msg}"),
            Self::InvalidHostPreference { key, reason } => {
                write!(f, "invalid per-host lens choice `{key}`: {reason}")
            }
            Self::MissingLensReference { key, lens } => write!(
                f,
                "per-host lens choice `{key}` refers to lens `{lens}`, which is not defined"
            ),
            Self::TooManyHosts { count } => write!(
                f,
                "backup lists {count} hosts; the limit is {MAX_BACKUP_HOSTS}"
            ),
            Self::DuplicateHost(label) => write!(f, "duplicate host `{label}` in backup"),
            Self::InvalidHost { label, reason } => write!(f, "invalid host `{label}`: {reason}"),
            Self::InvalidEndpoint {
                host,
                index,
                reason,
            } => write!(f, "host `{host}` endpoint {}: {reason}", index + 1),
            Self::ExcludedEndpoint { host, scheme } => write!(
                f,
                "host `{host}` carries a {scheme}:// endpoint, which backups never include ({})",
                excluded_reason(scheme)
            ),
            Self::UnknownHost(label) => write!(f, "no saved host named `{label}`"),
            Self::UnknownSection(raw) => write!(
                f,
                "unknown section `{raw}` (expected preferences, lenses, host_preferences, hosts or all)"
            ),
            Self::UnknownPolicy(raw) => write!(
                f,
                "unknown conflict policy `{raw}` (expected fail, skip or overwrite)"
            ),
            Self::SectionNotInBackup(section) => {
                write!(f, "this backup does not contain `{section}`")
            }
            Self::NothingSelected => f.write_str("choose at least one section"),
        }
    }
}

impl std::error::Error for BackupError {}

fn excluded_reason(scheme: &str) -> &'static str {
    if scheme == "unix" {
        "socket paths are local to one machine"
    } else {
        "it records a device trust decision; pair again on this machine"
    }
}

/// Lens definitions, visibility and order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableLenses {
    pub hide_auto: bool,
    pub profiles: Vec<Profile>,
}

/// Per-host preferred lens choices.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableHostPreferences {
    /// Legacy bare host label -> lens name.
    #[serde(default, deserialize_with = "unique_string_map")]
    pub hosts: BTreeMap<String, String>,
    /// Namespaced peer origin key (`local`, `registry:<label>`, …) -> lens name.
    #[serde(default, deserialize_with = "unique_string_map")]
    pub peer_hosts: BTreeMap<String, String>,
}

impl PortableHostPreferences {
    fn entries(&self) -> impl Iterator<Item = (&String, &String)> {
        self.hosts.iter().chain(self.peer_hosts.iter())
    }
}

fn unique_string_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object of host keys to lens names")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, String>()? {
                if out.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate host key `{key}`"
                    )));
                }
                out.insert(key, value);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(Visitor)
}

/// Wire form of a saved host: label, portable endpoint URIs and optional icon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableHost {
    label: String,
    endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackup {
    schema: String,
    created_at_ms: u64,
    app_version: String,
    source_os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preferences: Option<ClientPreferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lenses: Option<PortableLenses>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_preferences: Option<PortableHostPreferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hosts: Option<Vec<PortableHost>>,
}

#[derive(Deserialize)]
struct SchemaProbe {
    #[serde(default)]
    schema: Option<serde_json::Value>,
}

/// Who wrote a backup and when. Informational only; never used for trust.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupMeta {
    pub created_at_ms: u64,
    pub app_version: String,
    pub source_os: String,
}

/// A validated `baro.settings_backup.v1` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsBackup {
    meta: BackupMeta,
    preferences: Option<ClientPreferences>,
    lenses: Option<PortableLenses>,
    host_preferences: Option<PortableHostPreferences>,
    hosts: Option<Vec<HostEntry>>,
}

impl SettingsBackup {
    /// Parses and fully validates a backup file's contents.
    ///
    /// # Errors
    /// Returns a [`BackupError`] for oversized input, malformed JSON, duplicate keys, unknown
    /// fields, an incompatible schema, or any invalid or excluded entry.
    pub fn from_json_str(raw: &str) -> Result<Self, BackupError> {
        if raw.len() > MAX_BACKUP_BYTES {
            return Err(BackupError::TooLarge { bytes: raw.len() });
        }
        let probe: SchemaProbe = serde_json::from_str(raw).map_err(|err| {
            if err.is_syntax() || err.is_eof() {
                BackupError::Malformed(format!(
                    "invalid JSON at line {}, column {}",
                    err.line(),
                    err.column()
                ))
            } else {
                BackupError::Malformed(String::from("expected a JSON object"))
            }
        })?;
        match probe.schema {
            Some(serde_json::Value::String(schema)) if schema == SETTINGS_BACKUP_SCHEMA => {}
            Some(serde_json::Value::String(schema)) => {
                return Err(BackupError::IncompatibleSchema {
                    found: schema.chars().take(MAX_META_CHARS).collect(),
                });
            }
            Some(_) => {
                return Err(BackupError::Malformed(String::from(
                    "`schema` must be a string",
                )));
            }
            None => {
                return Err(BackupError::Malformed(String::from(
                    "missing `schema`; this is not a Baro settings backup",
                )));
            }
        }
        let raw: RawBackup = serde_json::from_str(raw).map_err(|err| {
            BackupError::Malformed(format!(
                "{} (line {}, column {})",
                strip_serde_position(&err.to_string()),
                err.line(),
                err.column()
            ))
        })?;
        Self::from_raw(raw)
    }

    fn from_raw(raw: RawBackup) -> Result<Self, BackupError> {
        validate_meta("app_version", &raw.app_version)?;
        validate_meta("source_os", &raw.source_os)?;
        if raw.preferences.is_none()
            && raw.lenses.is_none()
            && raw.host_preferences.is_none()
            && raw.hosts.is_none()
        {
            return Err(BackupError::Empty);
        }
        if let Some(lenses) = &raw.lenses {
            validate_lenses(lenses)?;
        }
        if let Some(prefs) = &raw.host_preferences {
            validate_host_preferences(prefs, raw.lenses.as_ref())?;
        }
        let hosts = raw.hosts.map(validate_hosts).transpose()?;
        Ok(Self {
            meta: BackupMeta {
                created_at_ms: raw.created_at_ms,
                app_version: raw.app_version,
                source_os: raw.source_os,
            },
            preferences: raw.preferences,
            lenses: raw.lenses,
            host_preferences: raw.host_preferences,
            hosts,
        })
    }

    /// Serializes the backup to canonical pretty JSON.
    ///
    /// # Errors
    /// Returns [`BackupError::Malformed`] if serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, BackupError> {
        let raw = RawBackup {
            schema: SETTINGS_BACKUP_SCHEMA.to_owned(),
            created_at_ms: self.meta.created_at_ms,
            app_version: self.meta.app_version.clone(),
            source_os: self.meta.source_os.clone(),
            preferences: self.preferences,
            lenses: self.lenses.clone(),
            host_preferences: self.host_preferences.clone(),
            hosts: self.hosts.as_ref().map(|hosts| {
                hosts
                    .iter()
                    .map(|entry| PortableHost {
                        label: entry.label.as_str().to_owned(),
                        endpoints: entry.endpoints.iter().map(ToString::to_string).collect(),
                        icon: entry.icon.clone(),
                    })
                    .collect()
            }),
        };
        serde_json::to_string_pretty(&raw).map_err(|err| BackupError::Malformed(err.to_string()))
    }

    /// Serializes the backup to canonical pretty JSON (with a trailing newline) and verifies that
    /// the exact bytes stay within [`MAX_BACKUP_BYTES`] and pass [`Self::from_json_str`].
    ///
    /// # Errors
    /// Returns [`BackupError::TooLarge`] or another [`BackupError`] if the serialized bytes would
    /// not pass validation on restore.
    pub fn to_validated_json_bytes(&self) -> Result<Vec<u8>, BackupError> {
        let mut json = self.to_json_pretty()?;
        json.push('\n');
        if json.len() > MAX_BACKUP_BYTES {
            return Err(BackupError::TooLarge { bytes: json.len() });
        }
        let reparsed = Self::from_json_str(&json)?;
        if reparsed != *self {
            return Err(BackupError::Malformed(String::from(
                "exported backup failed round-trip verification",
            )));
        }
        Ok(json.into_bytes())
    }

    #[must_use]
    pub const fn meta(&self) -> &BackupMeta {
        &self.meta
    }

    /// Sections present in this backup.
    #[must_use]
    pub fn sections(&self) -> SectionSet {
        let mut set = SectionSet::empty();
        if self.preferences.is_some() {
            set.insert(BackupSection::Preferences);
        }
        if self.lenses.is_some() {
            set.insert(BackupSection::Lenses);
        }
        if self.host_preferences.is_some() {
            set.insert(BackupSection::HostPreferences);
        }
        if self.hosts.is_some() {
            set.insert(BackupSection::Hosts);
        }
        set
    }

    #[must_use]
    pub const fn preferences(&self) -> Option<&ClientPreferences> {
        self.preferences.as_ref()
    }

    #[must_use]
    pub const fn lenses(&self) -> Option<&PortableLenses> {
        self.lenses.as_ref()
    }

    #[must_use]
    pub const fn host_preferences(&self) -> Option<&PortableHostPreferences> {
        self.host_preferences.as_ref()
    }

    /// Saved hosts carried by this backup (empty when the section is absent).
    #[must_use]
    pub fn hosts(&self) -> &[HostEntry] {
        self.hosts.as_deref().unwrap_or_default()
    }

    /// Explicit details for every host this backup carries.
    #[must_use]
    pub fn host_details(&self) -> Vec<HostDetail> {
        self.hosts().iter().map(HostDetail::from_entry).collect()
    }

    /// Short per-section entry counts for summaries.
    #[must_use]
    pub fn summary(&self) -> BackupSummary {
        BackupSummary {
            schema: SETTINGS_BACKUP_SCHEMA,
            meta: self.meta.clone(),
            sections: self.sections(),
            preferences: usize::from(self.preferences.is_some()),
            lenses: self.lenses.as_ref().map_or(0, |l| l.profiles.len()),
            host_preferences: self
                .host_preferences
                .as_ref()
                .map_or(0, |p| p.hosts.len() + p.peer_hosts.len()),
            hosts: self.host_details(),
            excluded: ALWAYS_EXCLUDED,
        }
    }
}

/// Serializable overview of a validated backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupSummary {
    pub schema: &'static str,
    pub meta: BackupMeta,
    pub sections: SectionSet,
    pub preferences: usize,
    pub lenses: usize,
    pub host_preferences: usize,
    pub hosts: Vec<HostDetail>,
    pub excluded: &'static [&'static str],
}

fn strip_serde_position(msg: &str) -> &str {
    msg.find(" at line ")
        .map_or(msg, |idx| msg.get(..idx).unwrap_or(msg))
}

fn validate_meta(field: &str, value: &str) -> Result<(), BackupError> {
    if value.chars().count() > MAX_META_CHARS || value.chars().any(char::is_control) {
        return Err(BackupError::InvalidMetadata(format!(
            "`{field}` must be at most {MAX_META_CHARS} printable characters"
        )));
    }
    Ok(())
}

fn validate_lenses(lenses: &PortableLenses) -> Result<(), BackupError> {
    let mut seen = BTreeSet::new();
    for profile in &lenses.profiles {
        if !seen.insert(profile.name.to_lowercase()) {
            return Err(BackupError::DuplicateLens(profile.name.clone()));
        }
    }
    LensBook::try_from(LensConfig {
        hide_auto: lenses.hide_auto,
        profiles: lenses.profiles.clone(),
        hosts: BTreeMap::new(),
        peer_hosts: BTreeMap::new(),
    })
    .map(drop)
    .map_err(BackupError::InvalidLens)
}

fn lens_names(profiles: &[Profile]) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = profiles.iter().map(|p| p.name.to_lowercase()).collect();
    names.insert(String::from("default"));
    names.insert(String::from("auto"));
    names
}

fn validate_host_preferences(
    prefs: &PortableHostPreferences,
    lenses: Option<&PortableLenses>,
) -> Result<(), BackupError> {
    let invalid = |key: &str, reason: &str| BackupError::InvalidHostPreference {
        key: key.to_owned(),
        reason: reason.to_owned(),
    };
    for key in prefs.hosts.keys() {
        if key.trim() != key || HostId::new(key.as_str()).is_err() {
            return Err(invalid(key, "expected a host label"));
        }
    }
    for key in prefs.peer_hosts.keys() {
        if !is_valid_peer_host_key(key) {
            return Err(invalid(
                key,
                "expected local, registry:<label>, alias:<label> or adhoc:<hash>",
            ));
        }
    }
    for (key, lens) in prefs.entries() {
        if lens.trim().is_empty() || lens.chars().any(char::is_control) {
            return Err(invalid(key, "lens name must be printable and nonempty"));
        }
    }
    if let Some(lenses) = lenses {
        let names = lens_names(&lenses.profiles);
        if let Some((key, lens)) = prefs
            .entries()
            .find(|(_, lens)| !names.contains(&lens.to_lowercase()))
        {
            return Err(BackupError::MissingLensReference {
                key: key.clone(),
                lens: lens.clone(),
            });
        }
    }
    Ok(())
}

fn validate_hosts(raw: Vec<PortableHost>) -> Result<Vec<HostEntry>, BackupError> {
    if raw.len() > MAX_BACKUP_HOSTS {
        return Err(BackupError::TooManyHosts { count: raw.len() });
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for host in raw {
        let label = HostId::new(host.label.as_str())
            .ok()
            .filter(|id| id.as_str() == host.label)
            .ok_or_else(|| BackupError::InvalidHost {
                label: host.label.chars().filter(|c| !c.is_control()).collect(),
                reason: String::from("labels must be printable without surrounding spaces"),
            })?;
        if !seen.insert(host.label.clone()) {
            return Err(BackupError::DuplicateHost(host.label));
        }
        if host.endpoints.is_empty() {
            return Err(BackupError::InvalidHost {
                label: host.label,
                reason: String::from("at least one endpoint is required"),
            });
        }
        if host
            .icon
            .as_deref()
            .is_some_and(|icon| icon.chars().any(char::is_control))
        {
            return Err(BackupError::InvalidHost {
                label: host.label,
                reason: String::from("icon cannot contain control characters"),
            });
        }
        let mut endpoints = Vec::with_capacity(host.endpoints.len());
        for (index, uri) in host.endpoints.iter().enumerate() {
            let endpoint = Endpoint::parse(uri).map_err(|err| BackupError::InvalidEndpoint {
                host: host.label.clone(),
                index,
                reason: err.to_string(),
            })?;
            if !is_portable(&endpoint) {
                return Err(BackupError::ExcludedEndpoint {
                    host: host.label,
                    scheme: endpoint.transport_name(),
                });
            }
            if endpoints.contains(&endpoint) {
                return Err(BackupError::InvalidEndpoint {
                    host: host.label,
                    index,
                    reason: String::from("duplicate endpoint"),
                });
            }
            endpoints.push(endpoint);
        }
        out.push(HostEntry {
            label,
            endpoints,
            icon: host.icon,
        });
    }
    Ok(out)
}

/// Whether an endpoint may travel in a backup. `unix://` paths are machine-local and `pair://`
/// routes encode a verified device trust decision, so neither is portable.
#[must_use]
pub const fn is_portable(endpoint: &Endpoint) -> bool {
    matches!(endpoint, Endpoint::Tcp { .. } | Endpoint::Ssh { .. })
}

/// Exactly what a backup says about one saved host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostDetail {
    pub label: String,
    pub endpoints: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub notes: Vec<&'static str>,
}

impl HostDetail {
    fn from_entry(entry: &HostEntry) -> Self {
        let mut notes = Vec::new();
        if entry
            .endpoints
            .iter()
            .any(|ep| matches!(ep, Endpoint::Tcp { .. }))
        {
            notes.push("tcp:// is unauthenticated and read-only");
        }
        if entry
            .endpoints
            .iter()
            .any(|ep| matches!(ep, Endpoint::Ssh { .. }))
        {
            notes.push("ssh:// uses your own ssh keys when you connect");
        }
        Self {
            label: entry.label.as_str().to_owned(),
            endpoints: entry.endpoints.iter().map(ToString::to_string).collect(),
            icon: entry.icon.clone(),
            notes,
        }
    }

    /// One-line `label  uri, uri` description.
    #[must_use]
    pub fn one_line(&self) -> String {
        format!("{}  {}", self.label, self.endpoints.join(", "))
    }
}

/// The local settings a backup is exported from or compared against.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CurrentSettings {
    pub preferences: ClientPreferences,
    pub lenses: LensBook,
    pub hosts: HostRegistry,
}

/// What to export. `hosts: None` exports every saved host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSelection {
    pub sections: SectionSet,
    pub hosts: Option<BTreeSet<String>>,
}

/// Turns per-host checkbox choices into an explicit host allowlist so unreviewed hosts added
/// concurrently are never exported or restored unexpectedly.
#[must_use]
pub fn host_filter<'a>(
    choices: impl IntoIterator<Item = (&'a str, bool)>,
) -> Option<BTreeSet<String>> {
    Some(
        choices
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(label, _)| label.to_owned())
            .collect(),
    )
}

impl Default for ExportSelection {
    fn default() -> Self {
        Self {
            sections: SectionSet::all(),
            hosts: None,
        }
    }
}

/// An endpoint left out of an export, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OmittedEndpoint {
    pub host: String,
    pub scheme: &'static str,
    pub reason: &'static str,
}

/// What an export included and left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportReport {
    pub sections: SectionSet,
    pub hosts: Vec<HostDetail>,
    pub omitted_endpoints: Vec<OmittedEndpoint>,
    /// Hosts left out because none of their routes are portable.
    pub omitted_hosts: Vec<String>,
    pub excluded: &'static [&'static str],
}

/// Assembles a backup from local settings using only allowlisted fields.
///
/// # Errors
/// Returns [`BackupError::NothingSelected`] for an empty selection or
/// [`BackupError::UnknownHost`] when the host filter names a host that is not saved.
pub fn build_backup(
    current: &CurrentSettings,
    selection: &ExportSelection,
    meta: BackupMeta,
) -> Result<(SettingsBackup, ExportReport), BackupError> {
    if selection.sections.is_empty() {
        return Err(BackupError::NothingSelected);
    }
    validate_meta("app_version", &meta.app_version)?;
    validate_meta("source_os", &meta.source_os)?;
    let sections = selection.sections;
    let config = current.lenses.config();
    let mut report = ExportReport {
        sections,
        hosts: Vec::new(),
        omitted_endpoints: Vec::new(),
        omitted_hosts: Vec::new(),
        excluded: ALWAYS_EXCLUDED,
    };
    let hosts = if sections.contains(BackupSection::Hosts) {
        if let Some(filter) = &selection.hosts
            && let Some(unknown) = filter
                .iter()
                .find(|label| current.hosts.get(label).is_none())
        {
            return Err(BackupError::UnknownHost(unknown.clone()));
        }
        let mut out = Vec::new();
        for entry in current.hosts.list() {
            if selection
                .hosts
                .as_ref()
                .is_some_and(|filter| !filter.contains(entry.label.as_str()))
            {
                continue;
            }
            let mut endpoints = Vec::new();
            for endpoint in &entry.endpoints {
                let round_trips = Endpoint::parse(&endpoint.to_string()).as_ref() == Ok(endpoint);
                if is_portable(endpoint) && round_trips {
                    if !endpoints.contains(endpoint) {
                        endpoints.push(endpoint.clone());
                    }
                } else {
                    report.omitted_endpoints.push(OmittedEndpoint {
                        host: entry.label.as_str().to_owned(),
                        scheme: endpoint.transport_name(),
                        reason: if is_portable(endpoint) {
                            "cannot be written as a portable URI"
                        } else {
                            excluded_reason(endpoint.transport_name())
                        },
                    });
                }
            }
            if endpoints.is_empty() {
                report.omitted_hosts.push(entry.label.as_str().to_owned());
                continue;
            }
            out.push(HostEntry {
                label: entry.label.clone(),
                endpoints,
                icon: entry.icon.clone(),
            });
        }
        if out.len() > MAX_BACKUP_HOSTS {
            return Err(BackupError::TooManyHosts { count: out.len() });
        }
        report.hosts = out.iter().map(HostDetail::from_entry).collect();
        Some(out)
    } else {
        None
    };
    let backup = SettingsBackup {
        meta,
        preferences: sections
            .contains(BackupSection::Preferences)
            .then_some(current.preferences),
        lenses: sections
            .contains(BackupSection::Lenses)
            .then(|| PortableLenses {
                hide_auto: config.hide_auto,
                profiles: config.profiles.clone(),
            }),
        host_preferences: sections.contains(BackupSection::HostPreferences).then(|| {
            PortableHostPreferences {
                hosts: config.hosts.clone(),
                peer_hosts: config.peer_hosts.clone(),
            }
        }),
        hosts,
    };
    let _ = backup.to_validated_json_bytes()?;
    Ok((backup, report))
}

/// What to restore. `hosts: None` restores every host the backup carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreSelection {
    pub sections: SectionSet,
    pub hosts: Option<BTreeSet<String>>,
}

impl RestoreSelection {
    /// Selects everything the backup contains.
    #[must_use]
    pub fn everything_in(backup: &SettingsBackup) -> Self {
        Self {
            sections: backup.sections(),
            hosts: None,
        }
    }
}

/// How an incoming entry compares with the local value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    /// Not present locally.
    Added,
    /// Present locally at its built-in default, so restoring loses nothing.
    Updated,
    /// Identical locally.
    Unchanged,
    /// Present locally with a customized, different value.
    Conflict,
}

impl EntryStatus {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Updated => "Updated",
            Self::Unchanged => "Unchanged",
            Self::Conflict => "Conflict",
        }
    }
}

/// What restore does with an entry under the chosen policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryAction {
    Write,
    KeepLocal,
    BlocksRestore,
    Nothing,
}

impl EntryAction {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Write => "will write",
            Self::KeepLocal => "keeps local",
            Self::BlocksRestore => "blocks restore",
            Self::Nothing => "no change",
        }
    }

    const fn for_status(status: EntryStatus, policy: ConflictPolicy) -> Self {
        match (status, policy) {
            (EntryStatus::Added | EntryStatus::Updated, _)
            | (EntryStatus::Conflict, ConflictPolicy::Overwrite) => Self::Write,
            (EntryStatus::Conflict, ConflictPolicy::Skip) => Self::KeepLocal,
            (EntryStatus::Conflict, ConflictPolicy::Fail) => Self::BlocksRestore,
            (EntryStatus::Unchanged, _) => Self::Nothing,
        }
    }
}

/// One compared entry in a restore preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffEntry {
    pub section: BackupSection,
    pub key: String,
    pub status: EntryStatus,
    pub action: EntryAction,
    pub local: Option<String>,
    pub incoming: String,
}

/// A per-host choice whose lens would not exist after restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingLensRef {
    pub key: String,
    pub lens: String,
}

/// Entry counts by status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct DiffCounts {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub conflicts: usize,
}

impl DiffCounts {
    /// Short summary naming only nonzero counts, such as `1 added · 2 conflicts`.
    #[must_use]
    pub fn summary(&self) -> String {
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let parts: Vec<String> = [
            (self.added, "added", "added"),
            (self.updated, "updated", "updated"),
            (self.unchanged, "unchanged", "unchanged"),
            (self.conflicts, "conflict", "conflicts"),
        ]
        .into_iter()
        .filter(|(n, _, _)| *n > 0)
        .map(|(n, one, many)| plural(n, one, many))
        .collect();
        if parts.is_empty() {
            String::from("nothing to compare")
        } else {
            parts.join(" · ")
        }
    }

    fn record(&mut self, status: EntryStatus) {
        match status {
            EntryStatus::Added => self.added += 1,
            EntryStatus::Updated => self.updated += 1,
            EntryStatus::Unchanged => self.unchanged += 1,
            EntryStatus::Conflict => self.conflicts += 1,
        }
    }
}

/// Pure preview of a restore: every compared entry, conflicts, missing lens references and
/// exactly which host details would be imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortableBackupDiff {
    pub policy: ConflictPolicy,
    pub sections: SectionSet,
    pub entries: Vec<DiffEntry>,
    pub missing_lens_references: Vec<MissingLensRef>,
    pub included_hosts: Vec<HostDetail>,
    pub counts: DiffCounts,
}

impl PortableBackupDiff {
    /// Counts for one section.
    #[must_use]
    pub fn counts_for(&self, section: BackupSection) -> DiffCounts {
        let mut counts = DiffCounts::default();
        for entry in self.entries.iter().filter(|e| e.section == section) {
            counts.record(entry.status);
        }
        counts
    }

    /// Whether restore must refuse under the chosen policy.
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        !self.missing_lens_references.is_empty()
            || (self.policy == ConflictPolicy::Fail && self.counts.conflicts > 0)
    }

    /// Readable reason restore is refused, if it is.
    #[must_use]
    pub fn blocked_reason(&self) -> Option<String> {
        if let Some(missing) = self.missing_lens_references.first() {
            return Some(format!(
                "{} per-host lens choice(s) refer to lenses that would not exist, starting with `{}` → `{}`. Include lenses or restore them first",
                self.missing_lens_references.len(),
                missing.key,
                missing.lens
            ));
        }
        (self.policy == ConflictPolicy::Fail && self.counts.conflicts > 0).then(|| {
            format!(
                "{} conflict(s) with customized local settings. Choose skip to keep local values or overwrite to use the backup",
                self.counts.conflicts
            )
        })
    }

    /// Whether restore would write anything.
    #[must_use]
    pub fn has_writes(&self) -> bool {
        !self.is_blocked() && self.entries.iter().any(|e| e.action == EntryAction::Write)
    }

    fn push(
        &mut self,
        section: BackupSection,
        key: impl Into<String>,
        status: EntryStatus,
        local: Option<String>,
        incoming: String,
    ) -> bool {
        let action = EntryAction::for_status(status, self.policy);
        self.counts.record(status);
        self.entries.push(DiffEntry {
            section,
            key: key.into(),
            status,
            action,
            local,
            incoming,
        });
        action == EntryAction::Write
    }
}

/// Files a restore would replace. Every field is `None` when the restore is blocked or nothing
/// changes for that file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub diff: PortableBackupDiff,
    pub preferences: Option<ClientPreferences>,
    pub lenses: Option<LensBook>,
    pub hosts: Option<HostRegistry>,
}

impl RestorePlan {
    /// Whether any file would change.
    #[must_use]
    pub const fn has_writes(&self) -> bool {
        self.preferences.is_some() || self.lenses.is_some() || self.hosts.is_some()
    }

    /// Settings files this plan would replace, in write order.
    #[must_use]
    pub fn target_files(&self) -> Vec<&'static str> {
        [
            (self.preferences.is_some(), "preferences.json"),
            (self.lenses.is_some(), "lenses.json"),
            (self.hosts.is_some(), "hosts.json"),
        ]
        .into_iter()
        .filter_map(|(writes, name)| writes.then_some(name))
        .collect()
    }
}

/// Pure restore preview without the planned file contents.
///
/// # Errors
/// See [`plan_restore`].
pub fn preview_restore(
    backup: &SettingsBackup,
    current: &CurrentSettings,
    selection: &RestoreSelection,
    policy: ConflictPolicy,
) -> Result<PortableBackupDiff, BackupError> {
    plan_restore(backup, current, selection, policy).map(|plan| plan.diff)
}

/// Compares a backup with local settings and computes the files a restore would write.
///
/// # Errors
/// Returns [`BackupError::NothingSelected`], [`BackupError::SectionNotInBackup`] or
/// [`BackupError::UnknownHost`] for an invalid selection, or [`BackupError::InvalidLens`] if the
/// merged lens book would be invalid.
pub fn plan_restore(
    backup: &SettingsBackup,
    current: &CurrentSettings,
    selection: &RestoreSelection,
    policy: ConflictPolicy,
) -> Result<RestorePlan, BackupError> {
    if selection.sections.is_empty() {
        return Err(BackupError::NothingSelected);
    }
    let available = backup.sections();
    if let Some(missing) = selection.sections.iter().find(|s| !available.contains(*s)) {
        return Err(BackupError::SectionNotInBackup(missing));
    }
    let restore_hosts = selection.sections.contains(BackupSection::Hosts);
    if restore_hosts
        && let Some(filter) = &selection.hosts
        && let Some(unknown) = filter.iter().find(|label| {
            !backup
                .hosts()
                .iter()
                .any(|h| h.label.as_str() == label.as_str())
        })
    {
        return Err(BackupError::UnknownHost(unknown.clone()));
    }

    let mut diff = PortableBackupDiff {
        policy,
        sections: selection.sections,
        entries: Vec::new(),
        missing_lens_references: Vec::new(),
        included_hosts: Vec::new(),
        counts: DiffCounts::default(),
    };

    // Merged first because a restored host can take over a legacy per-host lens label.
    let hosts = backup
        .hosts
        .as_ref()
        .filter(|_| restore_hosts)
        .map(|incoming| {
            let chosen: Vec<&HostEntry> = incoming
                .iter()
                .filter(|h| {
                    selection
                        .hosts
                        .as_ref()
                        .is_none_or(|filter| filter.contains(h.label.as_str()))
                })
                .collect();
            diff.included_hosts = chosen.iter().map(|h| HostDetail::from_entry(h)).collect();
            merge_hosts(&mut diff, &current.hosts, &chosen)
        });

    let preferences = backup
        .preferences
        .filter(|_| selection.sections.contains(BackupSection::Preferences))
        .map(|incoming| merge_preferences(&mut diff, current.preferences, incoming));

    let local_config = current.lenses.config();
    let mut config = local_config.clone();
    if let Some(lenses) = backup
        .lenses
        .as_ref()
        .filter(|_| selection.sections.contains(BackupSection::Lenses))
    {
        merge_lenses(&mut diff, &mut config, lenses);
    }
    if let Some(prefs) = backup
        .host_preferences
        .as_ref()
        .filter(|_| selection.sections.contains(BackupSection::HostPreferences))
    {
        let owners = LegacyOwners {
            before: &current.hosts,
            after: hosts.as_ref().unwrap_or(&current.hosts),
        };
        merge_host_preferences(&mut diff, &mut config, prefs, owners);
    }
    diff.entries.sort_by_key(|entry| entry.section);

    if diff.is_blocked() {
        return Ok(RestorePlan {
            diff,
            preferences: None,
            lenses: None,
            hosts: None,
        });
    }
    let lenses = if config == *local_config {
        None
    } else {
        Some(LensBook::try_from(config).map_err(BackupError::InvalidLens)?)
    };
    Ok(RestorePlan {
        diff,
        preferences: preferences.filter(|p| *p != current.preferences),
        lenses,
        hosts: hosts.filter(|h| *h != current.hosts),
    })
}

fn classify<T: PartialEq>(local: &T, incoming: &T, local_is_default: bool) -> EntryStatus {
    if local == incoming {
        EntryStatus::Unchanged
    } else if local_is_default {
        EntryStatus::Updated
    } else {
        EntryStatus::Conflict
    }
}

fn preference_fields(p: ClientPreferences) -> [(&'static str, String); 9] {
    let on_off = |v: bool| String::from(if v { "on" } else { "off" });
    [
        ("appearance", p.appearance.as_str().to_owned()),
        ("light_theme", p.light_theme.as_str().to_owned()),
        ("dark_theme", p.dark_theme.as_str().to_owned()),
        ("motion", p.motion.as_str().to_owned()),
        ("cursor_trail", on_off(p.cursor_trail)),
        ("cursor_effect", p.cursor_effect.as_str().to_owned()),
        ("glass", on_off(p.glass)),
        ("window_density", p.window_density.as_str().to_owned()),
        ("terminal_colors", p.terminal_colors.as_str().to_owned()),
    ]
}

fn merge_preferences(
    diff: &mut PortableBackupDiff,
    local: ClientPreferences,
    incoming: ClientPreferences,
) -> ClientPreferences {
    let defaults = preference_fields(ClientPreferences::default());
    let mut write = [false; 9];
    for (((slot, (key, loc)), (_, inc)), (_, def)) in write
        .iter_mut()
        .zip(preference_fields(local))
        .zip(preference_fields(incoming))
        .zip(defaults)
    {
        let status = classify(&loc, &inc, loc == def);
        *slot = diff.push(BackupSection::Preferences, key, status, Some(loc), inc);
    }
    let pick = |idx: usize| write.get(idx).copied().unwrap_or(false);
    ClientPreferences {
        appearance: if pick(0) {
            incoming.appearance
        } else {
            local.appearance
        },
        light_theme: if pick(1) {
            incoming.light_theme
        } else {
            local.light_theme
        },
        dark_theme: if pick(2) {
            incoming.dark_theme
        } else {
            local.dark_theme
        },
        motion: if pick(3) {
            incoming.motion
        } else {
            local.motion
        },
        cursor_trail: if pick(4) {
            incoming.cursor_trail
        } else {
            local.cursor_trail
        },
        cursor_effect: if pick(5) {
            incoming.cursor_effect
        } else {
            local.cursor_effect
        },
        glass: if pick(6) { incoming.glass } else { local.glass },
        window_density: if pick(7) {
            incoming.window_density
        } else {
            local.window_density
        },
        terminal_colors: if pick(8) {
            incoming.terminal_colors
        } else {
            local.terminal_colors
        },
    }
}

fn describe_profile(profile: &Profile) -> String {
    let sort = match profile.sort {
        SortBy::Cpu => "cpu",
        SortBy::Memory => "memory",
        SortBy::Io => "io",
        SortBy::Vram => "vram",
        SortBy::Name => "name",
    };
    let mut text = format!(
        "base {} · {} · {} metric(s) · sort {sort}",
        profile.base.label(),
        if profile.hidden { "hidden" } else { "shown" },
        profile.metrics.len(),
    );
    if !profile.filter.is_empty() {
        let _ = write!(text, " · filter {:?}", profile.filter);
    }
    text
}

fn is_unmodified_preset(profile: &Profile) -> bool {
    *profile == Profile::preset(profile.base)
}

fn merge_lenses(diff: &mut PortableBackupDiff, config: &mut LensConfig, incoming: &PortableLenses) {
    let visibility = |hidden: bool| String::from(if hidden { "hidden" } else { "shown" });
    let auto_status = classify(&config.hide_auto, &incoming.hide_auto, !config.hide_auto);
    if diff.push(
        BackupSection::Lenses,
        "Auto lens",
        auto_status,
        Some(visibility(config.hide_auto)),
        visibility(incoming.hide_auto),
    ) {
        config.hide_auto = incoming.hide_auto;
    }

    let find_local = |name: &str| {
        let key = name.to_lowercase();
        config
            .profiles
            .iter()
            .find(|p| p.name.to_lowercase() == key)
    };
    let mut writes: Vec<bool> = Vec::with_capacity(incoming.profiles.len());
    for profile in &incoming.profiles {
        let local = find_local(&profile.name);
        let status = local.map_or(EntryStatus::Added, |l| {
            classify(l, profile, is_unmodified_preset(l))
        });
        writes.push(diff.push(
            BackupSection::Lenses,
            profile.name.clone(),
            status,
            local.map(describe_profile),
            describe_profile(profile),
        ));
    }

    let incoming_common: Vec<String> = incoming
        .profiles
        .iter()
        .filter(|p| find_local(&p.name).is_some())
        .map(|p| p.name.to_lowercase())
        .collect();
    let local_common: Vec<String> = config
        .profiles
        .iter()
        .map(|p| p.name.to_lowercase())
        .filter(|name| incoming_common.contains(name))
        .collect();
    let mut apply_order = true;
    if incoming_common.len() >= 2 {
        let default_order = config.profiles == LensConfig::default().profiles;
        let status = classify(&local_common, &incoming_common, default_order);
        let wrote = diff.push(
            BackupSection::Lenses,
            "Lens order",
            status,
            Some(local_common.join(", ")),
            incoming_common.join(", "),
        );
        apply_order = status == EntryStatus::Unchanged || wrote;
    }

    config.profiles =
        merge_profile_list(&config.profiles, &incoming.profiles, &writes, apply_order);
}

fn merge_profile_list(
    local_profiles: &[Profile],
    incoming_profiles: &[Profile],
    writes: &[bool],
    apply_order: bool,
) -> Vec<Profile> {
    let find_local = |name: &str| {
        let key = name.to_lowercase();
        local_profiles.iter().find(|p| p.name.to_lowercase() == key)
    };
    let write_for = |name: &str| {
        let key = name.to_lowercase();
        incoming_profiles
            .iter()
            .zip(writes)
            .find(|(p, _)| p.name.to_lowercase() == key)
            .map(|(p, write)| (p, *write))
    };
    let mut merged: Vec<Profile> =
        Vec::with_capacity(local_profiles.len() + incoming_profiles.len());
    if apply_order {
        let mut common_slots: Vec<Profile> = Vec::new();
        let mut before_common: Vec<Vec<Profile>> = Vec::new();
        let mut pending_new: Vec<Profile> = Vec::new();
        for (profile, write) in incoming_profiles.iter().zip(writes) {
            if let Some(local) = find_local(&profile.name) {
                before_common.push(std::mem::take(&mut pending_new));
                common_slots.push(if *write {
                    profile.clone()
                } else {
                    local.clone()
                });
            } else if *write {
                pending_new.push(profile.clone());
            }
        }
        let mut common_iter = common_slots.into_iter().zip(before_common);
        for local in local_profiles {
            if write_for(&local.name).is_none() {
                merged.push(local.clone());
            } else if let Some((chosen, prefix_new)) = common_iter.next() {
                merged.extend(prefix_new);
                merged.push(chosen);
            }
        }
        merged.extend(pending_new);
    } else {
        for local in local_profiles {
            match write_for(&local.name) {
                Some((profile, true)) => merged.push(profile.clone()),
                _ => merged.push(local.clone()),
            }
        }
        for (profile, write) in incoming_profiles.iter().zip(writes) {
            if *write && find_local(&profile.name).is_none() {
                merged.push(profile.clone());
            }
        }
    }
    merged
}

fn peer_key_origin(key: &str) -> Option<PeerOrigin> {
    if key == "local" {
        return Some(PeerOrigin::Local);
    }
    if let Some(rest) = key.strip_prefix("registry:") {
        return HostId::new(rest)
            .ok()
            .map(|key| PeerOrigin::Registry { key });
    }
    if let Some(rest) = key.strip_prefix("alias:") {
        return HostId::new(rest)
            .ok()
            .map(|label| PeerOrigin::CliAlias { label });
    }
    None
}

/// Saved hosts before and after the restore. A legacy label belongs to a CLI alias only when
/// neither registry has a saved host with that label.
#[derive(Clone, Copy)]
struct LegacyOwners<'a> {
    before: &'a HostRegistry,
    after: &'a HostRegistry,
}

impl LegacyOwners<'_> {
    fn legacy_key_for_peer(self, key: &str) -> Option<String> {
        let origin = peer_key_origin(key)?;
        unambiguous_legacy_host_key(&origin, Some(self.before))?;
        unambiguous_legacy_host_key(&origin, Some(self.after)).map(str::to_owned)
    }

    fn has_saved_host(self, label: &str) -> bool {
        self.before.get(label).is_some() || self.after.get(label).is_some()
    }
}

fn structured_shadow_for_legacy(
    key: &str,
    owners: LegacyOwners<'_>,
    orig_peer: &BTreeMap<String, String>,
    incoming_peer: &BTreeMap<String, String>,
) -> Option<(String, String)> {
    let mut candidates = Vec::new();
    if key == "local" {
        candidates.push(String::from("local"));
    } else if !is_reserved_preference_key(key) {
        candidates.push(format!("registry:{key}"));
        if !owners.has_saved_host(key) {
            candidates.push(format!("alias:{key}"));
        }
    }
    candidates
        .into_iter()
        .filter(|peer_key| !incoming_peer.contains_key(peer_key))
        .find_map(|peer_key| orig_peer.get(&peer_key).map(|val| (peer_key, val.clone())))
}

fn merge_host_preferences(
    diff: &mut PortableBackupDiff,
    config: &mut LensConfig,
    incoming: &PortableHostPreferences,
    owners: LegacyOwners<'_>,
) {
    let names = lens_names(&config.profiles);
    let orig_legacy = config.hosts.clone();
    let orig_peer = config.peer_hosts.clone();

    for (key, lens) in &incoming.hosts {
        let shadow_peer =
            structured_shadow_for_legacy(key, owners, &orig_peer, &incoming.peer_hosts);
        let local = shadow_peer
            .as_ref()
            .map(|(_, val)| val.clone())
            .or_else(|| orig_legacy.get(key).cloned());
        let status = local.as_ref().map_or(EntryStatus::Added, |l| {
            if l.eq_ignore_ascii_case(lens) {
                if orig_legacy
                    .get(key)
                    .is_some_and(|v| v.eq_ignore_ascii_case(lens))
                {
                    EntryStatus::Unchanged
                } else {
                    EntryStatus::Updated
                }
            } else {
                EntryStatus::Conflict
            }
        });
        let display_key = format!("{key} (legacy label)");
        if diff.push(
            BackupSection::HostPreferences,
            display_key.clone(),
            status,
            local,
            lens.clone(),
        ) {
            if names.contains(&lens.to_lowercase()) {
                config.hosts.insert(key.clone(), lens.clone());
                if let Some((peer_key, _)) = shadow_peer {
                    config.peer_hosts.remove(&peer_key);
                }
            } else {
                diff.missing_lens_references.push(MissingLensRef {
                    key: display_key,
                    lens: lens.clone(),
                });
            }
        }
    }

    for (key, lens) in &incoming.peer_hosts {
        let fallback_legacy = (!orig_peer.contains_key(key))
            .then(|| {
                owners
                    .legacy_key_for_peer(key)
                    .and_then(|legacy| orig_legacy.get(&legacy).map(|val| (legacy, val.clone())))
            })
            .flatten();
        let local = orig_peer
            .get(key)
            .cloned()
            .or_else(|| fallback_legacy.as_ref().map(|(_, val)| val.clone()));
        let status = local.as_ref().map_or(EntryStatus::Added, |l| {
            if l.eq_ignore_ascii_case(lens) {
                if orig_peer.contains_key(key) {
                    EntryStatus::Unchanged
                } else {
                    EntryStatus::Updated
                }
            } else {
                EntryStatus::Conflict
            }
        });
        if diff.push(
            BackupSection::HostPreferences,
            key.clone(),
            status,
            local,
            lens.clone(),
        ) {
            if names.contains(&lens.to_lowercase()) {
                config.peer_hosts.insert(key.clone(), lens.clone());
                if let Some((legacy_key, _)) = fallback_legacy
                    && !incoming.hosts.contains_key(&legacy_key)
                {
                    config.hosts.remove(&legacy_key);
                }
            } else {
                diff.missing_lens_references.push(MissingLensRef {
                    key: key.clone(),
                    lens: lens.clone(),
                });
            }
        }
    }
}

fn merge_hosts(
    diff: &mut PortableBackupDiff,
    local: &HostRegistry,
    incoming: &[&HostEntry],
) -> HostRegistry {
    let mut registry = local.clone();
    for entry in incoming {
        let describe = |endpoints: &[Endpoint], icon: Option<&String>| {
            let uris: Vec<String> = endpoints.iter().map(ToString::to_string).collect();
            let mut text = if uris.is_empty() {
                String::from("no portable routes")
            } else {
                uris.join(", ")
            };
            if let Some(icon) = icon {
                let _ = write!(text, " · icon {icon}");
            }
            text
        };
        let existing = registry.get(entry.label.as_str()).cloned();
        let status = existing.as_ref().map_or(EntryStatus::Added, |l| {
            let portable: Vec<Endpoint> = l
                .endpoints
                .iter()
                .filter(|e| is_portable(e))
                .cloned()
                .collect();
            classify(
                &(portable, l.icon.clone()),
                &(entry.endpoints.clone(), entry.icon.clone()),
                false,
            )
        });
        let local_text = existing.as_ref().map(|l| {
            let portable: Vec<Endpoint> = l
                .endpoints
                .iter()
                .filter(|e| is_portable(e))
                .cloned()
                .collect();
            let kept = l.endpoints.len() - portable.len();
            let mut text = describe(&portable, l.icon.as_ref());
            if kept > 0 {
                let _ = write!(text, " · {kept} local-only route(s) kept");
            }
            text
        });
        if diff.push(
            BackupSection::Hosts,
            entry.label.as_str(),
            status,
            local_text,
            describe(&entry.endpoints, entry.icon.as_ref()),
        ) {
            let mut endpoints: Vec<Endpoint> = existing.map_or_default(|l| {
                l.endpoints
                    .into_iter()
                    .filter(|e| !is_portable(e))
                    .collect()
            });
            endpoints.extend(entry.endpoints.iter().cloned());
            registry.upsert(HostEntry {
                label: entry.label.clone(),
                endpoints,
                icon: entry.icon.clone(),
            });
            // Restored hosts stay inactive until explicitly enabled so restore never initiates
            // a remote connection automatically.
            registry.mark_inactive(entry.label.as_str());
        }
    }
    registry
}
