use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::hosts::{HostRegistry, PeerOrigin};
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::profiles::{Grouping, LensBook, LensConfig, Metric, Profile, SortBy, Trigger};
use baro_core::types::Lens;
use barod::preferences::{LensEdit, PreferTargetGuard, preview_lens};

const MAX_NAME_CHARS: usize = 48;
const MAX_FILTER_CHARS: usize = 120;
const MAX_WARNING_DIGITS: usize = 4;

/// Standard subsystem metric display order shared across lenses.
pub const ALL_METRICS: [Metric; 6] = [
    Metric::Cpu,
    Metric::Memory,
    Metric::Gpu,
    Metric::Storage,
    Metric::Network,
    Metric::Frame,
];

/// Ordered fields inside the lens field editor.
pub const ALL_EDIT_FIELDS: [LensEditField; 15] = [
    LensEditField::Name,
    LensEditField::Metric(0),
    LensEditField::Metric(1),
    LensEditField::Metric(2),
    LensEditField::Metric(3),
    LensEditField::Metric(4),
    LensEditField::Metric(5),
    LensEditField::Ribbon,
    LensEditField::Column,
    LensEditField::Grouping,
    LensEditField::Sort,
    LensEditField::Filter,
    LensEditField::MemoryWarning,
    LensEditField::CpuPsiWarning,
    LensEditField::Trigger,
];

/// Human-readable sentence-case label for a subsystem metric.
#[must_use]
pub const fn metric_label(metric: Metric) -> &'static str {
    match metric {
        Metric::Cpu => "CPU",
        Metric::Memory => "Memory",
        Metric::Gpu => "GPU",
        Metric::Storage => "Storage",
        Metric::Network => "Network",
        Metric::Frame => "Frametime",
    }
}

/// Human-readable label for a workload sort order.
#[must_use]
pub const fn sort_label(sort: SortBy) -> &'static str {
    match sort {
        SortBy::Cpu => "CPU",
        SortBy::Memory => "Memory",
        SortBy::Vram => "VRAM",
        SortBy::Io => "I/O",
        SortBy::Name => "Name",
    }
}

/// Human-readable label for a workload grouping strategy.
#[must_use]
pub const fn grouping_label(grouping: Grouping) -> &'static str {
    match grouping {
        Grouping::Workload => "Workload",
        Grouping::Process => "Process",
    }
}

/// Human-readable label for an Auto selection trigger rule.
#[must_use]
pub const fn trigger_label(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Never => "Manual (never)",
        Trigger::Frames => "Frames",
        Trigger::Compute => "Compute",
        Trigger::Sessions => "Sessions",
        Trigger::Storage => "Storage",
    }
}

/// One row displayed in the full lens catalog manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensCatalogRow {
    Default,
    Auto {
        hidden: bool,
    },
    Profile {
        name: String,
        position: usize,
        hidden: bool,
    },
    DeletedPreset(String),
}

impl LensCatalogRow {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Default => Lens::General.label(),
            Self::Auto { .. } => Lens::Auto.label(),
            Self::Profile { name, .. } | Self::DeletedPreset(name) => name.as_str(),
        }
    }
}

/// Builds the ordered catalog rows for the lens manager list.
#[must_use]
pub fn catalog_rows(book: &LensBook) -> Vec<LensCatalogRow> {
    let config = book.config();
    let mut rows = Vec::with_capacity(config.profiles.len() + 6);
    rows.push(LensCatalogRow::Default);
    rows.push(LensCatalogRow::Auto {
        hidden: config.hide_auto,
    });
    for (idx, profile) in config.profiles.iter().enumerate() {
        rows.push(LensCatalogRow::Profile {
            name: profile.name.clone(),
            position: idx + 1,
            hidden: profile.hidden,
        });
    }
    for preset in LensConfig::default().profiles {
        if !config
            .profiles
            .iter()
            .any(|existing| same_name(&existing.name, &preset.name))
        {
            rows.push(LensCatalogRow::DeletedPreset(preset.name));
        }
    }
    rows
}

/// Focused field inside the lens creation form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CreateLensField {
    #[default]
    Name,
    From,
}

impl CreateLensField {
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Name => Self::From,
            Self::From => Self::Name,
        }
    }
}

/// Unsaved draft for creating a new lens from Default or an existing lens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateLensDraft {
    pub name: String,
    pub from_options: Vec<String>,
    pub from_idx: usize,
    pub focused: CreateLensField,
}

impl CreateLensDraft {
    /// Seeds a creation draft from the current lens book and optional starting source.
    #[must_use]
    pub fn new(book: &LensBook, initial_from: Option<&str>) -> Self {
        let mut from_options = Vec::with_capacity(book.config().profiles.len() + 1);
        from_options.push(Lens::General.label().to_owned());
        for profile in &book.config().profiles {
            from_options.push(profile.name.clone());
        }
        let from_idx = initial_from
            .and_then(|source| from_options.iter().position(|opt| same_name(opt, source)))
            .unwrap_or(0);
        Self {
            name: String::new(),
            from_options,
            from_idx,
            focused: CreateLensField::Name,
        }
    }

    #[must_use]
    pub fn selected_from(&self) -> &str {
        self.from_options
            .get(self.from_idx)
            .map_or(Lens::General.label(), String::as_str)
    }

    /// Builds the candidate [`LensEdit::Create`] without writing to disk.
    #[must_use]
    pub fn to_edit(&self) -> LensEdit {
        LensEdit::Create {
            from: self.selected_from().to_owned(),
            name: self.name.clone(),
        }
    }

    /// Validates the creation draft using the shared [`preview_lens`] API.
    ///
    /// # Errors
    /// Returns the validation error when the name or source is invalid.
    pub fn preview(&self, book: &LensBook) -> Result<LensBook, String> {
        preview_lens(book, &self.to_edit())
    }
}

/// Focused field inside the full lens profile editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensEditField {
    Name,
    Metric(usize),
    Ribbon,
    Column,
    Grouping,
    Sort,
    Filter,
    MemoryWarning,
    CpuPsiWarning,
    Trigger,
}

