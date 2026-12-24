//! Lens and host drafts, previews and background jobs.
use std::io::{self, ErrorKind};

use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::pairing::{AccessScope, EndpointIdHex, SasCode};
use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy, Trigger};
use baro_core::types::{HostId, Lens};
use barod::pairing::{
    AcceptInviteOutcome, AcceptInviteRequest, OpenPairingOutcome, OpenPairingRequest,
    PairHelperClient, PairingStatus,
};
use barod::preferences::{HostEdit, LensEdit, preview_lens};

const BASES: [Lens; 5] = [
    Lens::General,
    Lens::Agents,
    Lens::MlCompute,
    Lens::Gaming,
    Lens::Server,
];
const TRIGGERS: [Trigger; 5] = [
    Trigger::Never,
    Trigger::Frames,
    Trigger::Compute,
    Trigger::Sessions,
    Trigger::Storage,
];
pub const METRICS: [Metric; 6] = [
    Metric::Cpu,
    Metric::Memory,
    Metric::Gpu,
    Metric::Storage,
    Metric::Network,
    Metric::Frame,
];
const SORTS: [SortBy; 5] = [
    SortBy::Cpu,
    SortBy::Memory,
    SortBy::Io,
    SortBy::Vram,
    SortBy::Name,
];

fn step<T: Copy + PartialEq>(all: &[T], current: T, forward: bool) -> T {
    let i = all.iter().position(|v| *v == current).unwrap_or(0);
    let n = all.len();
    all.get(if forward {
        (i + 1) % n
    } else {
        (i + n - 1) % n
    })
    .copied()
    .unwrap_or(current)
}

#[must_use]
pub const fn metric_label(metric: Metric) -> &'static str {
    match metric {
        Metric::Cpu => "CPU",
        Metric::Memory => "Memory",
        Metric::Gpu => "GPU",
        Metric::Storage => "Storage",
        Metric::Network => "Network",
        Metric::Frame => "Frames",
    }
}

#[must_use]
pub const fn trigger_label(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Never => "Never",
        Trigger::Frames => "Frames",
        Trigger::Compute => "Compute",
        Trigger::Sessions => "Agent sessions",
        Trigger::Storage => "Storage",
    }
}

#[must_use]
pub const fn sort_label(sort: SortBy) -> &'static str {
    match sort {
        SortBy::Cpu => "CPU",
        SortBy::Memory => "Memory",
        SortBy::Io => "I/O",
        SortBy::Vram => "VRAM",
        SortBy::Name => "Name",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ManageTab {
    #[default]
    Lenses,
    Hosts,
}

/// Every editable lens field, in Tab order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensField {
    Name,
    Base,
    When,
    Metrics,
    Ribbon,
    Column,
    Grouping,
    Sort,
    Filter,
    MemoryWarning,
    CpuPsiWarning,
}

impl LensField {
    pub const ALL: [Self; 11] = [
        Self::Name,
        Self::Base,
        Self::When,
        Self::Metrics,
        Self::Ribbon,
        Self::Column,
        Self::Grouping,
        Self::Sort,
        Self::Filter,
        Self::MemoryWarning,
        Self::CpuPsiWarning,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Base => "Base lens",
            Self::When => "Auto trigger",
            Self::Metrics => "Metrics",
            Self::Ribbon => "Show in ribbon",
            Self::Column => "Extra column",
            Self::Grouping => "Grouping",
            Self::Sort => "Sort by",
            Self::Filter => "Filter",
            Self::MemoryWarning => "Memory score (1–81)",
            Self::CpuPsiWarning => "CPU PSI warning %",
        }
    }

    /// Text fields accept typing; the rest cycle with arrows or a click.
    #[must_use]
    pub const fn is_text(self) -> bool {
        matches!(
            self,
            Self::Name | Self::Filter | Self::MemoryWarning | Self::CpuPsiWarning
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensDraft {
    /// `None` for a lens being created.
    pub original: Option<String>,
    pub copy_from: String,
    pub profile: Profile,
    pub memory_warning: String,
    pub cpu_psi_warning: String,
    pub field: LensField,
    pub metric_cursor: usize,
}

impl LensDraft {
    fn from_profile(original: Option<String>, copy_from: String, profile: Profile) -> Self {
        Self {
            memory_warning: profile.memory_warning.to_string(),
            cpu_psi_warning: profile.cpu_psi_warning.to_string(),
            original,
            copy_from,
            profile,
            field: LensField::Name,
            metric_cursor: 0,
        }
    }

    /// The draft as a full profile, or the first field error.
    ///
    /// # Errors
    /// Reports unparsable warning thresholds.
    pub fn to_profile(&self) -> Result<Profile, String> {
        let mut profile = self.profile.clone();
        profile.memory_warning = self
            .memory_warning
            .trim()
            .parse()
            .map_err(|_| "Memory warning must be a whole number 1–81".to_string())?;
        profile.cpu_psi_warning = self
            .cpu_psi_warning
            .trim()
            .parse()
            .map_err(|_| "CPU PSI warning must be a whole number 1–100".to_string())?;
        Ok(profile)
    }

    fn to_edit(&self) -> Result<LensEdit, String> {
        let profile = self.to_profile()?;
        Ok(match &self.original {
            Some(original) => LensEdit::Replace {
                original: original.clone(),
                profile,
            },
            None => LensEdit::CreateProfile(profile),
        })
    }

    #[must_use]
    pub fn value(&self, field: LensField) -> String {
        let p = &self.profile;
        match field {
            LensField::Name => p.name.clone(),
            LensField::Base => p.base.label().to_owned(),
            LensField::When => trigger_label(p.when).to_owned(),
            LensField::Metrics => METRICS
                .iter()
                .filter(|m| p.metrics.contains(m))
                .map(|m| metric_label(*m))
                .collect::<Vec<_>>()
                .join(", "),
            LensField::Ribbon => if p.ribbon { "Yes" } else { "No" }.to_owned(),
            LensField::Column => p.column.header().to_owned(),
            LensField::Grouping => match p.grouping {
                Grouping::Workload => "Workload",
                Grouping::Process => "Process",
            }
            .to_owned(),
            LensField::Sort => sort_label(p.sort).to_owned(),
            LensField::Filter => p.filter.clone(),
            LensField::MemoryWarning => self.memory_warning.clone(),
            LensField::CpuPsiWarning => self.cpu_psi_warning.clone(),
        }
    }

    fn text_mut(&mut self) -> Option<&mut String> {
        match self.field {
            LensField::Name => Some(&mut self.profile.name),
            LensField::Filter => Some(&mut self.profile.filter),
            LensField::MemoryWarning => Some(&mut self.memory_warning),
            LensField::CpuPsiWarning => Some(&mut self.cpu_psi_warning),
            _ => None,
        }
    }

    /// Cycles a choice field, or moves the metric cursor for the metrics field.
    pub fn cycle(&mut self, forward: bool) {
        let p = &mut self.profile;
        match self.field {
            LensField::Base => p.base = step(&BASES, p.base, forward),
            LensField::When => p.when = step(&TRIGGERS, p.when, forward),
            LensField::Metrics => {
                let n = METRICS.len();
                self.metric_cursor = if forward {
                    (self.metric_cursor + 1) % n
                } else {
                    (self.metric_cursor + n - 1) % n
                };
            }
            LensField::Ribbon => p.ribbon = !p.ribbon,
            LensField::Column => {
                p.column = step(
                    &[ExtraWorkloadColumn::Io, ExtraWorkloadColumn::Vram],
                    p.column,
                    forward,
                );
            }
            LensField::Grouping => {
                p.grouping = step(
                    &[Grouping::Workload, Grouping::Process],
                    p.grouping,
                    forward,
                );
            }
            LensField::Sort => p.sort = step(&SORTS, p.sort, forward),
            _ => {}
        }
    }

    /// Toggles the highlighted (or given) metric, keeping canonical order.
    pub fn toggle_metric(&mut self, metric: Option<Metric>) {
        let Some(metric) = metric.or_else(|| METRICS.get(self.metric_cursor).copied()) else {
            return;
        };
        let metrics = &mut self.profile.metrics;
        if let Some(i) = metrics.iter().position(|m| *m == metric) {
            metrics.remove(i);
        } else {
            metrics.push(metric);
            metrics.sort_by_key(|m| METRICS.iter().position(|x| x == m));
        }
    }
}

/// Host registry form. Endpoints are one per comma so the field stays single-line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostDraft {
    pub original: Option<String>,
    pub label: String,
    pub endpoints: String,
    pub icon: String,
    pub field: HostField,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostField {
    #[default]
    Label,
    Endpoints,
    Icon,
}

impl HostField {
    pub const ALL: [Self; 3] = [Self::Label, Self::Endpoints, Self::Icon];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Label => "Label",
            Self::Endpoints => "Endpoints",
            Self::Icon => "Icon",
        }
    }
}

