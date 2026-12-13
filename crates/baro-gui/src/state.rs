use std::mem;
use std::num::NonZeroUsize;

use baro_core::history::HistoryStore;
use baro_core::hosts::PeerStatus;
use baro_core::lens::{EvaluatedView, evaluate};
use baro_core::theme::BaroThemeTokens;
use baro_core::types::{HealthState, HostId, Lens, Percent, SystemSnapshot, Watts};
use baro_core::workloads::{
    StabilizedWorkload, WorkloadStabilizer, classify_historical, group_workloads,
};
use barod::client::PeerUpdate;

use crate::actions::{CommandEntry, GuiAction, build_palette_commands, filter_palette_commands};
use crate::ribbon::{RibbonSnapshot, build_ribbon, scrub_index_from_ratio};
use crate::theme::{Density, GuiPalette, GuiThemeMode};

/// Timeline playback state for one host slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackMode {
    #[default]
    Live,
    Scrubbed {
        timestamp_ms: u64,
    },
}

/// OS window activation state for focus-based workspace dimming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowFocus {
    #[default]
    Active,
    Inactive,
}

/// Drag-scrubbing gesture state across the Pressure Ribbon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrubState {
    #[default]
    Idle,
    Dragging,
}

/// Compact peer row summary used in the left host rail and Command Palette.
#[derive(Debug, Clone, PartialEq)]
pub struct GuiPeerSummary {
    pub host_idx: usize,
    pub label: HostId,
    pub status: PeerStatus,
    pub health: HealthState,
    pub total_power_w: Option<Watts>,
    pub cpu_pct: Option<Percent>,
    pub frame_count: usize,
}

#[derive(Debug)]
struct PeerSlot {
    label: HostId,
    status: PeerStatus,
    history: HistoryStore,
    stabilizer: WorkloadStabilizer,
    playback: PlaybackMode,
    last_poll_error: Option<String>,
    selected_workload_id: Option<String>,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
}

impl PeerSlot {
    fn new(label: HostId, status: PeerStatus, cap: NonZeroUsize) -> Self {
        Self {
            label,
            status,
            history: HistoryStore::new(cap),
            stabilizer: WorkloadStabilizer::new(),
            playback: PlaybackMode::Live,
            last_poll_error: None,
            selected_workload_id: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
        }
    }
}

/// Borrowed view-model slice representing the currently inspected host snapshot.
#[derive(Debug)]
pub struct ActiveGuiView<'a> {
    pub host_label: &'a str,
    pub peer_status: &'a PeerStatus,
    pub snapshot: Option<&'a SystemSnapshot>,
    pub evaluated: Option<EvaluatedView>,
    pub ribbon: RibbonSnapshot,
    pub workloads: &'a [StabilizedWorkload],
    pub selected_workload: Option<&'a StabilizedWorkload>,
    pub last_poll_error: Option<&'a str>,
    pub is_live: bool,
}

/// Pure, testable desktop GUI application state supporting O(1) multi-host switching.
#[derive(Debug)]
pub struct GuiState {
    pub history: HistoryStore,
    pub stabilizer: WorkloadStabilizer,
    pub lens: Lens,
    pub playback: PlaybackMode,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    pub rail_collapsed: bool,
    pub density: Density,
    pub theme_mode: GuiThemeMode,
    pub custom_tokens: Option<BaroThemeTokens>,
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_selected: usize,
    window_focus: WindowFocus,
    scrub_state: ScrubState,
    pub last_poll_error: Option<String>,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
    peers: Vec<PeerSlot>,
    active_host: usize,
}

impl GuiState {
    /// Creates an empty single-host state.
    #[must_use]
    pub fn new(theme_mode: GuiThemeMode, density: Density) -> Self {
        Self::with_peers(
            vec![(HostId::localhost(), PeerStatus::Local)],
            0,
            theme_mode,
            density,
            None,
        )
    }