impl LensEditField {
    #[must_use]
    pub fn index(self) -> usize {
        ALL_EDIT_FIELDS
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn next(self) -> Self {
        let idx = (self.index() + 1) % ALL_EDIT_FIELDS.len();
        ALL_EDIT_FIELDS.get(idx).copied().unwrap_or(Self::Name)
    }

    #[must_use]
    pub fn prev(self) -> Self {
        let idx = (self.index() + ALL_EDIT_FIELDS.len() - 1) % ALL_EDIT_FIELDS.len();
        ALL_EDIT_FIELDS.get(idx).copied().unwrap_or(Self::Name)
    }

    #[must_use]
    pub const fn is_text_input(self) -> bool {
        matches!(
            self,
            Self::Name | Self::Filter | Self::MemoryWarning | Self::CpuPsiWarning
        )
    }
}

/// Unsaved full-field draft for editing (and optionally renaming) an existing profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensEditDraft {
    pub original_name: String,
    pub base: Lens,
    pub hidden: bool,
    pub name: String,
    pub metrics: [bool; 6],
    pub ribbon: bool,
    pub column: ExtraWorkloadColumn,
    pub grouping: Grouping,
    pub sort: SortBy,
    pub filter: String,
    pub memory_warning: String,
    pub cpu_psi_warning: String,
    pub when: Trigger,
    pub focused: LensEditField,
    pub full_preview: bool,
}

impl LensEditDraft {
    /// Constructs an editable draft from an existing saved [`Profile`].
    #[must_use]
    pub fn from_profile(profile: &Profile) -> Self {
        let mut metrics = [false; 6];
        for (slot, metric) in metrics.iter_mut().zip(ALL_METRICS) {
            *slot = profile.metrics.contains(&metric);
        }
        Self {
            original_name: profile.name.clone(),
            base: profile.base,
            hidden: profile.hidden,
            name: profile.name.clone(),
            metrics,
            ribbon: profile.ribbon,
            column: profile.column,
            grouping: profile.grouping,
            sort: profile.sort,
            filter: profile.filter.clone(),
            memory_warning: profile.memory_warning.to_string(),
            cpu_psi_warning: profile.cpu_psi_warning.to_string(),
            when: profile.when,
            focused: LensEditField::Name,
            full_preview: false,
        }
    }

    /// Builds a validated [`Profile`] from the current draft values.
    ///
    /// # Errors
    /// Returns a field error when numeric thresholds cannot be parsed.
    pub fn to_profile(&self) -> Result<Profile, String> {
        let memory_warning = parse_warning_field(
            &self.memory_warning,
            1,
            81,
            "Memory pressure warning must be 1–81",
        )?;
        let cpu_psi_warning = parse_warning_field(
            &self.cpu_psi_warning,
            1,
            100,
            "CPU PSI warning must be 1–100",
        )?;
        let metrics = ALL_METRICS
            .into_iter()
            .enumerate()
            .filter_map(|(idx, metric)| {
                self.metrics
                    .get(idx)
                    .copied()
                    .filter(|on| *on)
                    .map(|_| metric)
            })
            .collect();
        Ok(Profile {
            name: self.name.clone(),
            base: self.base,
            hidden: self.hidden,
            when: self.when,
            metrics,
            ribbon: self.ribbon,
            column: self.column,
            grouping: self.grouping,
            sort: self.sort,
            filter: self.filter.clone(),
            memory_warning,
            cpu_psi_warning,
        })
    }

    /// Builds the candidate [`LensEdit::Replace`] without persisting anything.
    ///
    /// # Errors
    /// Returns a validation error if numeric thresholds are invalid.
    pub fn to_edit(&self) -> Result<LensEdit, String> {
        Ok(LensEdit::Replace {
            original: self.original_name.clone(),
            profile: self.to_profile()?,
        })
    }

    /// Validates the draft via [`preview_lens`] and produces a displayable preview book and index.
    ///
    /// Even when editing a hidden lens, the returned display book makes the edited lens visible
    /// solely for live rendering without changing the draft's `hidden` flag.
    ///
    /// # Errors
    /// Returns the canonical validation error from `baro-core` / `barod::preferences`.
    pub fn preview_for_display(&self, book: &LensBook) -> Result<(LensBook, usize), String> {
        let edit = self.to_edit()?;
        let validated = preview_lens(book, &edit)?;
        let display_book = if self.hidden {
            let mut shown = self.to_profile()?;
            shown.hidden = false;
            preview_lens(
                book,
                &LensEdit::Replace {
                    original: self.original_name.clone(),
                    profile: shown,
                },
            )?
        } else {
            validated
        };
        let vis_idx = display_book
            .visible()
            .position(|label| same_name(label, &self.name))
            .unwrap_or(0);
        Ok((display_book, vis_idx))
    }

    /// Summary string of currently enabled metrics for compact previews.
    #[must_use]
    pub fn enabled_metrics_summary(&self) -> String {
        let names: Vec<&str> = ALL_METRICS
            .into_iter()
            .enumerate()
            .filter_map(|(idx, metric)| {
                self.metrics
                    .get(idx)
                    .copied()
                    .filter(|on| *on)
                    .map(|_| metric_label(metric))
            })
            .collect();
        if names.is_empty() {
            String::from("none")
        } else {
            names.join(", ")
        }
    }
}

/// Active sub-view inside the keyboard Lens Manager.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LensManagerView {
    #[default]
    List,
    Create(CreateLensDraft),
    Edit(Box<LensEditDraft>),
    ConfirmDelete {
        name: String,
        is_active: bool,
        affected_hosts: usize,
    },
}

/// Severity of an inline Lens Manager status banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensBannerKind {
    Info,
    Warning,
    Error,
}

/// Inline status or conflict banner displayed inside the Lens Manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensBanner {
    pub kind: LensBannerKind,
    pub text: String,
}

impl LensBanner {
    #[must_use]
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            kind: LensBannerKind::Info,
            text: text.into(),
        }
    }

    #[must_use]
    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            kind: LensBannerKind::Warning,
            text: text.into(),
        }
    }

    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: LensBannerKind::Error,
            text: text.into(),
        }
    }
}

/// Logical intent paired with a saved [`LensEdit`] so the TUI can reconcile selection and banners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensSaveIntent {
    Create { name: String },
    Replace { original: String, new_name: String },
    Move { name: String },
    SetHidden { name: String, hidden: bool },
    Delete { name: String },
    Restore { name: String },
    Prefer { host: String, name: String },
}

/// Non-blocking I/O command queued by [`LensManagerState`] for the background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensCommand {
    Reload,
    Save {
        expected: Box<LensBook>,
        edit: Box<LensEdit>,
        intent: LensSaveIntent,
        prefer_guard: Option<Box<PreferTargetGuard>>,
    },
}

