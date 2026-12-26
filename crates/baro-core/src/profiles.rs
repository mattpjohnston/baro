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
    pub hosts: BTreeMap<String, String>,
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

    #[must_use]
    pub fn preferred(&self, host: &str) -> usize {
        self.0
            .hosts
            .get(host)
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
            let choice = self.resolved(index, sample);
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
