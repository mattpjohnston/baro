mod investigation;
pub use investigation::Panel;

use std::collections::VecDeque;
use std::mem;
use std::num::NonZeroUsize;

use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore};
use baro_core::hosts::PeerStatus;
use baro_core::lens::EvaluatedView;
use baro_core::profiles::LensBook;
use baro_core::theme::BaroThemeTokens;
use baro_core::types::{AttentionBucket, HealthState, HostId, Percent, SystemSnapshot};
use baro_core::workloads::{StabilizedWorkload, WorkloadStabilizer, classify_historical_sorted};
use barod::client::PeerUpdate;

use crate::actions::{CommandEntry, GuiAction, build_palette_commands, filter_palette_commands};
use crate::hud::HudCorner;
use crate::ribbon::{
    RibbonFrameSummary, RibbonSnapshot, RibbonViewport, build_ribbon_in_viewport,
    scrub_index_from_ratio,
};
use crate::theme::{Density, GuiPalette, GuiThemeMode, PlatformChrome, SystemAppearance, TargetOs};
use crate::tray::TrayReadoutMode;

const MAX_PALETTE_QUERY_CHARS: usize = 64;
/// Maximum idle workloads rendered before clicking the inline expand toggle.
pub const COLLAPSED_IDLE_WORKLOAD_LIMIT: usize = 8;
/// Maximum idle workloads rendered when expanded so GPUI layout stays bounded on 500+ process hosts.
pub const EXPANDED_IDLE_WORKLOAD_LIMIT: usize = 64;
/// Maximum process rows rendered inside the Detail Inspector tree.
pub const INSPECTOR_PROCESS_TREE_LIMIT: usize = 64;

/// Bounded visible-workload projection shared by the Workloads renderer and keyboard navigation.
#[derive(Debug, Clone)]
pub struct VisibleWorkloads<'a> {
    pub pressured: Vec<&'a StabilizedWorkload>,
    pub active: Vec<&'a StabilizedWorkload>,
    pub idle: Vec<&'a StabilizedWorkload>,
    pub total_idle: usize,
    pub hidden_idle: usize,
    pub expandable_idle: usize,
    pub show_all_idle: bool,
}

impl<'a> VisibleWorkloads<'a> {
    /// Iterates every visible workload in rendered bucket order (`Pressured`, `Active`, `Idle`).
    pub fn iter_all(&self) -> impl Iterator<Item = &'a StabilizedWorkload> + '_ {
        self.pressured
            .iter()
            .chain(self.active.iter())
            .chain(self.idle.iter())
            .copied()
    }
}

/// Projects stabilized workloads into the bounded visible buckets rendered by the desktop UI.
#[must_use]
pub fn select_visible_workloads<'a>(
    workloads: &'a [StabilizedWorkload],
    selected_workload_id: Option<&str>,
    show_all_idle: bool,
) -> VisibleWorkloads<'a> {
    let mut pressured = Vec::new();
    let mut active = Vec::new();
    let mut idle_all = Vec::new();

    for item in workloads {
        match item.bucket {
            AttentionBucket::Pressured => pressured.push(item),
            AttentionBucket::Active => active.push(item),
            AttentionBucket::Idle => idle_all.push(item),
        }
    }

    let total_idle = idle_all.len();
    let limit = if show_all_idle {
        EXPANDED_IDLE_WORKLOAD_LIMIT
    } else {
        COLLAPSED_IDLE_WORKLOAD_LIMIT
    };

    let mut idle: Vec<&'a StabilizedWorkload> = idle_all.iter().copied().take(limit).collect();
    if let Some(sel_id) = selected_workload_id
        && !idle.iter().any(|w| w.group.id == sel_id)
        && let Some(sel_idle) = idle_all
            .iter()
            .skip(limit)
            .copied()
            .find(|w| w.group.id == sel_id)
    {
        idle.push(sel_idle);
    }

    let selected_past_expanded = selected_workload_id.is_some_and(|sel_id| {
        idle_all
            .iter()
            .skip(EXPANDED_IDLE_WORKLOAD_LIMIT)
            .any(|w| w.group.id == sel_id)
    });
    let expanded_shown = total_idle
        .min(EXPANDED_IDLE_WORKLOAD_LIMIT)
        .saturating_add(usize::from(selected_past_expanded));
    let expandable_idle = if show_all_idle {
        0
    } else {
        expanded_shown.saturating_sub(idle.len())
    };
    let hidden_idle = total_idle.saturating_sub(idle.len());

    VisibleWorkloads {
        pressured,
        active,
        idle,
        total_idle,
        hidden_idle,
        expandable_idle,
        show_all_idle,
    }
}

/// Timeline playback state for one host slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackMode {
    #[default]
    Live,
    Scrubbed {
        timestamp_ms: u64,
    },
}

impl PlaybackMode {
    const fn pinned_timestamp_ms(self) -> Option<u64> {
        match self {
            Self::Live => None,
            Self::Scrubbed { timestamp_ms } => Some(timestamp_ms),
        }
    }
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

/// Shared pointer hover state over the Workloads list across host switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkloadsHoverState {
    #[default]
    Away,
    Hovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum IdleWorkloadsVisibility {
    #[default]
    Collapsed,
    Expanded,
}

impl IdleWorkloadsVisibility {
    const fn is_expanded(self) -> bool {
        matches!(self, Self::Expanded)
    }