/// Target host metadata passed into [`LensManagerState::handle_key_with_prefer_target`] so `[p]`
/// saves persist under stable keys, clear legacy fallbacks cleanly, and validate target identity
/// against `hosts.json` at save time.
#[derive(Debug, Clone)]
pub struct PreferTargetContext<'a> {
    pub storage_key: &'a str,
    pub display_label: &'a str,
    pub current_pref: Option<&'a str>,
    pub guard: Option<PreferTargetGuard>,
}

/// Result delivered from the background worker back to [`LensManagerState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensEvent {
    Reloaded(Result<LensBook, String>),
    Saved {
        book: LensBook,
        intent: LensSaveIntent,
    },
    SaveConflict {
        message: String,
        latest: Result<LensBook, String>,
    },
    SaveFailed(String),
    ExternalUpdated(Result<LensBook, String>),
}

/// Outcome of handling one keyboard event while the Lens Manager is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensKeyOutcome {
    Ignore,
    Redraw,
    Close,
    ActivateLens(String),
}

/// Pure keyboard state machine for managing saved lenses via `barod::preferences`.
#[derive(Debug, Clone, Default)]
pub struct LensManagerState {
    pub view: LensManagerView,
    pub selected_idx: usize,
    pub pending: bool,
    pub conflict: bool,
    pub banner: Option<LensBanner>,
    /// Optional explicit host target for per-host lens preference (`Shift+P` cycles known hosts).
    pub target_host: Option<String>,
    pub target_host_origin: Option<PeerOrigin>,
    queued_command: Option<LensCommand>,
}

impl LensManagerState {
    /// Opens the manager in List view focused on `focus_name` when present.
    pub fn open_list(&mut self, book: &LensBook, focus_name: Option<&str>) {
        self.view = LensManagerView::List;
        self.conflict = false;
        self.banner = None;
        self.target_host = None;
        self.target_host_origin = None;
        self.select_by_name(book, focus_name);
    }

    /// Opens the manager directly into Create mode seeded from `initial_from`.
    pub fn open_create(&mut self, book: &LensBook, initial_from: Option<&str>) {
        self.conflict = false;
        self.banner = None;
        self.target_host = None;
        self.target_host_origin = None;
        self.select_by_name(book, initial_from);
        self.view = LensManagerView::Create(CreateLensDraft::new(book, initial_from));
    }

    /// Opens the manager directly into Edit mode for `profile_name`, falling back to List for built-ins.
    pub fn open_edit(&mut self, book: &LensBook, profile_name: &str) {
        self.conflict = false;
        self.banner = None;
        self.target_host = None;
        self.target_host_origin = None;
        self.select_by_name(book, Some(profile_name));
        if let Some(profile) = book
            .config()
            .profiles
            .iter()
            .find(|p| same_name(&p.name, profile_name))
        {
            self.view = LensManagerView::Edit(Box::new(LensEditDraft::from_profile(profile)));
        } else {
            self.view = LensManagerView::List;
            self.banner = Some(LensBanner::info(format!(
                "{profile_name} is built-in. Press [n] to create a copy or [p] to prefer for this host."
            )));
        }
    }

    /// Host label currently targeted by `[p]` prefer actions.
    #[must_use]
    pub fn effective_host_key<'a>(&'a self, active_host_key: &'a str) -> &'a str {
        self.target_host.as_deref().unwrap_or(active_host_key)
    }

    /// Cycles the target host for `[p]` prefer actions across active and saved hosts.
    pub fn cycle_target_host(&mut self, active_host_key: &str, known_hosts: &[String]) {
        let targets: Vec<(String, Option<PeerOrigin>)> =
            known_hosts.iter().map(|h| (h.clone(), None)).collect();
        self.cycle_target_host_with_origins(active_host_key, None, &targets);
    }

    /// Cycles the target host for `[p]` prefer actions while recording stable [`PeerOrigin`]
    /// identity so disambiguated labels (`local-2` -> `local-3`) keep targeting the same peer.
    pub fn cycle_target_host_with_origins(
        &mut self,
        active_host_key: &str,
        active_origin: Option<&PeerOrigin>,
        known_hosts: &[(String, Option<PeerOrigin>)],
    ) {
        let mut hosts: Vec<(String, Option<PeerOrigin>)> =
            Vec::with_capacity(known_hosts.len() + 2);
        hosts.push((active_host_key.to_owned(), active_origin.cloned()));
        for (host, origin) in known_hosts {
            let duplicate = hosts
                .iter()
                .any(|(h, o)| (origin.is_some() && o == origin) || (origin.is_none() && h == host));
            if !duplicate {
                hosts.push((host.clone(), origin.clone()));
            }
        }
        if active_origin.is_none()
            && !hosts
                .iter()
                .any(|(h, o)| h == "local" || *o == Some(PeerOrigin::Local))
        {
            hosts.push((String::from("local"), Some(PeerOrigin::Local)));
        }
        if hosts.len() <= 1 {
            return;
        }
        let current_origin = self.target_host_origin.as_ref().or(active_origin);
        let current_label = self.effective_host_key(active_host_key);
        let current_idx = current_origin
            .and_then(|co| hosts.iter().position(|(_, o)| o.as_ref() == Some(co)))
            .or_else(|| hosts.iter().position(|(h, _)| h == current_label));
        let next_idx = current_idx.map_or(0, |i| (i + 1) % hosts.len());
        if let Some((next_label, next_origin)) = hosts.get(next_idx).cloned() {
            self.banner = Some(LensBanner::info(format!(
                "Host preference target set to '{next_label}'."
            )));
            self.target_host = Some(next_label);
            self.target_host_origin = next_origin;
        }
    }

    /// Reconciles an explicit [`Self::target_host`] against updated live peers and saved hosts so
    /// label shifts (`local-2` -> `local-3`) track the original [`PeerOrigin`] and removed peers
    /// invalidate cleanly instead of targeting a newly added host.
    pub fn sync_target_host(&mut self, peers: &[(String, PeerOrigin)], registry: &HostRegistry) {
        let Some(origin) = self.target_host_origin.as_ref() else {
            return;
        };
        let prev = self.target_host.clone();
        let next = if let Some((label, _)) = peers.iter().find(|(_, o)| o == origin) {
            Some(label.clone())
        } else if let PeerOrigin::Registry { key } = origin
            && registry.get(key.as_str()).is_some()
        {
            Some(key.as_str().to_owned())
        } else {
            None
        };
        if let Some(next_label) = next {
            if prev.as_deref() != Some(next_label.as_str())
                && self
                    .banner
                    .as_ref()
                    .is_some_and(|b| b.text.starts_with("Host preference target set to '"))
            {
                self.banner = Some(LensBanner::info(format!(
                    "Host preference target set to '{next_label}'."
                )));
            }
            self.target_host = Some(next_label);
        } else {
            self.target_host = None;
            self.target_host_origin = None;
            if matches!(self.view, LensManagerView::List) {
                self.banner = Some(LensBanner::info(
                    "Selected host target was removed; reverted to active host.",
                ));
            }
        }
    }