impl HostDraft {
    fn endpoint_list(&self) -> Vec<String> {
        self.endpoints
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Validates locally with the same parsers the shared save uses.
    ///
    /// # Errors
    /// Reports the first invalid label or endpoint.
    pub fn validate(&self) -> Result<Vec<Endpoint>, String> {
        HostId::new(self.label.trim()).map_err(|e| e.to_string())?;
        let raw = self.endpoint_list();
        if raw.is_empty() {
            return Err("Provide at least one endpoint".into());
        }
        raw.iter()
            .map(|r| Endpoint::parse(r).map_err(|e| format!("{r}: {e}")))
            .collect()
    }

    #[must_use]
    pub fn to_edit(&self) -> HostEdit {
        let icon = self.icon.trim();
        HostEdit::Save {
            original: self.original.clone(),
            label: self.label.trim().to_owned(),
            endpoints: self.endpoint_list(),
            icon: (!icon.is_empty()).then(|| icon.to_owned()),
        }
    }

    const fn text_mut(&mut self) -> &mut String {
        match self.field {
            HostField::Label => &mut self.label,
            HostField::Endpoints => &mut self.endpoints,
            HostField::Icon => &mut self.icon,
        }
    }
}

/// Editable field inside the Accept pairing invite form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AcceptInviteField {
    #[default]
    Invite,
    Label,
    DirectAddr,
    SaveHost,
}

impl AcceptInviteField {
    pub const ALL: [Self; 4] = [Self::Invite, Self::Label, Self::DirectAddr, Self::SaveHost];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Invite => "Invite token",
            Self::Label => "Device label (optional)",
            Self::DirectAddr => "Direct address ip:port (optional)",
            Self::SaveHost => "Save as host label (optional)",
        }
    }

    #[must_use]
    pub const fn placeholder(self) -> &'static str {
        match self {
            Self::Invite => "Paste pair-invite/1:...",
            Self::Label => "Optional device name",
            Self::DirectAddr => "e.g. 192.168.1.20:51234",
            Self::SaveHost => "e.g. workstation (adds to hosts.json)",
        }
    }
}

/// Unsaved form draft for joining a remote host with an out-of-band pairing invite.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AcceptInviteDraft {
    pub invite: String,
    pub label: String,
    pub direct_addr: String,
    pub save_host: String,
    pub field: AcceptInviteField,
}

impl AcceptInviteDraft {
    const fn text_mut(&mut self) -> &mut String {
        match self.field {
            AcceptInviteField::Invite => &mut self.invite,
            AcceptInviteField::Label => &mut self.label,
            AcceptInviteField::DirectAddr => &mut self.direct_addr,
            AcceptInviteField::SaveHost => &mut self.save_host,
        }
    }
}

/// Pairing and access-grant sub-view state inside `Manage hosts`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairPanel {
    pub open: bool,
    pub status: Option<PairingStatus>,
    pub opened: Option<OpenPairingOutcome>,
    pub accept_draft: Option<AcceptInviteDraft>,
    pub last_accepted: Option<AcceptInviteOutcome>,
    pub open_scope: AccessScope,
    pub selected_row: usize,
}

impl PairPanel {
    /// Whether pairing operations can run (helper available and enabled by `device-policy.jsonc`).
    #[must_use]
    pub fn actions_allowed(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(PairingStatus::allows_pairing_actions)
    }

    /// Total selectable rows (pending requests followed by active grants).
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.status
            .as_ref()
            .map_or(0, |st| st.pending_sessions.len() + st.grants.len())
    }

    pub fn clamp_selection(&mut self) {
        let len = self.row_count();
        self.selected_row = if len == 0 {
            0
        } else {
            self.selected_row.min(len - 1)
        };
    }

    pub fn move_selection(&mut self, down: bool) {
        let len = self.row_count();
        if len == 0 {
            self.selected_row = 0;
            return;
        }
        self.selected_row = if down {
            (self.selected_row + 1).min(len - 1)
        } else {
            self.selected_row.saturating_sub(1)
        };
    }

    #[must_use]
    pub fn selected_pending_index(&self) -> Option<usize> {
        let st = self.status.as_ref()?;
        (self.selected_row < st.pending_sessions.len()).then_some(self.selected_row)
    }

    #[must_use]
    pub fn selected_grant_index(&self) -> Option<usize> {
        let st = self.status.as_ref()?;
        let pending_len = st.pending_sessions.len();
        if self.selected_row >= pending_len && self.selected_row < pending_len + st.grants.len() {
            Some(self.selected_row - pending_len)
        } else {
            None
        }
    }

    fn close_and_clear_secrets(&mut self) {
        self.open = false;
        self.opened = None;
        self.accept_draft = None;
    }
}