    const fn toggle(self) -> Self {
        match self {
            Self::Collapsed => Self::Expanded,
            Self::Expanded => Self::Collapsed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RailViewportFit {
    #[default]
    Fits,
    TooNarrow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsBackdropSupport {
    Mica,
    Standard,
}

impl WindowsBackdropSupport {
    const fn from_supported(supported: bool) -> Self {
        if supported {
            Self::Mica
        } else {
            Self::Standard
        }
    }

    const fn supports_mica(self) -> bool {
        matches!(self, Self::Mica)
    }
}

/// Compact peer row summary used in the left host rail and Command Palette.
#[derive(Debug, Clone, PartialEq)]
pub struct GuiPeerSummary {
    pub host_idx: usize,
    pub label: HostId,
    pub status: PeerStatus,
    pub health: HealthState,
    pub power_label: String,
    pub cpu_pct: Option<Percent>,
    pub frame_count: usize,
}

#[derive(Debug)]
struct PeerSlot {
    label: HostId,
    status: PeerStatus,
    chosen_lens: usize,
    history: HistoryStore,
    ribbon_frames: VecDeque<RibbonFrameSummary>,
    ribbon_viewport: Option<RibbonViewport>,
    spike_count: usize,
    stabilizer: WorkloadStabilizer,
    playback: PlaybackMode,
    pinned_time: Option<investigation::ComparisonPin>,
    last_poll_error: Option<String>,
    selected_workload_id: Option<String>,
    inspector_open: bool,
    idle_visibility: IdleWorkloadsVisibility,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
}

impl PeerSlot {
    fn new(label: HostId, status: PeerStatus, cap: NonZeroUsize) -> Self {
        Self {
            label,
            status,
            chosen_lens: 0,
            history: HistoryStore::new_empty_lazy(cap),
            ribbon_frames: VecDeque::new(),
            ribbon_viewport: None,
            spike_count: 0,
            stabilizer: WorkloadStabilizer::new(),
            playback: PlaybackMode::Live,
            pinned_time: None,
            last_poll_error: None,
            selected_workload_id: None,
            inspector_open: false,
            idle_visibility: IdleWorkloadsVisibility::Collapsed,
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
    pub panel: Option<Panel>,
    pinned_time: Option<investigation::ComparisonPin>,
    undo_lens: Option<usize>,
    history: HistoryStore,
    ribbon_frames: VecDeque<RibbonFrameSummary>,
    ribbon_viewport: Option<RibbonViewport>,
    spike_count: usize,
    pub stabilizer: WorkloadStabilizer,
    pub lenses: LensBook,
    pub lens: usize,
    pub playback: PlaybackMode,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    idle_visibility: IdleWorkloadsVisibility,
    pub rail_collapsed: bool,
    rail_viewport: RailViewportFit,
    pub density: Density,
    pub theme_mode: GuiThemeMode,
    pub system_appearance: SystemAppearance,
    target_os: TargetOs,
    pub hud_corner: HudCorner,
    pub tray_readout: TrayReadoutMode,
    pub custom_tokens: Option<BaroThemeTokens>,
    saved_custom_tokens: Option<BaroThemeTokens>,
    windows_backdrop: WindowsBackdropSupport,
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_selected: usize,
    window_focus: WindowFocus,
    scrub_state: ScrubState,
    workloads_hover: WorkloadsHoverState,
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
        let specs = if specs.is_empty() {
            vec![(HostId::localhost(), PeerStatus::Local)]
        } else {
            specs
        };
        let cap = NonZeroUsize::MIN.saturating_add(899);
        let clamped = active_host.min(specs.len().saturating_sub(1));
        let peers: Vec<PeerSlot> = specs
            .into_iter()
            .map(|(label, status)| PeerSlot::new(label, status, cap))
            .collect();

        Self {
            panel: None,
            pinned_time: None,
            undo_lens: None,
            history: HistoryStore::default_fifteen_minutes(),
            ribbon_frames: VecDeque::new(),
            ribbon_viewport: None,
            spike_count: 0,
            stabilizer: WorkloadStabilizer::new(),
            lenses: LensBook::default(),
            lens: 0,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            idle_visibility: IdleWorkloadsVisibility::Collapsed,
            rail_collapsed: false,
            rail_viewport: RailViewportFit::Fits,
            density,
            theme_mode,
            system_appearance: SystemAppearance::Dark,
            target_os: TargetOs::current(),
            hud_corner: HudCorner::TopRight,
            tray_readout: TrayReadoutMode::Off,
            custom_tokens,
            saved_custom_tokens: custom_tokens,
            windows_backdrop: WindowsBackdropSupport::from_supported(
                crate::overlay_sys::windows_supports_mica(),
            ),
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            window_focus: WindowFocus::Active,
            scrub_state: ScrubState::Idle,
            workloads_hover: WorkloadsHoverState::Away,
            last_poll_error: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            peers,
            active_host: clamped,
        }
    }

    /// Sets the configured lens collection and restores the preferred lens for each host.
    #[must_use]
    pub fn with_lenses(mut self, lenses: LensBook) -> Self {
        self.replace_lenses(lenses);
        self
    }

    pub fn replace_lenses(&mut self, lenses: LensBook) {
        self.dismiss_panel();
        self.undo_lens = None;
        let previous = std::mem::replace(&mut self.lenses, lenses);
        let single_local = matches!(
            self.peers.as_slice(),
            [PeerSlot {
                status: PeerStatus::Local,
                ..
            }]
        );
        for peer in &mut self.peers {
            let host = peer.label.as_str();
            let preferred = self.lenses.preferred_for_peer(host, single_local);
            let old_preference = previous.preferred_for_peer(host, single_local);
            peer.chosen_lens = if previous.label(old_preference) == self.lenses.label(preferred) {
                self.lenses
                    .visible()
                    .position(|name| name == previous.label(peer.chosen_lens))
                    .unwrap_or(preferred)
            } else {
                preferred
            };
            peer.last_stabilized_ts = None;
            peer.stabilizer = WorkloadStabilizer::new();
            peer.cached_workloads.clear();
            peer.live_workloads.clear();
        }
        self.lens = self
            .peers
            .get(self.active_host)
            .map_or(0, |peer| peer.chosen_lens);
        self.stabilizer = WorkloadStabilizer::new();
        self.last_stabilized_ts = None;
        self.recompute_workloads(self.is_scrubbed());
    }

    /// Current selected lens label, including the resolved target of Auto.
    #[must_use]
    pub fn lens_label(&self) -> String {
        self.active_evaluation()
            .map_or_else(|| self.lenses.label(self.lens).to_string(), |ev| ev.label)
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

    /// Records host desktop light/dark appearance (used when `theme_mode` is `Native`).
    pub const fn set_system_appearance(&mut self, appearance: SystemAppearance) {
        self.system_appearance = appearance;
    }

    /// Sets the optional menu bar / tray metric readout mode (`Off`, `CpuPercent`, `PowerWatts`).
    pub const fn set_tray_readout(&mut self, mode: TrayReadoutMode) {
        self.tray_readout = mode;
    }

    /// Updates `system_appearance` only when tracking OS appearance (`Native` mode without custom tokens).
    pub const fn sync_os_appearance(&mut self, appearance: SystemAppearance) -> bool {
        if matches!(self.theme_mode, GuiThemeMode::Native) && self.custom_tokens.is_none() {
            self.system_appearance = appearance;
            true
        } else {
            false
        }
    }

    /// Overrides whether Windows 11 Mica backdrop is supported on the host OS.
    pub const fn set_windows_mica_supported(&mut self, supported: bool) {
        self.windows_backdrop = WindowsBackdropSupport::from_supported(supported);
    }

    /// Overrides target platform style used to resolve native themes and chrome.
    pub const fn set_target_os(&mut self, os: TargetOs) {
        self.target_os = os;
    }

    /// Target platform style driving native themes and window chrome.
    #[must_use]
    pub const fn target_os(&self) -> TargetOs {
        self.target_os
    }

    /// Resolved window backdrop, titlebar geometry, and radii for the current OS and theme.
    #[must_use]
    pub const fn platform_chrome(&self) -> PlatformChrome {
        PlatformChrome::for_mode(
            self.target_os,
            self.theme_mode,
            self.custom_tokens.is_some(),
            self.windows_backdrop.supports_mica(),
        )
    }

    /// Resolved theme identifier incorporating active light/dark polarity when `Native`.
    #[must_use]
    pub const fn effective_theme_tag(&self) -> &'static str {
        if self.custom_tokens.is_some() {
            "Custom"
        } else {
            self.theme_mode.resolved_tag(self.system_appearance)
        }
    }

    /// Short theme label rendered on the toolbar toggle button.
    #[must_use]
    pub const fn toolbar_theme_label(&self) -> &'static str {
        if self.custom_tokens.is_some() {
            "Custom"
        } else {
            self.theme_mode.label()
        }
    }

    /// Desired application-wide window appearance override (`None` to track OS in `Native` mode).
    #[must_use]
    pub fn desired_app_appearance(&self) -> Option<gpui::WindowAppearance> {
        if matches!(self.theme_mode, GuiThemeMode::Native) && self.custom_tokens.is_none() {
            return None;
        }
        let tokens = self.custom_tokens.unwrap_or_else(|| {
            self.theme_mode
                .tokens_for(self.target_os, self.system_appearance)
        });
        Some(if tokens.bg_canvas.is_light() {
            gpui::WindowAppearance::Light
        } else {
            gpui::WindowAppearance::Dark
        })
    }

    /// Resolved color palette for the current OS, theme mode, or custom Ghostty tokens.
    #[must_use]
    pub fn resolved_palette(&self) -> GuiPalette {
        let tokens = self.custom_tokens.unwrap_or_else(|| {
            self.theme_mode
                .tokens_for(self.target_os, self.system_appearance)
        });
        GuiPalette::from_tokens_with_chrome(&tokens, self.platform_chrome())
    }

    /// Read-only view of the active host's ring buffer (kept locked to `ribbon_frames`).
    #[must_use]
    pub const fn history(&self) -> &HistoryStore {
        &self.history
    }

    /// Cached normalized ribbon frame summaries aligned 1:1 with `self.history`.
    #[must_use]
    pub const fn ribbon_frames(&self) -> &VecDeque<RibbonFrameSummary> {
        &self.ribbon_frames
    }

    /// Whether any retained frame in the active host buffer leaves `HealthState::Healthy`.
    #[must_use]
    pub fn has_pressure_spike(&self) -> bool {
        self.custom_threshold_evaluation().map_or_else(
            || self.spike_count > 0,
            |ev| {
                self.history
                    .iter()
                    .any(|snap| ev.subsystems_for(snap).has_non_healthy())
            },
        )
    }

    fn custom_threshold_evaluation(&self) -> Option<EvaluatedView> {
        self.active_evaluation()
            .filter(EvaluatedView::has_custom_thresholds)
    }

    fn active_evaluation(&self) -> Option<EvaluatedView> {
        if self.is_scrubbed() {
            self.active_snapshot()
                .map(|snap| self.lenses.evaluate(self.lens, snap))
        } else {
            self.lenses.evaluate_live(self.lens, &self.history)
        }
    }

    /// Whether narrow viewport width currently auto-hides the Hosts & Lenses rail.
    #[must_use]
    pub const fn is_rail_auto_collapsed(&self) -> bool {
        matches!(self.rail_viewport, RailViewportFit::TooNarrow)
    }

    /// Updates narrow-viewport rail collapse state and returns filtered palette commands
    /// (clamping `palette_selected`) when the Command Palette is open.
    #[must_use]
    pub fn sync_rail_viewport_and_palette(
        &mut self,
        collapsed: bool,
        peers: &[GuiPeerSummary],
    ) -> Vec<CommandEntry> {
        self.rail_viewport = if collapsed {
            RailViewportFit::TooNarrow
        } else {
            RailViewportFit::Fits
        };
        if !self.palette_open {
            return Vec::new();
        }
        let filtered = self.filtered_palette_commands_for(peers);
        self.clamp_palette_selection_len(filtered.len());
        filtered
    }

    /// Updates narrow-viewport auto-collapse tracking so hidden manual rail toggles become no-ops.
    pub fn set_rail_auto_collapsed(&mut self, collapsed: bool) {
        self.rail_viewport = if collapsed {
            RailViewportFit::TooNarrow
        } else {
            RailViewportFit::Fits
        };
        self.clamp_palette_selection_if_open();
    }

    /// Clamps `palette_selected` to `0..len` (or `0` when empty).
    pub const fn clamp_palette_selection_len(&mut self, len: usize) {
        self.palette_selected = if len == 0 {
            0
        } else if self.palette_selected >= len {
            len.saturating_sub(1)
        } else {
            self.palette_selected
        };
    }

    fn clamp_palette_selection_if_open(&mut self) {
        if self.palette_open {
            let len = self.filtered_palette_commands().len();
            self.clamp_palette_selection_len(len);
        }
    }

    /// Applies one incremental update emitted by `MultiHostManager`.
    pub fn apply_peer_update(&mut self, update: PeerUpdate) {
        let _ = self.apply_peer_updates([update]);
    }

    /// Batches multiple `PeerUpdate` items and recomputes active-host workloads at most once.
    pub fn apply_peer_updates(&mut self, updates: impl IntoIterator<Item = PeerUpdate>) -> bool {
        let mut changed = false;
        let mut active_dirty_scrubbed: Option<bool> = None;

        for update in updates {
            changed = true;
            match update {
                PeerUpdate::Backfill {
                    host_idx,
                    frames,
                    status,
                } => {
                    // Reconnecting can complete the handshake before any new reading arrives.
                    if frames.is_empty() {
                        continue;
                    }
                    self.set_peer_status(host_idx, status);
                    if let Some(scrubbed) = self.ingest_peer_backfill(host_idx, frames) {
                        active_dirty_scrubbed = Some(scrubbed);
                    }
                }
                PeerUpdate::Tick {
                    host_idx,
                    snapshot,
                    status,
                } => {
                    self.set_peer_status(host_idx, status);
                    if let Some(scrubbed) = self.ingest_peer_snapshot(host_idx, *snapshot) {
                        active_dirty_scrubbed = Some(scrubbed);
                    }
                }
                PeerUpdate::Status { host_idx, status } => {
                    self.set_peer_status(host_idx, status);
                }
            }
        }

        if let Some(scrubbed) = active_dirty_scrubbed {
            self.recompute_workloads(scrubbed);
        }
        if changed {
            self.clamp_palette_selection_if_open();
        }
        changed
    }

    /// Appends a snapshot to peer `host_idx`.
    pub fn push_peer_snapshot(&mut self, host_idx: usize, snapshot: SystemSnapshot) {
        if let Some(scrubbed) = self.ingest_peer_snapshot(host_idx, snapshot) {
            self.recompute_workloads(scrubbed);
        }
        self.clamp_palette_selection_if_open();
    }

    /// Appends a snapshot directly to the active host buffer.
    pub fn push_local_snapshot(&mut self, snapshot: SystemSnapshot) {
        if let Some(scrubbed) = self.ingest_local_snapshot(snapshot) {
            self.recompute_workloads(scrubbed);
        }
        self.clamp_palette_selection_if_open();
    }

    fn ingest_peer_snapshot(&mut self, host_idx: usize, snapshot: SystemSnapshot) -> Option<bool> {
        if host_idx == self.active_host {
            return self.ingest_local_snapshot(snapshot);
        }
        let slot = self.peers.get_mut(host_idx)?;
        slot.last_poll_error = None;
        push_history_with_summary(
            &mut slot.history,
            &mut slot.ribbon_frames,
            &mut slot.spike_count,
            slot.playback.pinned_timestamp_ms(),
            snapshot,
        );
        None
    }

    fn ingest_local_snapshot(&mut self, snapshot: SystemSnapshot) -> Option<bool> {
        self.last_poll_error = None;
        if self.peers.len() == 1
            && let Some(slot) = self.peers.get_mut(0)
        {
            slot.label = snapshot.host.id.clone();
        }
        let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
        push_history_with_summary(
            &mut self.history,
            &mut self.ribbon_frames,
            &mut self.spike_count,
            self.playback.pinned_timestamp_ms(),
            snapshot,
        );
        match self.playback {
            PlaybackMode::Live => Some(false),
            PlaybackMode::Scrubbed { .. } => {
                (self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts).then_some(true)
            }
        }
    }

    fn ingest_peer_backfill(
        &mut self,
        host_idx: usize,
        frames: Vec<SystemSnapshot>,
    ) -> Option<bool> {
        if host_idx == self.active_host {
            self.last_poll_error = None;
            let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
            if let Some(last) = frames.last()
                && self.peers.len() == 1
                && let Some(slot) = self.peers.get_mut(0)
            {
                slot.label = last.host.id.clone();
            }
            let pinned_ts = self.playback.pinned_timestamp_ms();
            for snap in frames {
                push_history_with_summary(
                    &mut self.history,
                    &mut self.ribbon_frames,
                    &mut self.spike_count,
                    pinned_ts,
                    snap,
                );
            }
            return match self.playback {
                PlaybackMode::Live => Some(false),
                PlaybackMode::Scrubbed { .. } => (self.active_snapshot().map(|s| s.timestamp_ms)
                    != prev_pinned_ts)
                    .then_some(true),
            };
        }
        let slot = self.peers.get_mut(host_idx)?;
        slot.last_poll_error = None;
        let pinned_ts = slot.playback.pinned_timestamp_ms();
        for snap in frames {
            push_history_with_summary(
                &mut slot.history,
                &mut slot.ribbon_frames,
                &mut slot.spike_count,
                pinned_ts,
                snap,
            );
        }
        None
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
        self.dismiss_panel();
        self.undo_lens = None;
        // Release outgoing slot's hover-freeze flag so it never lingers off-screen.
        self.stabilizer.set_hover_frozen(false);
        let prev_idx = self.active_host;
        if let Some(prev_slot) = self.peers.get_mut(prev_idx) {
            swap_slot(
                prev_slot,
                &mut ActiveMut {
                    history: &mut self.history,
                    ribbon_frames: &mut self.ribbon_frames,
                    ribbon_viewport: &mut self.ribbon_viewport,
                    spike_count: &mut self.spike_count,
                    stabilizer: &mut self.stabilizer,
                    playback: &mut self.playback,
                    pinned_time: &mut self.pinned_time,
                    last_poll_error: &mut self.last_poll_error,
                    selected_workload_id: &mut self.selected_workload_id,
                    inspector_open: &mut self.inspector_open,
                    idle_visibility: &mut self.idle_visibility,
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
                    ribbon_frames: &mut self.ribbon_frames,
                    ribbon_viewport: &mut self.ribbon_viewport,
                    spike_count: &mut self.spike_count,
                    stabilizer: &mut self.stabilizer,
                    playback: &mut self.playback,
                    pinned_time: &mut self.pinned_time,
                    last_poll_error: &mut self.last_poll_error,
                    selected_workload_id: &mut self.selected_workload_id,
                    inspector_open: &mut self.inspector_open,
                    idle_visibility: &mut self.idle_visibility,
                    cached_workloads: &mut self.cached_workloads,
                    live_workloads: &mut self.live_workloads,
                    last_stabilized_ts: &mut self.last_stabilized_ts,
                },
            );
        }
        self.active_host = next_idx;
        self.lens = self.peers.get(next_idx).map_or(0, |peer| peer.chosen_lens);
        self.scrub_state = ScrubState::Idle;
        if self.history.is_empty() {
            // Connecting/empty hosts unmount the workloads hover region, so reset hover cleanly.
            self.workloads_hover = WorkloadsHoverState::Away;
            self.stabilizer.set_hover_frozen(false);
        } else {
            self.stabilizer
                .set_hover_frozen(matches!(self.workloads_hover, WorkloadsHoverState::Hovered));
        }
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
    pub fn set_lens(&mut self, lens: usize) {
        if self.lens == lens || self.lenses.visible().nth(lens).is_none() {
            return;
        }
        self.undo_lens = Some(self.lens);
        self.lens = lens;
        if let Some(peer) = self.peers.get_mut(self.active_host) {
            peer.chosen_lens = lens;
        }
        if let Some(snap) = self.history.latest()
            && self.last_stabilized_ts == Some(snap.timestamp_ms)
        {
            let ev = self
                .lenses
                .evaluate_live(self.lens, &self.history)
                .unwrap_or_else(|| self.lenses.evaluate(self.lens, snap));
            self.live_workloads =
                self.stabilizer
                    .reproject(ev.groups(snap), ev.pressure_context, ev.sort);
        }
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

    /// Scrubs across the full retained history window without ending an active pointer drag.
    pub fn scrub_to_ratio(&mut self, ratio: f32) -> bool {
        let total = self
            .ribbon_viewport
            .as_ref()
            .map_or(self.history.len(), |view| view.original_len);
        let retained = self
            .ribbon_viewport
            .as_ref()
            .map_or(total, |view| view.retained_len(&self.history));
        let Some(position) = scrub_index_from_ratio(total, ratio) else {
            return false;
        };
        let Some(target_idx) = position.checked_sub(total.saturating_sub(retained)) else {
            return false;
        };
        let last_idx = retained.saturating_sub(1);
        if target_idx >= last_idx && self.pinned_time.is_none() {
            if !self.is_scrubbed() {
                return false;
            }
            self.playback = PlaybackMode::Live;
            self.compact_released_history();
            self.recompute_workloads(false);
            return true;
        }
        let Some(target_ts) = self.history.get(target_idx).map(|snap| snap.timestamp_ms) else {
            return false;
        };
        if self.playback
            == (PlaybackMode::Scrubbed {
                timestamp_ms: target_ts,
            })
        {
            return false;
        }
        self.playback = PlaybackMode::Scrubbed {
            timestamp_ms: target_ts,
        };
        self.compact_released_history();
        self.recompute_workloads(true);
        true
    }

    /// Steps the scrubbed timeline cursor by `delta` frames (`-1` back, `+1` forward).
    pub fn step_scrub(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let Some(cur) = self.active_index() else {
            return;
        };
        let last = self.history.len().saturating_sub(1);
        let next = cur.saturating_add_signed(delta).min(last);
        if delta > 0 && next >= last && self.pinned_time.is_none() {
            self.return_to_live();
            return;
        }
        let Some(snap) = self.history.get(next) else {
            return;
        };
        let target_ts = snap.timestamp_ms;
        if self.playback
            == (PlaybackMode::Scrubbed {
                timestamp_ms: target_ts,
            })
        {
            return;
        }
        self.playback = PlaybackMode::Scrubbed {
            timestamp_ms: target_ts,
        };
        self.compact_released_history();
        self.recompute_workloads(true);
    }

    /// Jumps directly to the highest-pressure anomalous snapshot in the active host's ring buffer.
    pub fn jump_to_peak_spike(&mut self) {
        let peak_idx = self.custom_threshold_evaluation().map_or_else(
            || self.history.find_peak_spike_index(),
            |ev| {
                self.history
                    .find_peak_spike_index_by(|snap| ev.subsystems_for(snap).worst())
            },
        );
        let Some(peak_idx) = peak_idx else {
            return;
        };
        if let Some(snap) = self.history.get(peak_idx) {
            self.playback = PlaybackMode::Scrubbed {
                timestamp_ms: snap.timestamp_ms,
            };
            self.compact_released_history();
            self.recompute_workloads(true);
        }
    }

    /// Exits scrub mode and resumes following the live stream.
    pub fn return_to_live(&mut self) {
        self.dismiss_panel();
        self.pinned_time = None;
        self.playback = PlaybackMode::Live;
        self.scrub_state = ScrubState::Idle;
        self.compact_released_history();
        self.recompute_workloads(false);
    }

    fn compact_released_history(&mut self) {
        self.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            self.playback.pinned_timestamp_ms(),
        );
    }

    /// Enables or releases hover-freeze on the Workloads table and remembers global hover state.
    pub fn set_hover_frozen(&mut self, frozen: bool) {
        self.workloads_hover = if frozen {
            WorkloadsHoverState::Hovered
        } else {
            WorkloadsHoverState::Away
        };
        self.stabilizer.set_hover_frozen(frozen);
    }

    /// Selects a workload by ID and opens the Detail Inspector drawer.
    pub fn select_workload(&mut self, workload_id: String, open_inspector: bool) {
        self.selected_workload_id = Some(workload_id);
        if open_inspector {
            self.inspector_open = true;
        }
    }

    /// Whether the active host currently expands idle workloads beyond the default collapsed cap.
    #[must_use]
    pub const fn show_all_idle(&self) -> bool {
        self.idle_visibility.is_expanded()
    }

    /// Bounded visible workloads for the active host in rendered bucket order.
    #[must_use]
    pub fn visible_workloads(&self) -> VisibleWorkloads<'_> {
        select_visible_workloads(
            &self.cached_workloads,
            self.selected_workload_id.as_deref(),
            self.show_all_idle(),
        )
    }

    /// Moves keyboard workload selection up (`-1`) or down (`1`) across visible workloads.
    pub fn move_workload_selection(&mut self, delta: isize) {
        let next_id = {
            let visible = self.visible_workloads();
            let visible_ids: Vec<&str> = visible.iter_all().map(|w| w.group.id.as_str()).collect();
            if visible_ids.is_empty() {
                None
            } else {
                let len = visible_ids.len();
                let cur = self
                    .selected_workload_id
                    .as_deref()
                    .and_then(|id| visible_ids.iter().position(|&vid| vid == id))
                    .unwrap_or(0);
                let next = cur.saturating_add_signed(delta).min(len.saturating_sub(1));
                visible_ids.get(next).map(|&id| id.to_owned())
            }
        };
        self.selected_workload_id = next_id;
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
        self.end_scrubbing();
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

    /// Replaces the Command Palette query string (capped at 64 chars) and clamps selection.
    pub fn set_palette_query(&mut self, query: String) {
        self.palette_query = if query.chars().count() > MAX_PALETTE_QUERY_CHARS {
            query.chars().take(MAX_PALETTE_QUERY_CHARS).collect()
        } else {
            query
        };
        let filtered_len = self.filtered_palette_commands().len();
        self.clamp_palette_selection_len(filtered_len);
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

    /// Command Palette items for a precomputed `peers` slice without re-scanning peer histories.
    #[must_use]
    pub fn palette_commands_for(&self, peers: &[GuiPeerSummary]) -> Vec<CommandEntry> {
        let spike_available = self.has_pressure_spike();
        let labels = self.lenses.visible().collect::<Vec<_>>();
        let mut commands =
            build_palette_commands(peers, spike_available, !self.is_scrubbed(), &labels);
        if self.undo_lens.is_none() {
            commands.retain(|entry| entry.action != GuiAction::UndoLens);
        }
        if self.is_rail_auto_collapsed() {
            commands.retain(|entry| entry.action != GuiAction::ToggleRail);
        }
        commands
    }

    /// All Command Palette items matching the current workspace state.
    #[must_use]
    pub fn palette_commands(&self) -> Vec<CommandEntry> {
        let peers = self.peer_summaries();
        self.palette_commands_for(&peers)
    }

    /// Subset of palette commands matching `self.palette_query` using precomputed `peers`.
    #[must_use]
    pub fn filtered_palette_commands_for(&self, peers: &[GuiPeerSummary]) -> Vec<CommandEntry> {
        let all = self.palette_commands_for(peers);
        filter_palette_commands(&all, &self.palette_query)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Subset of palette commands matching `self.palette_query`.
    #[must_use]
    pub fn filtered_palette_commands(&self) -> Vec<CommandEntry> {
        let peers = self.peer_summaries();
        self.filtered_palette_commands_for(&peers)
    }

    /// Executes the highlighted Command Palette entry and closes the palette, returning its [`GuiAction`].
    pub fn execute_selected_palette_command(&mut self) -> Option<GuiAction> {
        let filtered = self.filtered_palette_commands();
        if filtered.is_empty() {
            self.close_palette();
            return None;
        }
        let idx = self.palette_selected.min(filtered.len().saturating_sub(1));
        let Some(entry) = filtered.get(idx).cloned() else {
            self.close_palette();
            return None;
        };
        self.close_palette();
        self.apply_action(entry.action);
        Some(entry.action)
    }

    /// Dispatches a typed [`GuiAction`].
    pub fn apply_action(&mut self, action: GuiAction) {
        match action {
            GuiAction::PinSample => self.pin_sample(),
            GuiAction::CompareSample => self.compare_selected(),
            GuiAction::ComparePeak => self.compare_peak(),
            GuiAction::UndoLens => {
                if let Some(index) = self.undo_lens.take() {
                    self.set_lens(index);
                    self.undo_lens = None;
                }
            }
            GuiAction::PreviewLenses => {
                self.panel = Some(Panel::Lenses {
                    original: self.lens,
                    undo: self.undo_lens,
                });
            }
            GuiAction::About => self.panel = Some(Panel::About),
            GuiAction::Guide => self.panel = Some(Panel::Guide),
            GuiAction::SelectHost(idx) => self.select_host(idx),
            GuiAction::SelectLens(lens) => self.set_lens(lens),
            GuiAction::ToggleRail => {
                if !self.is_rail_auto_collapsed() {
                    self.rail_collapsed = !self.rail_collapsed;
                }
            }
            GuiAction::TogglePause => self.toggle_pause(),
            GuiAction::JumpToPeakSpike => self.jump_to_peak_spike(),
            GuiAction::ReturnToLive => self.return_to_live(),
            GuiAction::ToggleTheme => {
                if self.custom_tokens.is_some() {
                    self.custom_tokens = None;
                    self.theme_mode = GuiThemeMode::Native;
                } else if self.theme_mode == GuiThemeMode::Daylight
                    && self.saved_custom_tokens.is_some()
                {
                    self.custom_tokens = self.saved_custom_tokens;
                    self.theme_mode = GuiThemeMode::Native;
                } else {
                    self.theme_mode = self.theme_mode.toggle();
                }
            }
            GuiAction::SetTheme(mode) => {
                self.custom_tokens = None;
                self.theme_mode = mode;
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
            GuiAction::ToggleHudOverlay
            | GuiAction::ToggleQuickGlance
            | GuiAction::OpenSettings => {}
            GuiAction::CycleHudCorner => self.hud_corner = self.hud_corner.cycle(),
            GuiAction::CycleTrayReadout => self.tray_readout = self.tray_readout.cycle(),
            GuiAction::ToggleShowAllIdle => self.idle_visibility = self.idle_visibility.toggle(),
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

    /// Worst [`HealthState`] observed across precomputed peer summaries.
    #[must_use]
    pub fn worst_peer_health_for(peers: &[GuiPeerSummary]) -> HealthState {
        peers
            .iter()
            .map(|p| p.health)
            .max()
            .unwrap_or(HealthState::Healthy)
    }

    /// Worst [`HealthState`] observed across all connected or local hosts.
    #[must_use]
    pub fn worst_peer_health(&self) -> HealthState {
        let peers = self.peer_summaries();
        Self::worst_peer_health_for(&peers)
    }

    /// Effective workspace opacity computed from precomputed peer summaries.
    #[must_use]
    pub fn effective_opacity_for(&self, peers: &[GuiPeerSummary]) -> f32 {
        GuiPalette::inactive_opacity(self.is_window_active(), Self::worst_peer_health_for(peers))
    }

    /// Effective workspace opacity (`0.80` while unfocused without constraints, `1.0` when active or alerted).
    #[must_use]
    pub fn effective_opacity(&self) -> f32 {
        let peers = self.peer_summaries();
        self.effective_opacity_for(&peers)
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
                let health = self
                    .lenses
                    .evaluate_live(slot.chosen_lens, hist)
                    .map_or(HealthState::Healthy, |ev| ev.health);
                GuiPeerSummary {
                    host_idx,
                    label: slot.label.clone(),
                    status: slot.status.clone(),
                    health,
                    power_label: latest
                        .map_or_else(String::new, baro_core::presentation::power_label),
                    cpu_pct: latest.map(|s| s.cpu.total_pct),
                    frame_count: hist.len(),
                }
            })
            .collect()
    }

    #[must_use]
    pub(crate) fn waiting_for_reading(&self) -> bool {
        self.last_poll_error.is_some()
            || self
                .peers
                .get(self.active_host)
                .is_some_and(|slot| slot.status.is_waiting())
    }

    /// Builds a clean borrowed view-model for rendering the active host.
    #[must_use]
    pub fn active_view(&self) -> ActiveGuiView<'_> {
        let active_slot = self.peers.get(self.active_host);
        let host_label = active_slot.map_or("local", |s| s.label.as_str());
        let peer_status = active_slot.map_or(&PeerStatus::Local, |s| &s.status);
        let active_idx = self.active_index();
        let snapshot = active_idx.and_then(|idx| self.history.get(idx));
        let evaluated = self.active_evaluation();
        let is_live = !self.is_scrubbed();
        let mut ribbon = build_ribbon_in_viewport(
            &self.history,
            &self.ribbon_frames,
            active_idx,
            evaluated.as_ref(),
            is_live,
            self.ribbon_viewport.as_ref(),
        );
        if snapshot.is_some() && self.waiting_for_reading() {
            ribbon.offset_label = String::from("Stale");
        }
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
            PlaybackMode::Scrubbed { timestamp_ms } => self.history.exact_index(timestamp_ms),
        }
    }

    fn active_snapshot(&self) -> Option<&SystemSnapshot> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    fn recompute_workloads(&mut self, scrubbed: bool) {
        if scrubbed && let Some(snapshot) = self.active_snapshot() {
            if self
                .ribbon_viewport
                .as_ref()
                .is_none_or(|view| snapshot.timestamp_ms > view.end_timestamp_ms)
            {
                self.ribbon_viewport = RibbonViewport::capture(&self.history);
            }
        } else {
            // Once the cursor expires, new clicks address the remaining history.
            self.ribbon_viewport = None;
        }
        let Some(snap) = self.active_snapshot() else {
            self.cached_workloads.clear();
            self.selected_workload_id = None;
            self.inspector_open = false;
            if matches!(self.panel, Some(Panel::Changes(_))) {
                self.panel = Some(Panel::Notice(
                    "Selected sample expired. Return to live or select another sample.",
                ));
            }
            return;
        };
        let snap_ts = snap.timestamp_ms;

        if !scrubbed && self.last_stabilized_ts == Some(snap_ts) {
            self.cached_workloads.clone_from(&self.live_workloads);
        } else {
            let ev = self
                .active_evaluation()
                .unwrap_or_else(|| self.lenses.evaluate(self.lens, snap));
            let groups = ev.groups(snap);
            if scrubbed {
                self.cached_workloads =
                    classify_historical_sorted(groups, ev.pressure_context, ev.sort);
            } else {
                self.live_workloads =
                    self.stabilizer
                        .update_sorted(groups, ev.pressure_context, ev.sort);
                self.last_stabilized_ts = Some(snap_ts);
                self.cached_workloads.clone_from(&self.live_workloads);
            }
        }

        if let Some(selected_id) = &self.selected_workload_id {
            if !self.inspector_open
                && !self
                    .cached_workloads
                    .iter()
                    .any(|w| &w.group.id == selected_id)
            {
                self.selected_workload_id = None;
            }
        } else {
            self.inspector_open = false;
        }
    }
}

fn push_history_with_summary(
    history: &mut HistoryStore,
    summaries: &mut VecDeque<RibbonFrameSummary>,
    spike_count: &mut usize,
    pinned_ts: Option<u64>,
    snapshot: SystemSnapshot,
) {
    let summary = RibbonFrameSummary::from_snapshot(&snapshot);
    let overwrites_back = history
        .latest()
        .is_some_and(|prev| prev.timestamp_ms == u64::MAX);
    history.push(snapshot);
    history.compact_aged_processes(
        AGED_FULL_RECENT_FRAMES,
        AGED_COMPACT_MAX_PROCESSES,
        pinned_ts,
    );
    if overwrites_back {
        if let Some(last) = summaries.back_mut() {
            if last.is_spike() {
                *spike_count = spike_count.saturating_sub(1);
            }
            if summary.is_spike() {
                *spike_count = spike_count.saturating_add(1);
            }
            *last = summary;
        }
    } else {
        if summaries.len() == history.capacity()
            && let Some(evicted) = summaries.pop_front()
            && evicted.is_spike()
        {
            *spike_count = spike_count.saturating_sub(1);
        }
        if summary.is_spike() {
            *spike_count = spike_count.saturating_add(1);
        }
        summaries.push_back(summary);
    }
    debug_assert_eq!(summaries.len(), history.len());
    debug_assert_eq!(
        *spike_count,
        summaries.iter().filter(|s| s.is_spike()).count()
    );
}

struct ActiveMut<'a> {
    history: &'a mut HistoryStore,
    ribbon_frames: &'a mut VecDeque<RibbonFrameSummary>,
    ribbon_viewport: &'a mut Option<RibbonViewport>,
    spike_count: &'a mut usize,
    stabilizer: &'a mut WorkloadStabilizer,
    playback: &'a mut PlaybackMode,
    pinned_time: &'a mut Option<investigation::ComparisonPin>,
    last_poll_error: &'a mut Option<String>,
    selected_workload_id: &'a mut Option<String>,
    inspector_open: &'a mut bool,
    idle_visibility: &'a mut IdleWorkloadsVisibility,
    cached_workloads: &'a mut Vec<StabilizedWorkload>,
    live_workloads: &'a mut Vec<StabilizedWorkload>,
    last_stabilized_ts: &'a mut Option<u64>,
}

fn swap_slot(slot: &mut PeerSlot, active: &mut ActiveMut<'_>) {
    mem::swap(active.history, &mut slot.history);
    mem::swap(active.ribbon_frames, &mut slot.ribbon_frames);
    mem::swap(active.ribbon_viewport, &mut slot.ribbon_viewport);
    mem::swap(active.spike_count, &mut slot.spike_count);
    mem::swap(active.stabilizer, &mut slot.stabilizer);
    mem::swap(active.playback, &mut slot.playback);
    mem::swap(active.pinned_time, &mut slot.pinned_time);
    mem::swap(active.last_poll_error, &mut slot.last_poll_error);
    mem::swap(active.selected_workload_id, &mut slot.selected_workload_id);
    mem::swap(active.inspector_open, &mut slot.inspector_open);
    mem::swap(active.idle_visibility, &mut slot.idle_visibility);
    mem::swap(active.cached_workloads, &mut slot.cached_workloads);
    mem::swap(active.live_workloads, &mut slot.live_workloads);
    mem::swap(active.last_stabilized_ts, &mut slot.last_stabilized_ts);
}