    /// Whether an unsaved Create or Edit draft is currently open.
    #[must_use]
    pub const fn has_open_draft(&self) -> bool {
        matches!(
            self.view,
            LensManagerView::Create(_) | LensManagerView::Edit(_)
        )
    }

    /// Takes the next queued background lens command, if any.
    pub fn take_command(&mut self) -> Option<LensCommand> {
        self.queued_command.take()
    }

    /// Live preview book and visible index when editing a valid lens draft.
    #[must_use]
    pub fn live_preview(&self, book: &LensBook) -> Option<(LensBook, usize)> {
        let LensManagerView::Edit(draft) = &self.view else {
            return None;
        };
        draft.preview_for_display(book).ok()
    }

    /// Current inline validation error for an active Create or Edit draft.
    #[must_use]
    pub fn draft_error(&self, book: &LensBook) -> Option<String> {
        match &self.view {
            LensManagerView::Create(draft) => draft.preview(book).err(),
            LensManagerView::Edit(draft) => draft.preview_for_display(book).err(),
            LensManagerView::List | LensManagerView::ConfirmDelete { .. } => None,
        }
    }

    /// Reconciles list cursor selection after the underlying lens book changes.
    pub fn reconcile_selection(&mut self, book: &LensBook, preferred_name: Option<&str>) {
        if let Some(name) = preferred_name {
            self.select_by_name(book, Some(name));
            return;
        }
        let len = catalog_rows(book).len().max(1);
        self.selected_idx = self.selected_idx.min(len - 1);
    }

    fn select_by_name(&mut self, book: &LensBook, name: Option<&str>) {
        let rows = catalog_rows(book);
        if let Some(target) = name
            && let Some(pos) = rows.iter().position(|row| same_name(row.name(), target))
        {
            self.selected_idx = pos;
            return;
        }
        let len = rows.len().max(1);
        self.selected_idx = self.selected_idx.min(len - 1);
    }

    /// Applies one completed background event to manager UI state.
    pub fn apply_event(&mut self, book: &LensBook, event: &LensEvent) {
        match event {
            LensEvent::Reloaded(Ok(_)) => {
                self.pending = false;
                self.conflict = false;
                self.view = LensManagerView::List;
                self.reconcile_selection(book, None);
                self.banner = Some(LensBanner::info("Reloaded saved lenses."));
            }
            LensEvent::Reloaded(Err(err)) => {
                self.pending = false;
                self.banner = Some(LensBanner::error(format!("Could not reload lenses: {err}")));
            }
            LensEvent::Saved { intent, .. } => self.apply_saved_intent(book, intent),
            LensEvent::SaveConflict { message, latest } => {
                self.apply_save_conflict(book, message, latest);
            }
            LensEvent::SaveFailed(err) => {
                self.pending = false;
                if matches!(self.view, LensManagerView::ConfirmDelete { .. }) {
                    self.view = LensManagerView::List;
                }
                self.banner = Some(LensBanner::error(format!("Save failed: {err}")));
            }
            LensEvent::ExternalUpdated(Ok(_))
                if !self.pending && matches!(self.view, LensManagerView::ConfirmDelete { .. }) =>
            {
                self.view = LensManagerView::List;
                self.reconcile_selection(book, None);
                self.banner = Some(LensBanner::warning("Lenses changed. Deletion cancelled."));
            }
            LensEvent::ExternalUpdated(Ok(_)) => {
                if self.has_open_draft() {
                    self.conflict = true;
                    self.banner = Some(LensBanner::warning(
                        "Lenses changed in another client. Draft kept; [Enter/Ctrl+S] save over latest or [Ctrl+R] reload.",
                    ));
                } else {
                    self.reconcile_selection(book, None);
                }
            }
            LensEvent::ExternalUpdated(Err(err)) => {
                if !self.pending && matches!(self.view, LensManagerView::ConfirmDelete { .. }) {
                    self.view = LensManagerView::List;
                }
                self.banner = Some(LensBanner::error(format!(
                    "Invalid lenses.json (keeping last valid lenses): {err}"
                )));
            }
        }
    }

    fn apply_saved_intent(&mut self, book: &LensBook, intent: &LensSaveIntent) {
        self.pending = false;
        self.conflict = false;
        self.view = LensManagerView::List;
        match intent {
            LensSaveIntent::Create { name } => {
                self.select_by_name(book, Some(name));
                self.banner = Some(LensBanner::info(format!(
                    "Created '{name}'. Press [e] to edit fields."
                )));
            }
            LensSaveIntent::Replace { new_name, .. } => {
                self.select_by_name(book, Some(new_name));
                self.banner = Some(LensBanner::info(format!("Saved '{new_name}'.")));
            }
            LensSaveIntent::Move { name } => {
                self.select_by_name(book, Some(name));
                self.banner = Some(LensBanner::info(format!("Moved '{name}'.")));
            }
            LensSaveIntent::SetHidden { name, hidden } => {
                self.select_by_name(book, Some(name));
                let verb = if *hidden { "Hidden" } else { "Shown" };
                self.banner = Some(LensBanner::info(format!("{verb} '{name}'.")));
            }
            LensSaveIntent::Delete { name } => {
                self.reconcile_selection(book, None);
                self.banner = Some(LensBanner::info(format!(
                    "Deleted '{name}'. Presets can be restored below."
                )));
            }
            LensSaveIntent::Restore { name } => {
                self.select_by_name(book, Some(name));
                self.banner = Some(LensBanner::info(format!("Restored preset '{name}'.")));
            }
            LensSaveIntent::Prefer { host, name } => {
                self.select_by_name(book, Some(name));
                if same_name(name, Lens::General.label()) {
                    self.banner = Some(LensBanner::info(format!(
                        "Cleared preferred lens for '{host}' (Default)."
                    )));
                } else {
                    self.banner = Some(LensBanner::info(format!(
                        "Preferred lens for '{host}' set to '{name}'."
                    )));
                }
            }
        }
    }