/// One row in the lens list; presets that were deleted appear as restorable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensRow {
    pub name: String,
    pub hidden: bool,
    pub restorable: bool,
    pub preferred_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staged {
    Lens {
        edit: LensEdit,
        summary: String,
    },
    Host {
        edit: HostEdit,
        summary: String,
    },
    RevokeGrant {
        peer_id: EndpointIdHex,
        summary: String,
    },
}

impl Staged {
    #[must_use]
    pub fn summary(&self) -> &str {
        match self {
            Self::Lens { summary, .. }
            | Self::Host { summary, .. }
            | Self::RevokeGrant { summary, .. } => summary,
        }
    }
}

/// Work the shell must run off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManageJob {
    SaveLens {
        expected: LensBook,
        edit: LensEdit,
    },
    SaveHost {
        expected: HostRegistry,
        edit: HostEdit,
    },
    Probe {
        label: String,
        endpoints: Vec<Endpoint>,
    },
    PairStatus,
    PairOpen {
        scope: AccessScope,
        ttl_secs: u64,
    },
    PairAccept {
        invite: String,
        peer_label: Option<String>,
        direct_addrs: Vec<String>,
        save_host: Option<String>,
    },
    PairConfirm {
        invite_id: String,
        peer_id: EndpointIdHex,
        sas: SasCode,
    },
    PairReject {
        invite_id: String,
    },
    PairRevoke {
        peer_id: EndpointIdHex,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Conflict {
    #[default]
    None,
    NeedsReload,
    Reloading,
    StaleDraft,
}

#[derive(Debug, Clone, Default)]
pub struct ManageEditor {
    pub open: bool,
    pub tab: ManageTab,
    pub lenses: LensBook,
    pub hosts: HostRegistry,
    /// After a host disappears, the list length means no selection.
    pub selected: usize,
    pub lens_draft: Option<LensDraft>,
    pub host_draft: Option<HostDraft>,
    pub pair: PairPanel,
    pub staged: Option<Staged>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub busy: bool,
    /// Host chosen for the lens host-preference action.
    pub prefer_host: Option<String>,
    conflict: Conflict,
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl ManageEditor {
    pub fn open(&mut self) {
        self.open = true;
        self.notice = None;
        self.error = None;
    }

    pub fn close(&mut self) {
        *self = Self {
            lenses: std::mem::take(&mut self.lenses),
            hosts: std::mem::take(&mut self.hosts),
            tab: self.tab,
            ..Self::default()
        };
    }

    pub fn apply_loaded(&mut self, lenses: io::Result<LensBook>, hosts: io::Result<HostRegistry>) {
        let (lenses, hosts) = match (lenses, hosts) {
            (Ok(l), Ok(h)) => (l, h),
            (Err(e), _) | (_, Err(e)) => {
                self.error = Some(format!("Could not load: {e}"));
                return;
            }
        };
        let changed = match self.tab {
            ManageTab::Hosts => self.hosts != hosts,
            ManageTab::Lenses => self.lenses != lenses,
        };
        if matches!(self.conflict, Conflict::NeedsReload | Conflict::Reloading) {
            self.conflict = Conflict::None;
            self.error = None;
            self.notice = Some("Reloaded settings. Review changes before saving.".into());
        }
        if changed && self.staged.take().is_some() {
            self.error =
                Some("Settings changed in another client. Review before confirming again.".into());
        }
        if self.tab == ManageTab::Hosts {
            // Never transfer a selection to the host that took its place.
            let selected = self.hosts.list().get(self.selected);
            self.selected = hosts
                .list()
                .iter()
                .position(|h| Some(h) == selected)
                .unwrap_or(hosts.list().len());
            if self.selected == hosts.list().len()
                && self
                    .host_draft
                    .as_ref()
                    .is_some_and(|d| d.original.is_some())
            {
                self.conflict = Conflict::StaleDraft;
            }
        }
        if let Some(original) = self.lens_draft.as_ref().and_then(|d| d.original.as_ref()) {
            let profile = |p: &&Profile| &p.name == original;
            if self.lenses.config().profiles.iter().find(profile)
                != lenses.config().profiles.iter().find(profile)
            {
                self.conflict = Conflict::StaleDraft;
            }
        }
        self.lenses = lenses;
        self.hosts = hosts;
        if self.tab == ManageTab::Lenses {
            self.selected = self.selected.min(self.row_count().saturating_sub(1));
        }
        self.check_conflict();
    }

    fn check_conflict(&mut self) -> bool {
        if self.conflict == Conflict::StaleDraft {
            self.error = Some(
                "This entry changed in another client. Cancel the draft and reopen it.".into(),
            );
        }
        self.conflict == Conflict::None
    }

    #[must_use]
    pub fn lens_rows(&self) -> Vec<LensRow> {
        let config = self.lenses.config();
        let preferred = |name: &str| {
            config
                .hosts
                .iter()
                .filter(|(_, v)| same(v, name))
                .map(|(k, _)| k.clone())
                .collect()
        };
        let mut rows: Vec<LensRow> = [Lens::General, Lens::Auto]
            .into_iter()
            .map(|lens| LensRow {
                name: lens.label().to_owned(),
                hidden: lens == Lens::Auto && config.hide_auto,
                restorable: false,
                preferred_by: preferred(lens.label()),
            })
            .chain(config.profiles.iter().map(|p| LensRow {
                name: p.name.clone(),
                hidden: p.hidden,
                restorable: false,
                preferred_by: preferred(&p.name),
            }))
            .collect();
        for preset in LensConfig::default().profiles {
            if !config.profiles.iter().any(|p| same(&p.name, &preset.name)) {
                rows.push(LensRow {
                    name: preset.name,
                    hidden: false,
                    restorable: true,
                    preferred_by: Vec::new(),
                });
            }
        }
        rows
    }

    #[must_use]
    pub fn row_count(&self) -> usize {
        match self.tab {
            ManageTab::Lenses => self.lens_rows().len(),
            ManageTab::Hosts => self.hosts.list().len(),
        }
    }

    pub fn switch_tab(&mut self) {
        if self.editing() || self.pair.open {
            return;
        }
        self.notice = None;
        self.tab = match self.tab {
            ManageTab::Lenses => ManageTab::Hosts,
            ManageTab::Hosts => ManageTab::Lenses,
        };
        self.selected = 0;
        self.staged = None;
        self.error = None;
    }

    #[must_use]
    pub const fn editing(&self) -> bool {
        self.lens_draft.is_some() || self.host_draft.is_some() || self.pair.accept_draft.is_some()
    }

    pub fn select(&mut self, index: usize) {
        if !self.editing() {
            self.notice = None;
            self.error = None;
            self.selected = index.min(self.row_count().saturating_sub(1));
            self.staged = None;
        }
    }

    pub fn move_selection(&mut self, down: bool) {
        let n = self.row_count();
        if n == 0 || self.editing() {
            return;
        }
        self.select(if down && self.selected >= n {
            0
        } else if down {
            (self.selected + 1) % n
        } else {
            (self.selected + n - 1) % n
        });
    }

    fn selected_lens(&self) -> Option<LensRow> {
        (self.tab == ManageTab::Lenses)
            .then(|| self.lens_rows().into_iter().nth(self.selected))
            .flatten()
    }

    fn selected_profile(&self) -> Option<&Profile> {
        let row = self.selected_lens()?;
        self.lenses
            .config()
            .profiles
            .iter()
            .find(|p| p.name == row.name)
    }

    #[must_use]
    pub fn focus_label(&self) -> String {
        if let Some(staged) = &self.staged {
            return format!("Confirm · {}", staged.summary());
        }
        if let Some(d) = &self.lens_draft {
            let verb = if d.original.is_some() {
                "Edit lens"
            } else {
                "New lens"
            };
            return format!("{verb} · {}", d.field.label());
        }
        if let Some(d) = &self.host_draft {
            let verb = if d.original.is_some() {
                "Edit host"
            } else {
                "Add host"
            };
            return format!("{verb} · {}", d.field.label());
        }
        if let Some(d) = &self.pair.accept_draft {
            return format!("Accept pairing invite · {}", d.field.label());
        }
        if self.pair.open {
            return String::from("Hosts · Pair & access grants");
        }
        match self.tab {
            ManageTab::Lenses => self
                .selected_lens()
                .map_or_else(|| "Lenses".to_owned(), |r| format!("Lenses · {}", r.name)),
            ManageTab::Hosts => self.hosts.list().get(self.selected).map_or_else(
                || "Hosts".to_owned(),
                |h| format!("Hosts · {}", h.label.as_str()),
            ),
        }
    }

    #[must_use]
    pub fn hints(&self) -> &'static str {
        if self.staged.is_some() {
            "Enter confirm · Esc cancel"
        } else if self.lens_draft.is_some() {
            "Tab next field · ←/→ change · Space toggle metric · Enter preview · Esc discard"
        } else if self.host_draft.is_some() {
            "Tab next field · Enter preview · Ctrl+P probe · Esc discard"
        } else if self.pair.accept_draft.is_some() {
            "Tab next field · Cmd/Ctrl+V paste · Enter join · Esc back"
        } else if self.pair.open {
            "↑/↓ select · O open · I accept · C/Enter confirm SAS · X reject · D revoke · R refresh · Esc back"
        } else {
            match self.tab {
                ManageTab::Lenses => {
                    "N new · E edit · H hide/show · Alt+↑/↓ reorder · D delete · R restore · P prefer for host · Tab hosts"
                }
                ManageTab::Hosts => {
                    "A add · E edit · D remove · P probe · G pair & grants · Tab lenses"
                }
            }
        }
    }

    /// Starts a new lens copied from the selection (or Default).
    pub fn new_lens(&mut self) {
        if self.tab != ManageTab::Lenses || self.editing() || self.staged.is_some() {
            return;
        }
        let from = self
            .selected_profile()
            .map_or_else(|| Lens::General.label().to_owned(), |p| p.name.clone());
        let mut name = format!("{from} copy");
        let mut n = 2;
        while self
            .lenses
            .config()
            .profiles
            .iter()
            .any(|p| same(&p.name, &name))
        {
            name = format!("{from} copy {n}");
            n += 1;
        }
        let edit = LensEdit::Create {
            from: from.clone(),
            name,
        };
        let profile = preview_lens(&self.lenses, &edit)
            .ok()
            .and_then(|b| b.config().profiles.last().cloned())
            .unwrap_or_else(|| Profile::preset(Lens::General));
        self.lens_draft = Some(LensDraft::from_profile(None, from, profile));
        self.error = None;
    }

    pub fn edit_selected(&mut self) {
        if self.editing() || self.staged.is_some() {
            return;
        }
        self.error = None;
        self.notice = None;
        match self.tab {
            ManageTab::Lenses => {
                if let Some(p) = self.selected_profile().cloned() {
                    self.lens_draft = Some(LensDraft::from_profile(
                        Some(p.name.clone()),
                        p.name.clone(),
                        p,
                    ));
                } else {
                    self.error = Some("Only saved lenses can be edited".into());
                }
            }
            ManageTab::Hosts => {
                if let Some(h) = self.hosts.list().get(self.selected) {
                    self.host_draft = Some(HostDraft {
                        original: Some(h.label.as_str().to_owned()),
                        label: h.label.as_str().to_owned(),
                        endpoints: h
                            .endpoints
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                        icon: h.icon.clone().unwrap_or_default(),
                        field: HostField::Label,
                    });
                }
            }
        }
    }

    fn stage_lens(&mut self, edit: LensEdit, summary: String) {
        match preview_lens(&self.lenses, &edit) {
            Ok(_) => {
                self.staged = Some(Staged::Lens { edit, summary });
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    pub fn toggle_hidden(&mut self) {
        if let Some(row) = self
            .selected_lens()
            .filter(|r| !r.restorable && r.name != Lens::General.label() && !self.editing())
        {
            let verb = if row.hidden { "Show" } else { "Hide" };
            self.stage_lens(
                LensEdit::SetHidden {
                    name: row.name.clone(),
                    hidden: !row.hidden,
                },
                format!("{verb} {}", row.name),
            );
        }
    }

    /// Reorders the selection among saved profiles (Auto and restorable rows stay put).
    pub fn reorder(&mut self, down: bool) {
        let Some(p) = self.selected_profile().cloned() else {
            return;
        };
        let profiles = &self.lenses.config().profiles;
        let Some(i) = profiles.iter().position(|x| x.name == p.name) else {
            return;
        };
        let position = if down { i + 2 } else { i };
        if position == 0 || position > profiles.len() || self.editing() {
            return;
        }
        self.stage_lens(
            LensEdit::Move {
                name: p.name.clone(),
                position,
            },
            format!("Move {} to position {position}", p.name),
        );
    }

    pub fn delete_or_restore(&mut self, restore: bool) {
        let Some(row) = self.selected_lens().filter(|_| !self.editing()) else {
            return;
        };
        if restore && row.restorable {
            self.stage_lens(
                LensEdit::Restore(row.name.clone()),
                format!("Restore preset {}", row.name),
            );
        } else if !restore && !row.restorable && self.selected_profile().is_some() {
            let note = if row.preferred_by.is_empty() {
                String::new()
            } else {
                format!(
                    " and clear its preference on {}",
                    row.preferred_by.join(", ")
                )
            };
            self.stage_lens(
                LensEdit::Delete(row.name.clone()),
                format!("Delete {}{note}", row.name),
            );
        }
    }

    pub fn cycle_prefer_host(&mut self, known: &[String]) {
        let mut hosts: Vec<String> = known.to_vec();
        for h in self.hosts.list() {
            if !hosts.iter().any(|k| k == h.label.as_str()) {
                hosts.push(h.label.as_str().to_owned());
            }
        }
        if hosts.is_empty() {
            self.error = Some("Add a host first".into());
            return;
        }
        let i = self
            .prefer_host
            .as_ref()
            .and_then(|c| hosts.iter().position(|h| h == c))
            .map_or(0, |i| (i + 1) % hosts.len());
        self.prefer_host = hosts.get(i).cloned();
    }

    pub fn prefer_for_host(&mut self) {
        let (Some(row), Some(host)) = (self.selected_lens(), self.prefer_host.clone()) else {
            self.error = Some("Choose a host with Shift+P first".into());
            return;
        };
        if row.restorable || self.editing() {
            return;
        }
        self.stage_lens(
            LensEdit::Prefer {
                host: host.clone(),
                name: row.name.clone(),
            },
            format!("Open {host} in {}", row.name),
        );
    }

    pub fn focus_next(&mut self, forward: bool) {
        if let Some(d) = &mut self.lens_draft {
            d.field = step(&LensField::ALL, d.field, forward);
        } else if let Some(d) = &mut self.host_draft {
            d.field = step(&HostField::ALL, d.field, forward);
        } else if let Some(d) = &mut self.pair.accept_draft {
            d.field = step(&AcceptInviteField::ALL, d.field, forward);
        }
    }

    pub fn focus_lens_field(&mut self, field: LensField) {
        if let Some(d) = &mut self.lens_draft {
            d.field = field;
        }
    }

    pub fn focus_host_field(&mut self, field: HostField) {
        if let Some(d) = &mut self.host_draft {
            d.field = field;
        }
    }

    pub fn focus_accept_field(&mut self, field: AcceptInviteField) {
        if let Some(d) = &mut self.pair.accept_draft {
            d.field = field;
        }
    }

    fn edit_text(&mut self, change: impl FnOnce(&mut String) -> bool) -> bool {
        if self.staged.is_some() || self.busy {
            return false;
        }
        let target = if let Some(d) = &mut self.lens_draft {
            d.text_mut()
        } else if let Some(d) = &mut self.host_draft {
            Some(d.text_mut())
        } else {
            self.pair
                .accept_draft
                .as_mut()
                .map(AcceptInviteDraft::text_mut)
        };
        if target.is_some_and(change) {
            self.error = None;
            self.notice = None;
            return true;
        }
        false
    }

    pub fn type_text(&mut self, text: &str) -> bool {
        self.edit_text(|target| {
            let len = target.len();
            target.extend(text.chars().filter(|c| !c.is_control()));
            target.len() != len
        })
    }

    pub fn backspace(&mut self) -> bool {
        self.edit_text(|t| t.pop().is_some())
    }

    pub fn clear_field(&mut self) -> bool {
        self.edit_text(|t| {
            let changed = !t.is_empty();
            t.clear();
            changed
        })
    }

    pub fn cycle_field(&mut self, forward: bool) {
        if let Some(d) = &mut self.lens_draft {
            d.cycle(forward);
        }
    }

    pub fn toggle_metric(&mut self, metric: Option<Metric>) {
        if let Some(d) = &mut self.lens_draft {
            d.toggle_metric(metric);
        }
    }

    pub fn add_host(&mut self) {
        if self.tab == ManageTab::Hosts && !self.editing() && self.staged.is_none() {
            self.notice = None;
            self.host_draft = Some(HostDraft::default());
            self.error = None;
        }
    }

    pub fn remove_host(&mut self) {
        if self.tab != ManageTab::Hosts || self.editing() {
            return;
        }
        if let Some(h) = self.hosts.list().get(self.selected) {
            let label = h.label.as_str().to_owned();
            self.staged = Some(Staged::Host {
                summary: format!("Remove host {label}"),
                edit: HostEdit::Remove(label),
            });
        }
    }

    /// The live preview of the current lens draft, or why it cannot be saved.
    #[must_use]
    pub fn lens_preview(&self) -> Option<Result<LensBook, String>> {
        let d = self.lens_draft.as_ref()?;
        Some(
            d.to_edit()
                .and_then(|edit| preview_lens(&self.lenses, &edit)),
        )
    }

    pub fn submit_draft(&mut self) {
        if self.busy || self.staged.is_some() || !self.check_conflict() {
            return;
        }
        if let Some(d) = &self.lens_draft {
            match d.to_edit() {
                Ok(edit) => {
                    let name = &d.profile.name;
                    let summary = match &d.original {
                        Some(o) if o != name => format!("Save {o} as {name}"),
                        Some(_) => format!("Save {name}"),
                        None => format!("Create {name}"),
                    };
                    self.stage_lens(edit, summary);
                }
                Err(e) => self.error = Some(e),
            }
        } else if let Some(d) = &self.host_draft {
            match d.validate() {
                Ok(_) => {
                    let verb = if d.original.is_some() { "Save" } else { "Add" };
                    self.staged = Some(Staged::Host {
                        summary: format!("{verb} host {}", d.label.trim()),
                        edit: d.to_edit(),
                    });
                }
                Err(e) => self.error = Some(e),
            }
        }
    }

    /// Opens the Pair & Access Grants panel inside `Manage hosts` and queues a status check.
    pub fn open_pair_panel(&mut self) -> Option<ManageJob> {
        if self.busy || self.tab != ManageTab::Hosts || self.editing() || self.staged.is_some() {
            return None;
        }
        self.pair.open = true;
        self.pair.accept_draft = None;
        self.error = None;
        self.notice = Some(String::from("Checking pairing status…"));
        self.busy = true;
        Some(ManageJob::PairStatus)
    }

    /// Refreshes pairing status, pending SAS requests, and active grants off the UI thread.
    pub fn refresh_pair(&mut self) -> Option<ManageJob> {
        if self.busy || !self.pair.open {
            return None;
        }
        self.error = None;
        self.notice = Some(String::from("Refreshing pairing status…"));
        self.busy = true;
        Some(ManageJob::PairStatus)
    }

    /// Moves keyboard selection inside the Pair & Access Grants list.
    pub fn move_pair_selection(&mut self, down: bool) {
        if !self.busy && self.pair.open && self.pair.accept_draft.is_none() {
            self.pair.move_selection(down);
        }
    }

    /// Confirms the 6-digit SAS code for the currently selected pending pairing row.
    pub fn confirm_selected_pending_sas(&mut self) -> Option<ManageJob> {
        if let Some(idx) = self.pair.selected_pending_index() {
            self.confirm_pending_sas(idx)
        } else {
            self.error = Some(String::from(
                "Select a pending pairing request first to confirm SAS.",
            ));
            None
        }
    }

    /// Rejects the currently selected pending pairing row.
    pub fn reject_selected_pending(&mut self) -> Option<ManageJob> {
        if let Some(idx) = self.pair.selected_pending_index() {
            self.reject_pending(idx)
        } else {
            self.error = Some(String::from(
                "Select a pending pairing request first to reject.",
            ));
            None
        }
    }

    /// Stages revocation confirmation for the currently selected active grant row.
    pub fn stage_revoke_selected_grant(&mut self) {
        if let Some(idx) = self.pair.selected_grant_index() {
            self.stage_revoke_grant(idx);
        } else {
            self.error = Some(String::from(
                "Select an active access grant first to revoke.",
            ));
        }
    }

    /// Toggles the scope requested by new pairing invites (default `MonitoringReadOnly`).
    pub fn toggle_pair_open_scope(&mut self) {
        self.pair.open_scope = match self.pair.open_scope {
            AccessScope::MonitoringReadOnly => AccessScope::RemoteConfig,
            AccessScope::RemoteConfig => AccessScope::MonitoringReadOnly,
        };
        self.error = None;
        self.notice = Some(format!(
            "New pairing invite scope set to {}.",
            self.pair.open_scope.label()
        ));
    }

    /// Queues opening a single-use pairing window on the local helper using `open_scope`.
    pub fn open_pairing_window(&mut self) -> Option<ManageJob> {
        if self.busy || !self.pair.open {
            return None;
        }
        if !self.pair.actions_allowed() {
            self.error = Some(String::from(
                "Pairing is unavailable or disabled by device policy.",
            ));
            return None;
        }
        let scope = self.pair.open_scope;
        self.error = None;
        self.notice = Some(format!("Opening pairing window ({})…", scope.label()));
        self.busy = true;
        Some(ManageJob::PairOpen {
            scope,
            ttl_secs: 300,
        })
    }

    /// Opens the inline form to paste an invite token from a remote host.
    pub fn start_accept_invite(&mut self) {
        if self.busy || !self.pair.open || self.pair.accept_draft.is_some() {
            return;
        }
        if !self.pair.actions_allowed() {
            self.error = Some(String::from(
                "Pairing is unavailable or disabled by device policy.",
            ));
            return;
        }
        self.error = None;
        self.notice = None;
        self.pair.accept_draft = Some(AcceptInviteDraft::default());
    }

    /// Validates and dispatches the pending Accept Invite form.
    pub fn submit_accept_invite(&mut self) -> Option<ManageJob> {
        if self.busy {
            return None;
        }
        let draft = self.pair.accept_draft.as_ref()?;
        let invite = draft.invite.trim();
        if invite.is_empty()
            || (!invite.starts_with("pair-invite/1:")
                && !invite.starts_with("https://")
                && !invite.starts_with("http://"))
        {
            self.error = Some(String::from(
                "Enter a valid `pair-invite/1:...` invite token.",
            ));
            return None;
        }
        let mut direct_addrs = Vec::new();
        for raw in draft.direct_addr.split(',') {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            match trimmed.parse::<std::net::SocketAddr>() {
                Ok(addr) if addr.port() != 0 => direct_addrs.push(addr.to_string()),
                _ => {
                    self.error = Some(format!(
                        "Invalid direct address `{trimmed}` (expected ip:port)."
                    ));
                    return None;
                }
            }
        }
        let save_raw = draft.save_host.trim();
        let save_host = if save_raw.is_empty() {
            None
        } else {
            if let Err(err) = HostId::new(save_raw) {
                self.error = Some(format!("Invalid host label `{save_raw}`: {err}"));
                return None;
            }
            Some(save_raw.to_owned())
        };
        let label = draft.label.trim();
        let peer_label = (!label.is_empty()).then(|| label.to_owned());
        let invite_owned = invite.to_owned();
        self.busy = true;
        self.error = None;
        self.notice = Some(String::from("Joining paired host…"));
        Some(ManageJob::PairAccept {
            invite: invite_owned,
            peer_label,
            direct_addrs,
            save_host,
        })
    }

    /// Confirms the 6-digit SAS code for pending request `index` strictly locally.
    pub fn confirm_pending_sas(&mut self, index: usize) -> Option<ManageJob> {
        if self.busy || !self.pair.open {
            return None;
        }
        let session = self
            .pair
            .status
            .as_ref()?
            .pending_sessions
            .get(index)?
            .clone();
        let (Some(peer_id), Some(sas)) = (session.peer_id, session.sas_code) else {
            self.error = Some(String::from(
                "Waiting for remote peer to connect before confirming SAS.",
            ));
            return None;
        };
        self.busy = true;
        self.error = None;
        self.notice = Some(format!(
            "Confirming SAS {} for {}…",
            sas.formatted(),
            peer_id.short_id()
        ));
        Some(ManageJob::PairConfirm {
            invite_id: session.invite_id,
            peer_id,
            sas,
        })
    }

    /// Rejects pending pairing request `index` locally.
    pub fn reject_pending(&mut self, index: usize) -> Option<ManageJob> {
        if self.busy || !self.pair.open {
            return None;
        }
        let session = self
            .pair
            .status
            .as_ref()?
            .pending_sessions
            .get(index)?
            .clone();
        self.busy = true;
        self.error = None;
        self.notice = Some(String::from("Rejecting pending pairing request…"));
        Some(ManageJob::PairReject {
            invite_id: session.invite_id,
        })
    }

    /// Stages explicit confirmation before revoking active access grant `index`.
    pub fn stage_revoke_grant(&mut self, index: usize) {
        if self.busy || !self.pair.open || self.staged.is_some() {
            return;
        }
        let Some(grant) = self.pair.status.as_ref().and_then(|s| s.grants.get(index)) else {
            return;
        };
        let label = grant
            .label
            .as_deref()
            .unwrap_or_else(|| grant.peer_id.short_id());
        self.error = None;
        self.staged = Some(Staged::RevokeGrant {
            peer_id: grant.peer_id.clone(),
            summary: format!(
                "Revoke access for {label} ({}) — active paired connections will drop immediately",
                grant.peer_id.short_id()
            ),
        });
    }

    /// Esc: back out one level, never saving.
    pub fn cancel(&mut self) {
        if self.busy || self.staged.take().is_some() {
            return;
        }
        if self.pair.accept_draft.take().is_some() {
            self.notice = None;
            self.error = None;
            return;
        }
        if self.pair.open {
            self.pair.close_and_clear_secrets();
            self.notice = None;
            self.error = None;
            return;
        }
        if self.lens_draft.take().is_some() || self.host_draft.take().is_some() {
            self.notice = None;
            if self.conflict == Conflict::StaleDraft {
                self.conflict = Conflict::None;
            }
            self.error = None;
        } else {
            self.close();
        }
    }

    pub fn confirm(&mut self) -> Option<ManageJob> {
        if self.busy || !self.check_conflict() {
            return None;
        }
        let job = match self.staged.take()? {
            Staged::Lens { edit, .. } => ManageJob::SaveLens {
                expected: self.lenses.clone(),
                edit,
            },
            Staged::Host { edit, .. } => ManageJob::SaveHost {
                expected: self.hosts.clone(),
                edit,
            },
            Staged::RevokeGrant { peer_id, .. } => ManageJob::PairRevoke { peer_id },
        };
        self.busy = true;
        Some(job)
    }

    /// A probe for the host draft or selection; it never changes the live target.
    pub fn probe(&mut self) -> Option<ManageJob> {
        if self.busy || self.tab != ManageTab::Hosts || !self.check_conflict() {
            return None;
        }
        let (label, endpoints) = if let Some(d) = &self.host_draft {
            match d.validate() {
                Ok(e) => (d.label.trim().to_owned(), e),
                Err(e) => {
                    self.error = Some(e);
                    return None;
                }
            }
        } else {
            let h: &HostEntry = self.hosts.list().get(self.selected)?;
            (h.label.as_str().to_owned(), h.endpoints.clone())
        };
        self.busy = true;
        self.notice = Some(format!("Probing {label}…"));
        Some(ManageJob::Probe { label, endpoints })
    }

    pub fn finish_probe(&mut self, label: &str, result: Result<String, String>) {
        self.busy = false;
        match result {
            Ok(summary) => {
                self.notice = Some(format!("{label} reachable · {summary}"));
                self.error = None;
            }
            Err(e) => {
                self.notice = None;
                self.error = Some(format!("{label} unreachable: {e}"));
            }
        }
    }

    pub fn finish_lens(&mut self, result: io::Result<LensBook>) {
        self.busy = false;
        match result {
            Ok(book) => {
                self.lenses = book;
                self.lens_draft = None;
                self.conflict = Conflict::None;
                self.notice = Some("Saved lenses".into());
                self.error = None;
            }
            Err(e) => self.record_failure(&e),
        }
        self.selected = self.selected.min(self.row_count().saturating_sub(1));
    }

    pub fn finish_host(&mut self, result: io::Result<HostRegistry>) {
        self.busy = false;
        match result {
            Ok(registry) => {
                self.hosts = registry;
                self.host_draft = None;
                self.conflict = Conflict::None;
                self.selected = self.selected.min(self.row_count().saturating_sub(1));
                self.notice = Some("Saved hosts".into());
                self.error = None;
            }
            Err(e) => self.record_failure(&e),
        }
    }

    fn record_failure(&mut self, e: &io::Error) {
        self.notice = None;
        self.error = Some(e.to_string());
        if e.kind() == ErrorKind::WouldBlock {
            self.conflict = Conflict::NeedsReload;
        }
    }
}

/// Runs a job against real storage or the local `baro-net-pair` UDS helper.
/// Call from a background executor, never the UI thread.
#[must_use]
pub fn run_job(job: ManageJob) -> JobOutcome {
    match job {
        ManageJob::SaveLens { expected, edit } => {
            JobOutcome::Lens(barod::preferences::save_lens(&expected, edit))
        }
        ManageJob::SaveHost { expected, edit } => {
            JobOutcome::Host(barod::preferences::save_host(&expected, edit))
        }
        ManageJob::Probe { label, endpoints } => JobOutcome::Probe {
            label,
            result: barod::client::probe_endpoints(&endpoints)
                .map(|p| {
                    format!(
                        "{} · {} ms via {}",
                        p.host_id.as_str(),
                        p.rtt_ms,
                        p.transport
                    )
                })
                .map_err(|e| e.to_string()),
        },
        other => run_pair_job(other),
    }
}

fn run_pair_job(job: ManageJob) -> JobOutcome {
    let client = PairHelperClient::from_env();
    match job {
        ManageJob::PairStatus => {
            JobOutcome::PairStatus(client.status().map(Box::new).map_err(|e| e.to_string()))
        }
        ManageJob::PairOpen { scope, ttl_secs } => {
            let outcome = client
                .open_pairing(&OpenPairingRequest {
                    scope,
                    ttl_secs,
                    ..OpenPairingRequest::default()
                })
                .map(Box::new)
                .map_err(|e| e.to_string());
            let status = client.status().map(Box::new).map_err(|e| e.to_string());
            JobOutcome::PairOpened { outcome, status }
        }
        ManageJob::PairAccept {
            invite,
            peer_label,
            direct_addrs,
            save_host,
        } => {
            let mut updated_hosts = None;
            let mut save_error = None;
            let result = client
                .accept_invite(&AcceptInviteRequest {
                    invite,
                    peer_label,
                    direct_addrs: direct_addrs.clone(),
                    wait_for_decision: false,
                })
                .map_err(|e| e.to_string())
                .map(|outcome| {
                    if let Some(save_label) = save_host
                        && outcome.approved != Some(false)
                    {
                        match HostId::new(&save_label)
                            .map_err(|e| e.to_string())
                            .and_then(|host_id| {
                                let ep = Endpoint::Pair {
                                    endpoint_id: outcome.host_endpoint_id.as_str().to_owned(),
                                    relay_url: client.config().relay_url.clone(),
                                    host_id: Some(host_id.as_str().to_owned()),
                                    direct_addrs,
                                };
                                barod::preferences::upsert_paired_host(&host_id, ep)
                                    .map_err(|e| e.to_string())
                            }) {
                            Ok(reg) => updated_hosts = Some(reg),
                            Err(err) => save_error = Some(err),
                        }
                    }
                    Box::new(outcome)
                });
            JobOutcome::PairAccepted {
                outcome: result,
                hosts: updated_hosts,
                save_error,
            }
        }
        ManageJob::PairConfirm {
            invite_id,
            peer_id,
            sas,
        } => match client.confirm_pairing(&invite_id, &peer_id, &sas) {
            Ok(grant) => JobOutcome::PairAction {
                summary: format!(
                    "Confirmed pairing for {} ({})",
                    grant.peer_id.short_id(),
                    grant.scope.label()
                ),
                status: client.status().map(Box::new).map_err(|e| e.to_string()),
            },
            Err(err) => JobOutcome::PairError(err.to_string()),
        },
        ManageJob::PairReject { invite_id } => {
            match client.reject_pairing(&invite_id, Some("rejected locally in GUI")) {
                Ok(()) => JobOutcome::PairAction {
                    summary: String::from("Rejected pending pairing request"),
                    status: client.status().map(Box::new).map_err(|e| e.to_string()),
                },
                Err(err) => JobOutcome::PairError(err.to_string()),
            }
        }
        ManageJob::PairRevoke { peer_id } => match client.revoke_peer(&peer_id) {
            Ok(true) => JobOutcome::PairAction {
                summary: format!("Revoked access grant for {}", peer_id.short_id()),
                status: client.status().map(Box::new).map_err(|e| e.to_string()),
            },
            Ok(false) => JobOutcome::PairAction {
                summary: format!("Grant {} was already revoked", peer_id.short_id()),
                status: client.status().map(Box::new).map_err(|e| e.to_string()),
            },
            Err(err) => JobOutcome::PairError(err.to_string()),
        },
        ManageJob::SaveLens { .. } | ManageJob::SaveHost { .. } | ManageJob::Probe { .. } => {
            JobOutcome::PairError(String::from("unexpected non-pair job"))
        }
    }
}

/// Reads both stores. Call from a background executor.
pub fn load_all() -> (io::Result<LensBook>, io::Result<HostRegistry>) {
    (
        barod::client::load_lenses(),
        barod::client::load_host_registry(&barod::client::default_hosts_registry_path()),
    )
}

#[derive(Debug)]
pub enum JobOutcome {
    Lens(io::Result<LensBook>),
    Host(io::Result<HostRegistry>),
    Probe {
        label: String,
        result: Result<String, String>,
    },
    PairStatus(Result<Box<PairingStatus>, String>),
    PairOpened {
        outcome: Result<Box<OpenPairingOutcome>, String>,
        status: Result<Box<PairingStatus>, String>,
    },
    PairAccepted {
        outcome: Result<Box<AcceptInviteOutcome>, String>,
        hosts: Option<HostRegistry>,
        save_error: Option<String>,
    },
    PairAction {
        summary: String,
        status: Result<Box<PairingStatus>, String>,
    },
    PairError(String),
}

impl ManageEditor {
    pub fn finish(&mut self, outcome: JobOutcome) {
        match outcome {
            JobOutcome::Lens(r) => self.finish_lens(r),
            JobOutcome::Host(r) => self.finish_host(r),
            JobOutcome::Probe { label, result } => self.finish_probe(&label, result),
            JobOutcome::PairStatus(res) => {
                self.busy = false;
                match res {
                    Ok(st) => {
                        self.pair.status = Some(*st);
                        self.pair.clamp_selection();
                        self.error = None;
                        self.notice = None;
                    }
                    Err(err) => {
                        self.notice = None;
                        self.error = Some(err);
                    }
                }
            }
            JobOutcome::PairOpened { outcome, status } => {
                self.busy = false;
                if let Ok(st) = status {
                    self.pair.status = Some(*st);
                    self.pair.clamp_selection();
                }
                match outcome {
                    Ok(opened) => {
                        let scope_lbl = opened.session.scope.label();
                        self.pair.opened = Some(*opened);
                        self.error = None;
                        self.notice = Some(format!(
                            "Pairing open ({scope_lbl}). Refresh once the peer joins to confirm SAS."
                        ));
                    }
                    Err(err) => {
                        self.notice = None;
                        self.error = Some(err);
                    }
                }
            }
            JobOutcome::PairAccepted {
                outcome: res,
                hosts,
                save_error,
            } => self.finish_pair_accepted(res, hosts, save_error),
            JobOutcome::PairAction { summary, status } => {
                self.busy = false;
                if let Ok(st) = status {
                    self.pair.status = Some(*st);
                    self.pair.clamp_selection();
                }
                self.error = None;
                self.notice = Some(summary);
            }
            JobOutcome::PairError(err) => {
                self.busy = false;
                self.notice = None;
                self.error = Some(err);
            }
        }
    }

    fn finish_pair_accepted(
        &mut self,
        res: Result<Box<AcceptInviteOutcome>, String>,
        hosts: Option<HostRegistry>,
        save_error: Option<String>,
    ) {
        self.busy = false;
        if let Some(updated) = hosts {
            self.hosts = updated;
        }
        match res {
            Ok(acc) => {
                let acc = *acc;
                let msg = match acc.approved {
                    Some(true) => format!(
                        "Paired with {} (SAS {})",
                        acc.host_endpoint_id.short_id(),
                        acc.sas_code.formatted()
                    ),
                    Some(false) => format!(
                        "Rejected by {}: {}",
                        acc.host_endpoint_id.short_id(),
                        acc.reason.as_deref().unwrap_or("rejected")
                    ),
                    None => format!(
                        "Pending host confirmation on {} · verify SAS {}",
                        acc.host_endpoint_id.short_id(),
                        acc.sas_code.formatted()
                    ),
                };
                let rejected = acc.approved == Some(false);
                self.pair.last_accepted = Some(acc);
                self.pair.accept_draft = None;
                if rejected {
                    self.notice = None;
                    self.error = Some(msg);
                } else if let Some(err) = save_error {
                    self.notice = Some(msg);
                    self.error = Some(format!("hosts.json not saved: {err}"));
                } else {
                    self.error = None;
                    self.notice = Some(msg);
                }
            }
            Err(err) => {
                self.notice = None;
                self.error = Some(err);
            }
        }
    }

    /// True once after a stale-write conflict: the shell should reload via [`load_all`].
    pub fn take_reload(&mut self) -> bool {
        if self.conflict != Conflict::NeedsReload {
            return false;
        }
        self.conflict = Conflict::Reloading;
        true
    }
}
