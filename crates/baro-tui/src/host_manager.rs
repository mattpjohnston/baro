use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::types::HostId;
use barod::preferences::HostEdit;

const MAX_LABEL_CHARS: usize = 64;
const MAX_ICON_CHARS: usize = 16;
const MAX_ENDPOINT_CHARS: usize = 256;
const MAX_ENDPOINTS: usize = 8;

/// Focused input field inside the Add/Edit host form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostField {
    Label,
    Icon,
    Endpoint(usize),
}

/// Pure validation summary for an unsaved [`HostDraft`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDraftValidation {
    pub label_error: Option<String>,
    pub icon_error: Option<String>,
    pub endpoint_errors: Vec<Option<String>>,
    pub parsed_endpoints: Option<Vec<Endpoint>>,
    pub edit: Option<HostEdit>,
}

/// Unsaved form draft for adding or editing a saved host in `hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDraft {
    pub original_label: Option<String>,
    pub label: String,
    pub icon: String,
    pub endpoints: Vec<String>,
    pub focused: HostField,
}

impl HostDraft {
    /// Creates an empty draft for adding a new host entry.
    #[must_use]
    pub fn new_host() -> Self {
        Self {
            original_label: None,
            label: String::new(),
            icon: String::new(),
            endpoints: vec![String::new()],
            focused: HostField::Label,
        }
    }

    /// Creates an edit draft seeded from an existing saved [`HostEntry`].
    #[must_use]
    pub fn from_entry(entry: &HostEntry) -> Self {
        let mut endpoints: Vec<String> = entry.endpoints.iter().map(ToString::to_string).collect();
        if endpoints.is_empty() {
            endpoints.push(String::new());
        }
        Self {
            original_label: Some(entry.label.as_str().to_owned()),
            label: entry.label.as_str().to_owned(),
            icon: entry.icon.clone().unwrap_or_default(),
            endpoints,
            focused: HostField::Label,
        }
    }

    /// Validates label, icon, and every ordered endpoint URI against `baro-core` rules.
    #[must_use]
    pub fn validate(&self, registry: &HostRegistry) -> HostDraftValidation {
        let trimmed_label = self.label.trim();
        let label_error = match HostId::new(trimmed_label) {
            Ok(valid) => {
                if self.original_label.as_deref() != Some(valid.as_str())
                    && registry.get(valid.as_str()).is_some()
                {
                    Some(format!("host `{}` already exists", valid.as_str()))
                } else {
                    None
                }
            }
            Err(err) => Some(err.to_string()),
        };

        let trimmed_icon = self.icon.trim();
        let icon_error = if trimmed_icon.chars().any(char::is_control) {
            Some(String::from("icon cannot contain control characters"))
        } else {
            None
        };

        let mut endpoint_errors = Vec::with_capacity(self.endpoints.len());
        let mut parsed = Vec::with_capacity(self.endpoints.len());
        let mut raw_endpoints = Vec::with_capacity(self.endpoints.len());
        let mut all_eps_valid = !self.endpoints.is_empty();

        for raw in &self.endpoints {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                let msg = if self.endpoints.len() == 1 {
                    String::from("Enter an endpoint (unix://, tcp://, or ssh://)")
                } else {
                    String::from("Endpoint cannot be empty (Ctrl+D removes row)")
                };
                endpoint_errors.push(Some(msg));
                all_eps_valid = false;
                continue;
            }
            match Endpoint::parse(trimmed) {
                Ok(ep) => {
                    endpoint_errors.push(None);
                    parsed.push(ep);
                    raw_endpoints.push(trimmed.to_owned());
                }
                Err(err) => {
                    endpoint_errors.push(Some(err.to_string()));
                    all_eps_valid = false;
                }
            }
        }