    fn apply_save_conflict(
        &mut self,
        book: &LensBook,
        message: &str,
        latest: &Result<LensBook, String>,
    ) {
        self.pending = false;
        self.conflict = true;
        if matches!(self.view, LensManagerView::ConfirmDelete { .. }) {
            self.view = LensManagerView::List;
        }
        match latest {
            Ok(_) => {
                self.reconcile_selection(book, None);
                let hint = if message.contains("Host target") {
                    message.to_owned()
                } else if self.has_open_draft() {
                    String::from("Draft kept; [Enter/Ctrl+S] save over latest or [Ctrl+R] reload.")
                } else {
                    String::from("Reloaded latest list; repeat action or press [g] to refresh.")
                };
                self.banner = Some(LensBanner::warning(format!("Conflict: {hint}")));
            }
            Err(err) => {
                self.banner = Some(LensBanner::error(format!(
                    "Conflict ({message}); reload failed: {err}"
                )));
            }
        }
    }

    /// Handles one keyboard event while the Lens Manager is open.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        book: &LensBook,
        active_lens_name: &str,
        host_key: &str,
    ) -> LensKeyOutcome {
        let current_pref = if host_key == "local" {
            book.config()
                .peer_hosts
                .get("local")
                .or_else(|| book.config().hosts.get("local"))
                .map(String::as_str)
        } else if baro_core::hosts::is_valid_peer_host_key(host_key) {
            book.config().peer_hosts.get(host_key).map(String::as_str)
        } else {
            book.config().hosts.get(host_key).map(String::as_str)
        };
        let target = PreferTargetContext {
            storage_key: host_key,
            display_label: host_key,
            current_pref,
            guard: None,
        };
        self.handle_key_with_prefer_target(key, book, active_lens_name, &target)
    }

    /// Handles one keyboard event while the Lens Manager is open, using rich [`PreferTargetContext`]
    /// metadata so `[p]` host-preference actions persist stable keys and carry save-time host guards.
    pub fn handle_key_with_prefer_target(
        &mut self,
        key: KeyEvent,
        book: &LensBook,
        active_lens_name: &str,
        target: &PreferTargetContext<'_>,
    ) -> LensKeyOutcome {
        if self.pending {
            return LensKeyOutcome::Ignore;
        }
        match self.view {
            LensManagerView::List => self.handle_list_key(key, book, active_lens_name, target),
            LensManagerView::Create(_) => self.handle_create_key(key, book),
            LensManagerView::Edit(_) => self.handle_edit_key(key, book),
            LensManagerView::ConfirmDelete { .. } => self.handle_confirm_delete_key(key, book),
        }
    }

    fn handle_list_key(
        &mut self,
        key: KeyEvent,
        book: &LensBook,
        active_lens_name: &str,
        target: &PreferTargetContext<'_>,
    ) -> LensKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain {
            return LensKeyOutcome::Ignore;
        }
        let is_press = key.kind == KeyEventKind::Press;
        let rows = catalog_rows(book);
        let count = rows.len().max(1);
        self.selected_idx = self.selected_idx.min(count - 1);

        match key.code {
            KeyCode::Esc if is_press => LensKeyOutcome::Close,
            KeyCode::Down if key.modifiers == KeyModifiers::SHIFT && is_press => {
                self.request_move(book, &rows, 1)
            }
            KeyCode::Up if key.modifiers == KeyModifiers::SHIFT && is_press => {
                self.request_move(book, &rows, -1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected_idx = (self.selected_idx + 1).min(count - 1);
                LensKeyOutcome::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_idx = self.selected_idx.saturating_sub(1);
                LensKeyOutcome::Redraw
            }
            KeyCode::Char('[' | 'K') if is_press => self.request_move(book, &rows, -1),
            KeyCode::Char(']' | 'J') if is_press => self.request_move(book, &rows, 1),
            KeyCode::Char('n') if is_press => {
                let source = rows.get(self.selected_idx).and_then(|row| match row {
                    LensCatalogRow::Default => Some(Lens::General.label()),
                    LensCatalogRow::Profile { name, .. } => Some(name.as_str()),
                    LensCatalogRow::Auto { .. } | LensCatalogRow::DeletedPreset(_) => None,
                });
                self.conflict = false;
                self.banner = None;
                self.view = LensManagerView::Create(CreateLensDraft::new(book, source));
                LensKeyOutcome::Redraw
            }
            KeyCode::Char('e') | KeyCode::Enter if is_press => {
                self.handle_list_enter_or_edit(book, &rows)
            }
            KeyCode::Char('a') if is_press => self.handle_activate_selected(book, &rows),
            KeyCode::Char('h') if is_press => self.request_toggle_hidden(book, &rows),
            KeyCode::Char('d') if is_press => {
                self.request_delete_confirm(book, &rows, active_lens_name)
            }
            KeyCode::Char('r') if is_press => self.request_restore(book, &rows),
            KeyCode::Char('p') if is_press => self.request_prefer(book, &rows, target),
            KeyCode::Char('g') if is_press => {
                self.pending = true;
                self.conflict = false;
                self.banner = Some(LensBanner::info("Reloading saved lenses..."));
                self.queued_command = Some(LensCommand::Reload);
                LensKeyOutcome::Redraw
            }
            _ => LensKeyOutcome::Ignore,
        }
    }

    fn handle_list_enter_or_edit(
        &mut self,
        book: &LensBook,
        rows: &[LensCatalogRow],
    ) -> LensKeyOutcome {
        let Some(row) = rows.get(self.selected_idx) else {
            return LensKeyOutcome::Ignore;
        };
        match row {
            LensCatalogRow::Profile { name, .. } => {
                if let Some(profile) = book
                    .config()
                    .profiles
                    .iter()
                    .find(|p| same_name(&p.name, name))
                {
                    self.conflict = false;
                    self.banner = None;
                    self.view =
                        LensManagerView::Edit(Box::new(LensEditDraft::from_profile(profile)));
                }
                LensKeyOutcome::Redraw
            }
            // Enter can be a late confirmation after a concurrent deletion.
            LensCatalogRow::DeletedPreset(_) => {
                self.banner = Some(LensBanner::info(
                    "Deleted preset. Press [r] to restore it first.",
                ));
                LensKeyOutcome::Redraw
            }
            LensCatalogRow::Default => {
                self.banner = Some(LensBanner::info(
                    "Default is built-in. Press [n] to create a copy or [p] to clear host preference.",
                ));
                LensKeyOutcome::Redraw
            }
            LensCatalogRow::Auto { .. } => {
                self.banner = Some(LensBanner::info(
                    "Auto is built-in. Press [h] to hide/show or [p] to prefer for this host.",
                ));
                LensKeyOutcome::Redraw
            }
        }
    }

    fn handle_activate_selected(
        &mut self,
        book: &LensBook,
        rows: &[LensCatalogRow],
    ) -> LensKeyOutcome {
        let Some(row) = rows.get(self.selected_idx) else {
            return LensKeyOutcome::Ignore;
        };
        let name = row.name();
        if book.visible().any(|v| same_name(v, name)) {
            LensKeyOutcome::ActivateLens(name.to_owned())
        } else {
            self.banner = Some(LensBanner::warning(format!(
                "'{name}' is hidden or deleted. Show or restore it before activating."
            )));
            LensKeyOutcome::Redraw
        }
    }

    fn request_move(
        &mut self,
        book: &LensBook,
        rows: &[LensCatalogRow],
        delta: isize,
    ) -> LensKeyOutcome {
        let Some(LensCatalogRow::Profile { name, position, .. }) = rows.get(self.selected_idx)
        else {
            self.banner = Some(LensBanner::info(
                "Only presets and custom lenses can be reordered. Default stays first and Auto stays second.",
            ));
            return LensKeyOutcome::Redraw;
        };
        let total = book.config().profiles.len();
        let next_pos = position.saturating_add_signed(delta);
        if next_pos == 0 || next_pos > total || next_pos == *position {
            return LensKeyOutcome::Redraw;
        }
        self.queue_save(
            book,
            LensEdit::Move {
                name: name.clone(),
                position: next_pos,
            },
            LensSaveIntent::Move { name: name.clone() },
            format!("Moving '{name}' to #{next_pos}..."),
        );
        LensKeyOutcome::Redraw
    }

    fn request_toggle_hidden(
        &mut self,
        book: &LensBook,
        rows: &[LensCatalogRow],
    ) -> LensKeyOutcome {
        let Some(row) = rows.get(self.selected_idx) else {
            return LensKeyOutcome::Ignore;
        };
        match row {
            LensCatalogRow::Auto { hidden } => {
                let next_hidden = !hidden;
                self.queue_save(
                    book,
                    LensEdit::SetHidden {
                        name: Lens::Auto.label().to_owned(),
                        hidden: next_hidden,
                    },
                    LensSaveIntent::SetHidden {
                        name: Lens::Auto.label().to_owned(),
                        hidden: next_hidden,
                    },
                    if next_hidden {
                        String::from("Hiding Auto...")
                    } else {
                        String::from("Showing Auto...")
                    },
                );
            }
            LensCatalogRow::Profile { name, hidden, .. } => {
                let next_hidden = !hidden;
                self.queue_save(
                    book,
                    LensEdit::SetHidden {
                        name: name.clone(),
                        hidden: next_hidden,
                    },
                    LensSaveIntent::SetHidden {
                        name: name.clone(),
                        hidden: next_hidden,
                    },
                    if next_hidden {
                        format!("Hiding '{name}'...")
                    } else {
                        format!("Showing '{name}'...")
                    },
                );
            }
            LensCatalogRow::Default => {
                self.banner = Some(LensBanner::info("Default always stays visible."));
            }
            LensCatalogRow::DeletedPreset(name) => {
                self.banner = Some(LensBanner::info(format!(
                    "'{name}' is deleted. Press [r] to restore it."
                )));
            }
        }
        LensKeyOutcome::Redraw
    }

    fn request_delete_confirm(
        &mut self,
        book: &LensBook,
        rows: &[LensCatalogRow],
        active_lens_name: &str,
    ) -> LensKeyOutcome {
        let Some(LensCatalogRow::Profile { name, .. }) = rows.get(self.selected_idx) else {
            self.banner = Some(LensBanner::info(
                "Only editable presets and custom lenses can be deleted.",
            ));
            return LensKeyOutcome::Redraw;
        };
        let affected_hosts = book.preference_count_for_lens(name);
        self.banner = None;
        self.view = LensManagerView::ConfirmDelete {
            name: name.clone(),
            is_active: same_name(active_lens_name, name),
            affected_hosts,
        };
        LensKeyOutcome::Redraw
    }

    fn request_restore(&mut self, book: &LensBook, rows: &[LensCatalogRow]) -> LensKeyOutcome {
        if let Some(LensCatalogRow::DeletedPreset(name)) = rows.get(self.selected_idx) {
            self.queue_save(
                book,
                LensEdit::Restore(name.clone()),
                LensSaveIntent::Restore { name: name.clone() },
                format!("Restoring '{name}'..."),
            );
            return LensKeyOutcome::Redraw;
        }
        if let Some(first_deleted) = rows
            .iter()
            .position(|row| matches!(row, LensCatalogRow::DeletedPreset(_)))
        {
            self.selected_idx = first_deleted;
            self.banner = Some(LensBanner::info(
                "Selected deleted preset. Press [r] to restore.",
            ));
        } else {
            self.banner = Some(LensBanner::info("All factory presets are already present."));
        }
        LensKeyOutcome::Redraw
    }

    fn request_prefer(
        &mut self,
        book: &LensBook,
        rows: &[LensCatalogRow],
        target: &PreferTargetContext<'_>,
    ) -> LensKeyOutcome {
        let Some(row) = rows.get(self.selected_idx) else {
            return LensKeyOutcome::Ignore;
        };
        if matches!(row, LensCatalogRow::DeletedPreset(_)) {
            self.banner = Some(LensBanner::warning(
                "Restore this preset before setting it as a host preference.",
            ));
            return LensKeyOutcome::Redraw;
        }
        let target_name = if target
            .current_pref
            .is_some_and(|pref| same_name(pref, row.name()))
        {
            Lens::General.label().to_owned()
        } else {
            row.name().to_owned()
        };
        let edit = if baro_core::hosts::is_valid_peer_host_key(target.storage_key) {
            LensEdit::PreferPeer {
                key: target.storage_key.to_owned(),
                name: target_name.clone(),
            }
        } else {
            LensEdit::Prefer {
                host: target.storage_key.to_owned(),
                name: target_name.clone(),
            }
        };
        self.queue_save_with_guard(
            book,
            edit,
            LensSaveIntent::Prefer {
                host: target.display_label.to_owned(),
                name: target_name,
            },
            format!("Saving host preference for '{}'...", target.display_label),
            target.guard.clone().map(Box::new),
        );
        LensKeyOutcome::Redraw
    }

    fn handle_create_key(&mut self, key: KeyEvent, book: &LensBook) -> LensKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let is_press = key.kind == KeyEventKind::Press;

        if key.code == KeyCode::Esc && plain && is_press {
            self.view = LensManagerView::List;
            self.conflict = false;
            self.banner = None;
            return LensKeyOutcome::Redraw;
        }
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('s') && is_press {
            return self.submit_create(book);
        }
        if key.code == KeyCode::Enter && plain && is_press {
            return self.submit_create(book);
        }
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('r') && is_press {
            return self.trigger_reload_from_draft();
        }

        let LensManagerView::Create(draft) = &mut self.view else {
            return LensKeyOutcome::Ignore;
        };

        if matches!(
            key.code,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down
        ) && plain
        {
            draft.focused = draft.focused.toggle();
            return LensKeyOutcome::Redraw;
        }

        match draft.focused {
            CreateLensField::Name => match key.code {
                KeyCode::Backspace => {
                    let _ = draft.name.pop();
                    if !self.conflict {
                        self.banner = None;
                    }
                    LensKeyOutcome::Redraw
                }
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                    draft.name.clear();
                    if !self.conflict {
                        self.banner = None;
                    }
                    LensKeyOutcome::Redraw
                }
                KeyCode::Char(ch) if plain && is_press && !ch.is_control() => {
                    if draft.name.chars().count() < MAX_NAME_CHARS {
                        draft.name.push(ch);
                        if !self.conflict {
                            self.banner = None;
                        }
                    }
                    LensKeyOutcome::Redraw
                }
                _ => LensKeyOutcome::Ignore,
            },
            CreateLensField::From => {
                let len = draft.from_options.len().max(1);
                match key.code {
                    KeyCode::Right | KeyCode::Char(' ' | 'l') if plain => {
                        draft.from_idx = (draft.from_idx + 1) % len;
                        LensKeyOutcome::Redraw
                    }
                    KeyCode::Left | KeyCode::Char('h') if plain => {
                        draft.from_idx = (draft.from_idx + len - 1) % len;
                        LensKeyOutcome::Redraw
                    }
                    KeyCode::Char('g') if plain && is_press && self.conflict => {
                        let _ = draft;
                        self.trigger_reload_from_draft()
                    }
                    _ => LensKeyOutcome::Ignore,
                }
            }
        }
    }

    fn submit_create(&mut self, book: &LensBook) -> LensKeyOutcome {
        let LensManagerView::Create(draft) = &self.view else {
            return LensKeyOutcome::Ignore;
        };
        let edit = draft.to_edit();
        if let Err(err) = preview_lens(book, &edit) {
            self.banner = Some(LensBanner::warning(err));
            return LensKeyOutcome::Redraw;
        }
        let name = draft.name.clone();
        self.queue_save(
            book,
            edit,
            LensSaveIntent::Create { name: name.clone() },
            format!("Creating '{name}'..."),
        );
        LensKeyOutcome::Redraw
    }

    fn handle_edit_key(&mut self, key: KeyEvent, book: &LensBook) -> LensKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let is_press = key.kind == KeyEventKind::Press;

        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('p') && is_press {
            if let LensManagerView::Edit(draft) = &mut self.view {
                draft.full_preview = !draft.full_preview;
            }
            return LensKeyOutcome::Redraw;
        }
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('s') && is_press {
            return self.submit_edit(book);
        }
        if key.code == KeyCode::Esc && plain && is_press {
            if let LensManagerView::Edit(draft) = &mut self.view
                && draft.full_preview
            {
                draft.full_preview = false;
                return LensKeyOutcome::Redraw;
            }
            self.view = LensManagerView::List;
            self.conflict = false;
            self.banner = None;
            return LensKeyOutcome::Redraw;
        }
        if key.code == KeyCode::Enter && plain && is_press {
            return self.submit_edit(book);
        }

        let (is_full_preview, is_text) = match &self.view {
            LensManagerView::Edit(draft) => (draft.full_preview, draft.focused.is_text_input()),
            _ => return LensKeyOutcome::Ignore,
        };
        if is_full_preview {
            return LensKeyOutcome::Ignore;
        }
        if (!is_text && plain && is_press && key.code == KeyCode::Char('g') && self.conflict)
            || (key.modifiers == KeyModifiers::CONTROL
                && key.code == KeyCode::Char('r')
                && is_press)
        {
            return self.trigger_reload_from_draft();
        }

        let LensManagerView::Edit(draft) = &mut self.view else {
            return LensKeyOutcome::Ignore;
        };

        match key.code {
            KeyCode::Tab | KeyCode::Down if plain => {
                draft.focused = draft.focused.next();
                return LensKeyOutcome::Redraw;
            }
            KeyCode::BackTab | KeyCode::Up if plain => {
                draft.focused = draft.focused.prev();
                return LensKeyOutcome::Redraw;
            }
            KeyCode::Char('j') if plain && !draft.focused.is_text_input() => {
                draft.focused = draft.focused.next();
                return LensKeyOutcome::Redraw;
            }
            KeyCode::Char('k') if plain && !draft.focused.is_text_input() => {
                draft.focused = draft.focused.prev();
                return LensKeyOutcome::Redraw;
            }
            _ => {}
        }

        let changed = edit_focused_field(draft, key, plain, is_press);
        if changed {
            if !self.conflict {
                self.banner = None;
            }
            LensKeyOutcome::Redraw
        } else {
            LensKeyOutcome::Ignore
        }
    }

    fn submit_edit(&mut self, book: &LensBook) -> LensKeyOutcome {
        let LensManagerView::Edit(draft) = &self.view else {
            return LensKeyOutcome::Ignore;
        };
        let edit = match draft.to_edit() {
            Ok(edit) => edit,
            Err(err) => {
                self.banner = Some(LensBanner::warning(err));
                return LensKeyOutcome::Redraw;
            }
        };
        if let Err(err) = preview_lens(book, &edit) {
            self.banner = Some(LensBanner::warning(err));
            return LensKeyOutcome::Redraw;
        }
        let original = draft.original_name.clone();
        let new_name = draft.name.clone();
        self.queue_save(
            book,
            edit,
            LensSaveIntent::Replace {
                original,
                new_name: new_name.clone(),
            },
            format!("Saving '{new_name}'..."),
        );
        LensKeyOutcome::Redraw
    }

    fn handle_confirm_delete_key(&mut self, key: KeyEvent, book: &LensBook) -> LensKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain || key.kind != KeyEventKind::Press {
            return LensKeyOutcome::Ignore;
        }
        let LensManagerView::ConfirmDelete { name, .. } = &self.view else {
            return LensKeyOutcome::Ignore;
        };
        let name = name.clone();
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                self.view = LensManagerView::List;
                self.banner = Some(LensBanner::info("Delete cancelled."));
                LensKeyOutcome::Redraw
            }
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                self.queue_save(
                    book,
                    LensEdit::Delete(name.clone()),
                    LensSaveIntent::Delete { name: name.clone() },
                    format!("Deleting '{name}'..."),
                );
                LensKeyOutcome::Redraw
            }
            _ => LensKeyOutcome::Ignore,
        }
    }

    fn trigger_reload_from_draft(&mut self) -> LensKeyOutcome {
        self.pending = true;
        self.conflict = false;
        self.banner = Some(LensBanner::info("Reloading saved lenses..."));
        self.queued_command = Some(LensCommand::Reload);
        LensKeyOutcome::Redraw
    }

    fn queue_save(
        &mut self,
        book: &LensBook,
        edit: LensEdit,
        intent: LensSaveIntent,
        status_text: String,
    ) {
        self.queue_save_with_guard(book, edit, intent, status_text, None);
    }

    fn queue_save_with_guard(
        &mut self,
        book: &LensBook,
        edit: LensEdit,
        intent: LensSaveIntent,
        status_text: String,
        prefer_guard: Option<Box<PreferTargetGuard>>,
    ) {
        self.pending = true;
        self.banner = Some(LensBanner::info(status_text));
        self.queued_command = Some(LensCommand::Save {
            expected: Box::new(book.clone()),
            edit: Box::new(edit),
            intent,
            prefer_guard,
        });
    }
}

