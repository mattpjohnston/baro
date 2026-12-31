mod investigation;
pub use investigation::Panel;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::mem;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use baro_core::fleet::{
    ClockSkewTracker, FleetSnapshot, FleetSort, LivePeerFleetInput, build_live_fleet_snapshot,
    epoch_ms_now,
};
use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore};
use baro_core::hosts::{Endpoint, HostRegistry, PeerOrigin, PeerStatus};
use baro_core::lens::EvaluatedView;
use baro_core::markers::{
    MarkerError, MarkerIngestStatus, MarkerIngestSummary, TaskMarker, TaskMarkerStore,
};
use baro_core::pairing::StaleGapMarker;
use baro_core::profiles::LensBook;
use baro_core::report::{
    HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions, ReportError,
    default_reports_dir, find_latest_report_in_dir, load_incident_report_file,
    neutral_report_export_path, save_incident_report_file, save_incident_report_unique_in_dir,
};
use baro_core::theme::BaroThemeTokens;
use baro_core::types::{AttentionBucket, HealthState, HostId, Lens, Percent, SystemSnapshot};
use baro_core::workloads::{StabilizedWorkload, WorkloadStabilizer, classify_historical_sorted};
use barod::client::{LivePeerPlan, PeerSpec, PeerUpdate};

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
enum GuiSessionMode {
    #[default]
    Live,
    OfflineReportOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReportModalState {
    #[default]
    Closed,
    PreviewLive,
    ReopenedOffline,
}

impl ReportModalState {
    const fn is_open(self) -> bool {
        !matches!(self, Self::Closed)
    }

    const fn is_reopened(self) -> bool {
        matches!(self, Self::ReopenedOffline)
    }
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
    pub origin: PeerOrigin,
    pub status: PeerStatus,
    pub primary_transport: Option<&'static str>,
    pub health: HealthState,
    pub power_label: String,
    pub cpu_pct: Option<Percent>,
    pub frame_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PaletteSelection {
    Host(PeerOrigin),
    Action(GuiAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PaletteSelectionState {
    #[default]
    Valid,
    RemovedHost,
}

/// Resolution result for confirming the highlighted Command Palette entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteEnterOutcome {
    /// Execute the resolved action and close the palette.
    Execute(GuiAction),
    /// The filtered palette list is empty; close the palette without action.
    CloseEmpty,
    /// The previously highlighted host was removed; keep the palette open with a notice.
    RemovedHostBlocked,
}

#[derive(Debug)]
struct PeerSlot {
    label: HostId,
    origin: PeerOrigin,
    endpoints: Vec<Endpoint>,
    status: PeerStatus,
    chosen_lens: usize,
    source_kind: Option<ReplaySourceKind>,
    reported_capacity: Option<usize>,
    reported_tick_ms: Option<u64>,
    clock_skew: ClockSkewTracker,
    history: HistoryStore,
    markers: TaskMarkerStore,
    ribbon_frames: VecDeque<RibbonFrameSummary>,
    ribbon_viewport: Option<RibbonViewport>,
    spike_count: usize,
    stabilizer: WorkloadStabilizer,
    playback: PlaybackMode,
    pinned_time: Option<investigation::ComparisonPin>,
    last_poll_error: Option<String>,
    selected_workload_id: Option<String>,
    inspector_open: bool,
    held_auto_lens: Option<usize>,
    idle_visibility: IdleWorkloadsVisibility,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
    stale_gaps: Vec<StaleGapMarker>,
}

impl PeerSlot {
    fn new(label: HostId, status: PeerStatus, cap: NonZeroUsize) -> Self {
        let origin = if matches!(status, PeerStatus::Local | PeerStatus::LocalFallback { .. }) {
            PeerOrigin::Local
        } else {
            PeerOrigin::Registry { key: label.clone() }
        };
        Self {
            label,
            origin,
            endpoints: Vec::new(),
            status,
            chosen_lens: 0,
            source_kind: None,
            reported_capacity: None,
            reported_tick_ms: None,
            clock_skew: ClockSkewTracker::default(),
            history: HistoryStore::new_empty_lazy(cap),
            markers: TaskMarkerStore::new(),
            ribbon_frames: VecDeque::new(),
            ribbon_viewport: None,
            spike_count: 0,
            stabilizer: WorkloadStabilizer::new(),
            playback: PlaybackMode::Live,
            pinned_time: None,
            last_poll_error: None,
            selected_workload_id: None,
            inspector_open: false,
            held_auto_lens: None,
            idle_visibility: IdleWorkloadsVisibility::Collapsed,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            stale_gaps: Vec::new(),
        }
    }
}

/// Borrowed view-model slice representing the currently inspected host snapshot.
#[derive(Debug)]
pub struct ActiveGuiView<'a> {
    pub host_label: &'a str,
    pub peer_status: &'a PeerStatus,
    pub snapshot: Option<std::borrow::Cow<'a, SystemSnapshot>>,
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
    markers: TaskMarkerStore,
    ribbon_frames: VecDeque<RibbonFrameSummary>,
    ribbon_viewport: Option<RibbonViewport>,
    spike_count: usize,
    pub stabilizer: WorkloadStabilizer,
    pub lenses: LensBook,
    host_registry: HostRegistry,
    pub lens: usize,
    pub lens_notice: Option<String>,
    pub host_notice: Option<String>,
    /// Warning from the most recent `baro://` handoff, cleared when the next one is applied.
    pub handoff_notice: Option<String>,
    reconnecting_notice_origin: Option<PeerOrigin>,
    pub playback: PlaybackMode,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    held_auto_lens: Option<usize>,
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
    palette_selection_state: PaletteSelectionState,
    report_modal: ReportModalState,
    session_mode: GuiSessionMode,
    offline_document: Option<IncidentReport>,
    report_preview: Option<IncidentReport>,
    preview_marker_revision: Option<u64>,
    pub report_scroll: usize,
    pub report_status: Option<String>,
    report_export_dir: Option<PathBuf>,
    last_exported_report_path: Option<PathBuf>,
    report_source_kind: ReplaySourceKind,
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
        let multi_peer = specs.len() > 1;
        let mut local_claimed = false;
        let peers: Vec<PeerSlot> = specs
            .into_iter()
            .map(|(label, status)| {
                let mut slot = PeerSlot::new(label, status, cap);
                if slot.origin == PeerOrigin::Local {
                    let named_demo_peer =
                        multi_peer && !slot.label.as_str().eq_ignore_ascii_case("local");
                    if local_claimed || named_demo_peer {
                        slot.origin = PeerOrigin::Registry {
                            key: slot.label.clone(),
                        };
                    } else {
                        local_claimed = true;
                    }
                }
                slot
            })
            .collect();

        Self {
            panel: None,
            pinned_time: None,
            undo_lens: None,
            history: HistoryStore::default_fifteen_minutes(),
            markers: TaskMarkerStore::new(),
            ribbon_frames: VecDeque::new(),
            ribbon_viewport: None,
            spike_count: 0,
            stabilizer: WorkloadStabilizer::new(),
            lenses: LensBook::default(),
            host_registry: HostRegistry::default(),
            lens: 0,
            lens_notice: None,
            host_notice: None,
            handoff_notice: None,
            reconnecting_notice_origin: None,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            held_auto_lens: None,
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
            palette_selection_state: PaletteSelectionState::Valid,
            report_modal: ReportModalState::Closed,
            session_mode: GuiSessionMode::Live,
            offline_document: None,
            report_preview: None,
            preview_marker_revision: None,
            report_scroll: 0,
            report_status: None,
            report_export_dir: None,
            last_exported_report_path: None,
            report_source_kind: ReplaySourceKind::LocalCollector,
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

    /// Attaches resolved endpoints and stable origins from `plan` so connecting states show
    /// transport cleanly and peer identity stays stable across live reloads.
    #[must_use]
    pub fn with_plan_endpoints(mut self, plan: &LivePeerPlan) -> Self {
        let mut ep_iter = plan.peer_endpoints().into_iter();
        let mut origin_iter = plan.origins.iter().cloned();
        for slot in &mut self.peers {
            slot.endpoints = ep_iter.next().unwrap_or_default();
            if let Some(origin) = origin_iter.next() {
                slot.origin = origin;
            }
        }
        self
    }

    /// Active workspace notice. A handoff warning is shown alongside any host or lens notice, and
    /// host removal/error notices take priority over lens fallback notices.
    #[must_use]
    pub fn active_notice(&self) -> Option<Cow<'_, str>> {
        let workspace = self.host_notice.as_deref().or(self.lens_notice.as_deref());
        match (self.handoff_notice.as_deref(), workspace) {
            (Some(handoff), Some(other)) => Some(Cow::Owned(format!("{handoff} · {other}"))),
            (handoff, other) => handoff.or(other).map(Cow::Borrowed),
        }
    }

    /// Configured primary transport label (`unix`, `tcp`, `pair`, `ssh`) for the active peer, if known.
    #[must_use]
    pub fn active_peer_transport(&self) -> Option<&'static str> {
        self.peers
            .get(self.active_host)
            .and_then(|slot| Endpoint::primary_transport(&slot.endpoints))
    }