    /// Creates multi-host state with 15-minute ring buffers per host for instant switching.
    #[must_use]
    pub fn with_peers(
        specs: Vec<(HostId, PeerStatus)>,
        active_host: usize,
        theme_mode: GuiThemeMode,
        density: Density,
        custom_tokens: Option<BaroThemeTokens>,
    ) -> Self {
        if specs.is_empty() {
            return Self::new(theme_mode, density);
        }
        let cap = NonZeroUsize::MIN.saturating_add(899);
        let clamped = active_host.min(specs.len().saturating_sub(1));
        let mut peers: Vec<PeerSlot> = specs
            .into_iter()
            .map(|(label, status)| PeerSlot::new(label, status, cap))
            .collect();
        if let Some(slot) = peers.get_mut(clamped) {
            slot.history = HistoryStore::new(NonZeroUsize::MIN);
        }

        Self {
            history: HistoryStore::default_fifteen_minutes(),
            stabilizer: WorkloadStabilizer::new(),
            lens: Lens::Auto,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            rail_collapsed: false,
            density,
            theme_mode,
            custom_tokens,
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            window_focus: WindowFocus::Active,
            scrub_state: ScrubState::Idle,
            last_poll_error: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            peers,
            active_host: clamped,
        }
    }

    /// Active host index in `0..host_count()`.
    #[must_use]
    pub const fn active_host_index(&self) -> usize {
        self.active_host
    }

    /// Number of configured host entries.
    #[must_use]
    pub fn host_count(&self) -> usize {
        self.peers.len()
    }

    /// Resolved color palette for the current theme mode (or custom Ghostty tokens).
    #[must_use]
    pub fn resolved_palette(&self) -> GuiPalette {
        let tokens = self
            .custom_tokens
            .unwrap_or_else(|| self.theme_mode.tokens());
        GuiPalette::from_tokens(&tokens)
    }

    /// Applies one incremental update emitted by `MultiHostManager`.
    pub fn apply_peer_update(&mut self, update: PeerUpdate) {
        match update {
            PeerUpdate::Backfill {
                host_idx,
                frames,
                status,
            } => {
                self.set_peer_status(host_idx, status);
                self.push_peer_backfill(host_idx, frames);
            }
            PeerUpdate::Tick {
                host_idx,
                snapshot,
                status,
            } => {
                self.set_peer_status(host_idx, status);
                self.push_peer_snapshot(host_idx, *snapshot);
            }
            PeerUpdate::Status { host_idx, status } => {
                self.set_peer_status(host_idx, status);
            }
        }
    }

    /// Appends a snapshot to peer `host_idx`.
    pub fn push_peer_snapshot(&mut self, host_idx: usize, snapshot: SystemSnapshot) {
        if host_idx == self.active_host {
            self.push_local_snapshot(snapshot);
            return;
        }
        let Some(slot) = self.peers.get_mut(host_idx) else {
            return;
        };
        slot.last_poll_error = None;
        slot.history.push(snapshot);
    }