fn edit_focused_field(
    draft: &mut LensEditDraft,
    key: KeyEvent,
    plain: bool,
    is_press: bool,
) -> bool {
    match draft.focused {
        LensEditField::Name => {
            edit_text_value(&mut draft.name, MAX_NAME_CHARS, key, plain, is_press)
        }
        LensEditField::Filter => {
            edit_text_value(&mut draft.filter, MAX_FILTER_CHARS, key, plain, is_press)
        }
        LensEditField::MemoryWarning => edit_digits_value(&mut draft.memory_warning, key, plain),
        LensEditField::CpuPsiWarning => edit_digits_value(&mut draft.cpu_psi_warning, key, plain),
        LensEditField::Metric(idx) => {
            if matches!(
                key.code,
                KeyCode::Char(' ' | 'h' | 'l') | KeyCode::Left | KeyCode::Right
            ) && plain
                && let Some(slot) = draft.metrics.get_mut(idx)
            {
                *slot = !*slot;
                return true;
            }
            false
        }
        LensEditField::Ribbon => {
            if matches!(
                key.code,
                KeyCode::Char(' ' | 'h' | 'l') | KeyCode::Left | KeyCode::Right
            ) && plain
            {
                draft.ribbon = !draft.ribbon;
                return true;
            }
            false
        }
        LensEditField::Column => {
            if matches!(
                key.code,
                KeyCode::Char(' ' | 'h' | 'l') | KeyCode::Left | KeyCode::Right
            ) && plain
            {
                draft.column = match draft.column {
                    ExtraWorkloadColumn::Io => ExtraWorkloadColumn::Vram,
                    ExtraWorkloadColumn::Vram => ExtraWorkloadColumn::Io,
                };
                return true;
            }
            false
        }
        LensEditField::Grouping => {
            if matches!(
                key.code,
                KeyCode::Char(' ' | 'h' | 'l') | KeyCode::Left | KeyCode::Right
            ) && plain
            {
                draft.grouping = match draft.grouping {
                    Grouping::Workload => Grouping::Process,
                    Grouping::Process => Grouping::Workload,
                };
                return true;
            }
            false
        }
        LensEditField::Sort => cycle_enum(
            &mut draft.sort,
            &[
                SortBy::Cpu,
                SortBy::Memory,
                SortBy::Vram,
                SortBy::Io,
                SortBy::Name,
            ],
            key,
            plain,
        ),
        LensEditField::Trigger => cycle_enum(
            &mut draft.when,
            &[
                Trigger::Never,
                Trigger::Frames,
                Trigger::Compute,
                Trigger::Sessions,
                Trigger::Storage,
            ],
            key,
            plain,
        ),
    }
}