    /// Attaches the saved `hosts.json` registry snapshot so legacy per-host lens preference
    /// fallback never misattributes registry-owned labels to ad-hoc or alias CLI peers.
    #[must_use]
    pub fn with_host_registry(mut self, registry: HostRegistry) -> Self {
        self.host_registry = registry;
        self
    }

    /// Updates the cached `hosts.json` registry snapshot used for unambiguous legacy preference
    /// fallback.
    pub fn set_host_registry(&mut self, registry: HostRegistry) {
        self.host_registry = registry;
    }

    /// Cached `hosts.json` registry snapshot currently used for legacy preference ownership checks.
    #[must_use]
    pub const fn host_registry(&self) -> &HostRegistry {
        &self.host_registry
    }

    /// Reconciles surviving peer slots whose effective preferred lens changed solely because the
    /// cached `HostRegistry` changed (for example, adding saved `lab` revokes legacy `hosts["lab"]`
    /// fallback from `--peer lab=...`). Leaves slots with unchanged preferences untouched.
    pub fn reconcile_preferences_after_registry_change(
        &mut self,
        previous_registry: &HostRegistry,
    ) -> bool {
        let mut any_changed = false;
        let mut active_changed = false;
        for (idx, peer) in self.peers.iter_mut().enumerate() {
            let old_idx = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(previous_registry));
            let preferred = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(&self.host_registry));
            if old_idx == preferred {
                continue;
            }
            let current = if idx == self.active_host {
                self.lens
            } else {
                peer.chosen_lens
            };
            peer.chosen_lens = preferred;
            if current != preferred {
                any_changed = true;
                if idx == self.active_host {
                    active_changed = true;
                }
                peer.last_stabilized_ts = None;
                peer.held_auto_lens = None;
                peer.stabilizer = WorkloadStabilizer::new();
                peer.cached_workloads.clear();
                peer.live_workloads.clear();
            }
        }
        if active_changed {
            self.lens = self
                .peers
                .get(self.active_host)
                .map_or(0, |peer| peer.chosen_lens);
            self.held_auto_lens = None;
            self.sync_auto_hold();
            self.stabilizer = WorkloadStabilizer::new();
            self.last_stabilized_ts = None;
            self.recompute_workloads(self.is_scrubbed());
        }
        any_changed
    }

    /// Sets the configured lens collection and restores the preferred lens for each host.
    #[must_use]
    pub fn with_lenses(mut self, lenses: LensBook) -> Self {
        self.replace_lenses(lenses);
        self
    }

    /// Replaces the active lens book, falling back to `Default` with an explanatory notice if the
    /// currently active lens became hidden or deleted.
    pub fn replace_lenses(&mut self, lenses: LensBook) {
        self.replace_lenses_with_rename(lenses, None);
    }

    /// Replaces the active lens book while optionally following a local rename `(original, new_name)`.
    pub fn replace_lenses_with_rename(&mut self, lenses: LensBook, renamed: Option<(&str, &str)>) {
        let prev_reg = self.host_registry.clone();
        self.replace_lenses_with_rename_and_prev_registry(lenses, renamed, &prev_reg);
    }

    /// Replaces the active lens book while comparing prior peer preferences against
    /// `previous_registry` and incoming preferences against the updated [`Self::host_registry`].
    pub fn replace_lenses_with_rename_and_prev_registry(
        &mut self,
        lenses: LensBook,
        renamed: Option<(&str, &str)>,
        previous_registry: &HostRegistry,
    ) {
        self.dismiss_panel();
        self.undo_lens = None;
        if self
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json"))
        {
            self.lens_notice = None;
        }
        let previous = std::mem::replace(&mut self.lenses, lenses);
        let resolve_name = |old_name: &str| -> String {
            if let Some((orig, new_name)) = renamed
                && old_name.to_lowercase() == orig.to_lowercase()
            {
                return new_name.to_owned();
            }
            old_name.to_owned()
        };

        let mut active_fallback_from: Option<String> = None;
        for (idx, peer) in self.peers.iter_mut().enumerate() {
            let preferred = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(&self.host_registry));
            let old_eff = resolve_name(
                previous
                    .label(previous.preferred_for_origin(&peer.origin, Some(previous_registry))),
            );
            let new_eff = self.lenses.label(preferred);
            let pref_changed = old_eff.to_lowercase() != new_eff.to_lowercase();

            let current_name = resolve_name(previous.label(if idx == self.active_host {
                self.lens
            } else {
                peer.chosen_lens
            }));

            let visible_match = self
                .lenses
                .visible()
                .position(|name| name.to_lowercase() == current_name.to_lowercase());

            if visible_match.is_none() {
                peer.chosen_lens = 0;
                if idx == self.active_host
                    && current_name.to_lowercase()
                        != baro_core::types::Lens::General.label().to_lowercase()
                {
                    active_fallback_from = Some(current_name);
                }
            } else if pref_changed {
                peer.chosen_lens = preferred;
            } else if let Some(found) = visible_match {
                peer.chosen_lens = found;
            }

            peer.last_stabilized_ts = None;
            peer.held_auto_lens = None;
            peer.stabilizer = WorkloadStabilizer::new();
            peer.cached_workloads.clear();
            peer.live_workloads.clear();
        }
        self.lens = self
            .peers
            .get(self.active_host)
            .map_or(0, |peer| peer.chosen_lens);
        self.held_auto_lens = None;
        self.sync_auto_hold();
        if let Some(missing) = active_fallback_from {
            self.lens_notice = Some(format!(
                "Lens '{missing}' is no longer visible; switched to Default"
            ));
        }
        self.stabilizer = WorkloadStabilizer::new();
        self.last_stabilized_ts = None;
        self.recompute_workloads(self.is_scrubbed());
    }

    /// Reconciles live peer slots against a rebuilt [`LivePeerPlan`] without relaunching.
    ///
    /// Preserves slot `0` (`local`) and unchanged remote slots across adds, edits, reorders, and
    /// removals. Resets replaced hosts (same label with changed endpoints) so identity and history
    /// never bleed across machines. When the currently active peer is removed, switches explicitly
    /// to `local` with a visible [`Self::host_notice`] instead of silently retargeting.
    fn rebuild_remote_slots(
        &self,
        plan: &LivePeerPlan,
        old_remotes: &mut [Option<PeerSlot>],
        old_active_idx: usize,
        old_active_origin: Option<&PeerOrigin>,
        cap: NonZeroUsize,
        new_peers: &mut Vec<PeerSlot>,
    ) -> Option<String> {
        let mut active_replaced_label = None;
        for (idx, (label, status)) in plan.initial_slots.iter().enumerate().skip(1) {
            let endpoints = match plan.specs.get(idx) {
                Some(PeerSpec::Remote { endpoints, .. }) => endpoints.clone(),
                _ => Vec::new(),
            };
            let origin = plan
                .origins
                .get(idx)
                .cloned()
                .unwrap_or_else(|| PeerOrigin::Registry { key: label.clone() });
            let existing = old_remotes
                .iter_mut()
                .find(|slot| slot.as_ref().is_some_and(|s| s.origin == origin))
                .and_then(Option::take);

            match existing {
                Some(mut slot) if slot.endpoints == endpoints => {
                    slot.label = label.clone();
                    new_peers.push(slot);
                }
                other => {
                    if other.is_some() && old_active_idx > 0 && old_active_origin == Some(&origin) {
                        active_replaced_label = Some(label.as_str().to_owned());
                    }
                    let mut fresh = PeerSlot::new(label.clone(), status.clone(), cap);
                    fresh.origin = origin;
                    fresh.endpoints = endpoints;
                    fresh.chosen_lens = self
                        .lenses
                        .preferred_for_origin(&fresh.origin, Some(&self.host_registry));
                    new_peers.push(fresh);
                }
            }
        }
        active_replaced_label
    }

    pub fn reconcile_live_peers(&mut self, plan: &LivePeerPlan) {
        if plan.initial_slots.is_empty() {
            return;
        }
        let prev_palette_target = self.current_palette_selection();
        let old_active_idx = self.active_host;
        self.swap_active_with_slot(old_active_idx);
        let old_active_label = self
            .peers
            .get(old_active_idx)
            .map(|slot| slot.label.clone());
        let old_active_origin = self
            .peers
            .get(old_active_idx)
            .map(|slot| slot.origin.clone());

        let mut old_peers = mem::take(&mut self.peers);
        let cap = NonZeroUsize::MIN.saturating_add(899);
        let mut new_peers = Vec::with_capacity(plan.initial_slots.len());
        let local_label = plan
            .initial_slots
            .first()
            .map_or_else(HostId::localhost, |(label, _)| label.clone());
        let mut old_local = if old_peers.is_empty() {
            PeerSlot::new(local_label.clone(), PeerStatus::Local, cap)
        } else {
            old_peers.remove(0)
        };
        if plan.initial_slots.len() > 1 {
            old_local.label = local_label;
        }
        old_local.origin = PeerOrigin::Local;
        new_peers.push(old_local);

        let mut old_remotes: Vec<Option<PeerSlot>> = old_peers.into_iter().map(Some).collect();
        let active_replaced_label = self.rebuild_remote_slots(
            plan,
            &mut old_remotes,
            old_active_idx,
            old_active_origin.as_ref(),
            cap,
            &mut new_peers,
        );

        let active_replaced = active_replaced_label.is_some();
        let next_active_idx = if old_active_idx == 0 {
            0
        } else if let Some(found) =
            new_peers.iter().enumerate().skip(1).find_map(|(i, slot)| {
                (old_active_origin.as_ref() == Some(&slot.origin)).then_some(i)
            })
        {
            if let Some(label) = active_replaced_label {
                self.dismiss_active_host_ephemeral_ui();
                self.host_notice = Some(format!("Host '{label}' endpoints changed; reconnecting"));
                self.reconnecting_notice_origin =
                    new_peers.get(found).map(|slot| slot.origin.clone());
            }
            found
        } else {
            let removed_name = old_active_label
                .as_ref()
                .map_or("active peer", HostId::as_str);
            self.dismiss_active_host_ephemeral_ui();
            self.host_notice = Some(format!(
                "Switched to local: host '{removed_name}' was removed"
            ));
            self.reconnecting_notice_origin = None;
            0
        };

        let active_changed = old_active_idx > 0 && (next_active_idx == 0 || active_replaced);
        self.peers = new_peers;
        self.active_host = next_active_idx;
        let current_label = self.reconnecting_notice_origin.as_ref().and_then(|o| {
            self.peers
                .iter()
                .find(|s| &s.origin == o)
                .map(|s| s.label.as_str().to_owned())
        });
        baro_core::hosts::sync_reconnecting_notice(
            &mut self.host_notice,
            &mut self.reconnecting_notice_origin,
            current_label.as_deref(),
        );
        self.swap_active_with_slot(next_active_idx);
        if active_changed {
            self.handoff_notice = None;
            self.end_scrubbing();
            self.lens = self
                .peers
                .get(next_active_idx)
                .map_or(0, |peer| peer.chosen_lens);
            self.sync_auto_hold();
            if self.history.is_empty() {
                self.workloads_hover = WorkloadsHoverState::Away;
                self.stabilizer.set_hover_frozen(false);
            } else {
                self.stabilizer
                    .set_hover_frozen(matches!(self.workloads_hover, WorkloadsHoverState::Hovered));
            }
            self.recompute_workloads(self.is_scrubbed());
        }
        self.reconcile_palette_after_peer_change(prev_palette_target);
    }

    fn current_palette_selection(&self) -> Option<PaletteSelection> {
        if !self.palette_open || self.palette_selection_state == PaletteSelectionState::RemovedHost
        {
            return None;
        }
        let filtered = self.filtered_palette_commands();
        let entry = filtered.get(self.palette_selected)?;
        if let GuiAction::SelectHost(idx) = entry.action {
            self.peers
                .get(idx)
                .map(|slot| PaletteSelection::Host(slot.origin.clone()))
        } else {
            Some(PaletteSelection::Action(entry.action))
        }
    }

    fn reconcile_palette_after_peer_change(&mut self, prev_target: Option<PaletteSelection>) {
        if !self.palette_open {
            return;
        }
        let filtered = self.filtered_palette_commands();
        match prev_target {
            Some(PaletteSelection::Host(origin)) => {
                if let Some(new_host_idx) = self.peers.iter().position(|s| s.origin == origin)
                    && let Some(pos) = filtered
                        .iter()
                        .position(|cmd| cmd.action == GuiAction::SelectHost(new_host_idx))
                {
                    self.palette_selected = pos;
                    self.palette_selection_state = PaletteSelectionState::Valid;
                    return;
                }
                self.palette_selection_state = PaletteSelectionState::RemovedHost;
                self.clamp_palette_selection_len(filtered.len());
                if self.host_notice.is_none() {
                    self.host_notice = Some(String::from(
                        "Highlighted host was removed; pick another host",
                    ));
                }
            }
            Some(PaletteSelection::Action(action)) => {
                if let Some(pos) = filtered.iter().position(|cmd| cmd.action == action) {
                    self.palette_selected = pos;
                } else {
                    self.clamp_palette_selection_len(filtered.len());
                }
            }
            None => self.clamp_palette_selection_len(filtered.len()),
        }
    }

    fn dismiss_active_host_ephemeral_ui(&mut self) {
        self.dismiss_panel();
        self.undo_lens = None;
        if self.report_modal == ReportModalState::PreviewLive {
            self.close_report_preview();
        }
    }

    fn swap_active_with_slot(&mut self, slot_idx: usize) {
        if let Some(slot) = self.peers.get_mut(slot_idx) {
            swap_slot(
                slot,
                &mut ActiveMut {
                    history: &mut self.history,
                    markers: &mut self.markers,
                    ribbon_frames: &mut self.ribbon_frames,
                    ribbon_viewport: &mut self.ribbon_viewport,
                    spike_count: &mut self.spike_count,
                    stabilizer: &mut self.stabilizer,
                    playback: &mut self.playback,
                    pinned_time: &mut self.pinned_time,
                    last_poll_error: &mut self.last_poll_error,
                    selected_workload_id: &mut self.selected_workload_id,
                    inspector_open: &mut self.inspector_open,
                    held_auto_lens: &mut self.held_auto_lens,
                    idle_visibility: &mut self.idle_visibility,
                    cached_workloads: &mut self.cached_workloads,
                    live_workloads: &mut self.live_workloads,
                    last_stabilized_ts: &mut self.last_stabilized_ts,
                },
            );
        }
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

    /// Read-only view of optional scoped task markers attached to the active host.
    #[must_use]
    pub const fn markers(&self) -> &TaskMarkerStore {
        &self.markers
    }

    /// Ingests one validated scoped task marker onto the active host under flood & capacity bounds.
    pub fn ingest_task_marker(&mut self, marker: TaskMarker) -> MarkerIngestStatus {
        self.markers.ingest(marker)
    }

    /// Ingests bounded NDJSON task markers onto the active host, tolerating malformed lines and floods.
    pub fn ingest_task_markers_ndjson(&mut self, raw: &str) -> MarkerIngestSummary {
        self.markers.ingest_ndjson(raw)
    }

    /// Loads optional NDJSON task markers from disk onto the active host with bounded limits.
    ///
    /// # Errors
    /// Returns [`MarkerError`] if the file cannot be opened or exceeds size bounds.
    pub fn load_task_markers_file(
        &mut self,
        path: &Path,
    ) -> Result<MarkerIngestSummary, MarkerError> {
        self.markers.load_ndjson_file(path)
    }

    /// Attaches an optional NDJSON markers file for initial load and bounded live refresh.
    ///
    /// # Errors
    /// Returns [`MarkerError`] if the initial file load fails safety or size checks.
    pub fn attach_markers_file(
        &mut self,
        path: PathBuf,
    ) -> Result<MarkerIngestSummary, MarkerError> {
        self.markers.attach_file(path)
    }

    /// Reloads the attached NDJSON markers file when its length or modification time changed.
    pub fn refresh_markers_file(&mut self) -> bool {
        let before_rev = self.markers.revision();
        let reloaded = self.markers.refresh_attached_file();
        let changed = reloaded || self.markers.revision() != before_rev;
        if changed && self.report_modal == ReportModalState::PreviewLive {
            let _ = self.sync_live_preview_markers();
        }
        changed
    }

    /// Overrides the local directory used by default desktop report export & reopen.
    pub fn set_report_export_dir(&mut self, dir: PathBuf) {
        self.report_export_dir = Some(dir);
    }

    /// Records the provenance source kind stamped on newly built incident reports.
    pub const fn set_report_source_kind(&mut self, source_kind: ReplaySourceKind) {
        self.report_source_kind = source_kind;
    }

    /// Whether the desktop incident-report preview modal is currently open.
    #[must_use]
    pub const fn is_report_modal_open(&self) -> bool {
        self.report_modal.is_open()
    }

    /// Whether this GUI session is a dedicated offline `--open-report` viewer with zero live telemetry.
    #[must_use]
    pub const fn is_offline_report_session(&self) -> bool {
        matches!(self.session_mode, GuiSessionMode::OfflineReportOnly)
    }

    /// Ensures the report modal is visible (preserving `ReopenedOffline` in offline sessions or when already viewing a file).
    pub fn ensure_report_modal_open(&mut self) {
        self.dismiss_panel();
        if !self.report_modal.is_open() {
            if self.session_mode == GuiSessionMode::OfflineReportOnly
                && let Some(doc) = &self.offline_document
            {
                if self.report_preview.is_none() {
                    self.report_preview = Some(doc.clone());
                }
                self.preview_marker_revision = None;
                self.report_modal = ReportModalState::ReopenedOffline;
            } else {
                self.report_modal = ReportModalState::PreviewLive;
            }
        }
    }

    /// Active previewed or offline-reopened incident report, if any.
    #[must_use]
    pub const fn report_preview(&self) -> Option<&IncidentReport> {
        self.report_preview.as_ref()
    }

    /// Whether the currently displayed incident report was reopened offline from a file.
    #[must_use]
    pub const fn is_report_reopened(&self) -> bool {
        self.report_modal.is_reopened()
    }

    /// Most recently exported or reopened local report file path, if any.
    #[must_use]
    pub fn last_exported_report_path(&self) -> Option<&Path> {
        self.last_exported_report_path.as_deref()
    }

    /// Builds a strictly redacted incident report from the active host's retained history and markers.
    ///
    /// Uses an anonymous `host-N` alias by default so raw hostnames, FQDNs, and IPs never leak.
    ///
    /// # Errors
    /// Returns [`ReportError`] if report generation or validation fails.
    pub fn build_active_incident_report(&self) -> Result<IncidentReport, ReportError> {
        let alias = HostAlias::new(format!("host-{}", self.active_host.saturating_add(1)))
            .unwrap_or_else(|_| HostAlias::default_alias());
        let active_slot = self.peers.get(self.active_host);
        let source_kind = active_slot
            .and_then(|slot| slot.source_kind)
            .unwrap_or_else(|| match active_slot.map(|slot| &slot.status) {
                Some(PeerStatus::Connected { .. } | PeerStatus::Reconnecting { .. })
                    if self.report_source_kind == ReplaySourceKind::LocalCollector =>
                {
                    ReplaySourceKind::LiveDaemon
                }
                _ => self.report_source_kind,
            });
        let source_history_capacity_frames = active_slot.and_then(|slot| slot.reported_capacity);
        let advertised_cadence_ms = active_slot.and_then(|slot| slot.reported_tick_ms);
        let baseline_ms = self.pinned_time();
        let target_ms = self
            .playback
            .pinned_timestamp_ms()
            .or_else(|| baseline_ms.and_then(|_| self.active_snapshot().map(|s| s.timestamp_ms)));
        let options = ReportBuildOptions {
            host_alias: alias,
            requested_lens: self.lenses.base_lens(self.lens),
            target_ms,
            baseline_ms,
            source_kind,
            history_capacity_frames: self.history.capacity(),
            source_history_capacity_frames,
            advertised_cadence_ms,
            custom_thresholds_active: self.lenses.uses_custom_thresholds(self.lens),
            ..ReportBuildOptions::default()
        };
        IncidentReport::from_history(&self.history, Some(&self.markers), options)
    }

    /// Opens the desktop redacted incident report preview modal without mutating live buffers.
    pub fn open_report_preview(&mut self) {
        let _ = self.markers.refresh_attached_file();
        self.end_scrubbing();
        self.close_palette();
        self.dismiss_panel();
        self.report_scroll = 0;
        if self.session_mode == GuiSessionMode::OfflineReportOnly
            && let Some(doc) = &self.offline_document
        {
            self.report_preview = Some(doc.clone());
            self.preview_marker_revision = None;
            self.report_modal = ReportModalState::ReopenedOffline;
            self.report_status = Some(String::from(
                "Offline report (read-only · original host not required)",
            ));
            return;
        }
        self.report_modal = ReportModalState::PreviewLive;
        self.refresh_live_report_preview();
    }

    fn refresh_live_report_preview(&mut self) {
        match self.build_active_incident_report() {
            Ok(report) => {
                self.report_preview = Some(report);
                self.preview_marker_revision = Some(self.markers.revision());
                self.report_status = Some(String::from(
                    "Strict redaction active · local only · zero automatic upload",
                ));
            }
            Err(err) => {
                self.report_preview = None;
                self.preview_marker_revision = None;
                self.report_status = Some(format!("Unable to build report: {err}"));
            }
        }
    }

    /// Closes the desktop redacted incident report preview modal while preserving offline documents.
    pub fn close_report_preview(&mut self) {
        self.report_modal = ReportModalState::Closed;
        if self.session_mode != GuiSessionMode::OfflineReportOnly {
            self.report_preview = None;
            self.preview_marker_revision = None;
        }
        self.report_scroll = 0;
        self.report_status = None;
    }

    fn sync_live_preview_markers(&mut self) -> Result<(), ReportError> {
        if let Some(existing) = self.report_preview.as_mut() {
            match existing.refresh_markers(&self.markers) {
                Ok(()) => {
                    self.preview_marker_revision = Some(self.markers.revision());
                    Ok(())
                }
                Err(err) => {
                    self.report_preview = None;
                    self.preview_marker_revision = None;
                    self.report_status = Some(format!("Unable to refresh report markers: {err}"));
                    Err(err)
                }
            }
        } else {
            let rebuilt = match self.build_active_incident_report() {
                Ok(report) => report,
                Err(err) => {
                    self.report_preview = None;
                    self.preview_marker_revision = None;
                    self.report_status = Some(format!("Unable to build report: {err}"));
                    return Err(err);
                }
            };
            self.report_preview = Some(rebuilt);
            self.preview_marker_revision = Some(self.markers.revision());
            Ok(())
        }
    }

    /// Returns the currently previewed or offline-loaded report, or builds a fresh redacted one.
    ///
    /// Offline-only sessions always prioritize their loaded offline document. Live previews refresh
    /// marker redaction in place before copy or export whenever the attached marker file changed or
    /// overflowed, keeping the frozen telemetry window intact.
    ///
    /// # Errors
    /// Returns [`ReportError`] if no report is loaded and fresh generation fails.
    pub fn active_or_built_report(&mut self) -> Result<IncidentReport, ReportError> {
        if self.session_mode == GuiSessionMode::OfflineReportOnly
            && let Some(doc) = &self.offline_document
        {
            self.report_preview = Some(doc.clone());
            self.preview_marker_revision = None;
            self.report_modal = ReportModalState::ReopenedOffline;
            return Ok(doc.clone());
        }
        if self.report_modal == ReportModalState::ReopenedOffline
            && let Some(existing) = &self.report_preview
        {
            return Ok(existing.clone());
        }
        if self.report_modal == ReportModalState::PreviewLive {
            let _ = self.markers.refresh_attached_file();
            if self.preview_marker_revision != Some(self.markers.revision()) {
                self.sync_live_preview_markers()?;
            }
            if let Some(existing) = &self.report_preview {
                return Ok(existing.clone());
            }
        }
        let _ = self.markers.refresh_attached_file();
        let report = self.build_active_incident_report()?;
        self.report_preview = Some(report.clone());
        self.preview_marker_revision = Some(self.markers.revision());
        self.report_modal = ReportModalState::PreviewLive;
        Ok(report)
    }

    /// Computes a collision-free neutral local JSON export path independent of host aliases.
    #[must_use]
    pub fn default_report_export_path(&self, report: &IncidentReport) -> PathBuf {
        let dir = self
            .report_export_dir
            .clone()
            .unwrap_or_else(default_reports_dir);
        neutral_report_export_path(&dir, report)
    }

    /// Exports the active redacted incident report atomically to `path` (local only, never uploaded).
    ///
    /// # Errors
    /// Returns [`ReportError`] if report generation, validation, symlink checks, or file writes fail.
    pub fn export_active_report_to(&mut self, path: &Path) -> Result<usize, ReportError> {
        let report = self.active_or_built_report()?;
        let bytes = save_incident_report_file(path, &report)?;
        self.last_exported_report_path = Some(path.to_path_buf());
        self.ensure_report_modal_open();
        self.report_status = Some(format!("Exported {bytes} bytes locally (no upload)"));
        Ok(bytes)
    }

    /// Exports the active redacted incident report to the local reports directory.
    ///
    /// # Errors
    /// Returns [`ReportError`] if generation or local file export fails.
    pub fn export_active_report_default(&mut self) -> Result<PathBuf, ReportError> {
        let report = self.active_or_built_report()?;
        let dir = self
            .report_export_dir
            .clone()
            .unwrap_or_else(default_reports_dir);
        let (path, bytes) = save_incident_report_unique_in_dir(&dir, &report)?;
        self.last_exported_report_path = Some(path.clone());
        self.ensure_report_modal_open();
        self.report_status = Some(format!("Exported {bytes} bytes locally (no upload)"));
        Ok(path)
    }

    /// Opens a dedicated offline `--open-report` session preserving the loaded report across modal toggles.
    ///
    /// # Errors
    /// Returns [`ReportError`] if the file fails safety, size, or strict schema validation.
    pub fn open_offline_report_session(&mut self, path: &Path) -> Result<(), ReportError> {
        self.reopen_report_from_file(path)?;
        self.session_mode = GuiSessionMode::OfflineReportOnly;
        Ok(())
    }

    /// Reopens a saved incident report offline without mutating live host buffers or telemetry.
    ///
    /// # Errors
    /// Returns [`ReportError`] if the file cannot be read, exceeds 512 KiB, or fails validation.
    pub fn reopen_report_from_file(&mut self, path: &Path) -> Result<(), ReportError> {
        let report = load_incident_report_file(path)?;
        self.end_scrubbing();
        self.close_palette();
        self.offline_document = Some(report.clone());
        self.report_preview = Some(report);
        self.preview_marker_revision = None;
        self.report_modal = ReportModalState::ReopenedOffline;
        self.report_scroll = 0;
        self.last_exported_report_path = Some(path.to_path_buf());
        self.report_status = Some(String::from(
            "Reopened offline report (read-only · original host not required)",
        ));
        Ok(())
    }

    /// Reopens the most recently exported local report file (or latest file in the reports dir).
    ///
    /// # Errors
    /// Returns [`ReportError`] if no saved report exists or validation fails.
    pub fn reopen_last_exported_report(&mut self) -> Result<PathBuf, ReportError> {
        let target = if let Some(explicit) = self.last_exported_report_path.clone() {
            Some(explicit)
        } else {
            let dir = self
                .report_export_dir
                .clone()
                .unwrap_or_else(default_reports_dir);
            find_latest_report_in_dir(&dir)
        };
        let Some(path) = target else {
            self.ensure_report_modal_open();
            self.report_status = Some(String::from(
                "No saved incident report found locally yet; press x to export one first",
            ));
            return Err(ReportError::Io(String::from(
                "no saved incident report found",
            )));
        };
        if let Err(err) = self.reopen_report_from_file(&path) {
            self.ensure_report_modal_open();
            self.report_status = Some(format!("Reopen failed: {err}"));
            return Err(err);
        }
        Ok(path)
    }

    /// Moves the report preview line scroll offset within valid line bounds.
    pub fn move_report_scroll(&mut self, delta: isize) {
        let max_line = self
            .report_preview
            .as_ref()
            .map_or(0, |report| report.render_text_summary().lines().count())
            .saturating_sub(1);
        self.report_scroll = self
            .report_scroll
            .saturating_add_signed(delta)
            .min(max_line);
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
                    .frames()
                    .any(|frame| ev.subsystems_for_frame(frame).has_non_healthy())
            },
        )
    }

    fn custom_threshold_evaluation(&self) -> Option<EvaluatedView> {
        self.active_evaluation()
            .filter(EvaluatedView::has_custom_thresholds)
    }

    /// Whether an active investigation (open inspector or pinned baseline)
    /// should hold automatic `Auto` lens switches until a navigation boundary.
    #[must_use]
    pub const fn is_inspecting(&self) -> bool {
        self.inspector_open || self.pinned_time.is_some()
    }

    const fn committed_lens(&self) -> usize {
        match self.panel {
            Some(Panel::Lenses { original, .. }) => original,
            _ => self.lens,
        }
    }

    const fn is_previewing_lens(&self) -> bool {
        matches!(self.panel, Some(Panel::Lenses { original, .. }) if original != self.lens)
    }

    /// Resolved lens held during active inspection when `Auto` is selected, or `None`.
    #[must_use]
    pub fn active_auto_hold(&self) -> Option<usize> {
        (self.is_inspecting() && self.lenses.label(self.lens) == Lens::Auto.label())
            .then_some(self.held_auto_lens)
            .flatten()
    }

    /// Resolved lens held for the committed `Auto` lens during active inspection, or `None`.
    #[must_use]
    pub fn committed_auto_hold(&self) -> Option<usize> {
        (self.is_inspecting() && self.lenses.label(self.committed_lens()) == Lens::Auto.label())
            .then_some(self.held_auto_lens)
            .flatten()
    }

    pub(super) fn sync_auto_hold(&mut self) {
        let committed = self.committed_lens();
        if self.lenses.label(committed) != Lens::Auto.label() {
            self.held_auto_lens = None;
        } else if !self.is_inspecting() || self.held_auto_lens.is_none() {
            self.held_auto_lens = Some(self.lenses.resolved_live(committed, &self.history));
        }
    }

    fn reproject_live_workloads(&mut self) {
        let committed = self.committed_lens();
        if let Some(snap) = self.history.latest()
            && self.last_stabilized_ts == Some(snap.timestamp_ms)
        {
            let ev = self
                .lenses
                .evaluate_live_with_hold(committed, &self.history, self.committed_auto_hold())
                .unwrap_or_else(|| self.lenses.evaluate(committed, snap));
            self.live_workloads =
                self.stabilizer
                    .reproject(ev.groups(snap), ev.pressure_context, ev.sort);
            if !self.is_scrubbed() && !self.is_previewing_lens() {
                self.cached_workloads.clone_from(&self.live_workloads);
            }
        }
    }

    pub(super) fn release_auto_hold_if_done(&mut self) {
        let prev = self.held_auto_lens;
        self.sync_auto_hold();
        if prev != self.held_auto_lens && !self.is_scrubbed() {
            self.reproject_live_workloads();
        }
    }

    fn active_evaluation(&self) -> Option<EvaluatedView> {
        if self.is_scrubbed() {
            self.active_snapshot()
                .map(|snap| self.lenses.evaluate(self.lens, &snap))
        } else {
            self.lenses
                .evaluate_live_with_hold(self.lens, &self.history, self.active_auto_hold())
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
                    if let Some(last_ts) = frames.last().map(|s| s.timestamp_ms)
                        && let Some(slot) = self.peers.get_mut(host_idx)
                    {
                        slot.clock_skew.seed_backfill(last_ts, epoch_ms_now());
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
                    if let Some(slot) = self.peers.get_mut(host_idx) {
                        slot.clock_skew
                            .observe_live_tick(snapshot.timestamp_ms, epoch_ms_now());
                    }
                    self.set_peer_status(host_idx, status);
                    if let Some(scrubbed) = self.ingest_peer_snapshot(host_idx, *snapshot) {
                        active_dirty_scrubbed = Some(scrubbed);
                    }
                }
                PeerUpdate::Status { host_idx, status } => {
                    self.set_peer_status(host_idx, status);
                }
                PeerUpdate::Provenance {
                    host_idx,
                    source_kind,
                    history_capacity,
                    tick_ms,
                } => {
                    if let Some(slot) = self.peers.get_mut(host_idx) {
                        slot.source_kind = Some(source_kind);
                        slot.reported_capacity = history_capacity;
                        slot.reported_tick_ms = tick_ms;
                    }
                }
                PeerUpdate::StaleGap { host_idx, gap } => {
                    if let Some(slot) = self.peers.get_mut(host_idx) {
                        if slot.stale_gaps.len() >= 64 {
                            let _ = slot.stale_gaps.remove(0);
                        }
                        slot.stale_gaps.push(gap);
                    }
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
        self.sync_auto_hold();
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
            self.sync_auto_hold();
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
        let is_connected = matches!(status, PeerStatus::Connected { .. });
        let err_msg = match &status {
            PeerStatus::Reconnecting { last_error } => last_error.clone(),
            _ => None,
        };
        if let Some(slot) = self.peers.get_mut(host_idx) {
            slot.status = status;
            if host_idx == self.active_host {
                self.last_poll_error = err_msg;
                if is_connected
                    && self
                        .reconnecting_notice_origin
                        .as_ref()
                        .is_some_and(|origin| origin == &slot.origin)
                {
                    if self
                        .host_notice
                        .as_deref()
                        .is_some_and(|notice| notice.ends_with("endpoints changed; reconnecting"))
                    {
                        self.host_notice = None;
                    }
                    self.reconnecting_notice_origin = None;
                }
            } else {
                slot.last_poll_error = err_msg;
            }
        }
    }

    /// Explicit reconnect/wake stale-gap markers recorded for the active host (`#24`).
    #[must_use]
    pub fn active_stale_gaps(&self) -> &[StaleGapMarker] {
        match self.peers.get(self.active_host) {
            Some(slot) => &slot.stale_gaps,
            None => &[],
        }
    }

    /// Switches focused host in O(1), keeping each host's ring buffer, cursor, and selection intact.
    pub fn select_host(&mut self, next_idx: usize) {
        if next_idx >= self.peers.len() || next_idx == self.active_host {
            return;
        }
        if !self
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid hosts.json"))
        {
            self.host_notice = None;
        }
        self.handoff_notice = None;
        self.reconnecting_notice_origin = None;
        self.dismiss_panel();
        self.undo_lens = None;
        // Release outgoing slot's hover-freeze flag so it never lingers off-screen.
        self.stabilizer.set_hover_frozen(false);
        let prev_idx = self.active_host;
        self.swap_active_with_slot(prev_idx);
        self.swap_active_with_slot(next_idx);
        self.active_host = next_idx;
        self.lens = self.peers.get(next_idx).map_or(0, |peer| peer.chosen_lens);
        self.sync_auto_hold();
        self.scrub_state = ScrubState::Idle;
        if self.report_modal == ReportModalState::PreviewLive {
            self.refresh_live_report_preview();
        }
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

    /// Newest cached sample for the peer at `host_idx`, used to seed diagnostics.
    #[must_use]
    pub fn latest_snapshot_for_host(&self, host_idx: usize) -> Option<&SystemSnapshot> {
        if host_idx == self.active_host {
            self.history.latest()
        } else {
            self.peers.get(host_idx)?.history.latest()
        }
    }

    /// Configured routes for the peer at `host_idx` (empty when unknown).
    #[must_use]
    pub fn peer_endpoints(&self, host_idx: usize) -> &[Endpoint] {
        self.peers
            .get(host_idx)
            .map_or(&[], |slot| slot.endpoints.as_slice())
    }

    /// Active peer slot's stable [`PeerOrigin`], if available.
    #[must_use]
    pub fn active_peer_origin(&self) -> Option<&PeerOrigin> {
        self.peers.get(self.active_host).map(|slot| &slot.origin)
    }

    /// Selects a peer by stable [`PeerOrigin`], avoiding silent retargeting across live reorders
    /// or removals. Returns `false` and surfaces a notice if the host was removed.
    pub fn select_host_by_origin(&mut self, origin: &PeerOrigin) -> bool {
        if let Some(idx) = self.peers.iter().position(|slot| &slot.origin == origin) {
            self.select_host(idx);
            true
        } else {
            self.host_notice = Some(String::from("Selected host is no longer available"));
            false
        }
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
        if matches!(self.panel, Some(Panel::Lenses { .. })) {
            self.lens = lens;
            let scrubbed = self.is_scrubbed();
            self.recompute_workloads(scrubbed);
            return;
        }
        if !self
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json"))
        {
            self.lens_notice = None;
        }
        self.undo_lens = Some(self.lens);
        self.lens = lens;
        self.commit_live_lens(lens);
        let scrubbed = self.is_scrubbed();
        self.recompute_workloads(scrubbed);
    }

    pub(super) fn commit_live_lens(&mut self, lens: usize) {
        if let Some(peer) = self.peers.get_mut(self.active_host) {
            peer.chosen_lens = lens;
        }
        self.sync_auto_hold();
        self.reproject_live_workloads();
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
        let Some(target_ts) = self
            .history
            .frame(target_idx)
            .map(baro_core::history::HistoryFrameRef::timestamp_ms)
        else {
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
        let Some(frame) = self.history.frame(next) else {
            return;
        };
        let target_ts = frame.timestamp_ms();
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
                    .find_peak_spike_index_by_frame(|frame| ev.subsystems_for_frame(frame).worst())
            },
        );
        let Some(peak_idx) = peak_idx else {
            return;
        };
        if let Some(frame) = self.history.frame(peak_idx) {
            self.playback = PlaybackMode::Scrubbed {
                timestamp_ms: frame.timestamp_ms(),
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
        self.sync_auto_hold();
        self.reproject_live_workloads();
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
                return;
            }
            let len = visible_ids.len();
            let next = self
                .selected_workload_id
                .as_deref()
                .and_then(|id| visible_ids.iter().position(|&vid| vid == id))
                .map_or(0, |cur| {
                    cur.saturating_add_signed(delta).min(len.saturating_sub(1))
                });
            visible_ids.get(next).map(|&id| id.to_owned())
        };
        self.selected_workload_id = next_id;
    }

    /// Toggles the Detail Inspector drawer using the currently selected (or first) workload.
    pub fn toggle_inspector(&mut self) {
        if self.inspector_open {
            self.inspector_open = false;
            self.release_auto_hold_if_done();
            return;
        }
        if self.selected_workload_id.is_none()
            && let Some(first) = self.cached_workloads.first()
        {
            self.selected_workload_id = Some(first.group.id.clone());
        }
        if self.selected_workload_id.is_some() {
            self.inspector_open = true;
            self.sync_auto_hold();
        }
    }

    /// Opens the Command Palette modal and resets the search filter.
    pub fn open_palette(&mut self) {
        self.end_scrubbing();
        self.palette_open = true;
        self.palette_query.clear();
        self.palette_selected = 0;
        self.palette_selection_state = PaletteSelectionState::Valid;
    }

    /// Closes the Command Palette modal.
    pub fn close_palette(&mut self) {
        self.palette_open = false;
        self.palette_query.clear();
        self.palette_selected = 0;
        self.palette_selection_state = PaletteSelectionState::Valid;
    }

    /// Replaces the Command Palette query string (capped at 64 chars) and clamps selection.
    pub fn set_palette_query(&mut self, query: String) {
        self.palette_selection_state = PaletteSelectionState::Valid;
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
        self.palette_selection_state = PaletteSelectionState::Valid;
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

    /// Resolves the highlighted Command Palette entry without executing it, preserving the
    /// removed-host safety guard for both keyboard `Enter` and programmatic execution.
    pub fn resolve_selected_palette_action(&mut self) -> PaletteEnterOutcome {
        if self.palette_selection_state == PaletteSelectionState::RemovedHost {
            self.host_notice = Some(String::from(
                "Highlighted host was removed; pick another host",
            ));
            return PaletteEnterOutcome::RemovedHostBlocked;
        }
        let filtered = self.filtered_palette_commands();
        let idx = self.palette_selected.min(filtered.len().saturating_sub(1));
        filtered
            .get(idx)
            .map_or(PaletteEnterOutcome::CloseEmpty, |entry| {
                PaletteEnterOutcome::Execute(entry.action)
            })
    }

    /// Executes the highlighted Command Palette entry and closes the palette, returning its [`GuiAction`].
    pub fn execute_selected_palette_command(&mut self) -> Option<GuiAction> {
        let action = match self.resolve_selected_palette_action() {
            PaletteEnterOutcome::Execute(action) => action,
            PaletteEnterOutcome::CloseEmpty => {
                self.close_palette();
                return None;
            }
            PaletteEnterOutcome::RemovedHostBlocked => return None,
        };
        self.close_palette();
        if !matches!(
            action,
            GuiAction::OpenReportPreview
                | GuiAction::CloseReportPreview
                | GuiAction::CopyReportJson
                | GuiAction::CopyReportSummary
                | GuiAction::ExportReport
                | GuiAction::ReopenReport
        ) {
            self.close_report_preview();
        }
        self.apply_action(action);
        Some(action)
    }

    /// Dispatches a typed [`GuiAction`].
    pub fn apply_action(&mut self, action: GuiAction) {
        match action {
            GuiAction::PinSample => self.pin_sample(),
            GuiAction::CompareSample => {
                self.close_report_preview();
                self.compare_selected();
            }
            GuiAction::ComparePeak => {
                self.close_report_preview();
                self.compare_peak();
            }
            GuiAction::UndoLens => {
                if let Some(index) = self.undo_lens.take() {
                    self.set_lens(index);
                    self.undo_lens = None;
                }
            }
            GuiAction::PreviewLenses => {
                self.close_report_preview();
                self.panel = Some(Panel::Lenses {
                    original: self.lens,
                    undo: self.undo_lens,
                });
            }
            GuiAction::About => {
                self.close_report_preview();
                self.panel = Some(Panel::About);
            }
            GuiAction::Guide => {
                self.close_report_preview();
                self.panel = Some(Panel::Guide);
            }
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
            GuiAction::CloseInspector => {
                self.inspector_open = false;
                self.release_auto_hold_if_done();
            }
            GuiAction::TogglePalette => {
                if self.palette_open {
                    self.close_palette();
                } else {
                    self.open_palette();
                }
            }
            GuiAction::ToggleHudOverlay
            | GuiAction::ToggleQuickGlance
            | GuiAction::OpenSettings
            | GuiAction::OpenPreferences
            | GuiAction::OpenManageLenses
            | GuiAction::OpenManageHosts
            | GuiAction::OpenSettingsBackup
            | GuiAction::DiagnoseHost
            | GuiAction::ToggleFleetOverview
            | GuiAction::ToggleSizing
            | GuiAction::ToggleMcpAccess
            | GuiAction::CopyReportJson
            | GuiAction::CopyReportSummary => {}
            GuiAction::CycleHudCorner => self.hud_corner = self.hud_corner.cycle(),
            GuiAction::CycleTrayReadout => self.tray_readout = self.tray_readout.cycle(),
            GuiAction::ToggleShowAllIdle => self.idle_visibility = self.idle_visibility.toggle(),
            GuiAction::OpenReportPreview => self.open_report_preview(),
            GuiAction::CloseReportPreview => self.close_report_preview(),
            GuiAction::ExportReport => {
                if let Err(err) = self.export_active_report_default() {
                    self.ensure_report_modal_open();
                    self.report_status = Some(format!("Export failed: {err}"));
                }
            }
            GuiAction::ReopenReport => {
                let _ = self.reopen_last_exported_report();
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

    /// Effective workspace opacity computed from precomputed peer summaries and active lens alerts.
    #[must_use]
    pub fn effective_opacity_for(&self, peers: &[GuiPeerSummary]) -> f32 {
        let active_health = self
            .active_evaluation()
            .map_or(HealthState::Healthy, |ev| ev.health);
        let worst = Self::worst_peer_health_for(peers).max(active_health);
        GuiPalette::inactive_opacity(self.is_window_active(), worst)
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

    /// Resolves a live peer [`PeerOrigin`] matching a stable `PeerOrigin::preference_key`.
    #[must_use]
    pub fn peer_origin_by_key(&self, origin_key: &str) -> Option<PeerOrigin> {
        self.peers
            .iter()
            .find(|slot| slot.origin.preference_key() == origin_key)
            .map(|slot| slot.origin.clone())
    }

    /// Builds a deterministic `baro.fleet.v1` snapshot at explicit epoch milliseconds `now_ms`.
    #[must_use]
    pub fn fleet_snapshot_at(
        &self,
        now_ms: u64,
        sort: FleetSort,
        filter: &str,
        demo_mode: bool,
    ) -> FleetSnapshot {
        let inputs: Vec<LivePeerFleetInput<'_>> = self
            .peers
            .iter()
            .enumerate()
            .map(|(host_idx, slot)| {
                let hist = if host_idx == self.active_host {
                    &self.history
                } else {
                    &slot.history
                };
                LivePeerFleetInput {
                    origin: &slot.origin,
                    label: &slot.label,
                    endpoints: &slot.endpoints,
                    status: &slot.status,
                    primary_transport: Endpoint::primary_transport(&slot.endpoints),
                    latest_snapshot: hist.latest(),
                    history_frames: hist.len(),
                    reported_tick_ms: slot.reported_tick_ms,
                    clock_offset_ms: slot.clock_skew.offset_ms(),
                }
            })
            .collect();
        let inactive_reg = (!demo_mode).then_some(&self.host_registry);
        build_live_fleet_snapshot(&inputs, inactive_reg, now_ms, sort, filter)
    }

    /// Builds a live `baro.fleet.v1` snapshot using the current wall-clock UTC timestamp.
    #[must_use]
    pub fn fleet_snapshot(&self, sort: FleetSort, filter: &str, demo_mode: bool) -> FleetSnapshot {
        self.fleet_snapshot_at(baro_core::fleet::epoch_ms_now(), sort, filter, demo_mode)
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
                // Host-level ambient health stays decoupled from per-lens presentation thresholds
                // so an Auto switch or lens choice never flips a peer's sidebar/tray health verdict.
                let health = latest.map_or(HealthState::Healthy, |snap| {
                    baro_core::lens::evaluate(snap, Lens::General).health
                });
                GuiPeerSummary {
                    host_idx,
                    label: slot.label.clone(),
                    origin: slot.origin.clone(),
                    status: slot.status.clone(),
                    primary_transport: Endpoint::primary_transport(&slot.endpoints),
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
            Some(&self.markers),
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
        self.history
            .active_index_for(self.playback.pinned_timestamp_ms())
    }

    fn active_snapshot(&self) -> Option<std::borrow::Cow<'_, SystemSnapshot>> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    pub(super) fn recompute_workloads(&mut self, scrubbed: bool) {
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
        let Some(snap_ts) = self.active_snapshot().map(|s| s.timestamp_ms) else {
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
        let committed_lens = self.committed_lens();
        let previewing = self.is_previewing_lens();

        if scrubbed {
            if let Some(snap) = self.active_snapshot() {
                let ev = self
                    .active_evaluation()
                    .unwrap_or_else(|| self.lenses.evaluate(self.lens, &snap));
                self.cached_workloads =
                    classify_historical_sorted(ev.groups(&snap), ev.pressure_context, ev.sort);
            }
        } else {
            if self.last_stabilized_ts != Some(snap_ts)
                && let Some(snap) = self.active_snapshot()
            {
                let live_ev = self
                    .lenses
                    .evaluate_live_with_hold(
                        committed_lens,
                        &self.history,
                        self.committed_auto_hold(),
                    )
                    .unwrap_or_else(|| self.lenses.evaluate(committed_lens, &snap));
                let live_groups = live_ev.groups(&snap);
                self.live_workloads = self.stabilizer.update_sorted(
                    live_groups,
                    live_ev.pressure_context,
                    live_ev.sort,
                );
                self.last_stabilized_ts = Some(snap_ts);
            }
            if previewing && let Some(snap) = self.active_snapshot() {
                let preview_ev = self
                    .lenses
                    .evaluate_live_with_hold(self.lens, &self.history, self.active_auto_hold())
                    .unwrap_or_else(|| self.lenses.evaluate(self.lens, &snap));
                let mut preview_stab = self.stabilizer.clone();
                self.cached_workloads = preview_stab.reproject(
                    preview_ev.groups(&snap),
                    preview_ev.pressure_context,
                    preview_ev.sort,
                );
            } else {
                self.cached_workloads.clone_from(&self.live_workloads);
            }
        }

        if self.selected_workload_id.is_none() {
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
    markers: &'a mut TaskMarkerStore,
    ribbon_frames: &'a mut VecDeque<RibbonFrameSummary>,
    ribbon_viewport: &'a mut Option<RibbonViewport>,
    spike_count: &'a mut usize,
    stabilizer: &'a mut WorkloadStabilizer,
    playback: &'a mut PlaybackMode,
    pinned_time: &'a mut Option<investigation::ComparisonPin>,
    last_poll_error: &'a mut Option<String>,
    selected_workload_id: &'a mut Option<String>,
    inspector_open: &'a mut bool,
    held_auto_lens: &'a mut Option<usize>,
    idle_visibility: &'a mut IdleWorkloadsVisibility,
    cached_workloads: &'a mut Vec<StabilizedWorkload>,
    live_workloads: &'a mut Vec<StabilizedWorkload>,
    last_stabilized_ts: &'a mut Option<u64>,
}

fn swap_slot(slot: &mut PeerSlot, active: &mut ActiveMut<'_>) {
    mem::swap(active.history, &mut slot.history);
    mem::swap(active.markers, &mut slot.markers);
    mem::swap(active.ribbon_frames, &mut slot.ribbon_frames);
    mem::swap(active.ribbon_viewport, &mut slot.ribbon_viewport);
    mem::swap(active.spike_count, &mut slot.spike_count);
    mem::swap(active.stabilizer, &mut slot.stabilizer);
    mem::swap(active.playback, &mut slot.playback);
    mem::swap(active.pinned_time, &mut slot.pinned_time);
    mem::swap(active.last_poll_error, &mut slot.last_poll_error);
    mem::swap(active.selected_workload_id, &mut slot.selected_workload_id);
    mem::swap(active.inspector_open, &mut slot.inspector_open);
    mem::swap(active.held_auto_lens, &mut slot.held_auto_lens);
    mem::swap(active.idle_visibility, &mut slot.idle_visibility);
    mem::swap(active.cached_workloads, &mut slot.cached_workloads);
    mem::swap(active.live_workloads, &mut slot.live_workloads);
    mem::swap(active.last_stabilized_ts, &mut slot.last_stabilized_ts);
}