        let parsed_endpoints = (all_eps_valid && !parsed.is_empty()).then_some(parsed);
        let edit = if label_error.is_none() && icon_error.is_none() && parsed_endpoints.is_some() {
            Some(HostEdit::Save {
                original: self.original_label.clone(),
                label: trimmed_label.to_owned(),
                endpoints: raw_endpoints,
                icon: (!trimmed_icon.is_empty()).then(|| trimmed_icon.to_owned()),
            })
        } else {
            None
        };

        HostDraftValidation {
            label_error,
            icon_error,
            endpoint_errors,
            parsed_endpoints,
            edit,
        }
    }

    /// Index of the currently focused row in the form (`0` = Label, `1` = Icon, `2 + i` = Endpoint `i`).
    #[must_use]
    pub const fn focused_row_index(&self) -> usize {
        match self.focused {
            HostField::Label => 0,
            HostField::Icon => 1,
            HostField::Endpoint(idx) => 2 + idx,
        }
    }

    fn move_focus(&mut self, delta: isize) {
        let total = 2 + self.endpoints.len().max(1);
        let cur = self.focused_row_index().min(total - 1);
        let next = if delta > 0 {
            (cur + 1) % total
        } else {
            (cur + total - 1) % total
        };
        self.focused = match next {
            0 => HostField::Label,
            1 => HostField::Icon,
            other => HostField::Endpoint(other - 2),
        };
    }

    fn focused_string_and_cap(&mut self) -> Option<(&mut String, usize)> {
        match self.focused {
            HostField::Label => Some((&mut self.label, MAX_LABEL_CHARS)),
            HostField::Icon => Some((&mut self.icon, MAX_ICON_CHARS)),
            HostField::Endpoint(idx) => self
                .endpoints
                .get_mut(idx)
                .map(|slot| (slot, MAX_ENDPOINT_CHARS)),
        }
    }
}

/// Background reachability probe state for one saved host or draft endpoint list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostProbeState {
    Probing {
        probe_id: u64,
    },
    Reachable {
        transport: String,
        rtt_ms: u32,
        history_len: usize,
        history_capacity: usize,
    },
    Failed(String),
}

/// Target of a probe request so results attach to either a saved entry or the active draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeTarget {
    SavedHost(String),
    Draft,
}

/// Active sub-view inside the keyboard Host Registry Manager.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HostManagerView {
    #[default]
    List,
    Edit(Box<HostDraft>),
    ConfirmRemove {
        label: String,
    },
}

/// Severity of an inline Host Manager banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBannerKind {
    Info,
    Warning,
    Error,
}

/// Inline status or conflict message displayed inside the Host Manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBanner {
    pub kind: HostBannerKind,
    pub text: String,
}

impl HostBanner {
    #[must_use]
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            kind: HostBannerKind::Info,
            text: text.into(),
        }
    }

    #[must_use]
    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            kind: HostBannerKind::Warning,
            text: text.into(),
        }
    }

    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: HostBannerKind::Error,
            text: text.into(),
        }
    }
}

/// Non-blocking I/O or network probe command produced by [`HostManagerState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    Reload,
    Save {
        expected: HostRegistry,
        edit: HostEdit,
        focus_label: Option<String>,
    },
    Probe {
        probe_id: u64,
        target: ProbeTarget,
        endpoints: Vec<Endpoint>,
    },
}

/// Result delivered back from the background worker to [`HostManagerState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    Reloaded(Result<HostRegistry, String>),
    Saved {
        registry: HostRegistry,
        focus_label: Option<String>,
        summary: String,
    },
    SaveConflict {
        message: String,
        latest: Result<HostRegistry, String>,
    },
    SaveFailed(String),
    Probed {
        probe_id: u64,
        target: ProbeTarget,
        result: Result<HostProbeSummary, String>,
    },
    ExternalUpdated(Result<HostRegistry, String>),
}

/// Compact summary returned by `barod::client::probe_endpoints`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProbeSummary {
    pub transport: String,
    pub rtt_ms: u32,
    pub history_len: usize,
    pub history_capacity: usize,
}

/// Outcome of handling one key event inside the Host Manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyOutcome {
    Ignore,
    Redraw,
    Close,
}