fn edit_text_value(
    value: &mut String,
    max_chars: usize,
    key: KeyEvent,
    plain: bool,
    is_press: bool,
) -> bool {
    match key.code {
        KeyCode::Backspace => {
            let _ = value.pop();
            true
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            value.clear();
            true
        }
        KeyCode::Char(ch) if plain && is_press && !ch.is_control() => {
            if value.chars().count() < max_chars {
                value.push(ch);
            }
            true
        }
        _ => false,
    }
}

fn edit_digits_value(value: &mut String, key: KeyEvent, plain: bool) -> bool {
    match key.code {
        KeyCode::Backspace => {
            let _ = value.pop();
            true
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            value.clear();
            true
        }
        KeyCode::Char(d @ '0'..='9') if plain => {
            if value.len() < MAX_WARNING_DIGITS {
                value.push(d);
            }
            true
        }
        _ => false,
    }
}

fn cycle_enum<T: Copy + PartialEq>(
    current: &mut T,
    variants: &[T],
    key: KeyEvent,
    plain: bool,
) -> bool {
    if !plain || variants.is_empty() {
        return false;
    }
    let delta: isize = match key.code {
        KeyCode::Right | KeyCode::Char(' ' | 'l') => 1,
        KeyCode::Left | KeyCode::Char('h') => -1,
        _ => return false,
    };
    let pos = variants.iter().position(|v| v == current).unwrap_or(0);
    let len = variants.len();
    let next = if delta > 0 {
        (pos + 1) % len
    } else {
        (pos + len - 1) % len
    };
    if let Some(updated) = variants.get(next).copied() {
        *current = updated;
        true
    } else {
        false
    }
}

fn parse_warning_field(raw: &str, min: u8, max: u8, err: &str) -> Result<u8, String> {
    let trimmed = raw.trim();
    let val = trimmed.parse::<u8>().map_err(|_| err.to_owned())?;
    if (min..=max).contains(&val) {
        Ok(val)
    } else {
        Err(err.to_owned())
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}
