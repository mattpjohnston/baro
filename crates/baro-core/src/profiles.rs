//! Client-side lens preferences. The wire format and collectors never depend on these settings.
use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::history::HistoryStore;
use crate::lens::{
    CPU_PSI_WARNING, EvaluatedView, ExtraWorkloadColumn, MEMORY_WARNING, evaluate_profile,
};
use crate::types::{HostId, Lens, SystemSnapshot};
use crate::workloads::{WorkloadGroup, group_by};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Metric {
    Cpu,
    Memory,
    Gpu,
    Storage,
    Network,
    Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    Cpu,
    Memory,
    Io,
    Vram,
    Name,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Grouping {
    Workload,
    Process,
}

/// An explicit opt-in rule for Auto. First matching visible profile wins within a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Never,
    Frames,
    Compute,
    Sessions,
    Storage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    pub base: Lens,
    pub hidden: bool,
    pub when: Trigger,
    pub metrics: Vec<Metric>,
    pub ribbon: bool,
    pub column: ExtraWorkloadColumn,
    pub grouping: Grouping,
    pub sort: SortBy,
    pub filter: String,
    pub memory_warning: u8,
    pub cpu_psi_warning: u8,
}

impl Profile {
    #[must_use]
    pub fn preset(base: Lens) -> Self {
        let mut metrics = vec![
            Metric::Cpu,
            Metric::Memory,
            Metric::Gpu,
            Metric::Storage,
            Metric::Network,
        ];
        let (when, column, sort) = match base {
            Lens::Gaming => {
                metrics.push(Metric::Frame);
                (Trigger::Frames, ExtraWorkloadColumn::Vram, SortBy::Cpu)
            }
            Lens::MlCompute => (Trigger::Compute, ExtraWorkloadColumn::Vram, SortBy::Vram),
            Lens::Agents => (Trigger::Sessions, ExtraWorkloadColumn::Io, SortBy::Cpu),
            Lens::Server => {
                metrics.retain(|m| *m != Metric::Gpu);
                (Trigger::Never, ExtraWorkloadColumn::Io, SortBy::Io)
            }
            Lens::General | Lens::Auto => (Trigger::Never, ExtraWorkloadColumn::Io, SortBy::Cpu),
        };
        Self {
            name: base.label().to_owned(),
            base,
            hidden: false,
            when,
            metrics,
            ribbon: true,
            column,
            grouping: Grouping::Workload,
            sort,
            filter: String::new(),
            memory_warning: MEMORY_WARNING,
            cpu_psi_warning: CPU_PSI_WARNING,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LensConfig {
    pub hide_auto: bool,
    pub profiles: Vec<Profile>,
    #[serde(default)]
    pub hosts: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_hosts: BTreeMap<String, String>,
}

impl Default for LensConfig {
    fn default() -> Self {
        Self {
            hide_auto: false,
            profiles: [Lens::Agents, Lens::MlCompute, Lens::Gaming, Lens::Server]
                .into_iter()
                .map(Profile::preset)
                .collect(),
            hosts: BTreeMap::new(),
            peer_hosts: BTreeMap::new(),
        }
    }
}

impl LensConfig {
    fn valid_host(host: &str) -> bool {
        host.trim() == host && HostId::new(host).is_ok()
    }

    /// # Errors
    /// Returns an error for an invalid host label, even if there is no saved preference.
    pub fn clear_preference(&mut self, host: &str) -> Result<(), String> {
        if !Self::valid_host(host) {
            return Err(format!("Invalid host label {host:?}"));
        }
        self.hosts.remove(host);
        Ok(())
    }

    /// Stores a structured origin-keyed preference in [`Self::peer_hosts`] without touching legacy
    /// [`Self::hosts`].
    ///
    /// # Errors
    /// Returns an error if `key` is not a valid canonical [`crate::hosts::PeerOrigin::preference_key`].
    pub fn set_peer_preference(&mut self, key: String, preferred: String) -> Result<(), String> {
        if !crate::hosts::is_valid_peer_host_key(&key) {
            return Err(format!("Invalid peer preference key {key:?}"));
        }
        self.peer_hosts.insert(key, preferred);
        Ok(())
    }

    /// Removes a structured origin-keyed preference from [`Self::peer_hosts`].
    ///
    /// # Errors
    /// Returns an error if `key` is not a valid canonical [`crate::hosts::PeerOrigin::preference_key`].
    pub fn clear_peer_preference(&mut self, key: &str) -> Result<(), String> {
        if !crate::hosts::is_valid_peer_host_key(key) {
            return Err(format!("Invalid peer preference key {key:?}"));
        }
        self.peer_hosts.remove(key);
        Ok(())
    }

    /// # Errors
    /// Returns an error for an unknown or fixed lens.
    pub fn profile_index(&self, name: &str) -> Result<usize, String> {
        let key = name.to_lowercase();
        self.profiles
            .iter()
            .position(|p| p.name.to_lowercase() == key)
            .ok_or_else(|| format!("Expected a preset or custom lens, got {name:?}"))
    }

    /// # Errors
    /// Returns an error for an unknown or fixed lens.
    pub fn profile_mut(&mut self, name: &str) -> Result<&mut Profile, String> {
        let index = self.profile_index(name)?;
        self.profiles
            .get_mut(index)
            .ok_or_else(|| format!("Missing lens {name:?}"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LensConfig")]
pub struct LensBook(LensConfig);

impl TryFrom<LensConfig> for LensBook {
    type Error = String;
    fn try_from(config: LensConfig) -> Result<Self, String> {
        let mut names = HashSet::from(["default".to_string(), "auto".to_string()]);
        for p in &config.profiles {
            if p.name.trim() != p.name
                || p.name.is_empty()
                || p.name.chars().count() > 48
                || p.name.chars().any(char::is_control)
                || p.name.starts_with('-')
            {
                return Err("Use a lens name of 1–48 characters without surrounding spaces, leading dashes or control characters".into());
            }
            if !names.insert(p.name.to_lowercase()) {
                return Err(format!("Duplicate or reserved lens name '{}'", p.name));
            }
            if p.base == Lens::Auto
                || p.filter.chars().any(char::is_control)
                || p.metrics.is_empty()
                || p.metrics
                    .iter()
                    .enumerate()
                    .any(|(i, m)| p.metrics.iter().skip(i + 1).any(|other| other == m))
            {
                return Err(format!(
                    "Invalid profile '{}'. Use a fixed base, printable filter and distinct, nonempty metrics",
                    p.name
                ));
            }
            if !(1..=81).contains(&p.memory_warning) || !(1..=100).contains(&p.cpu_psi_warning) {
                return Err(
                    "Memory pressure warning must be 1–81 and CPU PSI warning must be 1–100".into(),
                );
            }
        }
        for (host, name) in &config.hosts {
            if !LensConfig::valid_host(host) || !names.contains(&name.to_lowercase()) {
                return Err(format!("Invalid host preference {host:?} → {name:?}"));
            }
        }
        for (key, name) in &config.peer_hosts {
            if !crate::hosts::is_valid_peer_host_key(key) || !names.contains(&name.to_lowercase()) {
                return Err(format!("Invalid peer host preference {key:?} → {name:?}"));
            }
        }
        Ok(Self(config))
    }
}

impl LensBook {
    #[must_use]
    pub const fn config(&self) -> &LensConfig {
        &self.0
    }

    pub fn visible(&self) -> impl Iterator<Item = &str> {
        std::iter::once(Lens::General.label())
            .chain((!self.0.hide_auto).then_some(Lens::Auto.label()))
            .chain(
                self.0
                    .profiles
                    .iter()
                    .filter(|p| !p.hidden)
                    .map(|p| p.name.as_str()),
            )
    }

    #[must_use]
    pub fn label(&self, index: usize) -> &str {
        self.visible().nth(index).unwrap_or(Lens::General.label())
    }

    /// Built-in base [`Lens`] for a visible lens slot (used by incident reports and CLI handoffs).
    #[must_use]
    pub fn base_lens(&self, index: usize) -> Lens {
        if index == 0 {
            Lens::General
        } else if index == 1 && !self.0.hide_auto {
            Lens::Auto
        } else {
            self.profiles()
                .find_map(|(i, p)| (i == index).then_some(p.base))
                .unwrap_or(Lens::General)
        }
    }

    /// Whether evaluating the visible lens slot can apply non-default warning thresholds.
    #[must_use]
    pub fn uses_custom_thresholds(&self, index: usize) -> bool {
        if index == 0 {
            false
        } else if index == 1 && !self.0.hide_auto {
            self.auto_candidates().any(|(_, p)| {
                p.memory_warning != MEMORY_WARNING || p.cpu_psi_warning != CPU_PSI_WARNING
            })
        } else {
            self.profiles().any(|(i, p)| {
                i == index
                    && (p.memory_warning != MEMORY_WARNING || p.cpu_psi_warning != CPU_PSI_WARNING)
            })
        }
    }

    /// Returns human-readable display labels for all hosts (structured `peer_hosts` and legacy
    /// `hosts`) currently preferring `lens_name`.
    #[must_use]
    pub fn preferred_hosts_for_lens(&self, lens_name: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (key, pref) in &self.0.peer_hosts {
            if pref.eq_ignore_ascii_case(lens_name) {
                out.push(format_peer_host_display(key));
            }
        }
        for (host, pref) in &self.0.hosts {
            if pref.eq_ignore_ascii_case(lens_name) && !out.iter().any(|existing| existing == host)
            {
                out.push(host.clone());
            }
        }
        out
    }

    /// Returns the total number of saved preference bindings (across `peer_hosts` and legacy
    /// `hosts`) pointing at `lens_name`.
    #[must_use]
    pub fn preference_count_for_lens(&self, lens_name: &str) -> usize {
        self.0
            .peer_hosts
            .values()
            .chain(self.0.hosts.values())
            .filter(|pref| pref.eq_ignore_ascii_case(lens_name))
            .count()
    }

    #[must_use]
    pub fn preferred(&self, host: &str) -> usize {
        let configured = if host == "local" {
            self.0
                .peer_hosts
                .get("local")
                .or_else(|| self.0.hosts.get("local"))
        } else if crate::hosts::is_valid_peer_host_key(host) {
            self.0.peer_hosts.get(host)
        } else {
            self.0
                .peer_hosts
                .get(&format!("registry:{host}"))
                .or_else(|| self.0.hosts.get(host))
        };
        configured
            .and_then(|name| {
                self.visible()
                    .position(|v| v.to_lowercase() == name.to_lowercase())
            })
            .unwrap_or(0)
    }

    /// Local snapshots may replace the displayed hostname once the first sample arrives.
    #[must_use]
    pub fn preferred_for_peer(&self, label: &str, single_local: bool) -> usize {
        self.preferred(if single_local { "local" } else { label })
    }

    /// Raw configured preferred lens name for `origin`, checking structured [`LensConfig::peer_hosts`]
    /// first and falling back to legacy [`LensConfig::hosts`] only when [`unambiguous_legacy_host_key`]
    /// authorizes it against `registry`.
    #[must_use]
    pub fn preferred_name_for_origin(
        &self,
        origin: &crate::hosts::PeerOrigin,
        registry: Option<&crate::hosts::HostRegistry>,
    ) -> Option<&str> {
        let primary = origin.preference_key();
        if let Some(name) = self.0.peer_hosts.get(&primary) {
            return Some(name.as_str());
        }
        if let Some(legacy) = unambiguous_legacy_host_key(origin, registry)
            && let Some(name) = self.0.hosts.get(legacy)
        {
            return Some(name.as_str());
        }
        None
    }

    /// Visible lens index preferred for `origin`, resolving structured [`LensConfig::peer_hosts`]
    /// first and falling back to unambiguous legacy [`LensConfig::hosts`] entries when absent.
    #[must_use]
    pub fn preferred_for_origin(
        &self,
        origin: &crate::hosts::PeerOrigin,
        registry: Option<&crate::hosts::HostRegistry>,
    ) -> usize {
        self.preferred_name_for_origin(origin, registry)
            .and_then(|name| {
                self.visible()
                    .position(|v| v.to_lowercase() == name.to_lowercase())
            })
            .unwrap_or(0)
    }

    fn profiles(&self) -> impl Iterator<Item = (usize, &Profile)> {
        let first = if self.0.hide_auto { 1 } else { 2 };
        self.0
            .profiles
            .iter()
            .filter(|p| !p.hidden)
            .enumerate()
            .map(move |(i, p)| (first + i, p))
    }

    #[must_use]
    pub fn resolved(&self, index: usize, snapshot: &SystemSnapshot) -> usize {
        if index != 1 || self.0.hide_auto {
            return if self.visible().nth(index).is_some() {
                index
            } else {
                0
            };
        }
        self.auto_choice(snapshot).map_or(0, |(i, _)| i)
    }

    fn auto_choice(&self, snapshot: &SystemSnapshot) -> Option<(usize, &Profile)> {
        self.auto_candidates()
            .find(|(_, p)| p.when.matches(snapshot))
    }

    #[must_use]
    pub fn resolved_live(&self, index: usize, history: &HistoryStore) -> usize {
        if index != 1 || self.0.hide_auto {
            return history.latest().map_or(0, |s| self.resolved(index, s));
        }
        let mut previous = None;
        let mut consecutive = 0;
        for i in (0..history.len()).rev() {
            let Some(sample) = history.get(i) else { break };
            let choice = self.resolved(index, &sample);
            consecutive = if previous == Some(choice) {
                consecutive + 1
            } else {
                1
            };
            if consecutive == 3 {
                return choice;
            }
            previous = Some(choice);
        }
        0
    }

    #[must_use]
    pub fn evaluate_live(&self, index: usize, history: &HistoryStore) -> Option<EvaluatedView> {
        self.evaluate_live_with_hold(index, history, None)
    }

    /// Resolves the live lens, holding `held_resolved` when `Auto` is active during an
    /// ongoing investigation (open inspector or pinned baseline).
    #[must_use]
    pub fn resolved_live_with_hold(
        &self,
        index: usize,
        history: &HistoryStore,
        held_resolved: Option<usize>,
    ) -> usize {
        if index == 1
            && !self.0.hide_auto
            && let Some(held) = held_resolved
            && held != 1
            && self.visible().nth(held).is_some()
        {
            return held;
        }
        self.resolved_live(index, history)
    }

    /// Evaluates the live view, holding `Auto` lens switches while an investigation is active.
    /// Telemetry readings and health states still update immediately from the latest sample.
    #[must_use]
    pub fn evaluate_live_with_hold(
        &self,
        index: usize,
        history: &HistoryStore,
        held_resolved: Option<usize>,
    ) -> Option<EvaluatedView> {
        let latest = history.latest()?;
        let resolved = self.resolved_live_with_hold(index, history, held_resolved);
        let mut view = self.evaluate_resolved(index, resolved, latest);
        if !view.auto_warnings.is_empty() {
            view.live_auto_ms = Some(latest.timestamp_ms);
        }
        Some(view)
    }

    #[must_use]
    pub fn auto_reason_live(&self, history: &HistoryStore) -> String {
        self.auto_reason_live_with_hold(history, None)
    }

    /// Explains `Auto`'s live choice, surfacing a quiet suggestion when a lens switch is held
    /// during active inspection rather than changing layout mid-read.
    #[must_use]
    pub fn auto_reason_live_with_hold(
        &self,
        history: &HistoryStore,
        held_resolved: Option<usize>,
    ) -> String {
        let Some(latest) = history.latest() else {
            return String::new();
        };
        let live_choice = self.resolved_live(1, history);
        if let Some(held) = held_resolved
            && held != 1
            && self.visible().nth(held).is_some()
            && held != live_choice
        {
            return format!(
                "{} · Auto suggests {} (held while inspecting)",
                self.label(held),
                self.label(live_choice)
            );
        }
        if self.resolved(1, latest) == live_choice {
            self.auto_reason(latest)
        } else {
            format!("{} · Waiting for a stable signal", self.label(live_choice))
        }
    }

    #[must_use]
    pub fn auto_reason(&self, snapshot: &SystemSnapshot) -> String {
        let Some((_, profile)) = self.auto_choice(snapshot) else {
            return String::from("Default · No visible rule matched");
        };
        let reason = match profile.when {
            Trigger::Frames => "Frame timing available",
            Trigger::Compute => "GPU activity or video memory use",
            Trigger::Sessions => "Multiple tagged sessions",
            Trigger::Storage => "Storage pressure",
            Trigger::Never => "Manual selection",
        };
        format!("{} · {reason}", profile.name)
    }

    fn auto_candidates(&self) -> impl Iterator<Item = (usize, &Profile)> {
        [
            Trigger::Frames,
            Trigger::Compute,
            Trigger::Sessions,
            Trigger::Storage,
        ]
        .into_iter()
        .filter_map(|trigger| self.profiles().find(|(_, p)| p.when == trigger))
    }

    #[must_use]
    pub fn evaluate(&self, index: usize, snapshot: &SystemSnapshot) -> EvaluatedView {
        self.evaluate_resolved(index, self.resolved(index, snapshot), snapshot)
    }

    fn evaluate_resolved(
        &self,
        index: usize,
        resolved: usize,
        snapshot: &SystemSnapshot,
    ) -> EvaluatedView {
        let profile = self
            .profiles()
            .find_map(|(i, p)| (i == resolved).then_some(p));
        let mut view = profile.map_or_else(
            || evaluate_profile(snapshot, &Profile::preset(Lens::General)),
            |p| evaluate_profile(snapshot, p),
        );
        if index == 1 && !self.0.hide_auto {
            view.label = format!("Auto ({})", view.label);
            // Keep cached health summaries usable for the common case of factory warnings.
            if self.auto_candidates().any(|(_, p)| {
                p.memory_warning != MEMORY_WARNING || p.cpu_psi_warning != CPU_PSI_WARNING
            }) {
                view.auto_warnings = self
                    .auto_candidates()
                    .map(|(_, p)| (p.when, p.memory_warning, p.cpu_psi_warning))
                    .collect();
            }
        }
        view
    }
}

impl Trigger {
    pub(crate) fn matches(self, snapshot: &SystemSnapshot) -> bool {
        const FOUR_GIB: u64 = 4 * 1_073_741_824;
        match self {
            Self::Never => false,
            Self::Frames => snapshot.frame.is_some(),
            Self::Compute => {
                snapshot.gpus.iter().any(|g| {
                    g.busy_pct.value() >= 35.0
                        || (g.vram_used.as_u64() >= FOUR_GIB && g.busy_pct.value() >= 15.0)
                }) || snapshot
                    .processes
                    .iter()
                    .any(|p| p.vram.as_u64() >= FOUR_GIB)
            }
            Self::Sessions => {
                let mut sessions = snapshot
                    .processes
                    .iter()
                    .filter_map(|p| p.session_tag.as_deref());
                sessions
                    .next()
                    .is_some_and(|first| sessions.any(|s| s != first))
            }
            Self::Storage => {
                crate::lens::evaluate_subsystems(snapshot).storage
                    != crate::types::HealthState::Healthy
            }
        }
    }
}

impl EvaluatedView {
    #[must_use]
    pub fn shows(&self, metric: Metric) -> bool {
        self.metrics.contains(&metric)
    }

    #[must_use]
    pub fn groups(&self, snapshot: &SystemSnapshot) -> Vec<WorkloadGroup> {
        let mut groups = group_by(&snapshot.processes, self.grouping);
        if !self.filter.is_empty() {
            groups.retain(|g| g.matches_query(&self.filter));
        }
        groups
    }
}

/// Formats a canonical [`LensConfig::peer_hosts`] key for concise UI display without leaking
/// ad-hoc endpoint hashes.
#[must_use]
pub fn format_peer_host_display(key: &str) -> String {
    if key == "local" {
        return String::from("local");
    }
    if let Some(rest) = key.strip_prefix("registry:") {
        if rest == "local" {
            return String::from("local (saved)");
        }
        return rest.to_owned();
    }
    if let Some(rest) = key.strip_prefix("alias:") {
        return format!("{rest} (alias)");
    }
    if key.starts_with("adhoc:") {
        return String::from("ad-hoc peer");
    }
    key.to_owned()
}

/// Returns the single unambiguous static legacy [`LensConfig::hosts`] key corresponding to
/// `origin` against `registry`, if any.
///
/// Legacy ownership depends strictly on static [`PeerOrigin`] identity and never on runtime
/// display-label collision suffixes (such as `local-2` or `local-3`):
/// - [`PeerOrigin::Local`] owns legacy `"local"`.
/// - [`PeerOrigin::Registry`] owns legacy `key` iff `key` is not a reserved preference key (so a
///   saved host named `"local"` uses `peer_hosts["registry:local"]` exclusively).
/// - [`PeerOrigin::CliAlias`] owns legacy `label` iff `label` is not reserved and not present in
///   `registry`.
/// - [`PeerOrigin::CliAdHoc`] never owns any legacy `hosts` entry (uses hashed `adhoc:<sha256>`).
///
/// Both [`LensBook::preferred_name_for_origin`] (read fallback) and preference writers across
/// GUI, TUI, and CLI share this rule so legacy entries are never misattributed across origins
/// and never resurface after being updated or cleared.
#[must_use]
pub fn unambiguous_legacy_host_key<'a>(
    origin: &'a crate::hosts::PeerOrigin,
    registry: Option<&crate::hosts::HostRegistry>,
) -> Option<&'a str> {
    match origin {
        crate::hosts::PeerOrigin::Local => Some("local"),
        crate::hosts::PeerOrigin::Registry { key } => {
            (!crate::hosts::is_reserved_preference_key(key.as_str())).then_some(key.as_str())
        }
        crate::hosts::PeerOrigin::CliAlias { label } => {
            (!crate::hosts::is_reserved_preference_key(label.as_str())
                && registry.is_some_and(|reg| reg.get(label.as_str()).is_none()))
            .then_some(label.as_str())
        }
        crate::hosts::PeerOrigin::CliAdHoc { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::{Endpoint, HostEntry, HostRegistry, PeerOrigin};

    #[test]
    fn peer_hosts_and_legacy_hosts_separate_tricky_labels_and_registry_ownership()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut reg = HostRegistry::default();
        reg.upsert(HostEntry {
            label: HostId::new("lab")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
            icon: None,
        });
        reg.upsert(HostEntry {
            label: HostId::new("registry:lab")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
            icon: None,
        });

        let mut cfg = LensConfig::default();
        // Pre-existing legacy entries, including a literal `registry:lab` label and `lab`.
        cfg.hosts
            .insert(String::from("lab"), String::from("Gaming"));
        cfg.hosts
            .insert(String::from("registry:lab"), String::from("Server"));
        cfg.hosts
            .insert(String::from("local"), String::from("Development"));
        cfg.hosts
            .insert(String::from("workstation"), String::from("Compute"));
        cfg.set_peer_preference(String::from("registry:lab"), String::from("Compute"))?;
        cfg.set_peer_preference(String::from("registry:local"), String::from("Server"))?;
        let book = LensBook::try_from(cfg)?;

        // 1. Structured `peer_hosts` wins for Registry("lab") without colliding with legacy `hosts["registry:lab"]`.
        let reg_lab = PeerOrigin::Registry {
            key: HostId::new("lab")?,
        };
        assert_eq!(
            book.preferred_name_for_origin(&reg_lab, Some(&reg)),
            Some("Compute")
        );
        assert_eq!(
            book.config().hosts.get("registry:lab").map(String::as_str),
            Some("Server")
        );

        // 2. CLI alias `--peer lab=tcp://other:47621` must NOT inherit registry-owned legacy `hosts["lab"]`.
        let alias_lab = PeerOrigin::CliAlias {
            label: HostId::new("lab")?,
        };
        assert_eq!(book.preferred_name_for_origin(&alias_lab, Some(&reg)), None);
        // When `lab` is NOT in hosts.json, unowned legacy `hosts["lab"]` still applies cleanly.
        assert_eq!(
            book.preferred_name_for_origin(&alias_lab, Some(&HostRegistry::default())),
            Some("Gaming")
        );
        // Unknown registry (`None`) fails closed for CLI alias peers.
        assert_eq!(book.preferred_name_for_origin(&alias_lab, None), None);

        // 3. CLI alias named `registry:local` cannot read saved `local`'s `peer_hosts["registry:local"]`.
        let alias_reserved = PeerOrigin::CliAlias {
            label: HostId::new("registry:local")?,
        };
        assert_eq!(
            book.preferred_name_for_origin(&alias_reserved, Some(&reg)),
            None
        );

        // 4. `PeerOrigin::Local` falls back to legacy `hosts["local"]` and never to arbitrary hostnames.
        assert_eq!(
            book.preferred_name_for_origin(&PeerOrigin::Local, Some(&reg)),
            Some("Development")
        );

        // 4b. Saved host `local` (`Registry("local")`) and `CliAdHoc` NEVER own legacy `hosts` keys
        //     (including runtime collision suffixes like `local-2`), while `--peer local-2=...` does.
        let reg_local = PeerOrigin::Registry {
            key: HostId::new("local")?,
        };
        let adhoc = PeerOrigin::CliAdHoc {
            endpoints: vec![Endpoint::parse("tcp://10.0.0.9:47621")?],
        };
        let alias_local2 = PeerOrigin::CliAlias {
            label: HostId::new("local-2")?,
        };
        assert_eq!(unambiguous_legacy_host_key(&reg_local, Some(&reg)), None);
        assert_eq!(unambiguous_legacy_host_key(&adhoc, Some(&reg)), None);
        assert_eq!(
            unambiguous_legacy_host_key(&alias_local2, Some(&reg)),
            Some("local-2")
        );

        // 5. Invalid `peer_hosts` keys are rejected by validation, while `peer_hosts` omits cleanly when empty.
        let default_json = serde_json::to_string(&LensBook::default())?;
        assert!(!default_json.contains("peer_hosts"));
        let mut bad = LensConfig::default();
        bad.peer_hosts
            .insert(String::from("lab"), String::from("Gaming"));
        assert!(LensBook::try_from(bad).is_err());
        Ok(())
    }
}