/// Pure keyboard state machine for managing `hosts.json` without disrupting active telemetry targets.
#[derive(Debug, Clone, Default)]
pub struct HostManagerState {
    pub registry: HostRegistry,
    pub loaded: bool,
    pub load_error: Option<String>,
    pub view: HostManagerView,
    pub selected_idx: usize,
    pub pending_io: bool,
    pub conflict: bool,
    pub banner: Option<HostBanner>,
    pub probes: BTreeMap<String, HostProbeState>,
    pub draft_probe: Option<HostProbeState>,
    next_probe_id: u64,
    queued_commands: Vec<HostCommand>,
}

impl HostManagerState {
    /// Seeds initial registry data (used on startup or in state-machine tests).
    pub fn seed_registry(&mut self, registry: HostRegistry) {
        self.replace_registry(registry);
        self.loaded = true;
        self.load_error = None;
        self.reconcile_selection(None);
    }

    /// Opens the Host Registry Manager and queues a non-blocking reload from disk.
    pub fn open(&mut self) {
        self.view = HostManagerView::List;
        self.conflict = false;
        self.banner = None;
        self.draft_probe = None;
        self.pending_io = true;
        self.queued_commands.push(HostCommand::Reload);
    }

    /// Takes the next queued background host command, if any.
    pub fn take_command(&mut self) -> Option<HostCommand> {
        if self.queued_commands.is_empty() {
            None
        } else {
            Some(self.queued_commands.remove(0))
        }
    }

    /// Whether an unsaved Add/Edit host form is open.
    #[must_use]
    pub const fn has_open_draft(&self) -> bool {
        matches!(self.view, HostManagerView::Edit(_))
    }

    /// Whether any save/reload or probe operation is currently running in the background.
    #[must_use]
    pub fn has_pending_work(&self) -> bool {
        self.pending_io
            || matches!(self.draft_probe, Some(HostProbeState::Probing { .. }))
            || self
                .probes
                .values()
                .any(|state| matches!(state, HostProbeState::Probing { .. }))
    }

    /// Currently highlighted saved host entry in List view.
    #[must_use]
    pub fn selected_entry(&self) -> Option<&HostEntry> {
        self.registry.list().get(self.selected_idx)
    }

    /// Applies one background worker event back into the host manager.
    pub fn apply_event(&mut self, event: HostEvent) {
        match event {
            HostEvent::Reloaded(res) => self.apply_reloaded(res),
            HostEvent::Saved {
                registry,
                focus_label,
                summary,
            } => {
                self.pending_io = false;
                self.loaded = true;
                self.load_error = None;
                self.conflict = false;
                self.replace_registry(registry);
                self.view = HostManagerView::List;
                self.draft_probe = None;
                self.reconcile_selection(focus_label.as_deref());
                self.banner = Some(HostBanner::info(summary));
            }
            HostEvent::SaveConflict { message, latest } => {
                self.apply_save_conflict(&message, latest);
            }
            HostEvent::SaveFailed(err) => {
                self.pending_io = false;
                if matches!(self.view, HostManagerView::ConfirmRemove { .. }) {
                    self.view = HostManagerView::List;
                }
                self.banner = Some(HostBanner::error(format!("Save failed: {err}")));
            }
            HostEvent::Probed {
                probe_id,
                target,
                result,
            } => self.apply_probe_event(probe_id, target, result),
            HostEvent::ExternalUpdated(res) => self.apply_external_update(res),
        }
    }

    fn apply_reloaded(&mut self, result: Result<HostRegistry, String>) {
        self.pending_io = false;
        match result {
            Ok(registry) => {
                self.loaded = true;
                self.load_error = None;
                self.conflict = false;
                let prev_label = self
                    .selected_entry()
                    .map(|entry| entry.label.as_str().to_owned());
                self.replace_registry(registry);
                self.view = HostManagerView::List;
                self.draft_probe = None;
                self.reconcile_selection(prev_label.as_deref());
                if self
                    .banner
                    .as_ref()
                    .is_some_and(|b| b.text.contains("Reloading"))
                {
                    self.banner = Some(HostBanner::info("Reloaded saved hosts."));
                }
            }
            Err(err) => {
                self.load_error = Some(err.clone());
                self.banner = Some(HostBanner::error(format!(
                    "Could not read hosts.json: {err}"
                )));
            }
        }
    }