    /// Appends a snapshot directly to the active host buffer.
    pub fn push_local_snapshot(&mut self, snapshot: SystemSnapshot) {
        self.last_poll_error = None;
        if self.peers.len() == 1
            && let Some(slot) = self.peers.get_mut(0)
        {
            slot.label = snapshot.host.id.clone();
        }
        let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
        self.history.push(snapshot);
        match self.playback {
            PlaybackMode::Live => self.recompute_workloads(false),
            PlaybackMode::Scrubbed { .. } => {
                if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                    self.recompute_workloads(true);
                }
            }
        }
    }

    fn push_peer_backfill(&mut self, host_idx: usize, frames: Vec<SystemSnapshot>) {
        if frames.is_empty() {
            return;
        }
        if host_idx == self.active_host {
            self.last_poll_error = None;
            let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
            if let Some(last) = frames.last()
                && self.peers.len() == 1
                && let Some(slot) = self.peers.get_mut(0)
            {
                slot.label = last.host.id.clone();
            }
            for snap in frames {
                self.history.push(snap);
            }
            match self.playback {
                PlaybackMode::Live => self.recompute_workloads(false),
                PlaybackMode::Scrubbed { .. } => {
                    if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                        self.recompute_workloads(true);
                    }
                }
            }
            return;
        }
        let Some(slot) = self.peers.get_mut(host_idx) else {
            return;
        };
        slot.last_poll_error = None;
        for snap in frames {
            slot.history.push(snap);
        }
    }

    fn set_peer_status(&mut self, host_idx: usize, status: PeerStatus) {
        let err_msg = match &status {
            PeerStatus::Reconnecting { last_error } => last_error.clone(),
            _ => None,
        };
        if let Some(slot) = self.peers.get_mut(host_idx) {
            slot.status = status;
            if host_idx == self.active_host {
                self.last_poll_error = err_msg;
            } else {
                slot.last_poll_error = err_msg;
            }
        }
    }

    /// Switches focused host in O(1), keeping each host's ring buffer, cursor, and selection intact.
    pub fn select_host(&mut self, next_idx: usize) {
        if next_idx >= self.peers.len() || next_idx == self.active_host {
            return;
        }
        let prev_idx = self.active_host;
        if let Some(prev_slot) = self.peers.get_mut(prev_idx) {
            swap_slot(
                prev_slot,
                &mut ActiveMut {
                    history: &mut self.history,
                    stabilizer: &mut self.stabilizer,
                    playback: &mut self.playback,
                    last_poll_error: &mut self.last_poll_error,
                    selected_workload_id: &mut self.selected_workload_id,
                    cached_workloads: &mut self.cached_workloads,
                    live_workloads: &mut self.live_workloads,
                    last_stabilized_ts: &mut self.last_stabilized_ts,
                },
            );
        }
        if let Some(next_slot) = self.peers.get_mut(next_idx) {
            swap_slot(
                next_slot,
                &mut ActiveMut {
                    history: &mut self.history,
                    stabilizer: &mut self.stabilizer,
                    playback: &mut self.playback,
                    last_poll_error: &mut self.last_poll_error,
                    selected_workload_id: &mut self.selected_workload_id,
                    cached_workloads: &mut self.cached_workloads,
                    live_workloads: &mut self.live_workloads,
                    last_stabilized_ts: &mut self.last_stabilized_ts,
                },
            );
        }
        self.active_host = next_idx;
        self.scrub_state = ScrubState::Idle;
        self.recompute_workloads(self.is_scrubbed());
    }

    /// Cycles focus to the next configured peer host.
    pub fn cycle_host(&mut self) {
        if self.peers.len() > 1 {
            let next = (self.active_host + 1) % self.peers.len();
            self.select_host(next);
        }
    }

    /// Changes the active workload lens.
    pub fn set_lens(&mut self, lens: Lens) {
        self.lens = lens;
        let scrubbed = self.is_scrubbed();
        self.recompute_workloads(scrubbed);
    }

    /// Toggles playback pause at the current frame or returns to live tracking.
    pub fn toggle_pause(&mut self) {
        if self.is_scrubbed() {
            self.return_to_live();
        } else if let Some(snap) = self.history.latest() {
            self.playback = PlaybackMode::Scrubbed {
                timestamp_ms: snap.timestamp_ms,
            };
            self.recompute_workloads(true);
        }
    }

    /// Scrubs the timeline cursor proportionally across the visible Pressure Ribbon window.
    pub fn scrub_to_ratio(&mut self, ratio: f32) {
        let total = self.history.len();
        let start = total.saturating_sub(300);
        let visible_len = total.saturating_sub(start);
        let Some(local_idx) = scrub_index_from_ratio(visible_len, ratio) else {
            return;
        };
        let target_idx = start.saturating_add(local_idx);
        let last_idx = total.saturating_sub(1);
        if target_idx >= last_idx {
            self.return_to_live();
            return;
        }
        if let Some(snap) = self.history.get(target_idx) {
            self.playback = PlaybackMode::Scrubbed {
                timestamp_ms: snap.timestamp_ms,
            };
            self.recompute_workloads(true);
        }
    }

    /// Steps the scrubbed timeline cursor by `delta` frames (`-1` back, `+1` forward).
    pub fn step_scrub(&mut self, delta: isize) {
        let Some(cur) = self.active_index() else {
            return;
        };
        let last = self.history.len().saturating_sub(1);
        let next = cur.saturating_add_signed(delta).min(last);
        if next >= last {
            self.return_to_live();
            return;
        }
        if let Some(snap) = self.history.get(next) {
            self.playback = PlaybackMode::Scrubbed {
                timestamp_ms: snap.timestamp_ms,
            };
            self.recompute_workloads(true);
        }
    }

    /// Jumps directly to the highest-pressure snapshot in the active host's ring buffer.
    pub fn jump_to_peak_spike(&mut self) {
        let Some(peak_idx) = self.history.find_peak_pressure_index() else {
            return;
        };
        if let Some(snap) = self.history.get(peak_idx) {
            self.playback = PlaybackMode::Scrubbed {
                timestamp_ms: snap.timestamp_ms,
            };
            self.recompute_workloads(true);
        }
    }

    /// Exits scrub mode and resumes following the live stream.
    pub fn return_to_live(&mut self) {
        self.playback = PlaybackMode::Live;
        self.scrub_state = ScrubState::Idle;
        self.recompute_workloads(false);
    }

    /// Enables or releases hover-freeze on the Workloads table.
    pub fn set_hover_frozen(&mut self, frozen: bool) {
        self.stabilizer.set_hover_frozen(frozen);
    }

    /// Selects a workload by ID and opens the Detail Inspector drawer.
    pub fn select_workload(&mut self, workload_id: String, open_inspector: bool) {
        self.selected_workload_id = Some(workload_id);
        if open_inspector {
            self.inspector_open = true;
        }
    }

    /// Moves keyboard workload selection up (`-1`) or down (`1`).
    pub fn move_workload_selection(&mut self, delta: isize) {
        if self.cached_workloads.is_empty() {
            self.selected_workload_id = None;
            return;
        }
        let len = self.cached_workloads.len();
        let cur = self
            .selected_workload_id
            .as_deref()
            .and_then(|id| self.cached_workloads.iter().position(|w| w.group.id == id))
            .unwrap_or(0);
        let next = cur.saturating_add_signed(delta).min(len.saturating_sub(1));
        if let Some(item) = self.cached_workloads.get(next) {
            self.selected_workload_id = Some(item.group.id.clone());
        }
    }

    /// Toggles the Detail Inspector drawer using the currently selected (or first) workload.
    pub fn toggle_inspector(&mut self) {
        if self.inspector_open {
            self.inspector_open = false;
            return;
        }
        if self.selected_workload_id.is_none()
            && let Some(first) = self.cached_workloads.first()
        {
            self.selected_workload_id = Some(first.group.id.clone());
        }
        if self.selected_workload_id.is_some() {
            self.inspector_open = true;
        }
    }

    /// Opens the Command Palette modal and resets the search filter.
    pub fn open_palette(&mut self) {
        self.palette_open = true;
        self.palette_query.clear();
        self.palette_selected = 0;
    }

    /// Closes the Command Palette modal.
    pub fn close_palette(&mut self) {
        self.palette_open = false;
        self.palette_query.clear();
        self.palette_selected = 0;
    }

    /// Replaces the Command Palette query string and clamps selection.
    pub fn set_palette_query(&mut self, query: String) {
        self.palette_query = query;
        let filtered_len = self.filtered_palette_commands().len();
        self.palette_selected = if filtered_len == 0 {
            0
        } else {
            self.palette_selected.min(filtered_len.saturating_sub(1))
        };
    }

    /// Moves the Command Palette highlight up or down within filtered items.
    pub fn move_palette_selection(&mut self, delta: isize) {
        let len = self.filtered_palette_commands().len();
        if len == 0 {
            self.palette_selected = 0;
            return;
        }
        self.palette_selected = self
            .palette_selected
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
    }

    /// All Command Palette items matching the current workspace state.
    #[must_use]
    pub fn palette_commands(&self) -> Vec<CommandEntry> {
        let peers = self.peer_summaries();
        let spike_available = self.history.find_peak_pressure_index().is_some();
        build_palette_commands(&peers, spike_available, !self.is_scrubbed())
    }

    /// Subset of palette commands matching `self.palette_query`.
    #[must_use]
    pub fn filtered_palette_commands(&self) -> Vec<CommandEntry> {
        let all = self.palette_commands();
        filter_palette_commands(&all, &self.palette_query)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Executes the highlighted Command Palette entry and closes the palette.
    pub fn execute_selected_palette_command(&mut self) {
        let filtered = self.filtered_palette_commands();
        let Some(entry) = filtered.get(self.palette_selected).cloned() else {
            self.close_palette();
            return;
        };
        self.close_palette();
        self.apply_action(entry.action);
    }

    /// Dispatches a typed [`GuiAction`].
    pub fn apply_action(&mut self, action: GuiAction) {
        match action {
            GuiAction::SelectHost(idx) => self.select_host(idx),
            GuiAction::SetLens(lens) => self.set_lens(lens),
            GuiAction::ToggleRail => self.rail_collapsed = !self.rail_collapsed,
            GuiAction::TogglePause => self.toggle_pause(),
            GuiAction::JumpToPeakSpike => self.jump_to_peak_spike(),
            GuiAction::ReturnToLive => self.return_to_live(),
            GuiAction::ToggleTheme => {
                self.custom_tokens = None;
                self.theme_mode = self.theme_mode.toggle();
            }
            GuiAction::ToggleDensity => self.density = self.density.toggle(),
            GuiAction::CloseInspector => self.inspector_open = false,
            GuiAction::TogglePalette => {
                if self.palette_open {
                    self.close_palette();
                } else {
                    self.open_palette();
                }
            }
        }
    }

    /// Records OS window focus state for inactive dimming.
    pub const fn set_window_active(&mut self, active: bool) {
        self.window_focus = if active {
            WindowFocus::Active
        } else {
            WindowFocus::Inactive
        };
    }

    /// Whether the OS window currently holds focus.
    #[must_use]
    pub const fn is_window_active(&self) -> bool {
        matches!(self.window_focus, WindowFocus::Active)
    }

    /// Starts an interactive pointer drag-scrub gesture on the Pressure Ribbon.
    pub const fn begin_scrubbing(&mut self) {
        self.scrub_state = ScrubState::Dragging;
    }

    /// Ends an active pointer drag-scrub gesture on the Pressure Ribbon.
    pub const fn end_scrubbing(&mut self) {
        self.scrub_state = ScrubState::Idle;
    }

    /// Whether a pointer drag-scrub gesture is currently active.
    #[must_use]
    pub const fn is_scrubbing(&self) -> bool {
        matches!(self.scrub_state, ScrubState::Dragging)
    }

    /// Worst [`HealthState`] observed across all connected or local hosts.
    #[must_use]
    pub fn worst_peer_health(&self) -> HealthState {
        self.peer_summaries()
            .into_iter()
            .map(|p| p.health)
            .max()
            .unwrap_or(HealthState::Healthy)
    }

    /// Effective workspace opacity (`0.80` while unfocused and healthy, `1.0` when active or alerted).
    #[must_use]
    pub fn effective_opacity(&self) -> f32 {
        GuiPalette::inactive_opacity(self.is_window_active(), self.worst_peer_health())
    }

    /// Whether the active host timeline is paused on a historical timestamp.
    #[must_use]
    pub const fn is_scrubbed(&self) -> bool {
        matches!(self.playback, PlaybackMode::Scrubbed { .. })
    }

    /// Summaries of all configured peers for left rail rendering and Command Palette actions.
    #[must_use]
    pub fn peer_summaries(&self) -> Vec<GuiPeerSummary> {
        self.peers
            .iter()
            .enumerate()
            .map(|(host_idx, slot)| {
                let hist = if host_idx == self.active_host {
                    &self.history
                } else {
                    &slot.history
                };
                let latest = hist.latest();
                let (health, total_power_w) = match latest.map(|s| evaluate(s, self.lens)) {
                    Some(ev) => (ev.health, ev.total_power_w),
                    None => (HealthState::Healthy, None),
                };
                GuiPeerSummary {
                    host_idx,
                    label: slot.label.clone(),
                    status: slot.status.clone(),
                    health,
                    total_power_w,
                    cpu_pct: latest.map(|s| s.cpu.total_pct),
                    frame_count: hist.len(),
                }
            })
            .collect()
    }

    /// Builds a clean borrowed view-model for rendering the active host.
    #[must_use]
    pub fn active_view(&self) -> ActiveGuiView<'_> {
        let active_slot = self.peers.get(self.active_host);
        let host_label = active_slot.map_or("local", |s| s.label.as_str());
        let peer_status = active_slot.map_or(&PeerStatus::Local, |s| &s.status);
        let active_idx = self.active_index();
        let snapshot = active_idx.and_then(|idx| self.history.get(idx));
        let evaluated = snapshot.map(|s| evaluate(s, self.lens));
        let is_live = !self.is_scrubbed();
        let ribbon = build_ribbon(&self.history, active_idx, self.lens, is_live);
        let selected_workload = self
            .selected_workload_id
            .as_deref()
            .and_then(|id| self.cached_workloads.iter().find(|w| w.group.id == id));

        ActiveGuiView {
            host_label,
            peer_status,
            snapshot,
            evaluated,
            ribbon,
            workloads: &self.cached_workloads,
            selected_workload,
            last_poll_error: self.last_poll_error.as_deref(),
            is_live,
        }
    }

    /// Active ring-buffer index matching live or scrubbed cursor.
    #[must_use]
    pub fn active_index(&self) -> Option<usize> {
        if self.history.is_empty() {
            return None;
        }
        match self.playback {
            PlaybackMode::Live => Some(self.history.len().saturating_sub(1)),
            PlaybackMode::Scrubbed { timestamp_ms } => {
                self.history.index_by_timestamp(timestamp_ms)
            }
        }
    }

    fn active_snapshot(&self) -> Option<&SystemSnapshot> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    fn recompute_workloads(&mut self, scrubbed: bool) {
        let (snap_ts, ev, groups) = {
            let Some(snap) = self.active_snapshot() else {
                self.cached_workloads.clear();
                return;
            };
            (
                snap.timestamp_ms,
                evaluate(snap, self.lens),
                group_workloads(&snap.processes),
            )
        };

        if scrubbed {
            self.cached_workloads = classify_historical(groups, ev.pressure_context);
        } else {
            let should_stabilize = self.last_stabilized_ts != Some(snap_ts);
            if should_stabilize {
                self.live_workloads = self.stabilizer.update(groups, ev.pressure_context);
                self.last_stabilized_ts = Some(snap_ts);
            }
            self.cached_workloads.clone_from(&self.live_workloads);
        }

        if let Some(selected_id) = &self.selected_workload_id
            && !self
                .cached_workloads
                .iter()
                .any(|w| &w.group.id == selected_id)
        {
            self.selected_workload_id = None;
            self.inspector_open = false;
        }
    }
}

struct ActiveMut<'a> {
    history: &'a mut HistoryStore,
    stabilizer: &'a mut WorkloadStabilizer,
    playback: &'a mut PlaybackMode,
    last_poll_error: &'a mut Option<String>,
    selected_workload_id: &'a mut Option<String>,
    cached_workloads: &'a mut Vec<StabilizedWorkload>,
    live_workloads: &'a mut Vec<StabilizedWorkload>,
    last_stabilized_ts: &'a mut Option<u64>,
}

fn swap_slot(slot: &mut PeerSlot, active: &mut ActiveMut<'_>) {
    mem::swap(active.history, &mut slot.history);
    mem::swap(active.stabilizer, &mut slot.stabilizer);
    mem::swap(active.playback, &mut slot.playback);
    mem::swap(active.last_poll_error, &mut slot.last_poll_error);
    mem::swap(active.selected_workload_id, &mut slot.selected_workload_id);
    mem::swap(active.cached_workloads, &mut slot.cached_workloads);
    mem::swap(active.live_workloads, &mut slot.live_workloads);
    mem::swap(active.last_stabilized_ts, &mut slot.last_stabilized_ts);
}