    fn apply_save_conflict(&mut self, message: &str, latest: Result<HostRegistry, String>) {
        self.pending_io = false;
        self.conflict = true;
        if matches!(self.view, HostManagerView::ConfirmRemove { .. }) {
            self.view = HostManagerView::List;
        }
        match latest {
            Ok(registry) => {
                self.loaded = true;
                self.load_error = None;
                self.replace_registry(registry);
                self.reconcile_selection(None);
                let hint = if self.has_open_draft() {
                    "Draft kept; [Enter/Ctrl+S] save over latest or [Ctrl+R] reload."
                } else {
                    "Reloaded latest hosts; repeat action or press [g] to refresh."
                };
                self.banner = Some(HostBanner::warning(format!("Conflict: {hint}")));
            }
            Err(err) => {
                self.load_error = Some(err.clone());
                self.banner = Some(HostBanner::error(format!(
                    "Conflict ({message}); reload failed: {err}"
                )));
            }
        }
    }

    fn apply_external_update(&mut self, result: Result<HostRegistry, String>) {
        let cancel_removal =
            !self.pending_io && matches!(self.view, HostManagerView::ConfirmRemove { .. });
        if cancel_removal {
            self.view = HostManagerView::List;
        }
        match result {
            Ok(registry) => {
                self.loaded = true;
                self.load_error = None;
                if self.has_open_draft() {
                    self.replace_registry(registry);
                    self.conflict = true;
                    self.banner = Some(HostBanner::warning(
                        "Hosts changed in another client. Draft kept; [Enter/Ctrl+S] save over latest or [Ctrl+R] reload.",
                    ));
                } else {
                    let prev_label = self
                        .selected_entry()
                        .map(|entry| entry.label.as_str().to_owned());
                    self.replace_registry(registry);
                    self.reconcile_selection(prev_label.as_deref());
                    if cancel_removal {
                        self.banner =
                            Some(HostBanner::warning("Hosts changed. Removal cancelled."));
                    }
                }
            }
            Err(err) => {
                self.load_error = Some(err.clone());
                self.banner = Some(HostBanner::error(format!(
                    "Invalid hosts.json (keeping last valid list): {err}"
                )));
            }
        }
    }

    fn apply_probe_event(
        &mut self,
        probe_id: u64,
        target: ProbeTarget,
        result: Result<HostProbeSummary, String>,
    ) {
        let next_state = match result {
            Ok(summary) => HostProbeState::Reachable {
                transport: summary.transport,
                rtt_ms: summary.rtt_ms,
                history_len: summary.history_len,
                history_capacity: summary.history_capacity,
            },
            Err(err) => HostProbeState::Failed(err),
        };
        match target {
            ProbeTarget::SavedHost(label) => {
                let matches_latest = matches!(
                    self.probes.get(&label),
                    Some(HostProbeState::Probing { probe_id: cur }) if *cur == probe_id
                );
                if matches_latest {
                    if let HostProbeState::Reachable {
                        transport,
                        rtt_ms,
                        history_len,
                        history_capacity,
                    } = &next_state
                    {
                        self.banner = Some(HostBanner::info(format!(
                            "Probe OK: {label} via {transport} ({rtt_ms}ms, {history_len}/{history_capacity} frames)"
                        )));
                    } else if let HostProbeState::Failed(err) = &next_state {
                        self.banner = Some(HostBanner::warning(format!(
                            "Probe failed ({label}): {err}"
                        )));
                    }
                    self.probes.insert(label, next_state);
                }
            }
            ProbeTarget::Draft => {
                if matches!(self.draft_probe, Some(HostProbeState::Probing { probe_id: current }) if current == probe_id)
                {
                    self.draft_probe = Some(next_state);
                }
            }
        }
    }

    fn replace_registry(&mut self, registry: HostRegistry) {
        let previous_count = self.probes.len();
        self.probes.retain(|label, _| {
            self.registry
                .get(label)
                .zip(registry.get(label))
                .is_some_and(|(old, new)| old.endpoints == new.endpoints)
        });
        if self.probes.len() != previous_count {
            self.banner = None;
        }
        self.registry = registry;
    }

    fn reconcile_selection(&mut self, focus_label: Option<&str>) {
        let hosts = self.registry.list();
        if hosts.is_empty() {
            self.selected_idx = 0;
            return;
        }
        if let Some(target) = focus_label
            && let Some(pos) = hosts.iter().position(|h| h.label.as_str() == target)
        {
            self.selected_idx = pos;
            return;
        }
        self.selected_idx = self.selected_idx.min(hosts.len() - 1);
    }

    /// Handles one keyboard event while the Host Registry Manager is open.
    pub fn handle_key(&mut self, key: KeyEvent) -> HostKeyOutcome {
        if self.pending_io {
            return HostKeyOutcome::Ignore;
        }
        match self.view {
            HostManagerView::List => self.handle_list_key(key),
            HostManagerView::Edit(ref draft) => {
                let probed = self.draft_probe.as_ref().map(|_| draft.endpoints.clone());
                let outcome = self.handle_edit_key(key);
                if let (Some(endpoints), HostManagerView::Edit(draft)) = (probed, &self.view)
                    && endpoints != draft.endpoints
                {
                    self.draft_probe = None;
                }
                outcome
            }
            HostManagerView::ConfirmRemove { .. } => self.handle_confirm_remove_key(key),
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> HostKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain {
            return HostKeyOutcome::Ignore;
        }
        let is_press = key.kind == KeyEventKind::Press;
        let len = self.registry.list().len();

        match key.code {
            KeyCode::Esc if is_press => HostKeyOutcome::Close,
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                self.selected_idx = (self.selected_idx + 1).min(len - 1);
                HostKeyOutcome::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                self.selected_idx = self.selected_idx.saturating_sub(1);
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('a' | 'n') if is_press => {
                if self.load_error.is_some() && !self.loaded {
                    self.banner = Some(HostBanner::error(
                        "Repair hosts.json and press [g] to reload before editing.",
                    ));
                    return HostKeyOutcome::Redraw;
                }
                self.conflict = false;
                self.banner = None;
                self.draft_probe = None;
                self.view = HostManagerView::Edit(Box::new(HostDraft::new_host()));
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('e') | KeyCode::Enter if is_press => {
                if let Some(entry) = self.selected_entry().cloned() {
                    self.conflict = false;
                    self.banner = None;
                    self.draft_probe = None;
                    self.view = HostManagerView::Edit(Box::new(HostDraft::from_entry(&entry)));
                } else {
                    self.banner = Some(HostBanner::info(
                        "No saved hosts yet. Press [a] to add a host.",
                    ));
                }
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('d') if is_press => {
                let label = self
                    .selected_entry()
                    .map(|entry| entry.label.as_str().to_owned());
                if let Some(label) = label {
                    self.banner = None;
                    self.view = HostManagerView::ConfirmRemove { label };
                } else {
                    self.banner = Some(HostBanner::info("No saved host selected to remove."));
                }
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('t') if is_press => {
                if let Some(entry) = self.selected_entry().cloned() {
                    self.queue_probe(
                        ProbeTarget::SavedHost(entry.label.as_str().to_owned()),
                        entry.endpoints,
                    );
                } else {
                    self.banner = Some(HostBanner::info("No saved host selected to probe."));
                }
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('g') if is_press => {
                self.pending_io = true;
                self.conflict = false;
                self.banner = Some(HostBanner::info("Reloading saved hosts..."));
                self.queued_commands.push(HostCommand::Reload);
                HostKeyOutcome::Redraw
            }
            _ => HostKeyOutcome::Ignore,
        }
    }

    fn handle_edit_key(&mut self, key: KeyEvent) -> HostKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        let is_press = key.kind == KeyEventKind::Press;

        if key.code == KeyCode::Esc && plain && is_press {
            self.view = HostManagerView::List;
            self.conflict = false;
            self.banner = None;
            self.draft_probe = None;
            return HostKeyOutcome::Redraw;
        }
        if ((ctrl && key.code == KeyCode::Char('s')) || (plain && key.code == KeyCode::Enter))
            && is_press
        {
            return self.submit_edit();
        }
        if ctrl && key.code == KeyCode::Char('r') && is_press {
            self.pending_io = true;
            self.conflict = false;
            self.banner = Some(HostBanner::info("Reloading saved hosts..."));
            self.queued_commands.push(HostCommand::Reload);
            return HostKeyOutcome::Redraw;
        }
        if ctrl && key.code == KeyCode::Char('t') && is_press {
            return self.probe_draft();
        }

        if ctrl {
            return self.handle_edit_ctrl_key(key.code, is_press);
        }

        let HostManagerView::Edit(draft) = &mut self.view else {
            return HostKeyOutcome::Ignore;
        };

        match key.code {
            KeyCode::Tab | KeyCode::Down if plain => {
                draft.move_focus(1);
                return HostKeyOutcome::Redraw;
            }
            KeyCode::BackTab | KeyCode::Up if plain => {
                draft.move_focus(-1);
                return HostKeyOutcome::Redraw;
            }
            KeyCode::Backspace => {
                if let Some((slot, _)) = draft.focused_string_and_cap() {
                    let _ = slot.pop();
                }
                if !self.conflict {
                    self.banner = None;
                }
                return HostKeyOutcome::Redraw;
            }
            KeyCode::Char(ch) if plain && is_press && !ch.is_control() => {
                if let Some((slot, cap)) = draft.focused_string_and_cap()
                    && slot.chars().count() < cap
                {
                    slot.push(ch);
                }
                if !self.conflict {
                    self.banner = None;
                }
                return HostKeyOutcome::Redraw;
            }
            _ => {}
        }

        HostKeyOutcome::Ignore
    }

    fn handle_edit_ctrl_key(&mut self, code: KeyCode, is_press: bool) -> HostKeyOutcome {
        let HostManagerView::Edit(draft) = &mut self.view else {
            return HostKeyOutcome::Ignore;
        };
        match code {
            KeyCode::Char('u') => {
                if let Some((slot, _)) = draft.focused_string_and_cap() {
                    slot.clear();
                }
                if !self.conflict {
                    self.banner = None;
                }
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('a') if is_press => {
                if draft.endpoints.len() < MAX_ENDPOINTS {
                    draft.endpoints.push(String::new());
                    draft.focused = HostField::Endpoint(draft.endpoints.len() - 1);
                    if !self.conflict {
                        self.banner = None;
                    }
                } else {
                    self.banner = Some(HostBanner::warning(format!(
                        "Up to {MAX_ENDPOINTS} endpoints per host are supported."
                    )));
                }
                HostKeyOutcome::Redraw
            }
            KeyCode::Char('d') if is_press => {
                if let HostField::Endpoint(idx) = draft.focused
                    && draft.endpoints.len() > 1
                    && idx < draft.endpoints.len()
                {
                    draft.endpoints.remove(idx);
                    let next_idx = idx.min(draft.endpoints.len() - 1);
                    draft.focused = HostField::Endpoint(next_idx);
                    if !self.conflict {
                        self.banner = None;
                    }
                    return HostKeyOutcome::Redraw;
                }
                HostKeyOutcome::Ignore
            }
            KeyCode::Char('k') | KeyCode::Up if is_press => {
                if let HostField::Endpoint(idx) = draft.focused
                    && idx > 0
                    && idx < draft.endpoints.len()
                {
                    draft.endpoints.swap(idx, idx - 1);
                    draft.focused = HostField::Endpoint(idx - 1);
                    return HostKeyOutcome::Redraw;
                }
                HostKeyOutcome::Ignore
            }
            KeyCode::Char('j') | KeyCode::Down if is_press => {
                if let HostField::Endpoint(idx) = draft.focused
                    && idx + 1 < draft.endpoints.len()
                {
                    draft.endpoints.swap(idx, idx + 1);
                    draft.focused = HostField::Endpoint(idx + 1);
                    return HostKeyOutcome::Redraw;
                }
                HostKeyOutcome::Ignore
            }
            _ => HostKeyOutcome::Ignore,
        }
    }

    fn submit_edit(&mut self) -> HostKeyOutcome {
        let HostManagerView::Edit(draft) = &self.view else {
            return HostKeyOutcome::Ignore;
        };
        if self.load_error.is_some() && !self.loaded {
            self.banner = Some(HostBanner::error(
                "Cannot save while hosts.json is unreadable. Press [Ctrl+R] after fixing.",
            ));
            return HostKeyOutcome::Redraw;
        }
        let validation = draft.validate(&self.registry);
        let Some(edit) = validation.edit else {
            self.banner = Some(HostBanner::warning(
                "Fix the highlighted host field before saving.",
            ));
            return HostKeyOutcome::Redraw;
        };
        let label = draft.label.trim().to_owned();
        self.pending_io = true;
        self.banner = Some(HostBanner::info(format!("Saving host '{label}'...")));
        self.queued_commands.push(HostCommand::Save {
            expected: self.registry.clone(),
            edit,
            focus_label: Some(label),
        });
        HostKeyOutcome::Redraw
    }

    fn probe_draft(&mut self) -> HostKeyOutcome {
        let HostManagerView::Edit(draft) = &self.view else {
            return HostKeyOutcome::Ignore;
        };
        let validation = draft.validate(&self.registry);
        let Some(endpoints) = validation.parsed_endpoints else {
            self.banner = Some(HostBanner::warning(
                "Enter at least one valid endpoint before probing.",
            ));
            return HostKeyOutcome::Redraw;
        };
        self.queue_probe(ProbeTarget::Draft, endpoints);
        HostKeyOutcome::Redraw
    }

    fn handle_confirm_remove_key(&mut self, key: KeyEvent) -> HostKeyOutcome {
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain || key.kind != KeyEventKind::Press {
            return HostKeyOutcome::Ignore;
        }
        let HostManagerView::ConfirmRemove { label } = &self.view else {
            return HostKeyOutcome::Ignore;
        };
        let label = label.clone();
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                self.view = HostManagerView::List;
                self.banner = Some(HostBanner::info("Host removal cancelled."));
                HostKeyOutcome::Redraw
            }
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                self.pending_io = true;
                self.banner = Some(HostBanner::info(format!("Removing host '{label}'...")));
                self.queued_commands.push(HostCommand::Save {
                    expected: self.registry.clone(),
                    edit: HostEdit::Remove(label),
                    focus_label: None,
                });
                HostKeyOutcome::Redraw
            }
            _ => HostKeyOutcome::Ignore,
        }
    }

    fn queue_probe(&mut self, target: ProbeTarget, endpoints: Vec<Endpoint>) {
        self.next_probe_id = self.next_probe_id.saturating_add(1);
        let probe_id = self.next_probe_id;
        match &target {
            ProbeTarget::SavedHost(label) => {
                self.probes
                    .insert(label.clone(), HostProbeState::Probing { probe_id });
                self.banner = Some(HostBanner::info(format!("Probing '{label}'...")));
            }
            ProbeTarget::Draft => {
                self.draft_probe = Some(HostProbeState::Probing { probe_id });
                if !self.conflict {
                    self.banner = None;
                }
            }
        }
        self.queued_commands.push(HostCommand::Probe {
            probe_id,
            target,
            endpoints,
        });
    }
}
