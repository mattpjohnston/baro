mod dashboard;
mod diagnostics;
mod investigation;
mod management;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use baro_core::collector::Collector as _;
use baro_core::handoff::{
    DebugHandoffState, DebugStateSnapshot, DebugStreamSummary, HandoffRequest, ShutdownPhase,
    ShutdownReason, ShutdownReport, evaluate_window_close_shutdown, summarize_debug_streams,
};
use baro_core::hosts::HostRegistry;
use baro_core::lens::{EvaluatedView, evaluate_frame_health, evaluate_gpu_health};
use baro_core::markers::MarkerKind;
use baro_core::presentation::{history_span, network_rate, power_label, short_directory};
use baro_core::profiles::{LensBook, Metric};
use baro_core::report::baseline_label;
use baro_core::sim::SimCollector;
use baro_core::types::{
    AttentionBucket, GpuMetrics, HealthState, HostId, SystemSnapshot, format_event_count,
    format_rate, format_uptime,
};
use baro_core::workloads::{ProcessEntry, StabilizedWorkload};
use barod::client::{LiveSessionConfig, MultiHostManager};
use barod::preferences::ClientPreferencesTarget;
use gpui::{
    BorderStyle, Bounds, ClipboardItem, Context, Corners, Div, Edges, FocusHandle, Focusable,
    FontFeatures, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, PathBuilder,
    Pixels, Render, ScrollHandle, SharedString, Stateful, Subscription, Task, Window,
    WindowAppearance, WindowBackgroundAppearance, WindowHandle, WindowId, canvas, div, point,
    prelude::*, px, quad, rems, size, transparent_black,
};

use crate::actions::{
    CloseWindow, CycleHudCorner, CycleTrayReadout, GuiAction, ToggleHudOverlay, ToggleQuickGlance,
    WorkspaceKeyOutcome, lens_shortcut, map_workspace_key,
};
use crate::backup_modal::{BackupModal, render_backup_modal};
use crate::diagnostics_modal::{
    DiagnosticsModal, render_diagnostics_modal, unavailable_metric_for_reading,
};
use crate::fleet_view::{FleetGuiOutcome, FleetOverviewModal, render_fleet_modal};
use crate::handoff::{
    DebugWindowMetrics, GuiDebugStateConfig, apply_handoff_to_gui_state, build_gui_debug_state,
    emit_gui_debug_state,
};
use crate::hud::{
    HudCorner, HudOpenResolution, HudOverlayConfig, HudOverlayView, OverlayBackendKind,
    OverlayClickThrough, OverlayDisplayServer, OverlayWindowPlan, build_hud_readout,
    build_overlay_window_plan_avoiding, detect_display_server, in_window_hud_rect, render_hud_card,
    resolve_hud_open_outcome,
};
use crate::mcp_modal::{McpModalState, render_mcp_modal};
use crate::personalize::{
    AppearanceChoice, CliPreferenceOverrides, ClientPreferences, ClientPreferencesInit,
    CursorEffect, CursorTrail, DarkTheme, LightTheme, MotionStyle, OpenPreferences,
    Personalization, PersonalizationMask, TrailFrame, Transition, resolve_appearance,
};
pub use crate::prefs_worker::GuiPrefsFlushOutcome;
use crate::prefs_worker::{
    GuiPrefsEvent, GuiPrefsWorker, PendingReloadDelta, PendingSaveRequest, PrefsEventQueue,
    ReloadRequest,
};
use crate::quick_glance::{
    QuickGlanceTarget, QuickGlanceView, QuickGlanceWindowPlan,
    build_quick_glance_window_plan_avoiding,
};
use crate::report_modal::{ReportModalInput, render_report_modal};
use crate::ribbon::{RibbonMarkerTick, RibbonSample, RibbonSnapshot, RibbonTrackData};
use crate::settings::{
    SettingsBackend, SettingsBusy, SettingsConfirm, SettingsEditor, SettingsField, SettingsNotice,
    SimulatedBackend,
};
use crate::sizing_modal::{SizingModalState, render_sizing_modal};
use crate::state::{
    ActiveGuiView, COLLAPSED_IDLE_WORKLOAD_LIMIT, GuiPeerSummary, GuiState,
    INSPECTOR_PROCESS_TREE_LIMIT, VisibleWorkloads, select_visible_workloads,
};
use crate::theme::{
    Density, DensityMetrics, GuiPalette, GuiThemeMode, PlatformChrome, SystemAppearance,
};
use crate::tray::TrayAnchorPoint;

/// Poll interval while waiting for the first live backfill frame.
pub const LIVE_CONNECTING_POLL_MS: u64 = 100;
/// Poll interval when the main workspace is focused or a floating overlay/Quick-Glance is visible.
pub const LIVE_ACTIVE_POLL_MS: u64 = 250;
/// Poll interval when the main window is open but unfocused (no floating overlay visible).
pub const LIVE_INACTIVE_POLL_MS: u64 = 500;
/// Poll interval when closed to the OS tray with no visible windows (matches 1 Hz daemon cadence).
pub const LIVE_TRAY_ONLY_POLL_MS: u64 = 1_000;
const MIN_DEMO_POLL_MS: u64 = 50;
const MAX_DEMO_POLL_MS: u64 = 5_000;
const MONITOR_WIDTH_PX: f32 = 668.0;
const QUICK_GLANCE_BLUR_DEBOUNCE_MS: u64 = 250;

/// Visibility state of the main workspace window for adaptive live polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveWindowVisibility {
    Active,
    Inactive,
    ClosedInTray,
}

/// Pure poll-cadence selector for live telemetry streams.
#[must_use]
pub const fn compute_live_poll_delay(
    awaiting_initial_frame: bool,
    visibility: LiveWindowVisibility,
    overlay_or_popover_open: bool,
) -> Duration {
    if !overlay_or_popover_open && matches!(visibility, LiveWindowVisibility::ClosedInTray) {
        return Duration::from_millis(LIVE_TRAY_ONLY_POLL_MS);
    }
    if awaiting_initial_frame {
        return Duration::from_millis(LIVE_CONNECTING_POLL_MS);
    }
    if overlay_or_popover_open {
        return Duration::from_millis(LIVE_ACTIVE_POLL_MS);
    }
    match visibility {
        LiveWindowVisibility::Active => Duration::from_millis(LIVE_ACTIVE_POLL_MS),
        LiveWindowVisibility::Inactive => Duration::from_millis(LIVE_INACTIVE_POLL_MS),
        LiveWindowVisibility::ClosedInTray => Duration::from_millis(LIVE_TRAY_ONLY_POLL_MS),
    }
}

/// Pure poll-cadence selector for simulated demo streams.
#[must_use]
pub fn compute_demo_poll_delay(tick_ms: u64, elapsed: Duration) -> Duration {
    let target = Duration::from_millis(tick_ms.max(MIN_DEMO_POLL_MS));
    target.saturating_sub(elapsed).clamp(
        Duration::from_millis(MIN_DEMO_POLL_MS),
        Duration::from_millis(MAX_DEMO_POLL_MS),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewportHeight {
    Regular,
    Short,
}

#[derive(Clone, Copy)]
struct UiFrameStyle {
    chrome: PlatformChrome,
    metrics: DensityMetrics,
    opacity: f32,
    is_fullscreen: bool,
    accessibility: bool,
    viewport_height: ViewportHeight,
    root_focused: bool,
}

impl UiFrameStyle {
    const fn is_short_viewport(self) -> bool {
        matches!(self.viewport_height, ViewportHeight::Short)
    }
}

pub(crate) const SANS_FONT: &str = "Geist";
pub(crate) const MONO_FONT: &str = "Paper Mono";

/// Backing telemetry stream powering [`BaroGuiView`].
pub enum TelemetrySource {
    /// Live background daemon + peer streams managed by `barod::client`.
    LiveMulti(MultiHostManager),
    /// Simulated multi-host fleet (`mbp-m4`, `linux-ml`, `win-gaming`).
    DemoMulti {
        hosts: Vec<SimCollector>,
        tick_ms: u64,
        last_tick: Instant,
    },
    /// Simulated single host stream (`--demo`).
    DemoSingle {
        sim: SimCollector,
        tick_ms: u64,
        last_tick: Instant,
    },
    /// Offline reopened incident report with zero live telemetry polling or network access.
    OfflineReport,
    /// Active telemetry streams detached cleanly by the shutdown guard.
    Detached,
}

impl std::fmt::Debug for TelemetrySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiveMulti(_) => f.debug_tuple("LiveMulti").finish(),
            Self::DemoMulti { hosts, tick_ms, .. } => f
                .debug_struct("DemoMulti")
                .field("hosts", &hosts.len())
                .field("tick_ms", tick_ms)
                .finish(),
            Self::DemoSingle { tick_ms, .. } => f
                .debug_struct("DemoSingle")
                .field("tick_ms", tick_ms)
                .finish(),
            Self::OfflineReport => f.debug_tuple("OfflineReport").finish(),
            Self::Detached => f.debug_tuple("Detached").finish(),
        }
    }
}

enum HudOverlayLifecycle {
    Closed,
    Opening {
        generation: u64,
    },
    Open {
        window: WindowHandle<HudOverlayView>,
        backend: OverlayBackendKind,
        click_through: OverlayClickThrough,
    },
    InWindow,
}

enum QuickGlanceLifecycle {
    Closed,
    Opening {
        generation: u64,
    },
    Open {
        window: WindowHandle<QuickGlanceView>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppAppearanceCache {
    FollowOs,
    Forced(WindowAppearance),
}

impl AppAppearanceCache {
    const fn from_option(opt: Option<WindowAppearance>) -> Self {
        match opt {
            Some(val) => Self::Forced(val),
            None => Self::FollowOs,
        }
    }
}

type AppCallback = Rc<dyn Fn(&mut gpui::App)>;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum AppearanceSync {
    #[default]
    Launch,
    Pending,
    Applied,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum PrefsSyncState {
    #[default]
    Synced,
    Conflict(String),
    WriteFailed(String),
    ReadError {
        message: String,
        has_unsaved_edits: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingReloadState {
    reload_id: u64,
    dirty_mask: PersonalizationMask,
    had_unsaved_edits: bool,
}

#[derive(Debug)]
struct PrefsUi {
    prefs: Personalization,
    saved_client: Option<ClientPreferences>,
    target: Option<ClientPreferencesTarget>,
    open: bool,
    reduce_motion: bool,
    sync: AppearanceSync,
    sync_state: PrefsSyncState,
    sync_error_worker_seq: u64,
    notice: Option<String>,
    cli_overrides: CliPreferenceOverrides,
    last_poll: Instant,
    io_generation: u64,
    user_edit_epoch: u64,
    poll_invalidation_epoch: u64,
    conflict_epoch: u64,
    armed_conflict_key_epoch: Option<u64>,
    reload_seq: u64,
    pending_reload: Option<PendingReloadState>,
    explicit_save_in_flight: bool,
    scroll: ScrollHandle,
    focus_handles: std::collections::HashMap<SharedString, (u64, FocusHandle)>,
    mounted_focus_keys: Vec<SharedString>,
    next_focus_key: u64,
    last_scrolled_focus: Rc<Cell<Option<PrefsFocusScrollKey>>>,
    worker: Option<GuiPrefsWorker>,
    event_queue: Option<PrefsEventQueue>,
    event_task: Option<Task<()>>,
}

impl PrefsUi {
    const fn banner_state(&self) -> u8 {
        let variant: u8 = match &self.sync_state {
            PrefsSyncState::Synced => 0,
            PrefsSyncState::Conflict(_) => 1,
            PrefsSyncState::WriteFailed(_) => 2,
            PrefsSyncState::ReadError { .. } => 3,
        };
        let notice_bit = if self.notice.is_some() { 1 } else { 0 };
        (variant << 1) | notice_bit
    }
}

impl Default for PrefsUi {
    fn default() -> Self {
        Self {
            prefs: Personalization::default(),
            saved_client: Some(ClientPreferences::default()),
            target: None,
            open: false,
            reduce_motion: false,
            sync: AppearanceSync::Launch,
            sync_state: PrefsSyncState::Synced,
            sync_error_worker_seq: 0,
            notice: None,
            cli_overrides: CliPreferenceOverrides::default(),
            last_poll: Instant::now(),
            io_generation: 0,
            user_edit_epoch: 0,
            poll_invalidation_epoch: 0,
            conflict_epoch: 0,
            armed_conflict_key_epoch: None,
            reload_seq: 0,
            pending_reload: None,
            explicit_save_in_flight: false,
            scroll: ScrollHandle::new(),
            focus_handles: std::collections::HashMap::new(),
            mounted_focus_keys: Vec::new(),
            next_focus_key: 1,
            last_scrolled_focus: Rc::new(Cell::new(None)),
            worker: None,
            event_queue: None,
            event_task: None,
        }
    }
}

/// Interruptible chrome transitions and the scrub cursor trail.
#[derive(Debug, Clone, Copy)]
struct MotionRuntime {
    rail: Transition,
    inspector: Transition,
    trail: CursorTrail,
    trail_frame: Option<TrailFrame>,
    last_cursor_ratio: Option<f32>,
    host: usize,
    playback: crate::state::PlaybackMode,
}

impl Default for MotionRuntime {
    fn default() -> Self {
        Self {
            rail: Transition::settled(1.0),
            inspector: Transition::settled(0.0),
            trail: CursorTrail::default(),
            trail_frame: None,
            last_cursor_ratio: None,
            host: 0,
            playback: crate::state::PlaybackMode::Live,
        }
    }
}

impl MotionRuntime {
    /// Retargets rail, inspector and cursor feedback; requests frames only while something moves.
    fn advance(
        &mut self,
        prefs: &PrefsUi,
        state: &GuiState,
        hide_rail: bool,
        cursor: f32,
        window: &Window,
    ) {
        let now = Instant::now();
        let duration =
            if self.last_cursor_ratio.is_some() && window.is_visible() && window.is_window_active()
            {
                prefs.prefs.transition(prefs.reduce_motion)
            } else {
                None
            };
        // Panels ease in and leave at once, so a closing panel never swallows clicks or focus.
        if hide_rail {
            self.rail.retarget(0.0, now, None);
        } else {
            self.rail.retarget(1.0, now, duration);
        }
        if state.inspector_open {
            self.inspector.retarget(1.0, now, duration);
        } else {
            self.inspector.retarget(0.0, now, None);
        }

        if duration.is_none()
            || !prefs.prefs.cursor_trail
            || self.host != state.active_host_index()
            || !state.is_scrubbed()
        {
            self.trail.clear();
        } else if let Some(previous) = self.last_cursor_ratio
            && self.playback != state.playback
        {
            self.trail
                .record(previous, cursor, prefs.prefs.cursor_effect, now, duration);
        }
        self.playback = state.playback;
        self.host = state.active_host_index();
        self.last_cursor_ratio = Some(cursor);
        self.trail_frame = self.trail.frame(now);
        if self.rail.is_animating(now)
            || self.inspector.is_animating(now)
            || self.trail_frame.is_some()
        {
            window.request_animation_frame();
        }
    }
}

struct WorkspaceFocusState {
    handles: HashMap<SharedString, (u64, FocusHandle)>,
    mounted_keys: Vec<SharedString>,
    next_key: u64,
    last_rail_scroll: Rc<Cell<Option<PrefsFocusScrollKey>>>,
    last_workspace_scroll: Rc<Cell<Option<PrefsFocusScrollKey>>>,
}

impl Default for WorkspaceFocusState {
    fn default() -> Self {
        Self {
            handles: HashMap::new(),
            mounted_keys: Vec::new(),
            next_key: 1,
            last_rail_scroll: Rc::new(Cell::new(None)),
            last_workspace_scroll: Rc::new(Cell::new(None)),
        }
    }
}

impl WorkspaceFocusState {
    fn begin_frame(&mut self) {
        self.mounted_keys.clear();
    }

    fn clear_scroll_caches(&self) {
        self.last_rail_scroll.set(None);
        self.last_workspace_scroll.set(None);
    }

    fn track_handle(
        &mut self,
        key: impl Into<SharedString>,
        tab_stop: bool,
        cx: &mut Context<BaroGuiView>,
    ) -> (u64, FocusHandle) {
        let key = key.into();
        self.mounted_keys.push(key.clone());
        let next_id = self.next_key;
        let entry = self.handles.entry(key).or_insert_with(|| {
            self.next_key = next_id.wrapping_add(1);
            (next_id, cx.focus_handle().tab_stop(tab_stop).tab_index(0))
        });
        entry.1 = entry.1.clone().tab_stop(tab_stop);
        (entry.0, entry.1.clone())
    }

    fn rail_focus_scroll(
        &mut self,
        key: impl Into<SharedString>,
        tab_stop: bool,
        scroll: &ScrollHandle,
        cx: &mut Context<BaroGuiView>,
    ) -> PrefsFocusScroll {
        let item_slot = u32::try_from(self.mounted_keys.len()).unwrap_or(u32::MAX);
        let (focus_key, focus_handle) = self.track_handle(key, tab_stop, cx);
        PrefsFocusScroll {
            focus_key,
            banner_state: 0,
            item_slot,
            focus_handle,
            scroll: scroll.clone(),
            last_scrolled: Rc::clone(&self.last_rail_scroll),
        }
    }

    fn workspace_focus_scroll(
        &mut self,
        key: impl Into<SharedString>,
        tab_stop: bool,
        scroll: &ScrollHandle,
        cx: &mut Context<BaroGuiView>,
    ) -> PrefsFocusScroll {
        let (focus_key, focus_handle) = self.track_handle(key, tab_stop, cx);
        PrefsFocusScroll {
            focus_key,
            banner_state: 1,
            item_slot: 0,
            focus_handle,
            scroll: scroll.clone(),
            last_scrolled: Rc::clone(&self.last_workspace_scroll),
        }
    }

    fn pick_surviving_focus(
        &self,
        lost_key: &str,
        selected_workload_id: Option<&str>,
        root_focus: &FocusHandle,
    ) -> FocusHandle {
        if lost_key == "toggle-rail-btn" || lost_key.starts_with("rail-") {
            for candidate in ["toolbar-host-switcher-btn", "toggle-rail-btn"] {
                if let Some((_, handle)) = self.handles.get(candidate) {
                    return handle.clone();
                }
            }
            return root_focus.clone();
        }
        if lost_key == "toolbar-host-switcher-btn"
            && let Some((_, handle)) = self.handles.get("toggle-rail-btn")
        {
            return handle.clone();
        }
        if lost_key == "close-inspector-btn" || lost_key.starts_with("wl-row-") {
            if let Some(sel_id) = selected_workload_id {
                let sel_key = SharedString::from(format!("wl-row-{sel_id}"));
                if let Some((_, handle)) = self.handles.get(&sel_key) {
                    return handle.clone();
                }
            }
            if let Some((_, (_, handle))) = self
                .handles
                .iter()
                .filter(|(k, _)| k.starts_with("wl-row-"))
                .min_by_key(|(_, (id, _))| *id)
            {
                return handle.clone();
            }
        }
        root_focus.clone()
    }

    fn finish_frame(
        &mut self,
        window: &mut Window,
        workspace_interactive: bool,
        selected_workload_id: Option<&str>,
        root_focus: &FocusHandle,
        cx: &mut Context<BaroGuiView>,
    ) {
        let mounted = std::mem::take(&mut self.mounted_keys);
        let mut lost_focused_key: Option<SharedString> = None;
        self.handles.retain(|k, (_, handle)| {
            let keep = mounted.contains(k);
            if !keep && handle.is_focused(window) {
                lost_focused_key = Some(k.clone());
            }
            keep
        });
        if workspace_interactive {
            if let Some(lost_key) = lost_focused_key {
                let fallback =
                    self.pick_surviving_focus(&lost_key, selected_workload_id, root_focus);
                fallback.focus(window, cx);
            } else if window.is_window_active() && window.focused(cx).is_none() {
                root_focus.focus(window, cx);
            }
        }
    }
}

struct WorkspaceRenderCtx<'a> {
    scroll: &'a ScrollHandle,
    focus: &'a mut WorkspaceFocusState,
    network_layout: NetworkRowLayout,
}

#[derive(Clone, Copy)]
struct InspectorLayout {
    width_px: f32,
    overlay: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum BusyJobKind {
    #[default]
    Idle,
    Load,
    Mutate,
    Probe,
}

#[cfg(test)]
type ContentionHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

#[derive(Default, Clone)]
pub(super) struct PrefsReadCoordinator {
    io_lock: Arc<Mutex<()>>,
    next_gen: Arc<AtomicU64>,
    #[cfg(test)]
    on_contended: ContentionHook,
}

impl std::fmt::Debug for PrefsReadCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrefsReadCoordinator")
            .field("next_gen", &self.next_gen.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PrefsReadCoordinator {
    /// Lock-free generation allocation safe to call from the UI thread without blocking on disk I/O.
    pub(super) fn allocate_gen(&self) -> u64 {
        self.next_gen
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    }

    /// Serializes a background filesystem read together with generation assignment under `io_lock`.
    ///
    /// Acquires `io_lock`, allocates the generation, and then executes `read` while holding
    /// `io_lock`: later serialized reads always receive a strictly larger generation, and a
    /// lock-free UI barrier allocated while an older read is mid-I/O strictly exceeds that
    /// in-flight read's generation.
    pub(super) fn read_with<R>(&self, read: impl FnOnce() -> R) -> (u64, R) {
        #[cfg(test)]
        let _guard = match self.io_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(hook) = self
                    .on_contended
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    hook();
                }
                self.io_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }
            Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
        };
        #[cfg(not(test))]
        let _guard = self
            .io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let read_gen = self.allocate_gen();
        let result = read();
        (read_gen, result)
    }

    #[cfg(test)]
    pub(super) fn set_on_contended_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .on_contended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// Allocates a post-write generation barrier on a background thread after any in-flight
    /// serialized read finishes.
    pub(super) fn allocate_barrier_on_bg(&self) -> u64 {
        let _guard = self
            .io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.allocate_gen()
    }

    #[cfg(test)]
    pub(super) fn lock_io_for_test(&self) -> std::sync::MutexGuard<'_, ()> {
        self.io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn try_lock_io_for_test(
        &self,
    ) -> std::sync::TryLockResult<std::sync::MutexGuard<'_, ()>> {
        self.io_lock.try_lock()
    }

    pub(super) fn read_all(
        &self,
    ) -> (
        u64,
        std::io::Result<LensBook>,
        std::io::Result<HostRegistry>,
    ) {
        let (read_gen, (lenses, hosts)) = self.read_with(crate::manage::load_all);
        (read_gen, lenses, hosts)
    }

    pub(super) fn read_hosts(&self) -> (u64, std::io::Result<HostRegistry>) {
        self.read_with(|| {
            barod::client::load_host_registry(&barod::client::default_hosts_registry_path())
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct FileGenTrack {
    pub(super) applied_valid: u64,
    pub(super) applied_err: u64,
    pub(super) editor_valid: u64,
    pub(super) editor_err: u64,
}

#[derive(Debug)]
pub(super) struct DeferredManagerReload<T> {
    pub(super) valid: Option<(u64, T)>,
    pub(super) error: Option<(u64, String)>,
}

impl<T> Default for DeferredManagerReload<T> {
    fn default() -> Self {
        Self {
            valid: None,
            error: None,
        }
    }
}

impl<T> DeferredManagerReload<T> {
    pub(super) fn stash(&mut self, read_gen: u64, res: std::io::Result<T>) {
        match res {
            Ok(value) => {
                if self
                    .valid
                    .as_ref()
                    .is_none_or(|(prev, _)| *prev <= read_gen)
                {
                    self.valid = Some((read_gen, value));
                }
                if self
                    .error
                    .as_ref()
                    .is_some_and(|(prev, _)| *prev <= read_gen)
                {
                    self.error = None;
                }
            }
            Err(err) => {
                if self
                    .valid
                    .as_ref()
                    .is_none_or(|(v_gen, _)| *v_gen <= read_gen)
                    && self
                        .error
                        .as_ref()
                        .is_none_or(|(prev, _)| *prev <= read_gen)
                {
                    self.error = Some((read_gen, err.to_string()));
                }
            }
        }
    }

    pub(super) fn purge_older_than(&mut self, min_gen: u64) {
        if self.valid.as_ref().is_some_and(|(prev, _)| *prev < min_gen) {
            self.valid = None;
        }
        if self.error.as_ref().is_some_and(|(prev, _)| *prev < min_gen) {
            self.error = None;
        }
    }

    pub(super) fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

#[derive(Debug, Default)]
struct ExternalPrefsWatch {
    live_session: Option<LiveSessionConfig>,
    read_coordinator: PrefsReadCoordinator,
    lenses_gen: FileGenTrack,
    hosts_gen: FileGenTrack,
    busy_job: BusyJobKind,
    lens_save_in_flight: Option<u64>,
    last_lenses: Option<LensBook>,
    last_lenses_err: Option<String>,
    pending_lenses: Option<LensBook>,
    pending_lenses_prev_registry: Option<HostRegistry>,
    pending_hosts_sync: Option<HostRegistry>,
    last_hosts: Option<HostRegistry>,
    last_hosts_err: Option<String>,
    deferred_manager_lenses: DeferredManagerReload<LensBook>,
    deferred_manager_hosts: DeferredManagerReload<HostRegistry>,
    manage_scroll: ScrollHandle,
}

impl ExternalPrefsWatch {
    fn new(lenses: LensBook) -> Self {
        Self {
            live_session: None,
            read_coordinator: PrefsReadCoordinator::default(),
            lenses_gen: FileGenTrack::default(),
            hosts_gen: FileGenTrack::default(),
            busy_job: BusyJobKind::Idle,
            lens_save_in_flight: None,
            last_lenses: Some(lenses),
            last_lenses_err: None,
            pending_lenses: None,
            pending_lenses_prev_registry: None,
            pending_hosts_sync: None,
            last_hosts: Some(HostRegistry::default()),
            last_hosts_err: None,
            deferred_manager_lenses: DeferredManagerReload::default(),
            deferred_manager_hosts: DeferredManagerReload::default(),
            manage_scroll: ScrollHandle::new(),
        }
    }

    fn allocate_read_gen(&self) -> u64 {
        self.read_coordinator.allocate_gen()
    }
}

#[derive(Debug, Clone)]
struct PendingHandoff {
    request: HandoffRequest,
    target_origin: Option<baro_core::hosts::PeerOrigin>,
}

#[derive(Debug, Default)]
struct HandoffDebugRuntime {
    last_window_metrics: Option<DebugWindowMetrics>,
    debug_state_config: Option<GuiDebugStateConfig>,
    last_debug_state_json: Option<String>,
    last_debug_state_error: Option<String>,
    handoff_state: Option<DebugHandoffState>,
    pending_handoff: Option<PendingHandoff>,
    shutdown_report: Option<ShutdownReport>,
}

fn effective_workspace_mcp_key(ks: &gpui::Keystroke) -> &str {
    if ks.key == "m" && (ks.modifiers.shift || ks.key_char.as_deref() == Some("M")) {
        "M"
    } else {
        ks.key.as_str()
    }
}

fn effective_mcp_modal_key(ks: &gpui::Keystroke) -> &str {
    let shift_or = |lower, upper| {
        ks.key == lower && (ks.modifiers.shift || ks.key_char.as_deref() == Some(upper))
    };
    if shift_or("m", "M") {
        "M"
    } else if shift_or("c", "C") {
        "C"
    } else if shift_or("x", "X") {
        "X"
    } else {
        ks.key.as_str()
    }
}

pub struct BaroGuiView {
    pub state: GuiState,
    /// Daemon settings dialog; locked to its target when opened until closed.
    pub settings: SettingsEditor,
    /// Settings backup and restore dialog.
    pub backup: BackupModal,
    /// Read-only host diagnostics drawer.
    pub(crate) diagnostics: DiagnosticsModal,
    /// Multi-host fleet overview overlay.
    pub fleet: FleetOverviewModal,
    /// 48h/7d/30d hardware sizing report overlay.
    pub sizing: SizingModalState,
    /// Opt-in read-only stdio MCP grants dialog.
    pub mcp: McpModalState,
    settings_backend: SettingsBackend,
    active_settings_backend: SettingsBackend,
    source: TelemetrySource,
    prefs_ui: PrefsUi,
    manager: crate::manage::ManageEditor,
    prefs_watch: ExternalPrefsWatch,
    last_preferences_check: Instant,
    refreshing_lenses: bool,
    os_appearance: SystemAppearance,
    display: crate::overlay_sys::DisplayPreferences,
    text_size_override: Option<f32>,
    display_refresh: Option<Task<()>>,
    motion: MotionRuntime,
    focus_handle: FocusHandle,
    return_focus: Option<gpui::WeakFocusHandle>,
    workspace_focus: WorkspaceFocusState,
    ribbon_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    rail_scroll: ScrollHandle,
    host_picker_scroll: ScrollHandle,
    workspace_scrolls: HashMap<String, ScrollHandle>,
    palette_scroll: ScrollHandle,
    report_scroll: ScrollHandle,
    report_status_epoch: u64,
    hud_lifecycle: HudOverlayLifecycle,
    hud_generation: u64,
    active_hud_bounds: Option<Bounds<Pixels>>,
    active_hud_target: Option<HudTargetAnchor>,
    quick_glance_lifecycle: QuickGlanceLifecycle,
    quick_glance_generation: u64,
    active_quick_glance_bounds: Option<Bounds<Pixels>>,
    last_quick_glance_anchor: Option<TrayAnchorPoint>,
    last_overlay_clearance: Pixels,
    last_quick_glance_blur: Option<Instant>,
    main_window_id: Option<WindowId>,
    keep_alive_in_tray: bool,
    wayland_layer_shell_unsupported: bool,
    last_window_background: WindowBackgroundAppearance,
    last_app_appearance: AppAppearanceCache,
    open_main_window_cb: Option<AppCallback>,
    quit_app_cb: Option<AppCallback>,
    handoff_rt: HandoffDebugRuntime,
    window_subs: Vec<Subscription>,
    poll_task: Option<Task<()>>,
    _window_closed_sub: Subscription,
}

impl std::fmt::Debug for BaroGuiView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaroGuiView")
            .field("active_host", &self.state.active_host_index())
            .field("lens", &self.state.lens)
            .field("palette_open", &self.state.palette_open)
            .field("hud_open", &self.is_hud_open())
            .finish_non_exhaustive()
    }
}

impl BaroGuiView {
    /// Initializes the GPUI desktop view, window activation watcher, and background stream loop.
    pub fn new(
        mut state: GuiState,
        source: TelemetrySource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let init_bg = state.platform_chrome().window_background;
        let init_app_appearance = state.desired_app_appearance();
        let init_os_appearance = SystemAppearance::from_window_appearance(cx.window_appearance());
        state.set_system_appearance(init_os_appearance);

        let weak_this = cx.weak_entity();
        let window_closed_sub = cx.on_window_closed(move |cx, closed_id| {
            let Some(entity) = weak_this.upgrade() else {
                return;
            };
            let is_main = entity.read_with(cx, |this, _| this.main_window_id == Some(closed_id));
            if is_main {
                let (hud_win, qg_win) = entity.update(cx, |this, _| {
                    this.main_window_id = None;
                    this.window_subs.clear();
                    let _ = this.detach_sessions_for_shutdown(ShutdownReason::WindowClose);
                    if this.keep_alive_in_tray {
                        (None, None)
                    } else {
                        (
                            this.take_hud_for_shutdown(),
                            this.take_quick_glance_for_shutdown(),
                        )
                    }
                });
                close_deferred_windows(hud_win, qg_win, cx);
            } else {
                entity.update(cx, |this, cx| {
                    this.handle_hud_window_closed(closed_id, cx);
                    this.handle_quick_glance_window_closed(closed_id, cx);
                });
            }
        });

        cx.on_release(|this, cx| {
            let _ = this.detach_sessions_for_shutdown(ShutdownReason::SignalOrDrop);
            let hud_win = this.take_hud_for_shutdown();
            let qg_win = this.take_quick_glance_for_shutdown();
            close_deferred_windows(hud_win, qg_win, cx);
        })
        .detach();

        let poll_task = Self::spawn_poll_task(&source, &state, window, cx);

        let init_backend = settings_backend_for(&source);
        let initial_lenses = state.lenses.clone();
        let mut view = Self {
            state,
            settings: SettingsEditor::default(),
            backup: BackupModal::new(barod::backup::SettingsPaths::from_env()),
            diagnostics: DiagnosticsModal::new(),
            fleet: FleetOverviewModal::default(),
            sizing: SizingModalState::default(),
            mcp: McpModalState::default(),
            active_settings_backend: init_backend.clone(),
            settings_backend: init_backend,
            source,
            prefs_ui: PrefsUi::default(),
            manager: crate::manage::ManageEditor::with_lenses(initial_lenses.clone()),
            prefs_watch: ExternalPrefsWatch::new(initial_lenses),
            last_preferences_check: Instant::now(),
            refreshing_lenses: false,
            os_appearance: init_os_appearance,
            display: crate::overlay_sys::display_preferences(
                crate::overlay_sys::DisplayPreferences::default(),
            ),
            text_size_override: None,
            display_refresh: None,
            motion: MotionRuntime::default(),
            focus_handle,
            return_focus: None,
            workspace_focus: WorkspaceFocusState::default(),
            ribbon_bounds: Rc::new(Cell::new(None)),
            rail_scroll: ScrollHandle::new(),
            host_picker_scroll: ScrollHandle::new(),
            workspace_scrolls: HashMap::new(),
            palette_scroll: ScrollHandle::new(),
            report_scroll: ScrollHandle::new(),
            report_status_epoch: 0,
            hud_lifecycle: HudOverlayLifecycle::Closed,
            hud_generation: 0,
            active_hud_bounds: None,
            active_hud_target: None,
            quick_glance_lifecycle: QuickGlanceLifecycle::Closed,
            quick_glance_generation: 0,
            active_quick_glance_bounds: None,
            last_quick_glance_anchor: None,
            last_overlay_clearance: px(0.0),
            last_quick_glance_blur: None,
            main_window_id: None,
            keep_alive_in_tray: false,
            wayland_layer_shell_unsupported: false,
            last_window_background: init_bg,
            last_app_appearance: AppAppearanceCache::from_option(init_app_appearance),
            open_main_window_cb: None,
            quit_app_cb: None,
            handoff_rt: HandoffDebugRuntime::default(),
            window_subs: Vec::new(),
            poll_task: Some(poll_task),
            _window_closed_sub: window_closed_sub,
        };
        view.attach_main_window(window, cx);
        view
    }

    fn spawn_poll_task(
        source: &TelemetrySource,
        state: &GuiState,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        if matches!(
            source,
            TelemetrySource::OfflineReport | TelemetrySource::Detached
        ) {
            return cx.spawn(async move |_, _| {});
        }
        let initial_delay = Self::initial_poll_delay(source, state, window);
        cx.spawn(async move |this, cx| {
            let mut next_delay = initial_delay;
            loop {
                cx.background_executor().timer(next_delay).await;
                let next = this.update(cx, |view, cx| {
                    view.refresh_external_preferences(cx);
                    view.refresh_client_preferences(cx);
                    if view.poll_sources() {
                        cx.notify();
                    }
                    view.next_poll_delay()
                });
                match next {
                    Ok(delay) => next_delay = delay,
                    Err(_) => break,
                }
            }
        })
    }

    fn initial_poll_delay(source: &TelemetrySource, state: &GuiState, window: &Window) -> Duration {
        match source {
            TelemetrySource::LiveMulti(_) => compute_live_poll_delay(
                state.history().is_empty(),
                if window.is_window_active() {
                    LiveWindowVisibility::Active
                } else {
                    LiveWindowVisibility::Inactive
                },
                false,
            ),
            TelemetrySource::DemoMulti {
                tick_ms, last_tick, ..
            }
            | TelemetrySource::DemoSingle {
                tick_ms, last_tick, ..
            } => compute_demo_poll_delay(*tick_ms, last_tick.elapsed()),
            TelemetrySource::OfflineReport | TelemetrySource::Detached => {
                Duration::from_secs(3_600)
            }
        }
    }

    /// Binds activation, appearance, and focus listeners to a newly opened main workspace window.
    pub fn attach_main_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_subs.clear();
        if self
            .handoff_rt
            .shutdown_report
            .as_ref()
            .is_some_and(|report| report.phase == ShutdownPhase::KeptAliveInTray)
        {
            self.handoff_rt.shutdown_report = None;
        }
        crate::overlay_sys::configure_macos_metal_layer_memory(window);
        let _ = self.poll_sources();
        self.main_window_id = Some(gpui::Window::window_handle(window).window_id());
        self.focus_handle.focus(window, cx);
        self.state.set_window_active(window.is_window_active());
        self.sync_platform_appearance(window, cx);
        self.reposition_overlays_for_clearance(Some(window), cx);

        let act_sub = cx.observe_window_activation(window, |this, window, cx| {
            this.state.set_window_active(window.is_window_active());
            if window.is_window_active() {
                this.refresh_display(cx);
            }
            cx.notify();
        });
        let app_sub = cx.observe_window_appearance(window, |this, window, cx| {
            this.sync_platform_appearance(window, cx);
            cx.notify();
        });
        self.window_subs.push(act_sub);
        self.window_subs.push(app_sub);
        // AppKit must make the window key after GPUI installs its accessibility adapter.
        #[cfg(target_os = "macos")]
        window.activate_window();
    }

    /// Attaches launch-time live session targeting config and initial `hosts.json` so external
    /// registry edits reconcile live peers without relaunching.
    pub fn set_live_session(&mut self, session: LiveSessionConfig, initial_hosts: HostRegistry) {
        if self.is_offline_report_mode() {
            return;
        }
        self.prefs_watch.live_session = Some(session);
        self.prefs_watch.last_hosts = Some(initial_hosts.clone());
        self.prefs_watch.last_hosts_err = None;
        self.state.set_host_registry(initial_hosts.clone());
        self.manager.hosts = initial_hosts;
    }

    /// Read-only view of the Manage lenses/hosts modal state.
    #[must_use]
    pub const fn manager(&self) -> &crate::manage::ManageEditor {
        &self.manager
    }

    /// Mutable access to the Manage lenses/hosts modal state for deterministic integration tests.
    pub const fn manager_mut(&mut self) -> &mut crate::manage::ManageEditor {
        &mut self.manager
    }

    /// Drains pending live peer updates immediately into workspace state.
    pub fn poll_live_sources_now(&mut self) -> bool {
        self.poll_sources()
    }

    /// Configures whether closing the main window leaves `BaroGuiView` active in the OS tray.
    pub const fn set_keep_alive_in_tray(&mut self, keep_alive: bool) {
        self.keep_alive_in_tray = keep_alive;
    }

    /// Registers app-level callbacks for reopening the main window or quitting cleanly from popovers.
    pub fn set_app_callbacks(&mut self, open_main: AppCallback, quit_app: AppCallback) {
        self.open_main_window_cb = Some(open_main);
        self.quit_app_cb = Some(quit_app);
    }

    /// Configures live or one-shot `--debug-state` JSON introspection for this view.
    pub fn configure_debug_state(&mut self, config: GuiDebugStateConfig) {
        self.handoff_rt.debug_state_config = Some(config);
    }

    /// Whether this view's telemetry source is simulated demo data.
    #[must_use]
    pub const fn is_demo_source(&self) -> bool {
        self.source.is_demo_source()
    }

    /// Whether active telemetry streams have been detached by the clean shutdown guard.
    #[must_use]
    pub const fn is_source_detached(&self) -> bool {
        self.source.is_detached()
    }

    /// Last routed `baro://` handoff metadata applied to this view, if any.
    #[must_use]
    pub const fn handoff_state(&self) -> Option<&DebugHandoffState> {
        self.handoff_rt.handoff_state.as_ref()
    }

    /// Last clean shutdown guard transition recorded on window close or quit, if any.
    #[must_use]
    pub const fn shutdown_report(&self) -> Option<&ShutdownReport> {
        self.handoff_rt.shutdown_report.as_ref()
    }

    /// Stable active modal/panel identifier for `--debug-state` introspection.
    #[must_use]
    pub fn active_modal_name(&self) -> Option<&'static str> {
        if self.manager.open {
            return Some(match self.manager.tab {
                crate::manage::ManageTab::Lenses => "manage_lenses",
                crate::manage::ManageTab::Hosts => "manage_hosts",
            });
        }
        if self.settings.open {
            return Some("settings");
        }
        if self.prefs_ui.open {
            return Some("preferences");
        }
        if self.state.palette_open {
            return Some("palette");
        }
        if self.backup.open {
            return Some("backup");
        }
        if self.diagnostics.open {
            return Some("diagnostics");
        }
        if self.fleet.open {
            return Some("fleet_overview");
        }
        if self.sizing.open {
            return Some("sizing");
        }
        if self.mcp.open {
            return Some("mcp");
        }
        if self.state.is_report_modal_open() {
            return Some(if self.state.is_report_reopened() {
                "report_offline"
            } else {
                "report_preview"
            });
        }
        match &self.state.panel {
            Some(crate::state::Panel::About) => Some("about"),
            Some(crate::state::Panel::Guide) => Some("guide"),
            Some(crate::state::Panel::Example(_)) => Some("example"),
            Some(crate::state::Panel::Lenses { .. }) => Some("lens_switcher"),
            Some(crate::state::Panel::Hosts { .. }) => Some("host_switcher"),
            Some(crate::state::Panel::Changes(_)) => Some("changes"),
            Some(crate::state::Panel::Notice(_)) => Some("notice"),
            None => None,
        }
    }

    /// Aggregate active telemetry stream summary without leaking raw endpoints or paths.
    #[must_use]
    pub fn active_stream_summary(&self) -> DebugStreamSummary {
        let peers = self.state.peer_summaries();
        summarize_debug_streams(
            peers.iter().map(|peer| &peer.status),
            self.is_demo_source(),
            self.is_offline_report_mode(),
            self.is_source_detached(),
        )
    }

    /// Captures the current live `baro.debug_state.v1` JSON introspection snapshot.
    #[must_use]
    pub fn debug_state_snapshot(&self) -> DebugStateSnapshot {
        build_gui_debug_state(self, self.handoff_rt.last_window_metrics)
    }

    fn apply_handoff_inner(&mut self, request: HandoffRequest) -> DebugHandoffState {
        let outcome = apply_handoff_to_gui_state(&mut self.state, &request, false);
        let needs_backfill = outcome.applied
            && self.state.history().is_empty()
            && (request.from_ms.is_some()
                || request.to_ms.is_some()
                || request.window_secs.is_some()
                || request.workload.is_some());
        let target_origin = self.state.active_peer_origin().cloned();
        self.handoff_rt.handoff_state = Some(outcome.clone());
        self.handoff_rt.pending_handoff = needs_backfill.then_some(PendingHandoff {
            request,
            target_origin,
        });
        outcome
    }

    /// Applies an initial launch-time `baro://` handoff request, retaining time/workload filters
    /// until first backfill arrives when live history is still empty.
    pub fn apply_initial_handoff(&mut self, request: HandoffRequest) {
        if self.is_offline_report_mode() {
            return;
        }
        let _ = self.apply_handoff_inner(request);
    }

    /// Routes an incoming runtime `baro://` handoff request (e.g. from GPUI `on_open_urls`)
    /// safely without mutating offline report sessions and while preserving pending
    /// investigations until backfill arrives on an empty target host.
    pub fn apply_handoff_request(
        &mut self,
        request: &HandoffRequest,
        cx: &mut Context<Self>,
    ) -> DebugHandoffState {
        if self.is_offline_report_mode() {
            return DebugHandoffState::from_request(
                request,
                false,
                Some(String::from("Handoff URL ignored in offline report mode")),
            );
        }
        let outcome = self.apply_handoff_inner(request.clone());
        cx.notify();
        outcome
    }

    /// Re-applies a queued `baro://` investigation once the bound target host receives telemetry.
    pub fn apply_pending_handoff_if_ready(&mut self) -> bool {
        if self.is_offline_report_mode() || self.state.history().is_empty() {
            return false;
        }
        let ready = self
            .handoff_rt
            .pending_handoff
            .as_ref()
            .is_some_and(|pending| {
                let host_ok = crate::handoff::gui_active_host_matches_handoff(
                    &self.state,
                    pending.request.host.as_deref(),
                );
                let origin_ok = pending
                    .target_origin
                    .as_ref()
                    .is_none_or(|origin| self.state.active_peer_origin() == Some(origin));
                host_ok && origin_ok
            });
        if !ready {
            return false;
        }
        let Some(pending) = self.handoff_rt.pending_handoff.take() else {
            return false;
        };
        let outcome = apply_handoff_to_gui_state(&mut self.state, &pending.request, false);
        self.handoff_rt.handoff_state = Some(outcome);
        true
    }

    /// Last debug-state output write error encountered during this session, if any.
    #[must_use]
    pub fn last_debug_state_error(&self) -> Option<&str> {
        self.handoff_rt.last_debug_state_error.as_deref()
    }

    /// Cleanly detaches active telemetry streams on close/quit while preserving tray keep-alive
    /// semantics on window close when `keep_alive_in_tray` is active.
    ///
    /// Live `MultiHostManager` teardown is retired onto a short-lived background reaper thread
    /// (falling back to non-blocking `detach_without_joining` if spawning fails) so the UI thread
    /// never blocks behind a stalled connect or daemon startup timeout.
    pub fn detach_sessions_for_shutdown(&mut self, reason: ShutdownReason) -> ShutdownReport {
        if let Some(existing) = &self.handoff_rt.shutdown_report
            && existing.phase == ShutdownPhase::Detached
        {
            return existing.clone();
        }
        let streams = self.active_stream_summary();
        let report = evaluate_window_close_shutdown(self.keep_alive_in_tray, &streams, reason);
        if report.kept_alive_in_tray {
            self.handoff_rt.shutdown_report = Some(report.clone());
            return report;
        }

        self.poll_task = None;
        let previous = std::mem::replace(&mut self.source, TelemetrySource::Detached);
        if let TelemetrySource::LiveMulti(manager) = previous {
            manager.set_consumer_active(false);
            manager.signal_shutdown();
            let slot = Arc::new(Mutex::new(Some(manager)));
            let worker_slot = Arc::clone(&slot);
            let spawned = std::thread::Builder::new()
                .name(String::from("baro-gui-reap"))
                .spawn(move || {
                    let mgr = worker_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    drop(mgr);
                });
            if spawned.is_err()
                && let Some(mgr) = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            {
                mgr.detach_without_joining();
            }
        }
        self.open_main_window_cb = None;
        self.quit_app_cb = None;
        if let Some(notice) = &report.notice
            && self.state.host_notice.is_none()
        {
            self.state.host_notice = Some(notice.clone());
        }
        self.handoff_rt.shutdown_report = Some(report.clone());
        report
    }

    fn maybe_emit_debug_state(&mut self, cx: &mut Context<Self>) {
        let Some(cfg) = self.handoff_rt.debug_state_config.clone() else {
            return;
        };
        let snapshot = self.debug_state_snapshot();
        if cfg.one_shot {
            self.handoff_rt.debug_state_config = None;
            match emit_gui_debug_state(&snapshot, cfg.out_path.as_deref()) {
                Ok(payload) => {
                    self.handoff_rt.last_debug_state_json = Some(payload);
                    self.handoff_rt.last_debug_state_error = None;
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.handoff_rt.last_debug_state_error = Some(msg.clone());
                    if let Some(slot) = cfg.exit_error_slot.as_ref()
                        && let Ok(mut guard) = slot.lock()
                        && guard.is_none()
                    {
                        *guard = Some(msg.clone());
                    }
                    let mut stderr = std::io::stderr();
                    let _ =
                        std::io::Write::write_fmt(&mut stderr, format_args!("baro-gui: {msg}\n"));
                    let _ = std::io::Write::flush(&mut stderr);
                }
            }
            self.request_quit_app(cx);
            return;
        }
        if let Some(out_path) = cfg.out_path.as_deref() {
            match snapshot.to_json_pretty() {
                Ok(payload) => {
                    if self.handoff_rt.last_debug_state_json.as_deref() != Some(payload.as_str()) {
                        match baro_core::handoff::write_debug_state_file(out_path, &snapshot) {
                            Ok(_) => {
                                self.handoff_rt.last_debug_state_json = Some(payload);
                                self.handoff_rt.last_debug_state_error = None;
                            }
                            Err(err) => self.record_continuous_debug_state_error(&err.to_string()),
                        }
                    }
                }
                Err(err) => self.record_continuous_debug_state_error(&err.to_string()),
            }
        }
    }

    fn record_continuous_debug_state_error(&mut self, msg: &str) {
        if self.handoff_rt.last_debug_state_error.as_deref() == Some(msg) {
            return;
        }
        self.handoff_rt.last_debug_state_error = Some(msg.to_owned());
        self.state.host_notice = Some(String::from("Could not write debug state output file"));
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("baro-gui: failed to write debug state: {msg}\n"),
        );
    }

    /// Requests reopening or activating the main Baro window cleanly on the UI thread.
    pub fn request_open_main_window(&self, cx: &mut Context<Self>) {
        if let Some(cb) = self.open_main_window_cb.clone() {
            cx.defer(move |cx| cb(cx));
        }
    }

    /// Requests terminating the application cleanly on the UI thread.
    pub fn request_quit_app(&self, cx: &mut Context<Self>) {
        if let Some(cb) = self.quit_app_cb.clone() {
            cx.defer(move |cx| cb(cx));
        } else {
            let outcome = self.flush_preferences_blocking(Duration::from_millis(1_500));
            if let Some(warning) = outcome.warning_message() {
                let _ =
                    std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{warning}\n"));
            }
            cx.defer(|cx| cx.quit());
        }
    }

    /// Last window background appearance applied to the GPUI platform window.
    #[must_use]
    pub const fn active_window_background(&self) -> WindowBackgroundAppearance {
        self.last_window_background
    }

    fn refresh_display(&mut self, cx: &mut Context<Self>) {
        let previous = self.display;
        let motion = self.prefs_ui.reduce_motion;
        self.display_refresh = Some(cx.spawn(async move |this, cx| {
            let read = async move {
                (
                    crate::overlay_sys::display_preferences(previous),
                    crate::personalize::refresh_reduce_motion(motion),
                )
            };
            // Portal calls can block. AppKit preferences must stay on the main thread.
            #[cfg(target_os = "linux")]
            let read = cx.background_spawn(read);
            let (display, reduce_motion) = read.await;
            let _ = this.update(cx, |view, cx| {
                view.display = display;
                view.prefs_ui.reduce_motion = reduce_motion;
                if reduce_motion {
                    view.motion.trail.clear();
                }
                if view.prefs_ui.sync == AppearanceSync::Applied {
                    view.prefs_ui.sync = AppearanceSync::Pending;
                }
                cx.notify();
            });
        }));
    }

    fn sync_platform_appearance(&mut self, window: &Window, cx: &mut Context<Self>) {
        let live = SystemAppearance::from_window_appearance(cx.window_appearance());
        if self.prefs_ui.sync != AppearanceSync::Launch && live != self.os_appearance {
            self.os_appearance = live;
            self.apply_personalization(self.prefs_ui.prefs);
        }
        self.os_appearance = live;
        if self.prefs_ui.sync == AppearanceSync::Pending {
            self.prefs_ui.sync = AppearanceSync::Applied;
        }
        let next_bg = if self.prefs_ui.prefs.glass && !self.display.high_contrast {
            self.state.platform_chrome().window_background
        } else {
            WindowBackgroundAppearance::Opaque
        };
        if self.last_window_background != next_bg {
            window.set_background_appearance(next_bg);
            self.last_window_background = next_bg;
        }
        let next_app =
            if self.state.custom_tokens.is_some() || self.prefs_ui.sync == AppearanceSync::Launch {
                self.state.desired_app_appearance()
            } else {
                match self.prefs_ui.prefs.appearance {
                    AppearanceChoice::System => None,
                    AppearanceChoice::Light => Some(WindowAppearance::Light),
                    AppearanceChoice::Dark => Some(WindowAppearance::Dark),
                }
            };
        let next_cache = AppAppearanceCache::from_option(next_app);
        if self.last_app_appearance != next_cache {
            cx.set_window_appearance(next_app);
            self.last_app_appearance = next_cache;
        }
        if self.state.theme_mode == GuiThemeMode::Native && self.state.custom_tokens.is_none() {
            let _ = self
                .state
                .sync_os_appearance(resolve_appearance(self.prefs_ui.prefs.appearance, live));
        }
        crate::overlay_sys::sync_windows_caption_appearance(
            window,
            next_app,
            self.state.system_appearance,
            next_bg,
        );
    }

    /// Whether the secondary detached Gaming HUD overlay window is currently open.
    #[must_use]
    pub const fn is_hud_open(&self) -> bool {
        matches!(self.hud_lifecycle, HudOverlayLifecycle::Open { .. })
    }

    /// Whether the Gaming HUD is rendered inside the main workspace corner (compositor/click-through fallback).
    #[must_use]
    pub const fn is_hud_in_window(&self) -> bool {
        matches!(self.hud_lifecycle, HudOverlayLifecycle::InWindow)
    }

    /// Whether the Gaming HUD overlay (detached or in-window) is active or opening.
    #[must_use]
    pub const fn is_hud_active(&self) -> bool {
        !matches!(self.hud_lifecycle, HudOverlayLifecycle::Closed)
    }

    /// Active windowing backend driving the Gaming HUD overlay when open.
    #[must_use]
    pub const fn hud_backend(&self) -> Option<OverlayBackendKind> {
        match &self.hud_lifecycle {
            HudOverlayLifecycle::Open { backend, .. } => Some(*backend),
            HudOverlayLifecycle::Closed
            | HudOverlayLifecycle::Opening { .. }
            | HudOverlayLifecycle::InWindow => None,
        }
    }

    /// Active click-through support reported for the Gaming HUD overlay when open.
    #[must_use]
    pub const fn hud_click_through(&self) -> Option<OverlayClickThrough> {
        match &self.hud_lifecycle {
            HudOverlayLifecycle::Open { click_through, .. } => Some(*click_through),
            HudOverlayLifecycle::Closed
            | HudOverlayLifecycle::Opening { .. }
            | HudOverlayLifecycle::InWindow => None,
        }
    }

    /// Window handle for the open Gaming HUD overlay, if open.
    #[must_use]
    pub fn hud_window_handle(&self) -> Option<WindowHandle<HudOverlayView>> {
        match &self.hud_lifecycle {
            HudOverlayLifecycle::Open { window, .. } => Some(*window),
            HudOverlayLifecycle::Closed
            | HudOverlayLifecycle::Opening { .. }
            | HudOverlayLifecycle::InWindow => None,
        }
    }

    /// Toggles the translucent click-through Gaming HUD corner overlay.
    pub fn toggle_hud_overlay(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.toggle_hud_overlay_with_window(Some(window), cx);
    }

    /// Toggles the Gaming HUD overlay from the tray menu when no window reference is guaranteed.
    pub fn toggle_hud_overlay_from_tray(&mut self, cx: &mut Context<Self>) {
        self.toggle_hud_overlay_with_window(None, cx);
    }

    fn toggle_hud_overlay_with_window(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() {
            return;
        }
        if self.is_hud_active() {
            self.close_hud_overlay(cx);
        } else {
            self.open_hud_overlay_inner(window, None, cx);
        }
    }

    /// Whether the Quick-Glance tray popover window is open or opening.
    #[must_use]
    pub const fn is_quick_glance_open(&self) -> bool {
        !matches!(self.quick_glance_lifecycle, QuickGlanceLifecycle::Closed)
    }

    /// Window handle for the open Quick-Glance popover, if open.
    #[must_use]
    pub fn quick_glance_window_handle(&self) -> Option<WindowHandle<QuickGlanceView>> {
        match &self.quick_glance_lifecycle {
            QuickGlanceLifecycle::Open { window } => Some(*window),
            QuickGlanceLifecycle::Closed | QuickGlanceLifecycle::Opening { .. } => None,
        }
    }

    pub(crate) fn is_quick_glance_expecting_generation(&self, generation: u64) -> bool {
        self.quick_glance_generation == generation
            && matches!(
                self.quick_glance_lifecycle,
                QuickGlanceLifecycle::Opening { generation: g } if g == generation
            )
    }

    /// Toggles the tray Quick-Glance popover via tray icon click (respecting recent blur debounce).
    pub fn toggle_quick_glance_from_tray(
        &mut self,
        anchor: Option<TrayAnchorPoint>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        if self.is_offline_report_mode() {
            return;
        }
        if self.is_quick_glance_open() {
            self.close_quick_glance(cx);
            return;
        }
        if let Some(blurred_at) = self.last_quick_glance_blur.take()
            && blurred_at.elapsed() < Duration::from_millis(QUICK_GLANCE_BLUR_DEBOUNCE_MS)
        {
            return;
        }
        self.open_quick_glance(anchor, window, cx);
    }

    /// Toggles the tray Quick-Glance popover unconditionally from keyboard or palette actions.
    pub fn toggle_quick_glance(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() {
            return;
        }
        if self.is_quick_glance_open() {
            self.close_quick_glance(cx);
        } else {
            self.last_quick_glance_blur = None;
            self.open_quick_glance(None, window, cx);
        }
    }

    fn current_overlay_toolbar_clearance(&self, cx: &gpui::App) -> Pixels {
        self.overlay_toolbar_clearance(self.main_window_id.is_some(), cx)
    }

    fn overlay_toolbar_clearance(&self, has_main_window: bool, cx: &gpui::App) -> Pixels {
        if !has_main_window {
            return px(0.0);
        }
        let scale = self.text_scale(cx).max(1.0);
        px(self.state.platform_chrome().toolbar_height_px * scale + 8.0)
    }

    fn reposition_overlays_for_clearance(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let current = self.current_overlay_toolbar_clearance(cx);
        if (current - self.last_overlay_clearance).abs() <= px(0.5) {
            return;
        }
        self.last_overlay_clearance = current;
        let reopen_hud = self.is_hud_active() && !self.is_hud_in_window();
        let reopen_qg = self.is_quick_glance_open();
        let hud_target = self.active_hud_target;
        if reopen_hud && reopen_qg {
            self.active_quick_glance_bounds = None;
        }
        if reopen_hud {
            self.open_hud_overlay_inner(window, hud_target, cx);
        }
        if reopen_qg {
            let anchor = self.last_quick_glance_anchor;
            self.open_quick_glance(anchor, window, cx);
        }
    }

    /// Whether this desktop window is running as a strictly offline reopened-report viewer.
    #[must_use]
    pub fn is_offline_report_mode(&self) -> bool {
        self.state.is_offline_report_session()
            || matches!(self.source, TelemetrySource::OfflineReport)
    }

    /// Opens (or re-anchors) the Quick-Glance tray popover window.
    pub fn open_quick_glance(
        &mut self,
        anchor: Option<TrayAnchorPoint>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        if self.is_offline_report_mode() {
            return;
        }
        if let Some(old_win) = self.take_quick_glance_for_shutdown() {
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
        }
        let _ = self.poll_sources();
        let generation = self.quick_glance_generation;
        let server = window.map_or_else(
            crate::overlay_sys::fallback_display_server_for_process,
            |win| {
                let raw = raw_window_handle::HasWindowHandle::window_handle(win)
                    .ok()
                    .map(|h| h.as_raw());
                detect_display_server(raw)
            },
        );
        let display = anchor
            .and_then(|pt| {
                let displays = cx.displays();
                if let Some(did) = pt.display_id
                    && let Some(matched) = displays.iter().find(|d| u64::from(d.id()) == did)
                {
                    return Some(Rc::clone(matched));
                }
                displays
                    .into_iter()
                    .find(|d| d.bounds().contains(&point(px(pt.x), px(pt.y))))
            })
            .or_else(|| window.and_then(|win| win.display(cx)))
            .or_else(|| cx.primary_display());
        let display_id = display.as_ref().map(|d| d.id());
        let display_bounds = display.map_or_else(
            || Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0))),
            |d| d.visible_bounds(),
        );
        let wayland_layer_shell = server == OverlayDisplayServer::Wayland
            && !self.wayland_layer_shell_unsupported
            && crate::overlay_sys::wayland_layer_shell_available();
        let target = QuickGlanceTarget {
            server,
            anchor,
            display_bounds,
            display_id,
            peer_count: self.state.host_count(),
            target_os: self.state.target_os(),
            chrome: self.state.platform_chrome(),
            wayland_layer_shell,
        };
        let current_clearance = self.current_overlay_toolbar_clearance(cx);
        let top_clearance = if anchor.is_none() {
            current_clearance
        } else {
            px(0.0)
        };
        let avoid_hud = (self.is_hud_active() && !self.is_hud_in_window())
            .then_some(self.active_hud_bounds)
            .flatten();
        let plan = build_quick_glance_window_plan_avoiding(target, top_clearance, avoid_hud);
        self.last_quick_glance_anchor = anchor;
        self.last_overlay_clearance = current_clearance;
        self.active_quick_glance_bounds = Some(plan.target_bounds);
        let main_entity = cx.entity();
        self.quick_glance_lifecycle = QuickGlanceLifecycle::Opening { generation };
        cx.notify();

        cx.spawn(async move |this, cx| {
            run_quick_glance_open_task(
                this,
                main_entity,
                target,
                plan,
                (top_clearance, avoid_hud),
                generation,
                cx,
            )
            .await;
        })
        .detach();
    }

    /// Dismisses Quick-Glance when its window loses OS focus and records blur debounce time.
    pub fn dismiss_quick_glance_on_blur(&mut self, cx: &mut Context<Self>) {
        self.last_quick_glance_blur = Some(Instant::now());
        self.close_quick_glance(cx);
    }

    /// Closes any active or pending Quick-Glance popover window safely via deferred removal.
    pub fn close_quick_glance(&mut self, cx: &mut Context<Self>) {
        if let Some(old_win) = self.take_quick_glance_for_shutdown() {
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
        }
        cx.notify();
    }

    pub(crate) fn is_hud_expecting_generation(&self, generation: u64) -> bool {
        self.hud_generation == generation
            && matches!(
                self.hud_lifecycle,
                HudOverlayLifecycle::Opening { generation: g } if g == generation
            )
    }

    /// Opens (or re-anchors) the Gaming HUD overlay window at `self.state.hud_corner`.
    pub fn open_hud_overlay(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.open_hud_overlay_inner(Some(window), None, cx);
    }

    fn probe_hud_overlay_support(
        window: Option<&Window>,
        server: OverlayDisplayServer,
    ) -> crate::overlay_sys::OverlaySupportProbe {
        match window {
            Some(win) => crate::overlay_sys::probe_overlay_support(win, server),
            None => match server {
                OverlayDisplayServer::Wayland => {
                    if crate::overlay_sys::wayland_layer_shell_available() {
                        crate::overlay_sys::OverlaySupportProbe::Supported
                    } else {
                        crate::overlay_sys::OverlaySupportProbe::ConfirmedUnsupported
                    }
                }
                OverlayDisplayServer::MacOs | OverlayDisplayServer::Headless => {
                    crate::overlay_sys::OverlaySupportProbe::Supported
                }
                OverlayDisplayServer::X11 | OverlayDisplayServer::Windows => {
                    crate::overlay_sys::OverlaySupportProbe::Unverified
                }
            },
        }
    }

    fn resolve_hud_target(
        window: Option<&Window>,
        server: OverlayDisplayServer,
        preserved: Option<HudTargetAnchor>,
        live_hud_scale_factor: Option<f32>,
        cx: &gpui::App,
    ) -> ResolvedHudTarget {
        let to_candidate = |d: Rc<dyn gpui::PlatformDisplay>| DisplayCandidate {
            id: d.id(),
            visible_bounds: d.visible_bounds(),
        };
        let window_display = window.and_then(|win| win.display(cx)).map(to_candidate);
        let (window_x11_monitor_bounds, x11_active_monitors) =
            if server == OverlayDisplayServer::X11 {
                if preserved.is_some() {
                    window
                        .and_then(crate::overlay_sys::resolve_x11_monitor_layout)
                        .map_or((None, Vec::new()), |(containing, all)| {
                            (Some(containing), all)
                        })
                } else {
                    (
                        window.and_then(crate::overlay_sys::resolve_x11_monitor_bounds),
                        Vec::new(),
                    )
                }
            } else {
                (None, Vec::new())
            };
        let window_scale_factor = window.map_or(1.0, |win| win.scale_factor().max(0.1));
        let displays: Vec<DisplayCandidate> = cx.displays().into_iter().map(to_candidate).collect();
        let primary_display = cx.primary_display().map(to_candidate);
        resolve_hud_placement_target(
            preserved,
            HudTargetQuery {
                server,
                window_display,
                window_x11_monitor_bounds,
                x11_active_monitors: &x11_active_monitors,
                window_scale_factor,
                live_hud_scale_factor,
                displays: &displays,
                primary_display,
            },
        )
    }

    fn open_hud_overlay_inner(
        &mut self,
        window: Option<&Window>,
        preserved_target: Option<HudTargetAnchor>,
        cx: &mut Context<Self>,
    ) {
        if self.is_offline_report_mode() {
            return;
        }
        let live_hud_scale_factor = if let Some(old_win) = self.take_hud_for_shutdown() {
            let live_scale = (preserved_target.is_some()
                && window.is_none_or(|win| win.window_handle().window_id() != old_win.window_id()))
            .then(|| {
                old_win
                    .update(cx, |_, win, _| win.scale_factor().max(0.1))
                    .ok()
            })
            .flatten();
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
            live_scale
        } else {
            None
        };
        let _ = self.poll_sources();
        let generation = self.hud_generation;

        let server = window.map_or_else(
            crate::overlay_sys::fallback_display_server_for_process,
            |win| {
                let raw_handle = raw_window_handle::HasWindowHandle::window_handle(win)
                    .ok()
                    .map(|h| h.as_raw());
                detect_display_server(raw_handle)
            },
        );
        if server == OverlayDisplayServer::Wayland && self.wayland_layer_shell_unsupported {
            self.open_hud_in_window(cx);
            return;
        }
        match Self::probe_hud_overlay_support(window, server) {
            crate::overlay_sys::OverlaySupportProbe::Supported => {}
            crate::overlay_sys::OverlaySupportProbe::ConfirmedUnsupported => {
                if server == OverlayDisplayServer::Wayland {
                    self.wayland_layer_shell_unsupported = true;
                }
                self.open_hud_in_window(cx);
                return;
            }
            crate::overlay_sys::OverlaySupportProbe::Unverified => {
                self.open_hud_in_window(cx);
                return;
            }
        }

        let resolved =
            Self::resolve_hud_target(window, server, preserved_target, live_hud_scale_factor, cx);
        let corner = self.state.hud_corner;
        let top_clearance = self.current_overlay_toolbar_clearance(cx);
        let avoid_qg = self
            .is_quick_glance_open()
            .then_some(self.active_quick_glance_bounds)
            .flatten();
        let Some(plan) = build_overlay_window_plan_avoiding(
            server,
            corner,
            resolved.overlay_bounds,
            resolved.display_id,
            top_clearance,
            avoid_qg,
        ) else {
            self.open_hud_in_window(cx);
            return;
        };
        self.active_hud_target = Some(HudTargetAnchor {
            display_id: resolved.display_id,
            x11_monitor_bounds: resolved.x11_monitor_bounds,
            scale_factor: resolved.scale_factor,
        });
        self.active_hud_bounds = Some(plan.target_bounds);
        self.last_overlay_clearance = top_clearance;
        let target_scale = resolved.scale_factor;
        let main_entity = cx.entity();

        self.hud_lifecycle = HudOverlayLifecycle::Opening { generation };
        cx.notify();

        // Detach instead of storing a droppable `Task` so orphan cleanup runs to completion if toggled/closed mid-open.
        cx.spawn(async move |this, cx| {
            run_hud_open_task(
                this,
                main_entity,
                plan,
                corner,
                generation,
                target_scale,
                cx,
            )
            .await;
        })
        .detach();
    }

    /// Closes any active or pending Gaming HUD overlay window safely via deferred removal.
    pub fn close_hud_overlay(&mut self, cx: &mut Context<Self>) {
        if let Some(old_win) = self.take_hud_for_shutdown() {
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
        }
        cx.notify();
    }

    /// Opens the Gaming HUD card inside the main workspace corner fallback (reopening the main window if closed in tray).
    pub fn open_hud_in_window(&mut self, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() {
            return;
        }
        if let Some(old_win) = self.take_hud_for_shutdown() {
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
        }
        self.active_hud_bounds = None;
        self.active_hud_target = None;
        self.hud_lifecycle = HudOverlayLifecycle::InWindow;
        if self.main_window_id.is_none() {
            self.request_open_main_window(cx);
        }
        cx.notify();
    }

    /// Cycles the Gaming HUD corner and re-anchors an active detached HUD from global menus or the main window.
    pub fn cycle_hud_corner_from_app(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() {
            return;
        }
        self.state.apply_action(GuiAction::CycleHudCorner);
        if self.is_hud_active() && !self.is_hud_in_window() {
            let hud_target = self.active_hud_target;
            self.open_hud_overlay_inner(window, hud_target, cx);
        }
        cx.notify();
    }

    /// Falls back to the in-window HUD card only if `hud_window_id` matches the active detached HUD.
    pub fn fallback_hud_to_in_window_if_matching(
        &mut self,
        hud_window_id: WindowId,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            &self.hud_lifecycle,
            HudOverlayLifecycle::Open { window, .. } if window.window_id() == hud_window_id
        ) {
            self.open_hud_in_window(cx);
        }
    }

    fn take_quick_glance_for_shutdown(&mut self) -> Option<WindowHandle<QuickGlanceView>> {
        self.quick_glance_generation = self.quick_glance_generation.wrapping_add(1);
        self.active_quick_glance_bounds = None;
        match std::mem::replace(
            &mut self.quick_glance_lifecycle,
            QuickGlanceLifecycle::Closed,
        ) {
            QuickGlanceLifecycle::Closed | QuickGlanceLifecycle::Opening { .. } => None,
            QuickGlanceLifecycle::Open { window } => Some(window),
        }
    }

    fn handle_quick_glance_window_closed(&mut self, closed_id: WindowId, cx: &mut Context<Self>) {
        if let QuickGlanceLifecycle::Open { window } = &self.quick_glance_lifecycle
            && window.window_id() == closed_id
        {
            self.quick_glance_generation = self.quick_glance_generation.wrapping_add(1);
            self.active_quick_glance_bounds = None;
            self.quick_glance_lifecycle = QuickGlanceLifecycle::Closed;
            cx.notify();
        }
    }

    fn take_hud_for_shutdown(&mut self) -> Option<WindowHandle<HudOverlayView>> {
        self.hud_generation = self.hud_generation.wrapping_add(1);
        self.active_hud_bounds = None;
        self.active_hud_target = None;
        match std::mem::replace(&mut self.hud_lifecycle, HudOverlayLifecycle::Closed) {
            HudOverlayLifecycle::Closed
            | HudOverlayLifecycle::Opening { .. }
            | HudOverlayLifecycle::InWindow => None,
            HudOverlayLifecycle::Open { window, .. } => Some(window),
        }
    }

    fn handle_hud_window_closed(&mut self, closed_id: WindowId, cx: &mut Context<Self>) {
        if let HudOverlayLifecycle::Open { window, .. } = &self.hud_lifecycle
            && window.window_id() == closed_id
        {
            self.hud_generation = self.hud_generation.wrapping_add(1);
            self.active_hud_bounds = None;
            self.active_hud_target = None;
            self.hud_lifecycle = HudOverlayLifecycle::Closed;
            cx.notify();
        }
    }

    fn reanchor_hud_after_corner_change(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.is_hud_active() && !self.is_hud_in_window() {
            let hud_target = self.active_hud_target;
            self.open_hud_overlay_inner(Some(window), hud_target, cx);
        }
    }

    fn dispatch_gui_action(&mut self, action: GuiAction, window: &Window, cx: &mut Context<Self>) {
        if self.is_offline_report_mode()
            && !matches!(
                action,
                GuiAction::OpenPreferences
                    | GuiAction::OpenReportPreview
                    | GuiAction::CloseReportPreview
                    | GuiAction::CopyReportJson
                    | GuiAction::CopyReportSummary
                    | GuiAction::ExportReport
                    | GuiAction::ReopenReport
                    | GuiAction::ToggleTheme
                    | GuiAction::SetTheme(_)
                    | GuiAction::ToggleDensity
            )
        {
            return;
        }
        match action {
            GuiAction::ToggleHudOverlay => self.toggle_hud_overlay(window, cx),
            GuiAction::ToggleQuickGlance => self.toggle_quick_glance(Some(window), cx),
            GuiAction::CycleHudCorner => {
                self.state.apply_action(GuiAction::CycleHudCorner);
                self.reanchor_hud_after_corner_change(window, cx);
                cx.notify();
            }
            GuiAction::ToggleTheme | GuiAction::SetTheme(_) | GuiAction::ToggleDensity => {
                self.state.apply_action(action);
                self.remember_appearance(action, cx);
                self.sync_platform_appearance(window, cx);
                cx.notify();
            }
            GuiAction::OpenSettings => {
                self.open_settings(cx);
                cx.notify();
            }
            GuiAction::OpenPreferences => {
                self.open_preferences(cx);
                cx.notify();
            }
            GuiAction::OpenManageLenses => {
                self.fleet.close();
                self.sizing.close();
                self.mcp.close();
                self.open_manager_tab(crate::manage::ManageTab::Lenses, cx);
                cx.notify();
            }
            GuiAction::OpenManageHosts => {
                self.fleet.close();
                self.sizing.close();
                self.mcp.close();
                self.open_manager_tab(crate::manage::ManageTab::Hosts, cx);
                cx.notify();
            }
            GuiAction::OpenSettingsBackup => {
                self.fleet.close();
                self.sizing.close();
                self.mcp.close();
                self.open_settings_backup(cx);
            }
            GuiAction::ToggleMcpAccess => self.toggle_mcp_modal(cx),
            GuiAction::DiagnoseHost => self.open_active_diagnostics(None, cx),
            GuiAction::ToggleFleetOverview => self.toggle_fleet_overview(cx),
            GuiAction::ToggleSizing => self.toggle_sizing_modal(cx),
            GuiAction::OpenReportPreview => {
                self.open_report_modal();
                cx.notify();
            }
            GuiAction::CloseReportPreview => {
                self.close_report_modal();
                cx.notify();
            }
            GuiAction::CopyReportJson => {
                self.copy_report_json(cx);
                cx.notify();
            }
            GuiAction::CopyReportSummary => {
                self.copy_report_summary(cx);
                cx.notify();
            }
            GuiAction::ExportReport => {
                self.export_report_local();
                cx.notify();
            }
            GuiAction::ReopenReport => {
                self.reopen_saved_report();
                cx.notify();
            }
            other => {
                self.state.apply_action(other);
                cx.notify();
            }
        }
    }

    fn close_side_modals(&mut self) {
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
    }

    pub(crate) fn open_report_modal(&mut self) {
        if self.settings.open || self.manager.open {
            return;
        }
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        self.state.open_report_preview();
        self.report_scroll = ScrollHandle::new();
        self.report_status_epoch = self.report_status_epoch.wrapping_add(1);
    }

    pub(crate) fn close_report_modal(&mut self) {
        self.state.close_report_preview();
        self.report_scroll = ScrollHandle::new();
    }

    pub(crate) fn copy_report_json(&mut self, cx: &mut Context<Self>) {
        let result = self
            .state
            .active_or_built_report()
            .and_then(|rep| rep.to_json_pretty());
        self.state.ensure_report_modal_open();
        match result {
            Ok(json) => {
                let bytes = json.len();
                cx.write_to_clipboard(ClipboardItem::new_string(json));
                self.state.report_status =
                    Some(format!("Copied redacted JSON ({bytes} bytes) to clipboard"));
            }
            Err(err) => {
                self.state.report_status = Some(format!("Copy JSON failed: {err}"));
            }
        }
        self.report_status_epoch = self.report_status_epoch.wrapping_add(1);
    }

    pub(crate) fn copy_report_summary(&mut self, cx: &mut Context<Self>) {
        let result = self.state.active_or_built_report();
        self.state.ensure_report_modal_open();
        match result {
            Ok(rep) => {
                let summary = rep.render_text_summary();
                let bytes = summary.len();
                cx.write_to_clipboard(ClipboardItem::new_string(summary));
                self.state.report_status = Some(format!(
                    "Copied redacted summary ({bytes} bytes) to clipboard"
                ));
            }
            Err(err) => {
                self.state.report_status = Some(format!("Copy summary failed: {err}"));
            }
        }
        self.report_status_epoch = self.report_status_epoch.wrapping_add(1);
    }

    pub(crate) fn export_report_local(&mut self) {
        self.state.apply_action(GuiAction::ExportReport);
        self.report_status_epoch = self.report_status_epoch.wrapping_add(1);
    }

    pub(crate) fn reopen_saved_report(&mut self) {
        self.state.apply_action(GuiAction::ReopenReport);
        self.report_scroll = ScrollHandle::new();
        self.report_status_epoch = self.report_status_epoch.wrapping_add(1);
    }

    fn scroll_report(&mut self, delta: isize) {
        const LINE_STEP_PX: f32 = 18.0;
        self.state.move_report_scroll(delta);
        let cur = self.report_scroll.offset();
        let max = self.report_scroll.max_offset();
        let max_scroll_y = (max.y / px(1.0)).max(0.0);
        let cur_y = cur.y / px(1.0);
        let next_y = (cur_y - (delta as f32) * LINE_STEP_PX).clamp(-max_scroll_y, 0.0);
        self.report_scroll.set_offset(point(cur.x, px(next_y)));
    }

    /// Next adaptive poll timer delay matching telemetry cadence and window visibility.
    #[must_use]
    pub fn next_poll_delay(&self) -> Duration {
        match &self.source {
            TelemetrySource::LiveMulti(_) => {
                let visibility = if self.main_window_id.is_none() {
                    LiveWindowVisibility::ClosedInTray
                } else if self.state.is_window_active() {
                    LiveWindowVisibility::Active
                } else {
                    LiveWindowVisibility::Inactive
                };
                let awaiting_initial =
                    self.state.history().is_empty() && self.state.last_poll_error.is_none();
                compute_live_poll_delay(
                    awaiting_initial,
                    visibility,
                    self.is_hud_open() || self.is_quick_glance_open(),
                )
            }
            TelemetrySource::DemoMulti {
                tick_ms, last_tick, ..
            }
            | TelemetrySource::DemoSingle {
                tick_ms, last_tick, ..
            } => compute_demo_poll_delay(*tick_ms, last_tick.elapsed()),
            TelemetrySource::OfflineReport | TelemetrySource::Detached => {
                Duration::from_secs(3_600)
            }
        }
    }

    fn poll_sources(&mut self) -> bool {
        let mut changed = false;
        match &mut self.source {
            TelemetrySource::LiveMulti(manager) => {
                let _ = manager.retry_dead_workers();
                changed = self.state.apply_peer_updates(manager.drain_updates());
            }
            TelemetrySource::DemoMulti {
                hosts,
                tick_ms,
                last_tick,
            } => {
                if last_tick.elapsed() >= Duration::from_millis(*tick_ms) {
                    *last_tick = Instant::now();
                    for (idx, sim) in hosts.iter_mut().enumerate() {
                        if let Ok(snap) = sim.collect() {
                            self.state.push_peer_snapshot(idx, snap);
                            changed = true;
                        }
                    }
                }
            }
            TelemetrySource::DemoSingle {
                sim,
                tick_ms,
                last_tick,
            } => {
                if last_tick.elapsed() >= Duration::from_millis(*tick_ms) {
                    *last_tick = Instant::now();
                    match sim.collect() {
                        Ok(snap) => {
                            self.state.push_local_snapshot(snap);
                            changed = true;
                        }
                        Err(err) => {
                            self.state.last_poll_error = Some(err.to_string());
                            changed = true;
                        }
                    }
                }
            }
            TelemetrySource::OfflineReport | TelemetrySource::Detached => {}
        }
        if self.apply_pending_handoff_if_ready() {
            changed = true;
        }
        if self.state.refresh_markers_file() {
            changed = true;
        }
        changed
    }

    fn scrub_from_position(&mut self, pos_x: Pixels) -> bool {
        let Some(bounds) = self.ribbon_bounds.get() else {
            return false;
        };
        let width_px = bounds.size.width / px(1.0);
        if width_px <= 1.0 {
            return false;
        }
        let ratio = (pos_x - bounds.origin.x) / bounds.size.width;
        self.state.scrub_to_ratio(ratio)
    }

    fn handle_scrub_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.state.is_scrubbing() {
            if ev.pressed_button == Some(MouseButton::Left) {
                if self.scrub_from_position(ev.position.x) {
                    cx.notify();
                }
            } else {
                self.state.end_scrubbing();
                cx.notify();
            }
        }
    }

    fn handle_scrub_mouse_up(&mut self, cx: &mut Context<Self>) {
        if self.state.is_scrubbing() {
            self.state.end_scrubbing();
            cx.notify();
        }
    }

    fn toggle_palette_view(&mut self) {
        // Preserve any open/reopened report document across Command Palette invocation
        // so report actions (`Copy JSON`, `Export`) act on the exact displayed report.
        self.state.apply_action(GuiAction::TogglePalette);
        self.reset_palette_scroll();
    }

    fn close_palette_view(&mut self) {
        self.state.close_palette();
        self.reset_palette_scroll();
    }

    fn reset_palette_scroll(&mut self) {
        self.palette_scroll = ScrollHandle::new();
    }

    fn sync_palette_scroll_after_query(&mut self) {
        self.reset_palette_scroll();
        if self.state.palette_selected > 0 {
            self.palette_scroll
                .scroll_to_item(self.state.palette_selected);
        }
    }

    fn quit_offline_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let quit_cb = self.quit_app_cb.clone();
        let _ = self.detach_sessions_for_shutdown(ShutdownReason::OfflineQuit);
        if let Some(cb) = quit_cb {
            cx.defer(move |cx| cb(cx));
        } else {
            window.remove_window();
        }
    }

    fn handle_offline_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if self.prefs_ui.open {
            if ks.key == "escape" {
                self.close_preferences(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.state.is_report_modal_open() {
            self.handle_report_modal_key(event, cx);
            return;
        }
        let has_shortcut_modifier =
            ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt;
        if has_shortcut_modifier || event.is_held {
            return;
        }
        match ks.key.as_str() {
            "r" | "enter" => {
                self.open_report_modal();
                cx.stop_propagation();
                cx.notify();
            }
            "o" => {
                self.reopen_saved_report();
                cx.stop_propagation();
                cx.notify();
            }
            "q" => {
                self.quit_offline_window(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn handle_global_modal_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let ks = &event.keystroke;
        let cmd_or_ctrl = ks.modifiers.platform || ks.modifiers.control;
        if cmd_or_ctrl
            && ks.modifiers.shift
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("o")
        {
            if !event.is_held {
                self.toggle_hud_overlay(window, cx);
            }
            cx.stop_propagation();
            return true;
        }
        if cmd_or_ctrl
            && ks.modifiers.shift
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("g")
        {
            if !event.is_held {
                self.toggle_quick_glance(Some(window), cx);
            }
            cx.stop_propagation();
            return true;
        }
        if cmd_or_ctrl && !ks.modifiers.alt && ks.key == "," {
            if !event.is_held {
                self.close_palette_view();
                self.open_settings(cx);
                cx.notify();
            }
            cx.stop_propagation();
            return true;
        }
        if !self.settings.open
            && !self.prefs_ui.open
            && cmd_or_ctrl
            && ks.key == "m"
            && ks.modifiers.shift
        {
            if !event.is_held {
                self.open_manager(cx);
            }
            cx.stop_propagation();
            return true;
        }
        false
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" && self.is_quick_glance_open() {
            self.close_quick_glance(cx);
            cx.stop_propagation();
            return;
        }
        if self.is_offline_report_mode() {
            self.handle_offline_key_down(event, window, cx);
            return;
        }
        if self.handle_global_modal_shortcut(event, window, cx) {
            return;
        }
        let ks = &event.keystroke;
        let cmd_or_ctrl = ks.modifiers.platform || ks.modifiers.control;
        if self.settings.open {
            self.handle_settings_key(event, cx);
            cx.stop_propagation();
            return;
        }
        if self.prefs_ui.open {
            if ks.key == "escape" {
                self.close_preferences(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if cmd_or_ctrl && !ks.modifiers.alt && ks.key.eq_ignore_ascii_case("k") {
            if !event.is_held {
                self.toggle_palette_view();
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        if self.state.palette_open {
            self.handle_palette_key(event, window, cx);
            return;
        }

        if self.state.is_report_modal_open() {
            self.handle_report_modal_key(event, cx);
            return;
        }

        let has_shortcut_modifier =
            ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt;
        // GPUI Linux lowercases keystrokes to "m" and carries uppercase "M" in key_char;
        // real Shift+M sets modifiers.shift. Accept both without altering lowercase "m" or C/X.
        let effective_key = effective_workspace_mcp_key(ks);
        match map_workspace_key(effective_key, has_shortcut_modifier, event.is_held) {
            WorkspaceKeyOutcome::Ignore => return,
            WorkspaceKeyOutcome::Action(action) => self.dispatch_gui_action(action, window, cx),
            WorkspaceKeyOutcome::StepScrub(delta) => self.state.step_scrub(delta),
            WorkspaceKeyOutcome::MoveWorkload(delta) => self.state.move_workload_selection(delta),
            WorkspaceKeyOutcome::ToggleInspector => self.state.toggle_inspector(),
            WorkspaceKeyOutcome::CycleHost => self.cycle_host_flushing_deferred(),
            WorkspaceKeyOutcome::Escape if !self.handle_workspace_escape() => return,
            WorkspaceKeyOutcome::Escape => {}
        }
        cx.notify();
    }

    fn execute_palette_action(
        &mut self,
        action: GuiAction,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.close_palette_view();
        if !matches!(
            action,
            GuiAction::OpenReportPreview
                | GuiAction::CloseReportPreview
                | GuiAction::CopyReportJson
                | GuiAction::CopyReportSummary
                | GuiAction::ExportReport
                | GuiAction::ReopenReport
        ) {
            self.state.close_report_preview();
        }
        self.dispatch_gui_action(action, window, cx);
    }

    fn handle_workspace_escape(&mut self) -> bool {
        if self.state.inspector_open {
            self.state.apply_action(GuiAction::CloseInspector);
            true
        } else if self.state.is_scrubbed() {
            self.state.return_to_live();
            true
        } else if self.state.handoff_notice.take().is_some()
            || self.state.host_notice.take().is_some()
            || self.state.lens_notice.take().is_some()
        {
            true
        } else if self.fleet.view.return_on_escape {
            self.fleet.view.return_on_escape = false;
            self.open_fleet_overview_inner();
            true
        } else {
            false
        }
    }

    fn current_fleet_snapshot(&self) -> baro_core::fleet::FleetSnapshot {
        self.state
            .fleet_snapshot(self.fleet.view.sort, "", self.is_demo_source())
    }

    fn open_fleet_overview_inner(&mut self) {
        if self.is_offline_report_mode() || self.settings.open || self.manager.open {
            return;
        }
        self.close_palette_view();
        self.close_report_modal();
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        let active_key = self
            .state
            .active_peer_origin()
            .map(baro_core::hosts::PeerOrigin::preference_key);
        let snapshot = self.current_fleet_snapshot();
        self.fleet.open(active_key, &snapshot);
    }

    /// Opens the native all-hosts Fleet Overview while preserving saved sort, filter, selection, and scroll.
    pub fn open_fleet_overview(&mut self, cx: &mut Context<Self>) {
        self.open_fleet_overview_inner();
        cx.notify();
    }

    /// Closes Fleet Overview without discarding selected host, sort, filter, or scroll.
    pub fn close_fleet_overview(&mut self, cx: &mut Context<Self>) {
        self.fleet.close();
        cx.notify();
    }

    /// Opens the Hardware Sizing dialog (`S`), loading demo data synchronously or live rollups off-thread.
    pub fn open_sizing_modal(&mut self, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() || self.settings.open || self.manager.open {
            return;
        }
        self.close_palette_view();
        self.close_report_modal();
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.mcp.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        self.load_sizing_window(self.sizing.load.window, cx);
    }

    /// Closes the Hardware Sizing dialog without discarding cached state.
    pub fn close_sizing_modal(&mut self, cx: &mut Context<Self>) {
        self.sizing.close();
        cx.notify();
    }

    /// Toggles the Hardware Sizing dialog open or closed.
    pub fn toggle_sizing_modal(&mut self, cx: &mut Context<Self>) {
        if self.sizing.open {
            self.close_sizing_modal(cx);
        } else {
            self.open_sizing_modal(cx);
        }
    }

    pub(crate) fn select_sizing_window(
        &mut self,
        window: baro_core::sizing::SizingWindow,
        cx: &mut Context<Self>,
    ) {
        self.load_sizing_window(window, cx);
    }

    pub(crate) fn refresh_sizing_modal(&mut self, cx: &mut Context<Self>) {
        self.load_sizing_window(self.sizing.load.window, cx);
    }

    fn load_sizing_window(
        &mut self,
        window: baro_core::sizing::SizingWindow,
        cx: &mut Context<Self>,
    ) {
        self.sizing.open = true;
        if self.is_demo_source() {
            let scenario = match self.state.active_view().host_label {
                "mbp-m4" => baro_core::sim::SimScenario::AgentsMemory,
                "win-gaming" => baro_core::sim::SimScenario::GamingStutter,
                _ => baro_core::sim::SimScenario::MlDataloader,
            };
            self.sizing.load.show_demo(scenario, window);
            cx.notify();
            return;
        }
        let generation = self.sizing.load.begin_live_load(window);
        cx.notify();
        let task = cx.background_spawn(async move {
            barod::rollup_store::query_default_sizing_report(window, None)
                .map_err(|err| err.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.sizing.load.apply_result(generation, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn sizing_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
            return;
        }
        let key = ks.key.as_str();
        if ev.is_held && matches!(key, "escape" | "s" | "S" | "2" | "7" | "3" | "r") {
            return;
        }
        match key {
            "escape" | "s" | "S" => self.close_sizing_modal(cx),
            "2" => self.select_sizing_window(baro_core::sizing::SizingWindow::Hours48, cx),
            "7" => self.select_sizing_window(baro_core::sizing::SizingWindow::Days7, cx),
            "3" => self.select_sizing_window(baro_core::sizing::SizingWindow::Days30, cx),
            "r" => self.refresh_sizing_modal(cx),
            _ => {}
        }
    }

    /// Opens the MCP read-only access dialog (`M` or Command Palette).
    pub fn open_mcp_modal(&mut self, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() || self.settings.open || self.manager.open {
            return;
        }
        self.close_palette_view();
        self.close_report_modal();
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        if self.is_demo_source() {
            self.mcp.open_demo();
        } else {
            self.mcp.open_live();
        }
        cx.notify();
    }

    /// Closes the MCP read-only access dialog and clears any one-time revealed bearer token.
    pub fn close_mcp_modal(&mut self, cx: &mut Context<Self>) {
        self.mcp.close();
        cx.notify();
    }

    /// Toggles the MCP read-only access dialog open or closed.
    pub fn toggle_mcp_modal(&mut self, cx: &mut Context<Self>) {
        if self.mcp.open {
            self.close_mcp_modal(cx);
        } else {
            self.open_mcp_modal(cx);
        }
    }

    fn mcp_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if self.mcp.editing_label {
            match ks.key.as_str() {
                "escape" | "enter" => {
                    self.mcp.editing_label = false;
                    cx.notify();
                }
                "backspace" => {
                    self.mcp.pop_label_char();
                    cx.notify();
                }
                _ if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform => {
                    if let Some(text) = ks.key_char.as_deref() {
                        for ch in text.chars() {
                            self.mcp.push_label_char(ch);
                        }
                        cx.notify();
                    }
                }
                _ => {}
            }
            return;
        }
        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
            return;
        }
        let key = effective_mcp_modal_key(ks);
        if ev.is_held
            && matches!(
                key,
                "escape"
                    | "M"
                    | "1"
                    | "2"
                    | "3"
                    | "4"
                    | "t"
                    | "e"
                    | "r"
                    | "n"
                    | "c"
                    | "C"
                    | "x"
                    | "X"
                    | "p"
            )
        {
            return;
        }
        match key {
            "escape" | "M" => {
                self.close_mcp_modal(cx);
                return;
            }
            "1" => self.mcp.toggle_tool(0),
            "2" => self.mcp.toggle_tool(1),
            "3" => self.mcp.toggle_tool(2),
            "4" => self.mcp.toggle_tool(3),
            "t" => self.mcp.cycle_ttl(),
            "e" => self.mcp.editing_label = true,
            "n" => {
                self.mcp.editing_label = false;
                self.mcp.create_grant();
            }
            "c" => {
                let Some((_, token)) = &self.mcp.revealed else {
                    return;
                };
                cx.write_to_clipboard(ClipboardItem::new_string(token.clone()));
                self.mcp.notice = Some((String::from("Copied bearer token."), false));
            }
            "C" => {
                let Some((_, token)) = &self.mcp.revealed else {
                    return;
                };
                let cmd = format!("BARO_MCP_TOKEN=\"{token}\" baro mcp serve");
                cx.write_to_clipboard(ClipboardItem::new_string(cmd));
                self.mcp.notice = Some((String::from("Copied client command."), false));
            }
            "j" | "down" => self.mcp.select_next(),
            "k" | "up" => self.mcp.select_prev(),
            "x" => self.mcp.revoke_selected(),
            "X" => self.mcp.revoke_all(),
            "p" => self.mcp.prune_inactive(),
            "r" => self.mcp.refresh_and_scroll(),
            _ => return,
        }
        cx.notify();
    }

    /// Toggles Fleet Overview open or closed.
    pub fn toggle_fleet_overview(&mut self, cx: &mut Context<Self>) {
        if self.fleet.open {
            self.close_fleet_overview(cx);
        } else {
            self.open_fleet_overview(cx);
        }
    }

    pub(crate) fn set_fleet_sort(
        &mut self,
        sort: baro_core::fleet::FleetSort,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.current_fleet_snapshot();
        self.fleet.set_sort(sort, &snapshot);
        cx.notify();
    }

    pub(crate) fn clear_fleet_filter(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.current_fleet_snapshot();
        self.fleet.clear_filter(&snapshot);
        cx.notify();
    }

    pub(crate) fn click_fleet_row(
        &mut self,
        origin_key: &str,
        label: &str,
        open_now: bool,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.current_fleet_snapshot();
        self.fleet.select_row(origin_key, label, &snapshot);
        if open_now {
            let outcome = self.fleet.open_selected(&snapshot);
            self.finish_fleet_outcome(outcome, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn toggle_fleet_diagnostics(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.current_fleet_snapshot();
        let outcome = self.fleet.toggle_diagnostics(&snapshot);
        self.finish_fleet_outcome(outcome, cx);
    }

    pub(crate) fn open_selected_fleet_host(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.current_fleet_snapshot();
        let outcome = self.fleet.open_selected(&snapshot);
        self.finish_fleet_outcome(outcome, cx);
    }

    fn fleet_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        if ev.is_held && matches!(key, "enter" | "escape" | "f" | "F" | "s" | "d") {
            return;
        }
        let command = ks.modifiers.control || ks.modifiers.platform;
        if command && key.eq_ignore_ascii_case("v") && self.fleet.view.filter_editing {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let snapshot = self.current_fleet_snapshot();
                self.fleet.paste_filter(&text, &snapshot);
                cx.notify();
            }
            return;
        }
        let typed = ks
            .key_char
            .as_deref()
            .or_else(|| (key.chars().count() == 1).then_some(key));
        let non_typing_mod = command || (ks.modifiers.alt && !ev.prefer_character_input);
        let snapshot = self.current_fleet_snapshot();
        let outcome = self.fleet.handle_key(
            &snapshot,
            key,
            ks.modifiers.shift,
            command,
            non_typing_mod,
            typed,
        );
        self.finish_fleet_outcome(outcome, cx);
    }

    fn finish_fleet_outcome(&mut self, outcome: FleetGuiOutcome, cx: &mut Context<Self>) {
        match outcome {
            FleetGuiOutcome::Ignored => return,
            FleetGuiOutcome::Changed | FleetGuiOutcome::Close => {}
            FleetGuiOutcome::OpenHost { origin_key, .. } => {
                if let Some(origin) = self.state.peer_origin_by_key(&origin_key) {
                    let _ = self.select_host_by_origin_flushing_deferred(&origin);
                } else {
                    self.fleet.view.notice = Some(String::from(
                        "Selected host is no longer connected; select another host",
                    ));
                    self.fleet.open = true;
                }
            }
            FleetGuiOutcome::OpenDiagnostics { origin_key, .. } => {
                self.open_diagnostics_from_fleet(&origin_key, cx);
            }
        }
        cx.notify();
    }

    fn handle_palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        match ks.key.as_str() {
            "escape" if !event.is_held => self.close_palette_view(),
            "down" => {
                self.state.move_palette_selection(1);
                self.palette_scroll
                    .scroll_to_item(self.state.palette_selected);
            }
            "up" => {
                self.state.move_palette_selection(-1);
                self.palette_scroll
                    .scroll_to_item(self.state.palette_selected);
            }
            "enter" if !event.is_held => match self.state.resolve_selected_palette_action() {
                crate::state::PaletteEnterOutcome::Execute(action) => {
                    self.execute_palette_action(action, window, cx);
                }
                crate::state::PaletteEnterOutcome::CloseEmpty => {
                    self.close_palette_view();
                }
                crate::state::PaletteEnterOutcome::RemovedHostBlocked => {}
            },
            "backspace" => {
                let mut next = self.state.palette_query.clone();
                let _ = next.pop();
                self.state.set_palette_query(next);
                self.sync_palette_scroll_after_query();
            }
            _ => {
                let allow_char = event.prefer_character_input
                    || (!ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt);
                if allow_char
                    && let Some(ch) = &ks.key_char
                    && !ch.chars().any(char::is_control)
                {
                    let mut next = self.state.palette_query.clone();
                    next.push_str(ch);
                    self.state.set_palette_query(next);
                    self.sync_palette_scroll_after_query();
                } else {
                    return;
                }
            }
        }
        cx.notify();
    }

    fn handle_report_modal_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let has_shortcut_modifier =
            ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt;
        if has_shortcut_modifier && ks.key.as_str() != "escape" {
            return;
        }
        match ks.key.as_str() {
            "escape" | "r" if !event.is_held => self.close_report_modal(),
            "c" if !event.is_held => self.copy_report_json(cx),
            "m" if !event.is_held => self.copy_report_summary(cx),
            "x" if !event.is_held => self.export_report_local(),
            "o" if !event.is_held => self.reopen_saved_report(),
            "j" | "down" => self.scroll_report(1),
            "k" | "up" => self.scroll_report(-1),
            "pagedown" => self.scroll_report(12),
            "pageup" => self.scroll_report(-12),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Focusable for BaroGuiView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BaroGuiView {
    pub(crate) fn palette(&self) -> GuiPalette {
        let palette = self.state.resolved_palette();
        if self.display.high_contrast {
            palette.high_contrast()
        } else {
            palette
        }
    }

    fn system_text_scale(&self, cx: &gpui::App) -> f32 {
        self.display.text_scale.max(cx.text_scale_factor())
    }

    fn text_scale(&self, cx: &gpui::App) -> f32 {
        self.text_size_override
            .unwrap_or_else(|| self.system_text_scale(cx))
    }

    fn frame_style(&self, peers: &[GuiPeerSummary], window: &Window) -> UiFrameStyle {
        let short_viewport = window.viewport_size().height < px(600.0);
        let mut metrics = self.state.density.metrics();
        if short_viewport {
            metrics.row_height_px = 19.0;
            metrics.ribbon_track_height_px = 12.0;
            metrics.section_pad_y = 3.0;
        } else if window.viewport_size().height < px(740.0) {
            let compact = Density::Compact.metrics();
            metrics.row_height_px = compact.row_height_px;
            metrics.ribbon_track_height_px = compact.ribbon_track_height_px;
            metrics.section_pad_y = 4.0;
        }
        let scale = window.rem_size() / px(16.);
        metrics.row_height_px *= scale;
        metrics.ribbon_track_height_px *= scale;
        metrics.rail_width_px *= scale;
        metrics.inspector_width_px *= scale;
        let mut chrome = self.state.platform_chrome();
        chrome.toolbar_height_px *= scale;
        UiFrameStyle {
            chrome,
            metrics,
            opacity: if self.display.high_contrast {
                1.0
            } else {
                self.state.effective_opacity_for(peers)
            },
            is_fullscreen: window.is_fullscreen(),
            accessibility: window.is_a11y_active(),
            viewport_height: if short_viewport {
                ViewportHeight::Short
            } else {
                ViewportHeight::Regular
            },
            root_focused: self.focus_handle.is_focused(window),
        }
    }
}

impl BaroGuiView {
    /// Active host's workspace scroll handle, preserved by stable [`PeerOrigin`] across
    /// refreshes, peer reorderings, and host switches.
    #[must_use]
    pub fn active_workspace_scroll_handle(&mut self) -> ScrollHandle {
        let key = self.state.active_peer_origin().map_or_else(
            || String::from("local"),
            baro_core::hosts::PeerOrigin::preference_key,
        );
        self.workspace_scrolls.entry(key).or_default().clone()
    }

    fn render_workspace_shell(
        &mut self,
        pal: &GuiPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.is_offline_report_mode() {
            return self.render_offline_shell(pal, window, cx);
        }
        let peers = self.state.peer_summaries();
        self.workspace_scrolls.retain(|key, _| {
            peers
                .iter()
                .any(|peer| peer.origin.preference_key() == *key)
        });
        let style = self.frame_style(&peers, window);
        let viewport_w = window.viewport_size().width / px(1.0);
        let available = viewport_w - MONITOR_WIDTH_PX * self.text_scale(cx);
        let rail_auto_collapsed = available < style.metrics.rail_width_px;
        let rail_reflow = rail_auto_collapsed != self.state.is_rail_auto_collapsed();
        let filtered_palette = self
            .state
            .sync_rail_viewport_and_palette(rail_auto_collapsed, &peers);
        let hide_rail = self.state.rail_collapsed || rail_auto_collapsed;
        if rail_reflow && !hide_rail {
            self.motion.rail = Transition::settled(1.);
        }
        let inspector_w = style
            .metrics
            .inspector_width_px
            .min((viewport_w - 24.0).max(220.0));

        let workspace_scroll = self.active_workspace_scroll_handle();
        let mut focus = std::mem::take(&mut self.workspace_focus);
        focus.begin_frame();
        let (dashboard, host_label) = {
            let view = self.state.active_view();
            self.motion.advance(
                &self.prefs_ui,
                &self.state,
                hide_rail,
                view.ribbon.cursor_ratio,
                window,
            );
            let toolbar = self.render_toolbar(&view, pal, style, &mut focus, cx);
            let body = self.render_dashboard_body(
                &view,
                &mut DashboardBodyCtx {
                    peers: &peers,
                    workspace_scroll: &workspace_scroll,
                    focus: &mut focus,
                    hide_rail,
                    available,
                    viewport_w,
                    inspector_w,
                },
                pal,
                style,
                window,
                cx,
            );
            let dashboard = div()
                .size_full()
                .flex()
                .flex_col()
                .child(toolbar)
                .child(body);
            (dashboard, view.host_label.to_owned())
        };
        focus.finish_frame(
            window,
            !self.modal_open(),
            self.state.selected_workload_id.as_deref(),
            &self.focus_handle,
            cx,
        );
        self.workspace_focus = focus;

        let content = div()
            .relative()
            .flex_1()
            .size_full()
            .child(dashboard::Dashboard {
                content: dashboard,
                covered: self.modal_open(),
            });
        self.append_modal_overlays(content, pal, &host_label, &filtered_palette, window, cx)
    }

    fn render_offline_shell(
        &mut self,
        pal: &GuiPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let peers = self.state.peer_summaries();
        let style = self.frame_style(&peers, window);
        let host_alias = self.state.report_preview().map_or_else(
            || String::from("offline-report"),
            |r| r.host_alias.as_str().to_owned(),
        );
        let toolbar = self.render_offline_toolbar(&host_alias, pal, style, cx);
        let card = self.render_offline_summary_card(&host_alias, pal, style.chrome, cx);

        let dashboard = div().size_full().flex().flex_col().child(toolbar).child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .bg(pal.bg_canvas)
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .child(card),
        );

        let content = div()
            .relative()
            .flex_1()
            .size_full()
            .child(dashboard::Dashboard {
                content: dashboard,
                covered: self.modal_open(),
            });
        self.append_modal_overlays(content, pal, &host_alias, &[], window, cx)
    }

    fn render_offline_toolbar_actions(
        &self,
        pal: &GuiPalette,
        control_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(self.workspace_button(
                "open-prefs-btn",
                "Appearance",
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.open_preferences(cx);
                    cx.notify();
                }),
            ))
            .child(self.workspace_button(
                "open-report-btn",
                "Report",
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    if this.state.is_report_modal_open() {
                        this.close_report_modal();
                    } else {
                        this.open_report_modal();
                    }
                    cx.notify();
                }),
            ))
            .child(self.workspace_button(
                "offline-quit-btn",
                "Quit",
                pal,
                control_radius_px,
                cx.listener(|this, _, window, cx| {
                    this.quit_offline_window(window, cx);
                }),
            ))
    }

    fn render_offline_toolbar(
        &self,
        host_alias: &str,
        pal: &GuiPalette,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let chrome = style.chrome;
        div()
            .debug_selector(|| String::from("baro-toolbar"))
            .h(px(chrome.toolbar_height_px))
            .overflow_hidden()
            .bg(pal.bg_rail_surface)
            .border_b_1()
            .border_color(pal.border_hairline)
            .child(
                div()
                    .size_full()
                    .px_3()
                    .when(chrome.unified_titlebar && !style.is_fullscreen, |el| {
                        el.pl(px(chrome.toolbar_leading_inset_px))
                    })
                    .gap_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(pal.accent_soft)
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(pal.accent_text)
                                    .child("Offline"),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(host_alias.to_owned()),
                            )
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_xs()
                                    .text_color(pal.text_secondary)
                                    .child("Read-only incident report · No live telemetry"),
                            ),
                    )
                    .child(self.render_offline_toolbar_actions(pal, chrome.control_radius_px, cx)),
            )
    }

    fn offline_summary_lines(&self) -> Vec<String> {
        let mut summary_lines = Vec::new();
        if let Some(rep) = self.state.report_preview() {
            summary_lines.push(format!("Host alias: {}", rep.host_alias.as_str()));
            summary_lines.push(format!(
                "Coverage: {} ({} samples)",
                rep.coverage.status.label(),
                rep.coverage.sample_count
            ));
            summary_lines.push(format!("Baseline: {}", baseline_label(&rep.baseline)));
            let schema_suffix = format!(".v{}", rep.schema_version);
            let schema_label = if rep.schema.ends_with(&schema_suffix) {
                rep.schema.clone()
            } else {
                format!("{} v{}", rep.schema, rep.schema_version)
            };
            summary_lines.push(format!("Schema: {schema_label}"));
        }
        if let Some(name) = self
            .state
            .last_exported_report_path()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            summary_lines.push(format!("File: {name}"));
        }
        summary_lines
    }

    fn render_offline_summary_card(
        &self,
        host_alias: &str,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut meta_col = div().flex().flex_col().gap_1();
        for (idx, line) in self.offline_summary_lines().into_iter().enumerate() {
            meta_col = meta_col.child(
                div()
                    .id(SharedString::from(format!("offline-summary-line-{idx}")))
                    .role(gpui::Role::Label)
                    .aria_label(line.clone())
                    .aria_value(line.clone())
                    .font_family(MONO_FONT)
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(line),
            );
        }

        div()
            .id("offline-report-card")
            .debug_selector(|| String::from("baro-offline-card"))
            .role(gpui::Role::Region)
            .aria_label(format!("Offline incident report · {host_alias}"))
            .w_full()
            .max_w(rems(34.0))
            .p_5()
            .rounded(px(chrome.modal_radius_px))
            .border_1()
            .border_color(pal.border_hairline)
            .bg(pal.bg_rail)
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .id("offline-heading")
                            .role(gpui::Role::Heading)
                            .aria_label("Offline incident report")
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Offline incident report"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child("Read-only offline viewer · Original host not required · Zero live connections"),
                    ),
            )
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(pal.border_hairline)
                    .child(meta_col),
            )
            .child(self.render_offline_summary_actions(pal, chrome.control_radius_px, cx))
    }

    fn render_offline_summary_actions(
        &self,
        pal: &GuiPalette,
        control_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .pt_2()
            .border_t_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(self.workspace_button(
                "offline-open-report-btn",
                "Open report  r",
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.open_report_modal();
                    cx.notify();
                }),
            ))
            .child(self.workspace_button(
                "offline-reopen-report-btn",
                "Reopen file  o",
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.reopen_saved_report();
                    cx.notify();
                }),
            ))
            .child(self.workspace_button(
                "offline-quit-card-btn",
                "Quit  q",
                pal,
                control_radius_px,
                cx.listener(|this, _, window, cx| {
                    this.quit_offline_window(window, cx);
                }),
            ))
    }

    fn append_modal_overlays(
        &mut self,
        mut content: Div,
        pal: &GuiPalette,
        host_label: &str,
        filtered_palette: &[crate::actions::CommandEntry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let chrome = self.state.platform_chrome();
        let viewport_h = window.viewport_size().height;
        if self.state.palette_open {
            content = content.child(self.render_palette_modal(
                pal,
                chrome,
                viewport_h,
                filtered_palette,
                cx,
            ));
        }
        if let Some(panel) = &self.state.panel {
            content = content.child(self.investigation_panel(panel, pal, cx));
        }
        if self.settings.open {
            content = content.child(self.render_settings_modal(pal, chrome, host_label, cx));
        }
        if self.prefs_ui.open {
            content = content.child(self.render_prefs_modal(pal, chrome, window, cx));
        } else if !self.prefs_ui.focus_handles.is_empty() {
            self.prefs_ui.focus_handles.clear();
        }
        if self.manager.open {
            content = content.child(self.management_sheet(pal, cx));
        }
        if self.backup.open && !self.state.palette_open {
            content = content.child(render_backup_modal(&self.backup, pal, chrome, cx));
        }
        if self.diagnostics.open && !self.state.palette_open {
            content = content.child(render_diagnostics_modal(&self.diagnostics, pal, chrome, cx));
        }
        if self.fleet.open && !self.state.palette_open {
            let snapshot = self.current_fleet_snapshot();
            self.fleet.reconcile(&snapshot);
            content = content.child(render_fleet_modal(&self.fleet, &snapshot, pal, chrome, cx));
        }
        if self.sizing.open && !self.state.palette_open {
            content = content.child(render_sizing_modal(&self.sizing, pal, chrome, cx));
        }
        if self.mcp.open && !self.state.palette_open {
            content = content.child(render_mcp_modal(&self.mcp, pal, chrome, cx));
        }
        if self.state.is_report_modal_open() && !self.state.palette_open {
            content = content.child(render_report_modal(
                ReportModalInput {
                    report: self.state.report_preview(),
                    is_reopened: self.state.is_report_reopened(),
                    is_offline_session: self.is_offline_report_mode(),
                    status: self.state.report_status.as_deref(),
                    status_epoch: self.report_status_epoch,
                    scroll_handle: &self.report_scroll,
                },
                pal,
                chrome,
                cx,
            ));
        }
        content
    }
}

struct DashboardBodyCtx<'a> {
    peers: &'a [GuiPeerSummary],
    workspace_scroll: &'a ScrollHandle,
    focus: &'a mut WorkspaceFocusState,
    hide_rail: bool,
    available: f32,
    viewport_w: f32,
    inspector_w: f32,
}

impl BaroGuiView {
    fn render_dashboard_body(
        &self,
        view: &ActiveGuiView<'_>,
        ctx: &mut DashboardBodyCtx<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let rail_amount = self.motion.rail.value_at(Instant::now());
        let rail = (!ctx.hide_rail).then(|| {
            div()
                .flex_shrink_0()
                .h_full()
                .overflow_hidden()
                .w(px(style.metrics.rail_width_px))
                .opacity(rail_amount.clamp(0.0, 1.0))
                .child(self.render_left_rail(view, ctx.peers, pal, style, ctx.focus, cx))
        });
        let sidebar_w = rail.as_ref().map_or(0., |_| style.metrics.rail_width_px);
        let inspector_overlay = ctx.available < sidebar_w + ctx.inspector_w;
        let net_layout = network_row_layout(
            ctx.viewport_w - sidebar_w,
            self.state.inspector_open && !inspector_overlay,
            ctx.inspector_w,
            window.rem_size() / px(1.0),
            style.metrics,
        );
        let workspace = self.render_workspace(
            view,
            WorkspaceRenderCtx {
                scroll: ctx.workspace_scroll,
                focus: ctx.focus,
                network_layout: net_layout,
            },
            pal,
            style,
            cx,
        );
        let inspector_amount = self.motion.inspector.value_at(Instant::now());
        let inspector = self.state.inspector_open.then(|| {
            self.render_inspector(
                view,
                pal,
                InspectorLayout {
                    width_px: ctx.inspector_w,
                    overlay: inspector_overlay,
                },
                style,
                ctx.focus,
                cx,
            )
            .opacity(inspector_amount.clamp(0.0, 1.0))
        });
        let (inline_inspector, overlay_inspector) = if inspector_overlay {
            (None, inspector)
        } else {
            (inspector, None)
        };
        let in_window_hud = self
            .is_hud_in_window()
            .then(|| self.render_in_window_hud(view, pal, style.chrome, window));

        div()
            .relative()
            .flex()
            .flex_row()
            .flex_1()
            .min_h(px(0.0))
            .overflow_hidden()
            .children(rail)
            .child(workspace)
            .children(inline_inspector)
            .children(in_window_hud)
            .children(overlay_inspector)
    }

    fn sync_modal_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_open() {
            if self.return_focus.is_none() {
                self.return_focus = Some(
                    window
                        .focused(cx)
                        .as_ref()
                        .unwrap_or(&self.focus_handle)
                        .downgrade(),
                );
                self.focus_handle.focus(window, cx);
            } else if (!self.prefs_ui.open && !self.focus_handle.is_focused(window))
                || (self.prefs_ui.open && !self.focus_handle.contains_focused(window, cx))
            {
                self.focus_handle.focus(window, cx);
            }
        } else if let Some(previous) = self.return_focus.take() {
            previous
                .upgrade()
                .as_ref()
                .unwrap_or(&self.focus_handle)
                .focus(window, cx);
        }
    }
}

impl BaroGuiView {
    fn sync_pre_shell_render_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prefs_ui.sync == AppearanceSync::Pending {
            self.sync_platform_appearance(window, cx);
        }
        window.set_rem_size(px(16.0 * self.text_scale(cx)));
        self.reposition_overlays_for_clearance(Some(window), cx);
        self.sync_modal_focus(window, cx);
    }

    fn record_and_emit_debug_state(&mut self, window: &Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        self.handoff_rt.last_window_metrics = Some(DebugWindowMetrics {
            width_px: viewport.width / px(1.0),
            height_px: viewport.height / px(1.0),
            scale_factor: window.scale_factor(),
            focused: window.is_window_active(),
            visible: window.is_visible(),
        });
        self.maybe_emit_debug_state(cx);
    }
}

impl Render for BaroGuiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_pre_shell_render_state(window, cx);
        let pal = self.palette();
        let content = self.render_workspace_shell(&pal, window, cx);
        self.record_and_emit_debug_state(window, cx);

        div()
            .id("baro-root")
            .role(gpui::Role::Application)
            .aria_label("Baro")
            .size_full()
            .flex()
            .flex_col()
            .bg(if self.prefs_ui.prefs.glass {
                pal.bg_window
            } else {
                pal.bg_canvas
            })
            .text_color(pal.text_primary)
            .font_family(SANS_FONT)
            .font_features(tabular_features())
            .on_action::<crate::actions::AboutBaro>(cx.listener(|this, _, _, cx| {
                if !this.manager.open && !this.settings.open {
                    this.backup.close();
                }
                this.show_information(GuiAction::About, cx);
            }))
            .on_action::<crate::actions::GettingStarted>(cx.listener(|this, _, _, cx| {
                if !this.is_offline_report_mode() {
                    if !this.manager.open && !this.settings.open {
                        this.backup.close();
                    }
                    this.show_information(GuiAction::Guide, cx);
                }
            }))
            .on_action::<crate::actions::ManagePreferences>(cx.listener(|this, _, _, cx| {
                if !this.is_offline_report_mode() {
                    this.open_manager(cx);
                }
            }))
            .on_action::<crate::actions::DaemonSettings>(cx.listener(|this, _, _, cx| {
                if !this.is_offline_report_mode() {
                    this.close_palette_view();
                    this.open_settings(cx);
                    cx.notify();
                }
            }))
            .on_action::<OpenPreferences>(cx.listener(|this, _, _, cx| {
                this.open_preferences(cx);
                cx.notify();
            }))
            .track_focus(&self.focus_handle)
            .on_action::<CloseWindow>(cx.listener(|this, _, window, cx| {
                if !this.keep_alive_in_tray {
                    this.close_hud_overlay(cx);
                    this.close_quick_glance(cx);
                }
                window.remove_window();
            }))
            .on_action::<ToggleHudOverlay>(cx.listener(|this, _, window, cx| {
                if !this.is_offline_report_mode() {
                    this.toggle_hud_overlay(window, cx);
                }
            }))
            .on_action::<ToggleQuickGlance>(cx.listener(|this, _, window, cx| {
                if !this.is_offline_report_mode() {
                    this.toggle_quick_glance(Some(window), cx);
                }
            }))
            .on_action::<CycleTrayReadout>(cx.listener(|this, _, window, cx| {
                if !this.is_offline_report_mode() {
                    this.dispatch_gui_action(GuiAction::CycleTrayReadout, window, cx);
                }
            }))
            .on_action::<CycleHudCorner>(cx.listener(|this, _, window, cx| {
                if !this.is_offline_report_mode() {
                    this.dispatch_gui_action(GuiAction::CycleHudCorner, window, cx);
                }
            }))
            .on_key_down(cx.listener(Self::route_key))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                this.handle_scrub_mouse_move(ev, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.handle_scrub_mouse_up(cx);
                }),
            )
            .child(content)
    }
}

impl BaroGuiView {
    fn render_in_window_hud(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        window: &Window,
    ) -> Div {
        let viewport = window.viewport_size();
        // Exclude the fixed top toolbar so the card stays inside its clipped workspace parent.
        let workspace_size = size(
            viewport.width,
            (viewport.height - px(chrome.toolbar_height_px)).max(px(0.0)),
        );
        let (hud_w, hud_h, margin) = in_window_hud_rect(workspace_size);
        let readout = build_hud_readout(view);
        let card = render_hud_card(
            &readout,
            pal,
            size(hud_w, hud_h),
            self.state.effective_theme_tag(),
            Some(px(chrome.hud_radius_px)),
            Some("In-window"),
        );
        let holder = div().absolute().w(hud_w).h(hud_h).child(card);
        match self.state.hud_corner {
            HudCorner::TopRight => holder.top(margin).right(margin),
            HudCorner::TopLeft => holder.top(margin).left(margin),
            HudCorner::BottomRight => holder.bottom(margin).right(margin),
            HudCorner::BottomLeft => holder.bottom(margin).left(margin),
        }
    }

    fn route_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let modifiers = &ev.keystroke.modifiers;
        if (modifiers.platform || modifiers.control)
            && !modifiers.alt
            && matches!(key, "=" | "+" | "-" | "_" | "0")
        {
            let system = self.system_text_scale(cx);
            let scale = self.text_scale(cx);
            self.text_size_override = match key {
                "0" => None,
                "=" | "+" if scale < system.max(2.) => Some((scale + 0.125).min(system.max(2.))),
                "-" | "_" if scale > 1. => Some((scale - 0.125).max(1.)),
                _ => self.text_size_override,
            }
            .filter(|new| {
                // A step from a zoom limit can cross a fractional system scale.
                let crossed =
                    (scale < system && *new >= system) || (scale > system && *new <= system);
                !crossed && (*new - system).abs() > f32::EPSILON
            });
            self.reposition_overlays_for_clearance(Some(window), cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        let plain = !modifiers.control && !modifiers.alt && !modifiers.platform;
        if plain && (!self.modal_open() || self.prefs_ui.open) && key == "tab" {
            if self.prefs_ui.open {
                self.prefs_ui.last_scrolled_focus.set(None);
            } else {
                self.workspace_focus.clear_scroll_caches();
            }
            if ev.keystroke.modifiers.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            cx.stop_propagation();
            return;
        }
        if plain && !self.modal_open() && !self.focus_handle.is_focused(window) {
            match key {
                "enter" | "space" => return,
                "escape" => {
                    self.focus_handle.focus(window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.diagnostics.open {
            self.diagnostics_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.backup.open {
            self.backup_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.fleet.open {
            self.fleet_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.sizing.open {
            self.sizing_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.mcp.open {
            self.mcp_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.manager.open {
            self.manage_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if self.investigation_key(ev, cx) {
            return;
        }
        self.handle_key_down(ev, window, cx);
    }

    fn modal_open(&self) -> bool {
        self.manager.open
            || self.backup.open
            || self.diagnostics.open
            || self.fleet.open
            || self.sizing.open
            || self.mcp.open
            || self.settings.open
            || self.prefs_ui.open
            || self.state.palette_open
            || self.state.panel.is_some()
            || self.state.is_report_modal_open()
    }

    fn workspace_button(
        &self,
        id: &'static str,
        label: &str,
        pal: &GuiPalette,
        radius: f32,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    ) -> Stateful<Div> {
        toolbar_btn(id, label, false, pal, radius, on_click)
            .tab_index(0)
            .tab_stop(!self.modal_open())
            .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas))
    }

    fn render_toolbar_host_switcher(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        control_radius_px: f32,
        focus: &mut WorkspaceFocusState,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let host_health = view
            .evaluated
            .as_ref()
            .map_or(HealthState::Healthy, |ev| ev.health);
        let host_aria = format!("Switch host · {}", view.host_label);
        let tab_stop = !self.modal_open();
        let (_, track) = focus.track_handle("toolbar-host-switcher-btn", tab_stop, cx);
        div()
            .id("toolbar-host-switcher-btn")
            .role(gpui::Role::Button)
            .aria_label(host_aria)
            .debug_selector(|| String::from("baro-toolbar-host-switcher"))
            .track_focus(&track)
            .tab_index(0)
            .tab_stop(tab_stop)
            .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas))
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_2()
            .py(px(3.0))
            .rounded(px(control_radius_px))
            .border_1()
            .border_color(pal.border_hairline)
            .hover(|s| s.bg(pal.bg_hover).border_color(pal.border_strong))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(pal.text_primary)
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.open_host_picker();
                this.host_picker_scroll = ScrollHandle::new();
                this.host_picker_scroll
                    .scroll_to_item(this.state.active_host_index());
                cx.notify();
            }))
            .child(dot_badge(pal.status_color(host_health)))
            .child(view.host_label.to_string())
            .child(div().text_color(pal.text_secondary).child("▾"))
    }

    fn render_toolbar(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        focus: &mut WorkspaceFocusState,
        cx: &mut Context<Self>,
    ) -> Div {
        let chrome = style.chrome;
        let rail_auto_collapsed = self.state.is_rail_auto_collapsed();
        let show_host_switcher = rail_auto_collapsed || self.state.rail_collapsed;
        let tab_stop = !self.modal_open();
        let mut left = div()
            .flex_1()
            .h_full()
            .min_w(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap_2();
        if !rail_auto_collapsed {
            let (_, rail_btn_focus) = focus.track_handle("toggle-rail-btn", tab_stop, cx);
            left = left.child(
                self.workspace_button(
                    "toggle-rail-btn",
                    "Sidebar",
                    pal,
                    chrome.control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        this.state.apply_action(GuiAction::ToggleRail);
                        cx.notify();
                    }),
                )
                .track_focus(&rail_btn_focus),
            );
        }
        if show_host_switcher {
            left = left.child(self.render_toolbar_host_switcher(
                view,
                pal,
                chrome.control_radius_px,
                focus,
                cx,
            ));
        }

        // AppKit handles dragging natively in the transparent titlebar band when `app_owns_titlebar_drag` is false.
        let mut title_drag = div()
            .flex_1()
            .min_w(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap_2();
        if !show_host_switcher {
            title_drag = title_drag.child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(view.host_label.to_string()),
            );
        }
        let title_drag = title_drag.child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_xs()
                .text_color(pal.text_secondary)
                .child(self.toolbar_title_subtitle(view)),
        );

        div()
            .debug_selector(|| String::from("baro-toolbar"))
            .h(px(chrome.toolbar_height_px))
            .overflow_hidden()
            .bg(pal.bg_rail_surface)
            .border_b_1()
            .border_color(pal.border_hairline)
            .child(
                div()
                    .size_full()
                    .px_3()
                    .when(chrome.unified_titlebar && !style.is_fullscreen, |el| {
                        el.pl(px(chrome.toolbar_leading_inset_px))
                    })
                    .gap_2()
                    .opacity(style.opacity)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(left.child(title_drag))
                    .child(self.render_toolbar_actions(pal, chrome.control_radius_px, cx)),
            )
    }

    fn toolbar_title_subtitle(&self, view: &ActiveGuiView<'_>) -> String {
        let status =
            format_peer_status_with_transport(view.peer_status, self.state.active_peer_transport());
        let latest_ts = self.state.history().latest().map(|s| s.timestamp_ms);
        let gap_suffix = latest_ts
            .and_then(|ts| {
                self.state.active_stale_gaps().last().filter(|g| {
                    g.is_recent(
                        ts,
                        baro_core::pairing::StaleGapMarker::RECENT_DISPLAY_WINDOW_MS,
                    )
                })
            })
            .map_or_default(|g| format!(" · gap {}s", g.duration_ms().div_ceil(1_000).max(1)));
        format!("{} · {status}{gap_suffix}", self.state.lens_label())
    }

    fn render_toolbar_actions(
        &self,
        pal: &GuiPalette,
        control_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let palette_shortcut = if cfg!(target_os = "macos") {
            "Search  ⌘K"
        } else {
            "Search  Ctrl+K"
        };
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .when(self.source.is_demo(), |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(pal.text_muted)
                        .child("Sample data"),
                )
            })
            .child(self.workspace_button(
                "manage-btn",
                "Manage",
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.close_side_modals();
                    this.open_manager(cx);
                }),
            ))
            .child(self.workspace_button(
                "open-palette-btn",
                palette_shortcut,
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.toggle_palette_view();
                    cx.notify();
                }),
            ))
            .child(self.workspace_button(
                "open-prefs-btn",
                "Appearance",
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.open_preferences(cx);
                    cx.notify();
                }),
            ))
            .child(
                toolbar_btn(
                    "open-report-btn",
                    "Report",
                    self.state.is_report_modal_open(),
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        if this.state.is_report_modal_open() {
                            this.close_report_modal();
                        } else {
                            this.open_report_modal();
                        }
                        cx.notify();
                    }),
                )
                .tab_index(0)
                .tab_stop(!self.modal_open())
                .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas)),
            )
            .child(
                toolbar_btn(
                    "open-fleet-btn",
                    "Fleet",
                    self.fleet.open,
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| this.toggle_fleet_overview(cx)),
                )
                .aria_label("Fleet overview")
                .tab_index(0)
                .tab_stop(!self.modal_open())
                .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas)),
            )
            .child(
                toolbar_btn(
                    "open-sizing-btn",
                    "Sizing",
                    self.sizing.open,
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| this.toggle_sizing_modal(cx)),
                )
                .aria_label("Hardware sizing")
                .tab_index(0)
                .tab_stop(!self.modal_open())
                .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas)),
            )
    }

    fn render_lens_list(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        focus: &mut WorkspaceFocusState,
        cx: &mut Context<Self>,
    ) -> Div {
        let active_lens = self.state.lens;
        let resolved_lens = if self.state.is_scrubbed() {
            view.snapshot.as_deref().map_or(active_lens, |snap| {
                self.state.lenses.resolved(active_lens, snap)
            })
        } else {
            self.state.lenses.resolved_live_with_hold(
                active_lens,
                self.state.history(),
                self.state.active_auto_hold(),
            )
        };
        let tab_stop = !self.modal_open();
        let mut lens_col = div().flex().flex_col().gap_0p5();
        for (idx, label) in self.state.lenses.visible().enumerate() {
            let focus_scroll = focus.rail_focus_scroll(
                SharedString::from(format!("rail-lens-{}", label.to_lowercase())),
                tab_stop,
                &self.rail_scroll,
                cx,
            );
            lens_col = lens_col.child(Self::render_rail_lens_row(
                (idx, label),
                active_lens,
                resolved_lens,
                focus_scroll,
                pal,
                chrome,
                cx,
            ));
        }
        lens_col
            .child(self.render_rail_action_button(
                (
                    "rail-preview",
                    "Preview lenses",
                    "Preview lenses…",
                    pal.accent_text,
                ),
                tab_stop,
                pal,
                focus,
                cx.listener(|this, _, _, cx| {
                    this.state.apply_action(GuiAction::PreviewLenses);
                    cx.notify();
                }),
                cx,
            ))
            .child(self.render_rail_action_button(
                (
                    "rail-manage-lenses",
                    "Manage lenses",
                    "Manage lenses…",
                    pal.text_secondary,
                ),
                tab_stop,
                pal,
                focus,
                cx.listener(|this, _, _, cx| {
                    this.open_manager_tab(crate::manage::ManageTab::Lenses, cx);
                }),
                cx,
            ))
    }

    fn render_rail_action_button(
        &self,
        spec: (&'static str, &'static str, &'static str, Hsla),
        tab_stop: bool,
        pal: &GuiPalette,
        focus: &mut WorkspaceFocusState,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (id, aria_label, label, text_color) = spec;
        let focus_scroll = focus.rail_focus_scroll(id, tab_stop, &self.rail_scroll, cx);
        let track = focus_scroll.focus_handle.clone();
        div()
            .relative()
            .px_2()
            .py_1()
            .rounded_md()
            .text_xs()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(aria_label)
            .track_focus(&track)
            .tab_index(0)
            .tab_stop(tab_stop)
            .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas))
            .debug_selector(move || String::from(id))
            .cursor_pointer()
            .text_color(text_color)
            .on_click(on_click)
            .child(scroll_into_view_probe(focus_scroll))
            .child(label)
    }

    fn render_rail_footer(retained_span: &str, pal: &GuiPalette) -> Div {
        div()
            .debug_selector(|| String::from("baro-rail-footer"))
            .flex_shrink_0()
            .pt_2()
            .border_t_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_col()
            .gap_1()
            .child(mono_text(
                &format!("History {retained_span}"),
                pal.text_muted,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child("Space pause  Enter inspect  r report"),
            )
    }

    fn render_host_list(
        &self,
        peers: &[GuiPeerSummary],
        pal: &GuiPalette,
        chrome: PlatformChrome,
        focus: &mut WorkspaceFocusState,
        cx: &mut Context<Self>,
    ) -> Div {
        let active_idx = self.state.active_host_index();
        let tab_stop = !self.modal_open();
        let mut host_col = div().flex().flex_col().gap_0p5();
        for peer in peers {
            let focus_scroll = focus.rail_focus_scroll(
                SharedString::from(format!("rail-host-{}", peer.origin.preference_key())),
                tab_stop,
                &self.rail_scroll,
                cx,
            );
            host_col = host_col.child(Self::render_rail_host_row(
                peer,
                peer.host_idx == active_idx,
                focus_scroll,
                pal,
                chrome,
                cx,
            ));
        }
        host_col
            .child(self.render_rail_action_button(
                (
                    "rail-fleet-overview",
                    "Fleet overview",
                    "Fleet overview…",
                    pal.accent_text,
                ),
                tab_stop,
                pal,
                focus,
                cx.listener(|this, _, _, cx| {
                    this.open_fleet_overview(cx);
                }),
                cx,
            ))
            .child(self.render_rail_action_button(
                (
                    "rail-manage-hosts",
                    "Manage hosts",
                    "Manage hosts…",
                    pal.text_secondary,
                ),
                tab_stop,
                pal,
                focus,
                cx.listener(|this, _, _, cx| {
                    this.fleet.close();
                    this.sizing.close();
                    this.mcp.close();
                    this.open_manager_tab(crate::manage::ManageTab::Hosts, cx);
                }),
                cx,
            ))
    }

    fn render_left_rail(
        &self,
        view: &ActiveGuiView<'_>,
        peers: &[GuiPeerSummary],
        pal: &GuiPalette,
        style: UiFrameStyle,
        focus: &mut WorkspaceFocusState,
        cx: &mut Context<Self>,
    ) -> Div {
        let retained_span = history_span(self.state.history());
        let short_viewport = style.is_short_viewport();
        let host_col = self.render_host_list(peers, pal, style.chrome, focus, cx);
        let lens_col = self.render_lens_list(view, pal, style.chrome, focus, cx);
        div()
            .debug_selector(|| String::from("baro-left-rail"))
            .h_full()
            .w(px(style.metrics.rail_width_px))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(pal.bg_rail_surface)
            .border_r_1()
            .border_color(pal.border_hairline)
            .p_3()
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .gap_2()
                    .opacity(style.opacity)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("rail-content-scroll")
                                    .debug_selector(|| String::from("baro-rail-scroll"))
                                    .track_scroll(&self.rail_scroll)
                                    .min_h(px(0.0))
                                    .flex_1()
                                    .overflow_y_scroll()
                                    .pr_1()
                                    .flex()
                                    .flex_col()
                                    .when(short_viewport, gpui::Styled::gap_2p5)
                                    .when(!short_viewport, gpui::Styled::gap_4)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .child(section_heading("Hosts · Latest readings", pal))
                                            .child(host_col),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .child(section_heading("Lenses", pal))
                                            .child(lens_col),
                                    ),
                            )
                            .child(scroll_overflow_indicator(
                                self.rail_scroll.clone(),
                                pal.bg_rail,
                                pal,
                                "baro-rail-scroll-cue",
                            )),
                    )
                    .child(Self::render_rail_footer(&retained_span, pal)),
            )
    }

    fn render_rail_host_row(
        peer: &GuiPeerSummary,
        is_active: bool,
        focus_scroll: PrefsFocusScroll,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let host_idx = peer.host_idx;
        let watts_label = if peer.power_label.is_empty() {
            "--"
        } else {
            peer.power_label.as_str()
        };
        let status_label = format_peer_status_with_transport(&peer.status, peer.primary_transport);
        let row_bg = if is_active {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        };
        let track = focus_scroll.focus_handle.clone();

        div()
            .id(SharedString::from(format!(
                "rail-host-{}",
                peer.origin.preference_key()
            )))
            .debug_selector(move || format!("baro-rail-host-{host_idx}"))
            .role(gpui::Role::RadioButton)
            .aria_label(peer.label.as_str().to_owned())
            .aria_description(format!("{status_label} · {watts_label}"))
            .aria_toggled(is_active.into())
            .track_focus(&track)
            .tab_index(0)
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|s| s.bg(pal.accent_soft).border_color(pal.accent))
            .relative()
            .px_1p5()
            .py(px(4.0))
            .rounded(px(chrome.row_radius_px))
            .bg(row_bg)
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .on_click(cx.listener({
                let origin = peer.origin.clone();
                move |this, _, _, cx| {
                    let _ = this.select_host_by_origin_flushing_deferred(&origin);
                    cx.notify();
                }
            }))
            .child(scroll_into_view_probe(focus_scroll))
            .when(chrome.fluent_active_indicator && is_active, |el| {
                el.child(fluent_active_pill(pal.accent, "baro-fluent-active-host"))
            })
            .child(
                div()
                    .debug_selector(move || format!("baro-rail-host-content-{host_idx}"))
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w(px(0.0))
                            .child(dot_badge(pal.status_color(peer.health)))
                            .child(
                                div()
                                    .debug_selector(move || {
                                        format!("baro-rail-host-label-{host_idx}")
                                    })
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .truncate()
                                    .child(peer.label.as_str().to_string()),
                            ),
                    )
                    .child(Self::render_rail_host_meta_row(
                        status_label,
                        watts_label,
                        pal,
                    )),
            )
    }

    fn render_rail_host_meta_row(status_label: String, watts_label: &str, pal: &GuiPalette) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1()
            .min_w(px(0.0))
            .child(
                div()
                    .min_w(px(0.0))
                    .text_xs()
                    .text_color(pal.text_muted)
                    .truncate()
                    .child(status_label),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .font_family(MONO_FONT)
                    .font_features(tabular_features())
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(watts_label.to_owned()),
            )
    }

    fn render_rail_lens_row(
        spec: (usize, &str),
        active_lens: usize,
        resolved_lens: usize,
        focus_scroll: PrefsFocusScroll,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (idx, label) = spec;
        let key_label = lens_shortcut(idx);
        let selected = active_lens == idx;
        let auto_target = active_lens != idx && resolved_lens == idx;
        let row_bg = if selected {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        };
        let track = focus_scroll.focus_handle.clone();

        div()
            .id(SharedString::from(format!(
                "rail-lens-{}",
                label.to_lowercase()
            )))
            .debug_selector(move || format!("baro-rail-lens-{idx}"))
            .role(gpui::Role::RadioButton)
            .aria_label(label.to_string())
            .aria_toggled(selected.into())
            .track_focus(&track)
            .tab_index(0)
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|s| s.bg(pal.accent_soft).border_color(pal.accent))
            .relative()
            .px_1p5()
            .py(px(4.0))
            .rounded(px(chrome.row_radius_px))
            .bg(row_bg)
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.set_lens(idx);
                cx.notify();
            }))
            .child(scroll_into_view_probe(focus_scroll))
            .when(chrome.fluent_active_indicator && selected, |el| {
                el.child(fluent_active_pill(pal.accent, "baro-fluent-active-lens"))
            })
            .child(
                div()
                    .debug_selector(move || format!("baro-rail-lens-content-{idx}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.0))
                    .when(!key_label.is_empty(), |el| {
                        el.child(
                            div()
                                .px_1()
                                .rounded(px(3.0))
                                .border_1()
                                .border_color(pal.border_hairline)
                                .text_xs()
                                .text_color(pal.text_secondary)
                                .child(key_label),
                        )
                    })
                    .child(div().text_xs().truncate().child(label.to_string())),
            )
            .when(auto_target, |el| {
                el.child(
                    div()
                        .debug_selector(move || format!("baro-rail-lens-active-{idx}"))
                        .text_xs()
                        .text_color(pal.accent_text)
                        .child("Active"),
                )
            })
    }

    fn workspace_health_banner_copy<'a>(
        &self,
        view: &'a ActiveGuiView<'_>,
    ) -> (HealthState, &'a str, &'a str) {
        if view.snapshot.is_none() && self.state.is_scrubbed() {
            (
                HealthState::Notice,
                "Selected sample expired",
                "Return to live or select another sample.",
            )
        } else if let Some(err) = view.last_poll_error {
            view.evaluated
                .as_ref()
                .map(baro_core::explain::banner_verdict)
                .filter(|b| b.state != HealthState::Healthy)
                .map_or((HealthState::Notice, "Peer status", err), |last| {
                    (last.state, last.title, err)
                })
        } else if view.peer_status.is_waiting() {
            (
                HealthState::Notice,
                "Peer status",
                "Waiting for a fresh sample.",
            )
        } else if let Some(ev) = &view.evaluated {
            let banner = baro_core::explain::banner_verdict(ev);
            (banner.state, banner.title, banner.detail)
        } else {
            (HealthState::Healthy, "Waiting", "Collecting telemetry")
        }
    }

    fn render_workspace(
        &self,
        view: &ActiveGuiView<'_>,
        mut ws: WorkspaceRenderCtx<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let pad_x = px(style.metrics.section_pad_x);
        let pad_y = px(style.metrics.section_pad_y);
        let short_viewport = style.is_short_viewport();
        let expired = view.snapshot.is_none() && self.state.is_scrubbed();
        let (status, title, detail) = self.workspace_health_banner_copy(view);

        let mut col = div()
            .id("workspace-scroll")
            .debug_selector(|| String::from("baro-workspace-scroll"))
            .track_scroll(ws.scroll)
            .flex_1()
            .flex()
            .flex_col()
            .min_w(px(0.0))
            .overflow_y_scroll()
            .opacity(style.opacity)
            .child(self.render_host_header(view, pal, (pad_x, pad_y), short_viewport, cx))
            .child(Self::render_anomaly_banner(
                status,
                title,
                detail,
                &view.ribbon.offset_label,
                pal,
                pad_x,
                short_viewport,
            ));

        if view.evaluated.as_ref().is_none_or(|ev| {
            ev.ribbon
                && view
                    .ribbon
                    .tracks
                    .iter()
                    .any(|track| ev.shows(track.metric))
        }) {
            col = col.child(self.render_ribbon_section(view, pal, style, cx));
        } else {
            self.ribbon_bounds.set(None);
        }
        col = col.child(self.investigation_controls(
            view.snapshot.as_deref(),
            short_viewport,
            pal,
            cx,
        ));

        if let (Some(snap), Some(ev)) = (view.snapshot.as_deref(), view.evaluated.as_ref()) {
            col = col
                .child(render_subsystems_section(
                    snap,
                    ev,
                    pal,
                    style.metrics,
                    (
                        self.state.is_scrubbed() || self.state.waiting_for_reading(),
                        short_viewport,
                    ),
                    ws.network_layout,
                    cx,
                ))
                .child(self.render_workloads_section(view, ev, &mut ws, pal, style, cx));
        } else if !expired {
            col = col.child(self.render_waiting_placeholder(view, pal, pad_x, cx));
        }

        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .bg(pal.bg_canvas)
            .child(col)
    }

    fn render_host_header_left(
        host_label: &str,
        hw: String,
        lens_desc: String,
        pal: &GuiPalette,
        short_viewport: bool,
    ) -> Div {
        let heading = div()
            .id("host-name")
            .role(gpui::Role::Heading)
            .aria_label(host_label.to_owned())
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .when(short_viewport, |el| el.flex_shrink_0().text_sm())
            .when(!short_viewport, gpui::Styled::text_base)
            .child(host_label.to_owned());

        if short_viewport {
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .items_baseline()
                .gap_2()
                .overflow_hidden()
                .child(heading)
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.text_secondary)
                        .min_w(px(0.0))
                        .truncate()
                        .child(format!("{hw} · {lens_desc}")),
                )
        } else {
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .min_w(px(0.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .gap_2()
                        .child(heading)
                        .child(
                            div()
                                .text_xs()
                                .text_color(pal.text_secondary)
                                .truncate()
                                .child(hw),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.text_muted)
                        .truncate()
                        .child(lens_desc),
                )
        }
    }

    fn render_waiting_placeholder(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        pad_x: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let status =
            format_peer_status_with_transport(view.peer_status, self.state.active_peer_transport());
        let label = format!("Diagnose {}", view.host_label);
        div()
            .px(pad_x)
            .py_6()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .text_sm()
            .text_color(pal.text_secondary)
            .child(format!(
                "Waiting for telemetry from {} ({status})...",
                view.host_label
            ))
            .child(
                div()
                    .id("waiting-diagnose-btn")
                    .debug_selector(|| String::from("baro-waiting-diagnose-btn"))
                    .role(gpui::Role::Button)
                    .aria_label(label)
                    .px_2()
                    .py_1()
                    .rounded(px(self.state.platform_chrome().control_radius_px))
                    .border_1()
                    .border_color(pal.border_hairline)
                    .cursor_pointer()
                    .text_xs()
                    .text_color(pal.pressure)
                    .hover(|s| s.bg(pal.bg_hover).border_color(pal.border_strong))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_active_diagnostics(None, cx);
                    }))
                    .child("Diagnose host"),
            )
    }

    fn render_host_header(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        (pad_x, pad_y): (Pixels, Pixels),
        short_viewport: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let (hw, uptime) = view.snapshot.as_ref().map_or_else(
            || (String::from("Collecting metadata"), String::from("--")),
            |s| {
                let mut details = format!("{}  {}", s.host.os_name, s.host.hardware_summary);
                if view.host_label != s.host.id.as_str() {
                    details = format!("{} · {details}", s.host.id.as_str());
                }
                (details, format_uptime(s.host.uptime_secs))
            },
        );
        let watts = view
            .snapshot
            .as_deref()
            .map_or_else(String::new, power_label);
        let watts = if watts.is_empty() { "--".into() } else { watts };
        let lens_desc = view.evaluated.as_ref().map_or_else(
            || self.state.lenses.label(self.state.lens).to_string(),
            |ev| ev.label.clone(),
        );
        let affected = view.peer_status.is_waiting() || view.last_poll_error.is_some();

        let left =
            Self::render_host_header_left(view.host_label, hw, lens_desc, pal, short_viewport);

        div()
            .debug_selector(|| String::from("baro-host-header"))
            .px(pad_x)
            .when(short_viewport, |el| el.h(rems(1.625)).flex_shrink_0())
            .when(!short_viewport, |el| el.py(pad_y))
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(left)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(fixed_mono_cell(&uptime, 88.0, pal.text_secondary))
                    .child(fixed_mono_cell(&watts, 132.0, pal.text_primary))
                    .child(
                        div()
                            .id("host-diagnose-btn")
                            .debug_selector(|| String::from("baro-host-diagnose-btn"))
                            .role(gpui::Role::Button)
                            .aria_label(format!("Diagnose {}", view.host_label))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if affected {
                                pal.pressure
                            } else {
                                pal.text_secondary
                            })
                            .hover(|s| s.bg(pal.bg_hover).text_color(pal.text_primary))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_active_diagnostics(None, cx);
                            }))
                            .child("Diagnose"),
                    ),
            )
    }

    fn render_anomaly_banner(
        state: HealthState,
        title: &str,
        detail: &str,
        offset_label: &str,
        pal: &GuiPalette,
        pad_x: Pixels,
        short_viewport: bool,
    ) -> Div {
        let accent = pal.status_color(state);
        let status_label = state.label();
        let title = if title.is_empty() {
            status_label.to_string()
        } else if title == "Waiting" || title.starts_with(status_label) {
            title.to_string()
        } else {
            format!("{status_label} · {title}")
        };
        let bg = match state {
            HealthState::Stalled => pal.stall_bg,
            HealthState::Pressured => pal.pressure_bg,
            _ => pal.bg_canvas,
        };

        let text_group = if short_viewport {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .id("health-reading")
                        .role(gpui::Role::Label)
                        .aria_value(title.clone())
                        .aria_description(detail.to_owned())
                        .child(title),
                )
                .child(
                    div()
                        .min_w(px(0.0))
                        .text_xs()
                        .text_color(pal.text_primary)
                        .truncate()
                        .child(detail.to_string()),
                )
        } else {
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .flex_1()
                .min_w(px(0.0))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .truncate()
                        .id("health-reading")
                        .role(gpui::Role::Label)
                        .aria_value(title.clone())
                        .aria_description(detail.to_owned())
                        .child(title),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.text_primary)
                        .truncate()
                        .child(detail.to_string()),
                )
        };

        div()
            .debug_selector(|| String::from("baro-health-strip"))
            .h(if short_viewport {
                rems(1.875)
            } else {
                rems(3.25)
            })
            .flex_shrink_0()
            .overflow_hidden()
            .bg(bg)
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_stretch()
            .child(div().w(px(3.0)).flex_shrink_0().bg(accent))
            .child(
                div()
                    .flex_1()
                    .px(pad_x)
                    .when(!short_viewport, gpui::Styled::py_2)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(text_group)
                    .child(fixed_mono_cell(offset_label, 64.0, pal.text_secondary)),
            )
    }

    fn render_ribbon_section(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let pad_x = px(style.metrics.section_pad_x);
        let pad_y = px(style.metrics.section_pad_y);
        let ribbon = &view.ribbon;
        let has_spike = self.state.has_pressure_spike();
        let hit_bounds = Rc::clone(&self.ribbon_bounds);

        let mut tracks_box =
            div()
                .id("ribbon-tracks-hit")
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        if this.ribbon_bounds.get().is_some_and(|b| {
                            ev.position.x >= b.origin.x && ev.position.x <= b.right()
                        }) {
                            this.scrub_from_position(ev.position.x);
                            this.state.apply_action(GuiAction::CompareSample);
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                )
                .flex()
                .flex_col()
                .when(style.is_short_viewport(), gpui::Styled::gap_0p5)
                .when(!style.is_short_viewport(), gpui::Styled::gap_1)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        let Some(bounds) = hit_bounds.get() else {
                            return;
                        };
                        if ev.position.x < bounds.origin.x || ev.position.x > bounds.right() {
                            return;
                        }
                        this.state.begin_scrubbing();
                        let _ = this.scrub_from_position(ev.position.x);
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if this.state.is_scrubbing() {
                            this.state.end_scrubbing();
                            cx.notify();
                        }
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if this.state.is_scrubbing() {
                            this.state.end_scrubbing();
                            cx.notify();
                        }
                    }),
                );

        let marker_ticks = Arc::new(ribbon.marker_ticks.clone());
        for (idx, track) in ribbon
            .tracks
            .iter()
            .filter(|track| {
                view.evaluated
                    .as_ref()
                    .is_none_or(|ev| ev.shows(track.metric))
            })
            .enumerate()
        {
            tracks_box = tracks_box.child(self.render_ribbon_track(
                idx,
                track,
                Arc::clone(&marker_ticks),
                ribbon.cursor_ratio,
                pal,
                style.metrics.ribbon_track_height_px,
            ));
        }

        div()
            .debug_selector(|| String::from("baro-ribbon-section"))
            .flex_shrink_0()
            .px(pad_x)
            .py(pad_y)
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_col()
            .when(style.is_short_viewport(), gpui::Styled::gap_1)
            .when(!style.is_short_viewport(), gpui::Styled::gap_2)
            .child(self.render_ribbon_header(
                ribbon,
                has_spike,
                pal,
                style.chrome.control_radius_px,
                cx,
            ))
            .child(tracks_box)
    }

    fn render_ribbon_header(
        &self,
        ribbon: &RibbonSnapshot,
        has_spike: bool,
        pal: &GuiPalette,
        control_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap_2()
                    .min_w(px(0.0))
                    .child(section_heading("Recent history", pal))
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .truncate()
                            .child(ribbon.span_label.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(div().opacity(if has_spike { 1.0 } else { 0.45 }).child(
                        self.workspace_button(
                            "jump-spike-btn",
                            "Peak spike",
                            pal,
                            control_radius_px,
                            cx.listener(|this, _, _, cx| {
                                if this.state.has_pressure_spike() {
                                    this.state.jump_to_peak_spike();
                                    cx.notify();
                                }
                            }),
                        ),
                    ))
                    .child(
                        div()
                            .w(rems(3.75))
                            .flex_shrink_0()
                            .child(self.workspace_button(
                                "pause-ribbon-btn",
                                if ribbon.is_live { "Pause" } else { "Live" },
                                pal,
                                control_radius_px,
                                cx.listener(|this, _, _, cx| {
                                    this.state.toggle_pause();
                                    cx.notify();
                                }),
                            )),
                    ),
            )
    }

    fn render_ribbon_track(
        &self,
        track_idx: usize,
        track: &RibbonTrackData,
        marker_ticks: Arc<Vec<RibbonMarkerTick>>,
        cursor_ratio: f32,
        pal: &GuiPalette,
        height_px: f32,
    ) -> Div {
        let samples = Arc::new(track.samples.clone());
        let pal_copy = *pal;
        let trail = self.motion.trail_frame;
        let is_primary = track_idx == 0;
        let shared_bounds = if is_primary {
            Some(Rc::clone(&self.ribbon_bounds))
        } else {
            None
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .h(px(height_px))
            .child(
                div()
                    .when(is_primary, |el| {
                        el.debug_selector(|| String::from("baro-ribbon-label"))
                    })
                    .w(rems(4.75))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(track.label),
            )
            .child(
                div()
                    .when(is_primary, |el| {
                        el.debug_selector(|| String::from("baro-ribbon-canvas"))
                    })
                    .flex_1()
                    .min_w(px(64.0))
                    .h(px(height_px))
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                if let Some(cell) = &shared_bounds {
                                    cell.set(Some(bounds));
                                }
                                bounds
                            },
                            move |bounds, _prepaint, window, _cx| {
                                paint_ribbon_canvas(
                                    bounds,
                                    &samples,
                                    &marker_ticks,
                                    cursor_ratio,
                                    trail,
                                    &pal_copy,
                                    window,
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(fixed_mono_cell(
                &format!("Peak {}", track.peak),
                108.0,
                pal.text_secondary,
            ))
    }

    fn render_workload_bucket_header(
        bucket: AttentionBucket,
        visible: &VisibleWorkloads<'_>,
        ev: &EvaluatedView,
        pal: &GuiPalette,
        pad_x: Pixels,
        short_viewport: bool,
    ) -> Div {
        let bucket_color = match bucket {
            AttentionBucket::Pressured => {
                if ev.health == HealthState::Stalled {
                    pal.stall
                } else {
                    pal.pressure
                }
            }
            AttentionBucket::Active => pal.accent,
            AttentionBucket::Idle => pal.text_muted,
        };
        let mut bucket_header = div()
            .px(pad_x)
            .when(short_viewport, |el| el.pt_1().pb_0p5())
            .when(!short_viewport, |el| el.pt_2().pb_1())
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(dot_badge(bucket_color))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(pal.text_secondary)
                    .child(bucket.label()),
            );
        if bucket == AttentionBucket::Idle && visible.hidden_idle > 0 {
            bucket_header =
                bucket_header.child(div().text_xs().text_color(pal.text_muted).child(format!(
                    "{} of {}",
                    visible.idle.len(),
                    visible.total_idle
                )));
        }
        bucket_header
    }

    fn render_workloads_section(
        &self,
        view: &ActiveGuiView<'_>,
        ev: &EvaluatedView,
        ws: &mut WorkspaceRenderCtx<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let metrics = style.metrics;
        let pad_x = px(metrics.section_pad_x);
        let pad_y = px(metrics.section_pad_y);
        let frozen = self.state.stabilizer.is_hover_frozen();
        let selected_id = self.state.selected_workload_id.as_deref();
        let extra_header = ev.extra_col.header();

        let mut list = div()
            .id("workloads-hover-region")
            .role(gpui::Role::ListBox)
            .aria_label("Workloads")
            .debug_selector(|| String::from("baro-workloads-hover"))
            .flex()
            .flex_col()
            .on_hover(cx.listener(|this, &hovered, _, cx| {
                this.state.set_hover_frozen(hovered);
                cx.notify();
            }));

        let visible =
            select_visible_workloads(view.workloads, selected_id, self.state.show_all_idle());
        let tab_stop = !self.modal_open();
        let mut row_idx = 0_usize;
        for (bucket, group_items) in [
            (AttentionBucket::Pressured, visible.pressured.as_slice()),
            (AttentionBucket::Active, visible.active.as_slice()),
            (AttentionBucket::Idle, visible.idle.as_slice()),
        ] {
            if group_items.is_empty() {
                continue;
            }
            list = list.child(Self::render_workload_bucket_header(
                bucket,
                &visible,
                ev,
                pal,
                pad_x,
                style.is_short_viewport(),
            ));

            for item in group_items {
                let is_sel = selected_id == Some(item.group.id.as_str());
                let focus_scroll = ws.focus.workspace_focus_scroll(
                    SharedString::from(format!("wl-row-{}", item.group.id)),
                    tab_stop,
                    ws.scroll,
                    cx,
                );
                let row = Self::render_workload_row(
                    row_idx,
                    item,
                    is_sel,
                    focus_scroll,
                    ev,
                    pal,
                    metrics,
                    cx,
                );
                list = list.child(row.when(style.accessibility, |row| {
                    self.describe_workload(row, item, is_sel, style.root_focused)
                }));
                row_idx += 1;
            }

            if bucket == AttentionBucket::Idle {
                list = Self::append_idle_bucket_controls(
                    list, &visible, tab_stop, ws, pal, metrics, cx,
                );
            }
        }

        let aged_partial = view
            .snapshot
            .as_ref()
            .filter(|s| s.compacted_omitted_procs > 0)
            .map(|s| (s.processes.len(), s.compacted_omitted_procs));

        div()
            .py(pad_y)
            .flex()
            .flex_col()
            .child(Self::render_workloads_header(
                frozen,
                aged_partial,
                extra_header,
                style.is_short_viewport(),
                pal,
                pad_x,
            ))
            .child(list)
    }

    fn render_idle_toggle_button(
        label: String,
        focus_scroll: PrefsFocusScroll,
        pal: &GuiPalette,
        metrics: DensityMetrics,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let track = focus_scroll.focus_handle.clone();
        div()
            .relative()
            .id("workloads-toggle-idle")
            .role(gpui::Role::Button)
            .aria_label(label.clone())
            .track_focus(&track)
            .tab_index(0)
            .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas))
            .debug_selector(|| String::from("baro-workloads-toggle-idle"))
            .h(px(metrics.row_height_px))
            .px(px(metrics.section_pad_x))
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .text_xs()
            .text_color(pal.accent_text)
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.apply_action(GuiAction::ToggleShowAllIdle);
                cx.notify();
            }))
            .child(scroll_into_view_probe(focus_scroll))
            .child(label)
    }

    fn append_idle_bucket_controls(
        mut list: Stateful<Div>,
        visible: &VisibleWorkloads<'_>,
        tab_stop: bool,
        ws: &mut WorkspaceRenderCtx<'_>,
        pal: &GuiPalette,
        metrics: DensityMetrics,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let pad_x = px(metrics.section_pad_x);
        if !visible.show_all_idle && visible.expandable_idle > 0 {
            let toggle_label = if visible.total_idle
                > visible.idle.len().saturating_add(visible.expandable_idle)
            {
                format!(
                    "Show {} more background ({} total)",
                    visible.expandable_idle, visible.total_idle
                )
            } else {
                let unit = if visible.expandable_idle == 1 {
                    "workload"
                } else {
                    "workloads"
                };
                format!("Show {} more background {unit}", visible.expandable_idle)
            };
            let focus_scroll =
                ws.focus
                    .workspace_focus_scroll("workloads-toggle-idle", tab_stop, ws.scroll, cx);
            list = list.child(Self::render_idle_toggle_button(
                toggle_label,
                focus_scroll,
                pal,
                metrics,
                cx,
            ));
        } else if visible.show_all_idle && visible.total_idle > COLLAPSED_IDLE_WORKLOAD_LIMIT {
            let focus_scroll =
                ws.focus
                    .workspace_focus_scroll("workloads-toggle-idle", tab_stop, ws.scroll, cx);
            list = list.child(Self::render_idle_toggle_button(
                String::from("Show fewer background workloads"),
                focus_scroll,
                pal,
                metrics,
                cx,
            ));
            if visible.hidden_idle > 0 {
                let unit = if visible.hidden_idle == 1 {
                    "workload"
                } else {
                    "workloads"
                };
                list = list.child(
                    div()
                        .debug_selector(|| String::from("baro-workloads-idle-overflow"))
                        .px(pad_x)
                        .pb_1()
                        .text_xs()
                        .text_color(pal.text_muted)
                        .child(format!(
                            "and {} more background {unit}",
                            visible.hidden_idle
                        )),
                );
            }
        }
        list
    }

    fn render_workloads_header(
        frozen: bool,
        aged_partial: Option<(usize, u32)>,
        extra_header: &'static str,
        short_viewport: bool,
        pal: &GuiPalette,
        pad_x: Pixels,
    ) -> Div {
        let mut title_group = div()
            .flex()
            .flex_row()
            .items_baseline()
            .gap_2()
            .min_w(px(0.0))
            .child(section_heading("Workloads", pal))
            .child(
                div()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .truncate()
                    .child("100% CPU = one core"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(if frozen {
                        pal.accent_text
                    } else {
                        pal.text_muted
                    })
                    .truncate()
                    .child(if frozen {
                        "Order frozen"
                    } else {
                        "Hover to freeze order"
                    }),
            );
        if let Some((kept, omitted)) = aged_partial {
            title_group = title_group.child(
                div()
                    .debug_selector(|| String::from("baro-workloads-aged-partial"))
                    .text_xs()
                    .text_color(pal.text_muted)
                    .truncate()
                    .child(format!("Partial · {kept} kept, {omitted} omitted")),
            );
        }

        div()
            .debug_selector(|| String::from("baro-workloads-header"))
            .px(pad_x)
            .when(short_viewport, gpui::Styled::pb_1)
            .when(!short_viewport, gpui::Styled::pb_2)
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(title_group)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(fixed_mono_cell("Procs", 44.0, pal.text_muted))
                    .child(fixed_mono_cell("CPU%", 64.0, pal.text_muted))
                    .child(fixed_mono_cell("Memory", 64.0, pal.text_muted))
                    .child(fixed_mono_cell(extra_header, 68.0, pal.text_muted)),
            )
    }

    fn describe_workload(
        &self,
        row: Stateful<Div>,
        item: &StabilizedWorkload,
        is_sel: bool,
        root_focused: bool,
    ) -> Stateful<Div> {
        let group = &item.group;
        let proc_unit = if group.proc_count == 1 {
            "process"
        } else {
            "processes"
        };
        row.role(gpui::Role::ListBoxOption)
            .aria_label(format!(
                "{} {}",
                group.application_name(),
                group
                    .project_name()
                    .unwrap_or_else(|| short_directory(&group.directory, 38))
            ))
            .aria_description(format!(
                "{} {proc_unit}, {:.0}% CPU per core, {} memory",
                group.proc_count,
                group.cpu_pct.value(),
                group.rss.format_compact()
            ))
            .aria_selected(is_sel)
            .when(
                is_sel && !self.modal_open() && root_focused,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
    }

    // REASON(2026-12-27): Workload row styling needs explicit selection, focus/scroll, lens, palette, and density inputs.
    #[allow(clippy::too_many_arguments)]
    fn render_workload_row(
        row_idx: usize,
        item: &StabilizedWorkload,
        is_sel: bool,
        focus_scroll: PrefsFocusScroll,
        ev: &EvaluatedView,
        pal: &GuiPalette,
        metrics: DensityMetrics,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let pad_x = px(metrics.section_pad_x);
        let row_id = item.group.id.clone();
        let extra_val = match ev.extra_col {
            baro_core::lens::ExtraWorkloadColumn::Vram => item.group.vram.format_compact(),
            baro_core::lens::ExtraWorkloadColumn::Io => format_rate(item.group.io_bytes_per_sec),
        };
        let row_bg = if is_sel {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        };
        let cpu_col = if item.bucket == AttentionBucket::Pressured {
            if ev.health == HealthState::Stalled {
                pal.stall
            } else {
                pal.pressure
            }
        } else {
            pal.text_primary
        };
        let track = focus_scroll.focus_handle.clone();

        div()
            .relative()
            .id(SharedString::from(format!("wl-row-{row_id}")))
            .track_focus(&track)
            .tab_index(0)
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|s| s.bg(pal.accent_soft).border_color(pal.accent))
            .debug_selector(move || format!("baro-workload-row-{row_idx}"))
            .h(px(metrics.row_height_px))
            .px(pad_x)
            .bg(row_bg)
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.select_workload(row_id.clone(), true);
                cx.notify();
            }))
            .child(scroll_into_view_probe(focus_scroll))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .w(rems(8.75))
                            .max_w(rems(8.75))
                            .truncate()
                            .child(item.group.application_name().to_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .min_w(px(0.0))
                            .truncate()
                            .child(
                                item.group
                                    .project_name()
                                    .unwrap_or_else(|| short_directory(&item.group.directory, 38)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(fixed_mono_cell(
                        &item.group.proc_count.to_string(),
                        44.0,
                        pal.text_secondary,
                    ))
                    .child(fixed_mono_cell(
                        &format!("{:.0}%", item.group.cpu_pct.value()),
                        64.0,
                        cpu_col,
                    ))
                    .child(fixed_mono_cell(
                        &item.group.rss.format_compact(),
                        64.0,
                        pal.text_primary,
                    ))
                    .child(fixed_mono_cell(&extra_val, 68.0, pal.text_secondary)),
            )
    }

    /// Returns the exact explanation rendered when the selected workload cannot be inspected.
    #[must_use]
    pub fn unavailable_inspector_message(&self, view: &ActiveGuiView<'_>) -> &'static str {
        let Some(id) = self.state.selected_workload_id.as_deref() else {
            return "Selected workload unavailable at this sample.";
        };
        if let Some(ref snap) = view.snapshot {
            if baro_core::workloads::contains_workload_id(&snap.processes, id) {
                return "Selected workload is hidden or regrouped by the current lens.";
            }
            if baro_core::comparison::partial_processes(snap) {
                return if snap.compacted_omitted_procs > 0 {
                    "Selected workload is not retained in this compacted sample."
                } else {
                    "Selected workload is not retained in this partial sample."
                };
            }
        }
        "Selected workload unavailable at this sample."
    }

    fn render_inspector(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        layout: InspectorLayout,
        style: UiFrameStyle,
        focus: &mut WorkspaceFocusState,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let region_label = view.selected_workload.map_or_else(
            || String::from("Workload inspector"),
            |selected| format!("Workload inspector · {}", selected.group.display_name()),
        );
        let container = if layout.overlay {
            div()
                .id("workload-inspector")
                .role(gpui::Role::Region)
                .aria_label(region_label)
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .w(px(layout.width_px))
                .shadow_lg()
                .occlude()
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                    this.handle_scrub_mouse_move(ev, cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.handle_scrub_mouse_up(cx);
                    }),
                )
        } else {
            div()
                .id("workload-inspector")
                .role(gpui::Role::Region)
                .aria_label(region_label)
                .w(px(layout.width_px))
                .flex_shrink_0()
        };

        let container = container
            .debug_selector(|| String::from("baro-inspector"))
            .flex()
            .flex_col()
            .bg(pal.bg_rail)
            .border_l_1()
            .border_color(pal.border_hairline)
            .p_3();
        let (_, close_focus) = focus.track_handle("close-inspector-btn", !self.modal_open(), cx);
        let Some(selected) = view.selected_workload else {
            let unavailable_msg = self.unavailable_inspector_message(view);
            return container
                .gap_3()
                .text_sm()
                .text_color(pal.text_secondary)
                .child(
                    div()
                        .id("inspector-unavailable-msg")
                        .role(gpui::Role::Status)
                        .aria_label(unavailable_msg)
                        .aria_value(unavailable_msg)
                        .debug_selector(|| String::from("baro-inspector-unavailable"))
                        .child(unavailable_msg),
                )
                .child(
                    self.workspace_button(
                        "close-inspector-btn",
                        "Close",
                        pal,
                        style.chrome.control_radius_px,
                        cx.listener(|this, _, _, cx| {
                            this.state.apply_action(GuiAction::CloseInspector);
                            cx.notify();
                        }),
                    )
                    .track_focus(&close_focus),
                );
        };
        container.child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .gap_3()
                .opacity(style.opacity)
                .child(self.render_inspector_header(
                    selected,
                    view.snapshot.as_deref(),
                    pal,
                    style.chrome.control_radius_px,
                    &close_focus,
                    cx,
                ))
                .child(Self::render_inspector_summary(selected, pal))
                .child(section_heading("Process tree", pal))
                .child(Self::render_inspector_process_tree(
                    &selected.group.members,
                    pal,
                )),
        )
    }

    fn render_inspector_summary(selected: &StabilizedWorkload, pal: &GuiPalette) -> Stateful<Div> {
        let proc_unit = if selected.group.proc_count == 1 {
            "proc"
        } else {
            "procs"
        };
        let summary_text = format!(
            "{} {proc_unit} · {:.0}% CPU · {}",
            selected.group.proc_count,
            selected.group.cpu_pct.value(),
            selected.group.rss.format_compact()
        );
        div()
            .id("inspector-summary")
            .role(gpui::Role::Label)
            .aria_label(summary_text.clone())
            .aria_value(summary_text)
            .flex()
            .flex_row()
            .justify_between()
            .pb_2()
            .border_b_1()
            .border_color(pal.border_hairline)
            .child(mono_text(
                &format!("{} {proc_unit}", selected.group.proc_count),
                pal.text_secondary,
            ))
            .child(mono_text(
                &format!("{:.0}% CPU", selected.group.cpu_pct.value()),
                pal.text_primary,
            ))
            .child(mono_text(
                &selected.group.rss.format_compact(),
                pal.text_primary,
            ))
    }

    fn render_inspector_header(
        &self,
        selected: &StabilizedWorkload,
        snapshot: Option<&SystemSnapshot>,
        pal: &GuiPalette,
        control_radius_px: f32,
        close_focus: &FocusHandle,
        cx: &mut Context<Self>,
    ) -> Div {
        let heading = selected.group.display_name();
        let directory = selected.group.directory.clone();
        let session = investigation::inspector_attribution_text(selected, snapshot);
        div()
            .pb_2()
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .id("inspector-heading")
                            .role(gpui::Role::Heading)
                            .aria_label(heading.clone())
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .truncate()
                            .child(heading),
                    )
                    .child(
                        div()
                            .id("inspector-directory")
                            .role(gpui::Role::Label)
                            .aria_label(format!("Directory {directory}"))
                            .aria_value(directory.clone())
                            .font_family(MONO_FONT)
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .truncate()
                            .child(directory),
                    )
                    .child(
                        div()
                            .id("inspector-session")
                            .role(gpui::Role::Label)
                            .aria_label(session.clone())
                            .aria_value(session.clone())
                            .text_xs()
                            .text_color(pal.text_muted)
                            .truncate()
                            .child(session),
                    ),
            )
            .child(
                self.workspace_button(
                    "close-inspector-btn",
                    "Close",
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        this.state.apply_action(GuiAction::CloseInspector);
                        cx.notify();
                    }),
                )
                .track_focus(close_focus),
            )
    }

    fn render_inspector_process_tree(members: &[ProcessEntry], pal: &GuiPalette) -> Stateful<Div> {
        let mut tree_list = div()
            .id("inspector-tree-scroll")
            .role(gpui::Role::List)
            .aria_label("Process tree")
            .flex_1()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .gap_1();

        for (idx, proc_item) in members
            .iter()
            .take(INSPECTOR_PROCESS_TREE_LIMIT)
            .enumerate()
        {
            let pid_text = proc_item.pid.get().to_string();
            let proc_name = proc_item.name.to_string();
            let metrics_text = format!(
                "{:.0}%  {}",
                proc_item.cpu_pct.value(),
                proc_item.rss.format_compact()
            );
            let proc_a11y_label = format!(
                "{} {} · {:.0}% CPU · {}",
                proc_item.pid.get(),
                proc_item.name,
                proc_item.cpu_pct.value(),
                proc_item.rss.format_compact()
            );
            let cmdline = proc_item.cmdline.as_ref().to_string();
            tree_list = tree_list.child(
                div()
                    .id(SharedString::from(format!("inspector-proc-{idx}")))
                    .role(gpui::Role::ListItem)
                    .aria_label(proc_a11y_label)
                    .aria_description(cmdline.clone())
                    .p_2()
                    .border_b_1()
                    .border_color(pal.border_hairline)
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .min_w(px(0.0))
                                    .child(mono_text(&pid_text, pal.text_secondary))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .truncate()
                                            .child(proc_name),
                                    ),
                            )
                            .child(mono_text(&metrics_text, pal.text_secondary)),
                    )
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .text_xs()
                            .text_color(pal.text_muted)
                            .truncate()
                            .child(cmdline),
                    ),
            );
        }

        let hidden_procs = members.len().saturating_sub(INSPECTOR_PROCESS_TREE_LIMIT);
        if hidden_procs > 0 {
            let unit = if hidden_procs == 1 {
                "process"
            } else {
                "processes"
            };
            let overflow_text = format!("and {hidden_procs} more {unit}");
            tree_list = tree_list.child(
                div()
                    .id("inspector-tree-overflow")
                    .role(gpui::Role::Label)
                    .aria_label(overflow_text.clone())
                    .aria_value(overflow_text.clone())
                    .debug_selector(|| String::from("baro-inspector-tree-overflow"))
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child(overflow_text),
            );
        }

        tree_list
    }

    fn render_palette_items_list(
        &self,
        pal: &GuiPalette,
        row_radius_px: f32,
        commands: &[crate::actions::CommandEntry],
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut items_col = div()
            .id("palette-items-scroll")
            .track_scroll(&self.palette_scroll)
            .flex_1()
            .min_h(px(0.0))
            .max_h(rems(20.0))
            .overflow_y_scroll()
            .p_1p5()
            .pr_2p5()
            .flex()
            .flex_col()
            .gap_0p5();

        if commands.is_empty() {
            items_col = items_col.child(
                div()
                    .px_3()
                    .py_3()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .id("no-commands")
                    .role(gpui::Role::Status)
                    .aria_label("No matching commands")
                    .aria_active_descendant()
                    .child("No matching commands"),
            );
        } else {
            for (idx, cmd) in commands.iter().enumerate() {
                items_col = items_col.child(Self::render_palette_row(
                    idx,
                    cmd,
                    idx == self.state.palette_selected,
                    pal,
                    row_radius_px,
                    cx,
                ));
            }
        }
        items_col
    }

    fn render_palette_modal(
        &self,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        viewport_h: Pixels,
        commands: &[crate::actions::CommandEntry],
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let items_col = self.render_palette_items_list(pal, chrome.row_radius_px, commands, cx);
        let top_pad = if viewport_h < px(560.0) {
            px(16.0)
        } else {
            px(64.0)
        };
        let count = commands.len();
        let count_unit = if count == 1 { "command" } else { "commands" };
        let footer_text = format!("↑↓ navigate · Enter run · {count} {count_unit}");

        div()
            .id("palette-backdrop")
            .debug_selector(|| String::from("baro-palette-backdrop"))
            .absolute()
            .inset_0()
            .occlude()
            .bg(pal.backdrop_scrim)
            .flex()
            .items_start()
            .justify_center()
            .px_4()
            .pt(top_pad)
            .pb_4()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_palette_view();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("palette-dialog")
                    .role(gpui::Role::Dialog)
                    .aria_label("Command palette")
                    .debug_selector(|| String::from("baro-palette-dialog"))
                    .w_full()
                    .max_w(rems(32.5))
                    .max_h_full()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .rounded(px(chrome.modal_radius_px))
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_rail)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(Self::render_palette_header(
                        &self.state.palette_query,
                        pal,
                        chrome.control_radius_px,
                        cx,
                    ))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(items_col)
                            .child(scroll_overflow_indicator(
                                self.palette_scroll.clone(),
                                pal.bg_rail,
                                pal,
                                "baro-palette-scroll-cue",
                            )),
                    )
                    .child(
                        div()
                            .debug_selector(|| String::from("baro-palette-footer"))
                            .flex_shrink_0()
                            .px_3()
                            .py_1p5()
                            .border_t_1()
                            .border_color(pal.border_hairline)
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child(footer_text),
                    ),
            )
    }

    fn render_palette_header(
        query: &str,
        pal: &GuiPalette,
        control_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .px_3()
            .py_2p5()
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_sm()
                    .id("palette-query")
                    .role(gpui::Role::SearchInput)
                    .aria_label("Search commands")
                    .aria_value(query.to_owned())
                    .aria_description(query.to_owned())
                    .when(query.is_empty(), |el| {
                        el.text_color(pal.text_muted)
                            .child("Type to filter hosts, lenses, timeline, or appearance...")
                    })
                    .when(!query.is_empty(), |el| el.child(query.to_owned())),
            )
            .child(toolbar_btn(
                "palette-close-btn",
                "Esc",
                false,
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.close_palette_view();
                    cx.notify();
                }),
            ))
    }

    fn render_palette_row(
        idx: usize,
        cmd: &crate::actions::CommandEntry,
        is_sel: bool,
        pal: &GuiPalette,
        row_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let action = cmd.action;
        let bg = if is_sel {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        };

        div()
            .id(SharedString::from(format!("pal-item-{idx}")))
            .role(gpui::Role::ListBoxOption)
            .aria_label(cmd.label.clone())
            .aria_selected(is_sel)
            .when(
                is_sel,
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .debug_selector(move || format!("baro-palette-item-{idx}"))
            .px_3()
            .py_1p5()
            .rounded(px(row_radius_px))
            .bg(bg)
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.execute_palette_action(action, window, cx);
                cx.notify();
            }))
            .child(div().text_xs().child(cmd.label.clone()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(pal.text_muted).child(cmd.group))
                    .when(!cmd.shortcut.is_empty(), |el| {
                        el.child(mono_text(cmd.shortcut, pal.text_secondary))
                    }),
            )
    }
}

/// Precomputed subsystem utilization bar row exposed for testing.
#[derive(Debug, Clone, PartialEq)]
pub struct SubsystemRowView {
    pub metric: Metric,
    pub label: String,
    pub primary: String,
    pub pct: f32,
    pub state: HealthState,
    pub context: String,
}

const SUBSYS_GAUGE_PX: f32 = 136.0;
const NET_RX_TX_REMS: f32 = 5.5;
const NET_DROPS_REMS: f32 = 6.25;
const NET_ERRORS_REMS: f32 = 6.75;
const NET_COMPACT_EVENT_REMS: f32 = 3.75;
const NET_TIGHT_EVENT_REMS: f32 = 2.75;
const NET_GAP_REMS: f32 = 0.5;
const NET_ALL_FOUR_REMS: f32 =
    NET_RX_TX_REMS * 2.0 + NET_DROPS_REMS + NET_ERRORS_REMS + NET_GAP_REMS * 3.0;
const NET_RX_EVENTS_REMS: f32 =
    NET_RX_TX_REMS + NET_DROPS_REMS + NET_ERRORS_REMS + NET_GAP_REMS * 2.0;
const NET_EVENTS_ONLY_REMS: f32 = NET_DROPS_REMS + NET_ERRORS_REMS + NET_GAP_REMS;
const NET_COMPACT_EVENTS_REMS: f32 = NET_COMPACT_EVENT_REMS * 2.0 + NET_GAP_REMS;
const NET_TIGHT_EVENTS_REMS: f32 = NET_TIGHT_EVENT_REMS * 2.0 + NET_GAP_REMS;
const NET_HEADER_PAIR_REMS: f32 = 4.75 + 0.75 + 4.5;

#[derive(Clone, Copy)]
struct NetworkRowLayout {
    gauge_px: f32,
    context_budget_rems: f32,
    wrap_context_to_second_line: bool,
    stack_context_slots: bool,
}

fn network_row_layout(
    base_workspace_w: f32,
    inline_inspector_open: bool,
    inspector_w: f32,
    rem_px: f32,
    metrics: DensityMetrics,
) -> NetworkRowLayout {
    let rem = rem_px.max(1.0);
    let workspace_w = (base_workspace_w
        - if inline_inspector_open {
            inspector_w
        } else {
            0.0
        })
    .max(0.0);
    // Exact rendered prefix before context (excluding the blank network gauge spacer):
    // - literal px: section horizontal padding (`2 * section_pad_x`)
    // - rem-scaled: label (`4.75rem`) + 3 row gaps (`2.25rem`) + `fixed_mono_cell(..., 72.0)` (`4.5rem`) = `11.5rem`
    let base_prefix_px = 2.0 * metrics.section_pad_x + 11.5 * rem;
    let remaining_with_gauge = (workspace_w - base_prefix_px - SUBSYS_GAUGE_PX).max(0.0);
    let min_tight_px = NET_TIGHT_EVENTS_REMS * rem;
    // Keep the network reading aligned with sibling rows whenever `>= 6.0rem` remain for
    // `2.75rem` `{count}d`/`{count}e` slots; reclaim unused blank gauge width below `6.0rem`
    // (with a 2px safety margin against float rounding). If even reclaiming the full gauge
    // leaves `< 6.0rem`, wrap context onto a dedicated second line (stacking vertically if line 2
    // itself is `< 6.0rem`) so slots never shrink below `NET_TIGHT_EVENT_REMS` (`2.75rem`).
    let gauge_px = if remaining_with_gauge >= min_tight_px {
        SUBSYS_GAUGE_PX
    } else {
        (workspace_w - base_prefix_px - min_tight_px - 2.0).clamp(0.0, SUBSYS_GAUGE_PX)
    };
    let single_line_budget_rems = (workspace_w - base_prefix_px - gauge_px).max(0.0) / rem;
    let wrap_context_to_second_line = single_line_budget_rems < NET_TIGHT_EVENTS_REMS;
    let context_budget_rems = if wrap_context_to_second_line {
        (workspace_w - 2.0 * metrics.section_pad_x).max(0.0) / rem
    } else {
        single_line_budget_rems
    };
    let stack_context_slots =
        wrap_context_to_second_line && context_budget_rems < NET_TIGHT_EVENTS_REMS;
    NetworkRowLayout {
        gauge_px,
        context_budget_rems,
        wrap_context_to_second_line,
        stack_context_slots,
    }
}

fn network_context_slot(
    field_idx: usize,
    field: &str,
    budget_rems: f32,
) -> Option<(gpui::Rems, String)> {
    match field_idx {
        0 if budget_rems >= NET_RX_EVENTS_REMS => Some((rems(NET_RX_TX_REMS), field.to_owned())),
        1 if budget_rems >= NET_ALL_FOUR_REMS => Some((rems(NET_RX_TX_REMS), field.to_owned())),
        2 if budget_rems >= NET_EVENTS_ONLY_REMS => Some((rems(NET_DROPS_REMS), field.to_owned())),
        2 if budget_rems >= NET_COMPACT_EVENTS_REMS => {
            let count = field.split_whitespace().next().unwrap_or("0");
            Some((rems(NET_COMPACT_EVENT_REMS), format!("{count}d/s")))
        }
        2 => {
            let count = field.split_whitespace().next().unwrap_or("0");
            Some((rems(NET_TIGHT_EVENT_REMS), format!("{count}d")))
        }
        3 if budget_rems >= NET_EVENTS_ONLY_REMS => Some((rems(NET_ERRORS_REMS), field.to_owned())),
        3 if budget_rems >= NET_COMPACT_EVENTS_REMS => {
            let count = field.split_whitespace().next().unwrap_or("0");
            Some((rems(NET_COMPACT_EVENT_REMS), format!("{count}e/s")))
        }
        3 => {
            let count = field.split_whitespace().next().unwrap_or("0");
            Some((rems(NET_TIGHT_EVENT_REMS), format!("{count}e")))
        }
        _ => None,
    }
}

/// Returns the rendered `(slot_index, text)` pairs for a network subsystem row at `budget_rems`.
#[must_use]
pub fn network_context_slots_for_budget(
    row: &SubsystemRowView,
    budget_rems: f32,
) -> Vec<(usize, String)> {
    row.context
        .split("  ")
        .filter(|field| !field.is_empty())
        .enumerate()
        .filter_map(|(field_idx, field)| {
            let (_, text) = network_context_slot(field_idx, field, budget_rems)?;
            Some((field_idx, text))
        })
        .collect()
}

fn render_subsystems_section(
    snap: &SystemSnapshot,
    ev: &EvaluatedView,
    pal: &GuiPalette,
    metrics: DensityMetrics,
    (scrubbed, short_viewport): (bool, bool),
    network_layout: NetworkRowLayout,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let rows = build_subsystem_rows(snap, ev);

    let mut container = div()
        .flex_shrink_0()
        .px(px(metrics.section_pad_x))
        .py(px(metrics.section_pad_y))
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .when(short_viewport, gpui::Styled::gap_0p5)
        .when(!short_viewport, gpui::Styled::gap_1)
        .child(section_heading(
            if scrubbed {
                "Selected readings"
            } else {
                "Current readings"
            },
            pal,
        ));

    for (idx, row) in rows.into_iter().enumerate() {
        let unavailable = unavailable_metric_for_reading(snap, row.metric, &row.primary);
        container = container.child(render_subsystem_row(
            idx,
            row,
            unavailable,
            pal,
            metrics,
            network_layout,
            cx,
        ));
    }

    if let Some(summary) = baro_core::presentation::top_active_cgroup_summary(&snap.cgroups) {
        let label = format!("Top host cgroup: {summary}");
        let color = if snap.cgroups.iter().any(|cg| cg.oom_kills_delta > 0) {
            pal.stall
        } else {
            pal.text_secondary
        };
        container = container.child(
            div()
                .id("host-top-cgroup-summary")
                .role(gpui::Role::Label)
                .aria_label(label.clone())
                .aria_value(label.clone())
                .text_xs()
                .text_color(color)
                .truncate()
                .child(label),
        );
    }

    container
}

fn render_subsystem_context_fields(row: &SubsystemRowView, context_budget_rems: f32) -> Vec<Div> {
    let is_network = row.metric == Metric::Network;
    row.context
        .split("  ")
        .filter(|field| !field.is_empty())
        .enumerate()
        .filter_map(|(field_idx, field)| {
            if is_network {
                let (slot_w, text) = network_context_slot(field_idx, field, context_budget_rems)?;
                Some(
                    div()
                        .w(slot_w)
                        .debug_selector(move || format!("baro-net-ctx-{field_idx}"))
                        .flex_shrink_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(text),
                )
            } else {
                Some(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .child(field.to_owned()),
                )
            }
        })
        .collect()
}

fn render_wrapped_network_row(
    idx: usize,
    row: SubsystemRowView,
    pal: &GuiPalette,
    metrics: DensityMetrics,
    fill_color: Hsla,
    network_layout: NetworkRowLayout,
    context_children: Vec<Div>,
) -> Stateful<Div> {
    let stack_header = network_layout.context_budget_rems < NET_HEADER_PAIR_REMS;
    let stack_slots = network_layout.stack_context_slots;
    div()
        .id(SharedString::from(format!("subsys-row-{idx}")))
        .debug_selector(move || format!("baro-subsys-row-{idx}"))
        .role(gpui::Role::Label)
        .aria_value(format!("{} {}", row.label, row.primary))
        .aria_description(row.context)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .w_full()
                .flex()
                .when(stack_header, |el| el.flex_col().gap_1())
                .when(!stack_header, |el| {
                    el.h(px(metrics.row_height_px))
                        .flex_row()
                        .items_center()
                        .gap_3()
                })
                .child(
                    div()
                        .w(rems(4.75))
                        .flex_shrink_0()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(pal.text_secondary)
                        .child(row.label),
                )
                .child(
                    fixed_mono_cell(&row.primary, 72.0, pal.text_primary)
                        .debug_selector(move || format!("baro-subsys-reading-{idx}"))
                        .font_weight(gpui::FontWeight::MEDIUM),
                ),
        )
        .child(
            div()
                .w_full()
                .font_family(MONO_FONT)
                .text_xs()
                .text_color(if row.state == HealthState::Healthy {
                    pal.text_secondary
                } else {
                    fill_color
                })
                .flex()
                .when(stack_slots, |el| el.flex_col().gap_1())
                .when(!stack_slots, |el| {
                    el.h(rems(1.0)).overflow_hidden().flex_row().gap_2()
                })
                .children(context_children),
        )
}

fn render_subsystem_row(
    idx: usize,
    row: SubsystemRowView,
    unavailable_metric: Option<baro_core::diagnostics::MetricId>,
    pal: &GuiPalette,
    metrics: DensityMetrics,
    network_layout: NetworkRowLayout,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let fill_color = if row.state == HealthState::Healthy {
        pal.accent
    } else {
        pal.status_color(row.state)
    };
    let ratio = (row.pct / 100.0).clamp(0.0, 1.0);
    let track_empty = pal.track_empty;
    let context_children =
        render_subsystem_context_fields(&row, network_layout.context_budget_rems);
    if row.metric == Metric::Network && network_layout.wrap_context_to_second_line {
        return render_wrapped_network_row(
            idx,
            row,
            pal,
            metrics,
            fill_color,
            network_layout,
            context_children,
        );
    }
    let gauge_px = if row.metric == Metric::Network {
        network_layout.gauge_px
    } else {
        SUBSYS_GAUGE_PX
    };

    div()
        .id(SharedString::from(format!("subsys-row-{idx}")))
        .debug_selector(move || format!("baro-subsys-row-{idx}"))
        .role(gpui::Role::Label)
        .aria_value(format!("{} {}", row.label, row.primary))
        .aria_description(row.context.clone())
        .h(px(metrics.row_height_px))
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .child(
            div()
                .w(rems(4.75))
                .flex_shrink_0()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(pal.text_secondary)
                .child(row.label),
        )
        .child(div().w(px(gauge_px)).flex_shrink_0().h(px(8.0)).when(
            row.metric != Metric::Network && row.primary != "--",
            |gauge| {
                gauge.child(
                    canvas(
                        |bounds, _, _| bounds,
                        move |bounds, _, window, _| {
                            paint_bullet_bar(bounds, ratio, track_empty, fill_color, window);
                        },
                    )
                    .size_full(),
                )
            },
        ))
        .child(
            fixed_mono_cell(&row.primary, 72.0, pal.text_primary)
                .debug_selector(move || format!("baro-subsys-reading-{idx}"))
                .font_weight(gpui::FontWeight::MEDIUM),
        )
        .child(
            div()
                .flex_1()
                .font_family(MONO_FONT)
                .text_xs()
                .text_color(if row.state == HealthState::Healthy {
                    pal.text_secondary
                } else {
                    fill_color
                })
                .min_w(px(0.0))
                .h(rems(1.0))
                .overflow_hidden()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(context_children),
        )
        .when_some(unavailable_metric, |el, metric| {
            el.child(render_subsystem_diagnose_btn(idx, metric, pal, cx))
        })
}

fn render_subsystem_diagnose_btn(
    idx: usize,
    metric: baro_core::diagnostics::MetricId,
    pal: &GuiPalette,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let label = metric.label();
    div()
        .id(SharedString::from(format!("subsys-diagnose-{idx}")))
        .debug_selector(move || format!("baro-subsys-diagnose-{idx}"))
        .role(gpui::Role::Button)
        .aria_label(format!("Diagnose {label}"))
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_1p5()
        .py(px(1.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .text_xs()
        .text_color(pal.accent_text)
        .hover(|s| s.bg(pal.bg_hover))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.open_active_diagnostics(Some(metric), cx);
        }))
        .child("Diagnose")
}

/// Builds subsystem utilization bar view models for one snapshot.
#[must_use]
pub fn build_subsystem_rows(snap: &SystemSnapshot, ev: &EvaluatedView) -> Vec<SubsystemRowView> {
    let mut rows = Vec::with_capacity(6);
    if ev.shows(Metric::Frame)
        && let Some(fm) = &snap.frame
    {
        let ft = fm.frametime_ms.value();
        let gpu_b = fm.gpu_busy_ms.value();
        let low = fm.one_pct_low_fps.value();
        rows.push(SubsystemRowView {
            metric: Metric::Frame,
            label: String::from("Frametime"),
            primary: format!("{ft:.1}ms"),
            pct: ((ft / 24.0) * 100.0).clamp(0.0, 100.0),
            state: evaluate_frame_health(snap),
            context: format!(
                "1% low {low:.0} fps  GPU busy {gpu_b:.1}ms  {}",
                fm.target_name
            ),
        });
    } else if ev.shows(Metric::Frame) {
        rows.push(SubsystemRowView {
            metric: Metric::Frame,
            label: String::from("Frametime"),
            primary: String::from("--"),
            pct: 0.0,
            state: HealthState::Healthy,
            context: String::from("Waiting for active frame stream"),
        });
    }

    rows.push(build_cpu_subsystem_row(snap, ev.subsystems.cpu));
    let mut mem_context = format!(
        "Avail {} / {}  {}",
        snap.memory.available.format_compact(),
        snap.memory.total.format_compact(),
        snap.memory.psi.map_or_else(
            || format!("Pressure score {:.0}/100", snap.memory.pressure_pct.value()),
            |p| format!(
                "{:.1}% wait · {:.1}% all stalled",
                p.primary_some().value(),
                p.full_avg10.value()
            ),
        )
    );
    if let Some(note) = baro_core::presentation::memory_vmstat_note(&snap.memory) {
        mem_context.push_str("  ");
        mem_context.push_str(&note);
    }
    rows.push(SubsystemRowView {
        metric: Metric::Memory,
        label: String::from("Memory"),
        primary: format!("{:.0}%", snap.memory.used_pct.value()),
        pct: snap.memory.used_pct.value(),
        state: ev.subsystems.memory,
        context: mem_context,
    });

    if snap.gpus.is_empty() {
        rows.push(SubsystemRowView {
            metric: Metric::Gpu,
            label: String::from("GPU"),
            primary: String::from("--"),
            pct: 0.0,
            state: HealthState::Healthy,
            context: String::from("Telemetry unavailable"),
        });
    }
    for gpu in &snap.gpus {
        rows.push(build_gpu_subsystem_row(
            snap.gpus.len(),
            gpu,
            evaluate_gpu_health(snap, gpu),
        ));
    }

    rows.push(SubsystemRowView {
        metric: Metric::Storage,
        label: String::from("Storage"),
        primary: format!("{:.0}%", snap.storage.busy_pct.value()),
        pct: snap.storage.busy_pct.value(),
        state: ev.subsystems.storage,
        context: baro_core::presentation::storage_context(&snap.storage),
    });

    rows.push(build_network_subsystem_row(snap, ev.subsystems.network));
    rows.retain(|row| ev.shows(row.metric));
    rows
}

fn build_cpu_subsystem_row(snap: &SystemSnapshot, state: HealthState) -> SubsystemRowView {
    let mut parts = Vec::new();
    let cores = snap.logical_core_count();
    if cores > 0 {
        parts.push(format!("{cores} logical cores"));
    }
    if let Some(psi) = snap.cpu.psi {
        parts.push(format!("{:.1}% wait", psi.primary_some().value()));
    }
    parts.push(format!("Queue {}", snap.cpu.run_queue_len));
    if let Some(temp) = snap.cpu.temp_c {
        parts.push(format!("{:.0}C", temp.value()));
    }
    if let Some(power) = snap.cpu.power_w {
        parts.push(format!("{:.0}W", power.value()));
    }
    SubsystemRowView {
        metric: Metric::Cpu,
        label: String::from("CPU"),
        primary: format!("{:.0}%", snap.cpu.total_pct.value()),
        pct: snap.cpu.total_pct.value(),
        state,
        context: parts.join("  "),
    }
}

fn build_network_subsystem_row(snap: &SystemSnapshot, state: HealthState) -> SubsystemRowView {
    let rx = format_rate(snap.network.recv_bytes_per_sec);
    let tx = format_rate(snap.network.send_bytes_per_sec);
    let drops = format_event_count(snap.network.drops_per_sec);
    let errs = format_event_count(snap.network.errs_per_sec);
    let context = format!("Rx {rx}  Tx {tx}  {drops} drops/s  {errs} errors/s");
    SubsystemRowView {
        metric: Metric::Network,
        label: String::from("Network"),
        primary: format_rate(network_rate(snap)),
        pct: 0.0,
        state,
        context,
    }
}

fn build_gpu_subsystem_row(
    gpu_count: usize,
    gpu: &GpuMetrics,
    gpu_state: HealthState,
) -> SubsystemRowView {
    let label = if gpu_count > 1 {
        format!("GPU {}", gpu.index)
    } else {
        String::from("GPU")
    };
    let throttle = if gpu.throttled { "Throttling  " } else { "" };
    let watts = gpu
        .power_w
        .map_or_else(String::new, |w| format!("{:.0}W  ", w.value()));
    let temp = gpu
        .junction_temp_c
        .or(gpu.temp_c)
        .map_or_else(String::new, |t| format!("{:.0}C", t.value()));
    SubsystemRowView {
        metric: Metric::Gpu,
        label,
        primary: format!("{:.0}%", gpu.busy_pct.value()),
        pct: gpu.busy_pct.value(),
        state: gpu_state,
        context: format!(
            "{throttle}{}  VRAM {}/{}  {watts}{temp}",
            gpu.name,
            gpu.vram_used.format_compact(),
            gpu.vram_total.format_compact(),
        ),
    }
}

fn paint_ribbon_canvas(
    bounds: Bounds<Pixels>,
    samples: &[RibbonSample],
    marker_ticks: &[RibbonMarkerTick],
    cursor_ratio: f32,
    trail: Option<TrailFrame>,
    pal: &GuiPalette,
    window: &mut Window,
) {
    let w = bounds.size.width / px(1.0);
    let h = bounds.size.height / px(1.0);
    if w <= 1.0 || h <= 2.0 {
        return;
    }

    let base_y = bounds.origin.y + px(h - 1.0);
    paint_rect(
        window,
        Bounds {
            origin: point(bounds.origin.x, base_y),
            size: gpui::size(bounds.size.width, px(1.0)),
        },
        pal.track_empty,
    );

    if let Some(frame) = trail {
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            paint_cursor_trail(bounds, w, h, samples, frame, pal, window);
        });
    }

    // Optional scoped task boundary markers render inside the existing track canvas with
    // distinct non-color geometry (Start: top half, Finish: bottom half, Fail: full-height + cap)
    // so enabling or disabling markers never moves any workspace controls.
    for tick in marker_ticks {
        let tick_x = bounds.origin.x + px(tick.ratio.clamp(0.0, 1.0) * (w - 2.0).max(0.0));
        let (mut tick_col, tick_y, tick_h, tick_w) = match tick.kind {
            MarkerKind::Start => (pal.border_strong, bounds.origin.y, px(h * 0.55), px(1.0)),
            MarkerKind::Finish => (
                pal.accent,
                bounds.origin.y + px(h * 0.45),
                px(h * 0.55),
                px(1.0),
            ),
            MarkerKind::Fail => (pal.stall, bounds.origin.y, bounds.size.height, px(2.0)),
        };
        tick_col.a *= 0.72;
        paint_rect(
            window,
            Bounds {
                origin: point(tick_x, tick_y),
                size: gpui::size(tick_w, tick_h),
            },
            tick_col,
        );
        if tick.kind == MarkerKind::Fail {
            let cap_x = (tick_x - px(1.0)).max(bounds.origin.x);
            paint_rect(
                window,
                Bounds {
                    origin: point(cap_x, bounds.origin.y),
                    size: gpui::size(px(4.0), px(2.0)),
                },
                tick_col,
            );
        }
    }

    if samples.len() == 1 {
        if let Some(only) = samples.first()
            && let Some(norm) = only.norm
        {
            paint_ribbon_dot(bounds, w - 1.5, h, norm, only.state, pal, window);
        }
    } else if samples.len() >= 2 {
        paint_ribbon_series(bounds, w, h, samples, pal, window);
    }

    let cursor_x = bounds.origin.x + px(cursor_ratio.clamp(0.0, 1.0) * (w - 1.5).max(0.0));
    paint_rect(
        window,
        Bounds {
            origin: point(cursor_x, bounds.origin.y),
            size: gpui::size(px(1.5), bounds.size.height),
        },
        pal.accent,
    );
}

pub(crate) fn paint_ribbon_series(
    bounds: Bounds<Pixels>,
    w: f32,
    h: f32,
    samples: &[RibbonSample],
    pal: &GuiPalette,
    window: &mut Window,
) {
    let last_idx = samples.len().saturating_sub(1) as f32;
    let mut active_stroke: Option<(Hsla, bool)> = None;
    let mut builder: Option<PathBuilder> = None;

    for (idx, sample) in samples.iter().enumerate() {
        if let Some(norm) = sample.norm
            && (idx == 0
                || samples
                    .get(idx.saturating_sub(1))
                    .is_none_or(|s| s.norm.is_none()))
            && samples
                .get(idx.saturating_add(1))
                .is_none_or(|s| s.norm.is_none())
        {
            paint_ribbon_dot(
                bounds,
                idx as f32 / last_idx * w,
                h,
                norm,
                sample.state,
                pal,
                window,
            );
        }
    }

    for (idx, pair) in samples.windows(2).enumerate() {
        let (Some(a), Some(b)) = (pair.first(), pair.get(1)) else {
            continue;
        };
        let (Some(a_norm), Some(b_norm)) = (a.norm, b.norm) else {
            flush_ribbon_path(window, builder.take(), active_stroke.take().map(|(c, _)| c));
            continue;
        };
        let x1 = bounds.origin.x + px((idx as f32 / last_idx) * w);
        let x2 = bounds.origin.x + px(((idx + 1) as f32 / last_idx) * w);
        let y1 = bounds.origin.y + px((h - 2.0) - a_norm * (h - 4.0));
        let y2 = bounds.origin.y + px((h - 2.0) - b_norm * (h - 4.0));

        let seg_state = a.state.max(b.state);
        let stroke_col = if seg_state == HealthState::Healthy {
            pal.accent
        } else {
            pal.status_color(seg_state)
        };
        let emphasized = seg_state >= HealthState::Pressured;
        let stroke_key = (stroke_col, emphasized);

        if active_stroke == Some(stroke_key)
            && let Some(path_builder) = builder.as_mut()
        {
            path_builder.line_to(point(x2, y2));
        } else {
            flush_ribbon_path(window, builder.take(), active_stroke.map(|(c, _)| c));
            let stroke_w = if emphasized { px(2.0) } else { px(1.0) };
            let mut next_builder = PathBuilder::stroke(stroke_w);
            next_builder.move_to(point(x1, y1));
            next_builder.line_to(point(x2, y2));
            active_stroke = Some(stroke_key);
            builder = Some(next_builder);
        }
    }

    flush_ribbon_path(window, builder, active_stroke.map(|(c, _)| c));
}

fn paint_ribbon_dot(
    bounds: Bounds<Pixels>,
    offset_x: f32,
    h: f32,
    norm: f32,
    state: HealthState,
    pal: &GuiPalette,
    window: &mut Window,
) {
    let color = if state == HealthState::Healthy {
        pal.accent
    } else {
        pal.status_color(state)
    };
    let max_x = (f32::from(bounds.size.width) - 3.0).max(0.0);
    let x = bounds.origin.x + px((offset_x - 1.5).clamp(0.0, max_x));
    let y = bounds.origin.y + px(((h - 2.0) - norm * (h - 4.0) - 1.5).max(0.0));
    paint_rect(
        window,
        Bounds::new(point(x, y), size(px(3.0), px(3.0))),
        color,
    );
}

fn flush_ribbon_path(window: &mut Window, builder: Option<PathBuilder>, color: Option<Hsla>) {
    if let (Some(path_builder), Some(col)) = (builder, color)
        && let Ok(path) = path_builder.build()
    {
        window.paint_path(path, col);
    }
}

pub(crate) fn paint_bullet_bar(
    bounds: Bounds<Pixels>,
    ratio: f32,
    track_empty: Hsla,
    fill_color: Hsla,
    window: &mut Window,
) {
    let w = bounds.size.width / px(1.0);
    if w <= 1.0 {
        return;
    }
    paint_rect(window, bounds, track_empty);
    if !ratio.is_finite() || ratio <= 0.0 {
        return;
    }
    let fill_w = (w * ratio.clamp(0.0, 1.0)).max(2.0).min(w);
    paint_rect(
        window,
        Bounds {
            origin: bounds.origin,
            size: gpui::size(px(fill_w), bounds.size.height),
        },
        fill_color,
    );
}

fn paint_rect(window: &mut Window, bounds: Bounds<Pixels>, color: Hsla) {
    window.paint_quad(quad(
        bounds,
        Corners::default(),
        color,
        Edges::default(),
        transparent_black(),
        BorderStyle::default(),
    ));
}

/// Computes `(track_pad, track_h, thumb_y, thumb_h, show_bottom_fade)` for the overflow indicator.
/// Returns `None` when the container does not overflow or dimensions are non-finite/too small.
#[must_use]
pub fn scroll_thumb_geometry(
    viewport_h: f32,
    viewport_w: f32,
    max_y: f32,
    raw_scrolled_y: f32,
) -> Option<(f32, f32, f32, f32, bool)> {
    if !viewport_h.is_finite()
        || !viewport_w.is_finite()
        || !max_y.is_finite()
        || max_y <= 1.0
        || viewport_h <= 16.0
        || viewport_w <= 16.0
    {
        return None;
    }
    let scrolled_y = if raw_scrolled_y.is_finite() {
        raw_scrolled_y.clamp(0.0, max_y)
    } else {
        0.0
    };
    let ratio = (scrolled_y / max_y).clamp(0.0, 1.0);
    let total_h = viewport_h + max_y;
    let track_pad = 4.0;
    let track_h = (viewport_h - track_pad * 2.0).max(8.0);
    let min_thumb = 18.0_f32.min(track_h);
    let thumb_h = ((viewport_h / total_h) * track_h).clamp(min_thumb, track_h);
    let thumb_y = track_pad + (track_h - thumb_h) * ratio;
    let show_bottom_fade = scrolled_y < max_y - 1.0;
    Some((track_pad, track_h, thumb_y, thumb_h, show_bottom_fade))
}

/// Paints a quiet right-edge scrollbar thumb and bottom overflow cue strictly when a
/// tracked scroll container overflows its viewport. Never intercepts pointer events.
pub(crate) fn scroll_overflow_indicator(
    scroll: ScrollHandle,
    bg_surface: Hsla,
    pal: &GuiPalette,
    selector: &'static str,
) -> impl IntoElement {
    let thumb_color = pal.text_muted.opacity(0.55);
    let track_color = pal.border_hairline.opacity(0.45);
    let edge_color = pal.border_strong.opacity(0.6);
    let fade_near = bg_surface.opacity(0.85);
    let fade_far = bg_surface.opacity(0.35);
    div()
        .debug_selector(move || String::from(selector))
        .absolute()
        .inset_0()
        .child(
            canvas(
                |bounds, _, _| bounds,
                move |bounds, _, window, _| {
                    let max_y = scroll.max_offset().y / px(1.0);
                    let h = bounds.size.height / px(1.0);
                    let w = bounds.size.width / px(1.0);
                    let raw_scrolled = -(scroll.offset().y / px(1.0));
                    let Some((track_pad, track_h, thumb_y, thumb_h, show_bottom_fade)) =
                        scroll_thumb_geometry(h, w, max_y, raw_scrolled)
                    else {
                        return;
                    };
                    let bar_w = 3.0;
                    let bar_x = bounds.right() - px(bar_w + 2.0);

                    paint_rect(
                        window,
                        Bounds {
                            origin: point(bar_x, bounds.origin.y + px(track_pad)),
                            size: gpui::size(px(bar_w), px(track_h)),
                        },
                        track_color,
                    );
                    window.paint_quad(quad(
                        Bounds {
                            origin: point(bar_x, bounds.origin.y + px(thumb_y)),
                            size: gpui::size(px(bar_w), px(thumb_h)),
                        },
                        Corners::all(px(1.5)),
                        thumb_color,
                        Edges::default(),
                        transparent_black(),
                        BorderStyle::default(),
                    ));

                    if show_bottom_fade {
                        let fade_h = 10.0_f32.min(h * 0.2);
                        paint_rect(
                            window,
                            Bounds {
                                origin: point(bounds.origin.x, bounds.bottom() - px(fade_h)),
                                size: gpui::size(bounds.size.width, px(fade_h * 0.5)),
                            },
                            fade_far,
                        );
                        paint_rect(
                            window,
                            Bounds {
                                origin: point(bounds.origin.x, bounds.bottom() - px(fade_h * 0.5)),
                                size: gpui::size(bounds.size.width, px(fade_h * 0.5)),
                            },
                            fade_near,
                        );
                        paint_rect(
                            window,
                            Bounds {
                                origin: point(bounds.origin.x, bounds.bottom() - px(1.0)),
                                size: gpui::size(bounds.size.width, px(1.0)),
                            },
                            edge_color,
                        );
                    }
                },
            )
            .size_full(),
        )
}

pub(crate) fn toolbar_btn(
    id: &'static str,
    label: &str,
    active: bool,
    pal: &GuiPalette,
    radius_px: f32,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.to_owned())
        .debug_selector(move || id.to_string())
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_2()
        .py(px(3.0))
        .rounded(px(radius_px))
        .border_1()
        .border_color(if active {
            pal.accent
        } else {
            pal.border_hairline
        })
        .bg(if active {
            pal.accent_soft
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(pal.bg_hover).border_color(pal.border_strong))
        .cursor_pointer()
        .text_xs()
        .text_color(if active {
            pal.accent_text
        } else {
            pal.text_secondary
        })
        .on_click(on_click)
        .child(label.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrefsFocusScrollKey {
    focus_key: u64,
    banner_state: u8,
    item_slot: u32,
    viewport_h_tenths: i32,
    max_scroll_tenths: i32,
    rem_tenths: i32,
}

struct PrefsFocusScroll {
    focus_key: u64,
    banner_state: u8,
    item_slot: u32,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    last_scrolled: Rc<Cell<Option<PrefsFocusScrollKey>>>,
}

struct PrefsCardParts {
    close: Stateful<Div>,
    motion_rows: Vec<Div>,
    interface_rows: Vec<Div>,
    status_row: Option<Div>,
    footer: Div,
    scroll: ScrollHandle,
}

struct PrefsActionSpec {
    id: gpui::ElementId,
    selector: &'static str,
    label: &'static str,
    active: bool,
}

fn scroll_into_view_probe(target: PrefsFocusScroll) -> impl IntoElement {
    let focus_key = target.focus_key;
    let banner_state = target.banner_state;
    let item_slot = target.item_slot;
    canvas(
        move |bounds, window, cx| {
            if !target.focus_handle.is_focused(window) || !window.last_input_was_keyboard() {
                return;
            }
            let viewport = target.scroll.bounds();
            if viewport.size.height <= px(0.0) {
                return;
            }
            let max_scroll_y = (target.scroll.max_offset().y / px(1.0)).max(0.0);
            let cache_key = PrefsFocusScrollKey {
                focus_key,
                banner_state,
                item_slot,
                viewport_h_tenths: ((viewport.size.height / px(1.0)) * 10.0).round() as i32,
                max_scroll_tenths: (max_scroll_y * 10.0).round() as i32,
                rem_tenths: ((window.rem_size() / px(1.0)) * 10.0).round() as i32,
            };
            if target.last_scrolled.get() == Some(cache_key) {
                return;
            }
            target.last_scrolled.set(Some(cache_key));
            let current_y = target.scroll.offset().y;
            let pad = px(12.0).min((viewport.size.height - bounds.size.height).max(px(0.0)) * 0.5);
            let delta = if bounds.top() < viewport.top() + pad {
                (viewport.top() + pad) - bounds.top()
            } else if bounds.bottom() > viewport.bottom() - pad {
                (viewport.bottom() - pad) - bounds.bottom()
            } else {
                return;
            };
            let next_y = ((current_y + delta) / px(1.0)).clamp(-max_scroll_y, 0.0);
            if (next_y - (current_y / px(1.0))).abs() > 0.5 {
                let scroll = target.scroll.clone();
                window.defer(cx, move |window, _| {
                    scroll.set_offset(point(scroll.offset().x, px(next_y)));
                    window.refresh();
                });
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

fn prefs_action_btn(
    spec: PrefsActionSpec,
    pal: &GuiPalette,
    radius_px: f32,
    focus_scroll: PrefsFocusScroll,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    let track = focus_scroll.focus_handle.clone();
    let selector = spec.selector;
    div()
        .id(spec.id)
        .relative()
        .role(gpui::Role::Button)
        .aria_label(spec.label.to_owned())
        .debug_selector(move || selector.to_string())
        .track_focus(&track)
        .tab_index(0)
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_2()
        .py(px(3.0))
        .rounded(px(radius_px))
        .border_1()
        .border_color(if spec.active {
            pal.accent
        } else {
            pal.border_hairline
        })
        .bg(if spec.active {
            pal.accent_soft
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(pal.bg_hover).border_color(pal.border_strong))
        .focus_visible(|s| {
            s.border_2()
                .border_color(pal.text_primary)
                .bg(pal.accent)
                .text_color(pal.bg_canvas)
        })
        .cursor_pointer()
        .text_xs()
        .text_color(if spec.active {
            pal.accent_text
        } else {
            pal.text_secondary
        })
        .on_click(on_click)
        .child(scroll_into_view_probe(focus_scroll))
        .child(spec.label.to_string())
}

fn section_heading(title: &'static str, pal: &GuiPalette) -> Div {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(pal.text_secondary)
        .child(title)
}

pub(crate) fn dot_badge(color: Hsla) -> Div {
    div()
        .size(px(6.0))
        .rounded(px(3.0))
        .bg(color)
        .flex_shrink_0()
}

fn fluent_active_pill(color: Hsla, selector: &'static str) -> Div {
    div()
        .absolute()
        .left(px(-1.0))
        .top_0()
        .bottom_0()
        .flex()
        .items_center()
        .child(
            div()
                .debug_selector(move || selector.to_string())
                .w(px(3.0))
                .h(px(14.0))
                .rounded(px(1.5))
                .bg(color),
        )
}

pub(crate) fn mono_text(text: &str, color: Hsla) -> Div {
    div()
        .whitespace_nowrap()
        .font_family(MONO_FONT)
        .font_features(tabular_features())
        .text_xs()
        .text_color(color)
        .child(text.to_string())
}

fn fixed_mono_cell(text: &str, width_px: f32, color: Hsla) -> Div {
    div()
        .w(rems(width_px / 16.0))
        .flex_shrink_0()
        .whitespace_nowrap()
        .overflow_hidden()
        .flex()
        .justify_end()
        .font_family(MONO_FONT)
        .font_features(tabular_features())
        .text_xs()
        .text_color(color)
        .child(text.to_string())
}

pub(crate) fn tabular_features() -> FontFeatures {
    FontFeatures(Arc::new(vec![(String::from("tnum"), 1)]))
}

fn format_peer_status_with_transport(
    status: &baro_core::hosts::PeerStatus,
    configured_transport: Option<&str>,
) -> String {
    match status {
        baro_core::hosts::PeerStatus::Local => String::from("local"),
        baro_core::hosts::PeerStatus::LocalFallback { reason } => format!("local · {reason}"),
        baro_core::hosts::PeerStatus::Connected { transport, rtt_ms } => match rtt_ms {
            Some(ms) => format!("{transport} {ms}ms"),
            None => transport.clone(),
        },
        baro_core::hosts::PeerStatus::Connecting => match configured_transport {
            Some(transport) => format!("{transport} · connecting"),
            None => String::from("connecting"),
        },
        baro_core::hosts::PeerStatus::Reconnecting { .. } => match configured_transport {
            Some(transport) => format!("{transport} · reconnecting"),
            None => String::from("reconnecting"),
        },
    }
}

async fn run_hud_open_task(
    this: gpui::WeakEntity<BaroGuiView>,
    main_entity: gpui::Entity<BaroGuiView>,
    plan: OverlayWindowPlan,
    corner: HudCorner,
    generation: u64,
    target_scale: f32,
    cx: &mut gpui::AsyncApp,
) {
    let still_expected = this
        .read_with(cx, |view, _| view.is_hud_expecting_generation(generation))
        .unwrap_or(false);
    if !still_expected {
        return;
    }

    let config = HudOverlayConfig {
        corner,
        backend: plan.backend,
        expected_generation: generation,
        target_bounds: plan.target_bounds,
        target_scale,
    };
    let (open_win, failed_layer_shell) =
        open_hud_attempt(&main_entity, plan.options, config, cx).await;

    let outcome = if let Some(handle) = open_win {
        if let Ok((ct, live_scale)) = handle.update(cx, |hud, win, _| {
            (hud.click_through(), win.scale_factor().max(0.1))
        }) {
            (Some(handle), Ok(ct), Some(live_scale))
        } else {
            let _ = handle.update(cx, |_, win, _| win.remove_window());
            (None, Err(false), None)
        }
    } else {
        (None, Err(failed_layer_shell), None)
    };

    match resolve_hud_open_outcome(config.backend, outcome.1) {
        HudOpenResolution::FallbackInWindow {
            cache_layer_shell_unsupported,
        } => {
            if let Some(handle) = outcome.0 {
                let _ = handle.update(cx, |_, win, _| win.remove_window());
            }
            let _ = this.update(cx, |view, cx| {
                if cache_layer_shell_unsupported {
                    view.wayland_layer_shell_unsupported = true;
                }
                if view.is_hud_expecting_generation(generation) {
                    view.open_hud_in_window(cx);
                }
            });
        }
        HudOpenResolution::StayClosed => {
            if let Some(handle) = outcome.0 {
                let _ = handle.update(cx, |_, win, _| win.remove_window());
            }
            clear_opening_hud_state(&this, generation, cx);
        }
        HudOpenResolution::OpenDetached { click_through } => {
            let Some(handle) = outcome.0 else {
                clear_opening_hud_state(&this, generation, cx);
                return;
            };
            let mut orphan = true;
            let _ = this.update(cx, |view, cx| {
                if view.is_hud_expecting_generation(generation) {
                    orphan = false;
                    if let (Some(target), Some(scale)) = (&mut view.active_hud_target, outcome.2) {
                        target.scale_factor = scale;
                    }
                    view.hud_lifecycle = HudOverlayLifecycle::Open {
                        window: handle,
                        backend: config.backend,
                        click_through,
                    };
                    cx.notify();
                }
            });
            if orphan {
                let _ = handle.update(cx, |_, win, _| win.remove_window());
            }
        }
    }
}

async fn open_hud_attempt(
    main_entity: &gpui::Entity<BaroGuiView>,
    options: gpui::WindowOptions,
    config: HudOverlayConfig,
    cx: &mut gpui::AsyncApp,
) -> (Option<WindowHandle<HudOverlayView>>, bool) {
    let main_clone = main_entity.clone();
    match cx
        .open_window(options, move |win, cx| {
            cx.new(|cx| HudOverlayView::new(&main_clone, config, win, cx))
        })
        .await
    {
        Ok(handle) => (Some(handle), false),
        Err(err) => {
            let _ = &err;
            #[cfg(target_os = "linux")]
            let layer_shell_unsupported = config.backend == OverlayBackendKind::WaylandLayerShell
                && err
                    .downcast_ref::<gpui::layer_shell::LayerShellNotSupportedError>()
                    .is_some();
            #[cfg(not(target_os = "linux"))]
            let layer_shell_unsupported = false;
            (None, layer_shell_unsupported)
        }
    }
}

fn close_deferred_windows(
    hud_win: Option<WindowHandle<HudOverlayView>>,
    qg_win: Option<WindowHandle<QuickGlanceView>>,
    cx: &mut gpui::App,
) {
    if hud_win.is_some() || qg_win.is_some() {
        // Defer so the outer `window_closed_observers` dispatch finishes and restores subscribers
        // before removing auxiliary windows, ensuring macOS `cx.windows().is_empty()` quit runs.
        cx.defer(move |cx| {
            if let Some(win) = hud_win {
                let _ = win.update(cx, |_, w, _| w.remove_window());
            }
            if let Some(win) = qg_win {
                let _ = win.update(cx, |_, w, _| w.remove_window());
            }
        });
    }
}

async fn run_quick_glance_open_task(
    this: gpui::WeakEntity<BaroGuiView>,
    main_entity: gpui::Entity<BaroGuiView>,
    target: QuickGlanceTarget,
    plan: QuickGlanceWindowPlan,
    avoidance: (Pixels, Option<Bounds<Pixels>>),
    generation: u64,
    cx: &mut gpui::AsyncApp,
) {
    let (top_clearance, avoid_hud) = avoidance;
    #[cfg(not(target_os = "linux"))]
    let _ = (top_clearance, avoid_hud);
    let native_panel_frame = crate::quick_glance::uses_native_panel_frame(target.server);
    let still_expected = this
        .read_with(cx, |view, _| {
            view.is_quick_glance_expecting_generation(generation)
        })
        .unwrap_or(false);
    if !still_expected {
        return;
    }

    #[cfg(target_os = "linux")]
    let mut opened = cx
        .open_window(plan.options, {
            let main_clone = main_entity.clone();
            move |win, cx| {
                cx.new(|cx| {
                    QuickGlanceView::new(
                        &main_clone,
                        native_panel_frame,
                        target.wayland_layer_shell,
                        win,
                        cx,
                    )
                })
            }
        })
        .await;
    #[cfg(not(target_os = "linux"))]
    let opened = cx
        .open_window(plan.options, move |win, cx| {
            cx.new(|cx| QuickGlanceView::new(&main_entity, native_panel_frame, false, win, cx))
        })
        .await;

    #[cfg(target_os = "linux")]
    if let Err(err) = &opened
        && target.wayland_layer_shell
        && err
            .downcast_ref::<gpui::layer_shell::LayerShellNotSupportedError>()
            .is_some()
    {
        let fallback = build_quick_glance_window_plan_avoiding(
            QuickGlanceTarget {
                wayland_layer_shell: false,
                ..target
            },
            top_clearance,
            avoid_hud,
        );
        let fallback_bounds = fallback.target_bounds;
        let _ = this.update(cx, |view, _| {
            view.wayland_layer_shell_unsupported = true;
            if view.is_quick_glance_expecting_generation(generation) {
                view.active_quick_glance_bounds = Some(fallback_bounds);
            }
        });
        let main_fallback = main_entity;
        opened = cx
            .open_window(fallback.options, move |win, cx| {
                cx.new(|cx| {
                    QuickGlanceView::new(&main_fallback, native_panel_frame, false, win, cx)
                })
            })
            .await;
    }

    let Ok(handle) = opened else {
        let _ = this.update(cx, |view, cx| {
            if view.is_quick_glance_expecting_generation(generation) {
                view.active_quick_glance_bounds = None;
                view.quick_glance_lifecycle = QuickGlanceLifecycle::Closed;
                cx.notify();
            }
        });
        return;
    };

    let mut orphan = true;
    let _ = this.update(cx, |view, cx| {
        if view.is_quick_glance_expecting_generation(generation) {
            orphan = false;
            view.quick_glance_lifecycle = QuickGlanceLifecycle::Open { window: handle };
            cx.notify();
        }
    });
    if orphan {
        let _ = handle.update(cx, |_, win, _| win.remove_window());
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DisplayCandidate<Id = gpui::DisplayId> {
    id: Id,
    visible_bounds: Bounds<Pixels>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HudTargetAnchor<Id = gpui::DisplayId> {
    display_id: Option<Id>,
    x11_monitor_bounds: Option<Bounds<Pixels>>,
    scale_factor: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HudTargetQuery<'a, Id = gpui::DisplayId> {
    server: OverlayDisplayServer,
    window_display: Option<DisplayCandidate<Id>>,
    window_x11_monitor_bounds: Option<Bounds<Pixels>>,
    x11_active_monitors: &'a [Bounds<Pixels>],
    window_scale_factor: f32,
    live_hud_scale_factor: Option<f32>,
    displays: &'a [DisplayCandidate<Id>],
    primary_display: Option<DisplayCandidate<Id>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ResolvedHudTarget<Id = gpui::DisplayId> {
    display_id: Option<Id>,
    overlay_bounds: Bounds<Pixels>,
    x11_monitor_bounds: Option<Bounds<Pixels>>,
    scale_factor: f32,
}

fn resolve_hud_placement_target<Id: Copy + Eq>(
    preserved: Option<HudTargetAnchor<Id>>,
    query: HudTargetQuery<'_, Id>,
) -> ResolvedHudTarget<Id> {
    let fallback_bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0)));
    if let Some(anchor) = preserved
        && let Some(preferred_id) = anchor.display_id
        && let Some(candidate) = query
            .displays
            .iter()
            .copied()
            .find(|d| d.id == preferred_id)
    {
        let same_display_as_window = query
            .window_display
            .is_some_and(|win_disp| win_disp.id == candidate.id);
        let saved_x11 = if query.server == OverlayDisplayServer::X11 {
            anchor.x11_monitor_bounds.and_then(|saved| {
                if query.x11_active_monitors.is_empty() {
                    candidate
                        .visible_bounds
                        .contains(&saved.center())
                        .then_some(saved)
                } else {
                    query
                        .x11_active_monitors
                        .iter()
                        .copied()
                        .find(|mon| mon.contains(&saved.center()))
                }
            })
        } else {
            None
        };
        let overlay_bounds = if query.server == OverlayDisplayServer::X11 {
            saved_x11
                .or_else(|| {
                    same_display_as_window
                        .then_some(query.window_x11_monitor_bounds)
                        .flatten()
                })
                .or_else(|| query.x11_active_monitors.first().copied())
                .unwrap_or(candidate.visible_bounds)
        } else {
            candidate.visible_bounds
        };
        let scale_factor = if query.server == OverlayDisplayServer::X11 && saved_x11.is_none() {
            query.window_scale_factor.max(0.1)
        } else {
            query
                .live_hud_scale_factor
                .or_else(|| same_display_as_window.then_some(query.window_scale_factor))
                .unwrap_or(anchor.scale_factor)
                .max(0.1)
        };
        return ResolvedHudTarget {
            display_id: Some(candidate.id),
            overlay_bounds,
            x11_monitor_bounds: (query.server == OverlayDisplayServer::X11)
                .then_some(overlay_bounds),
            scale_factor,
        };
    }

    let target = query.window_display.or(query.primary_display);
    let base_bounds = target.map_or(fallback_bounds, |d| d.visible_bounds);
    let overlay_bounds = if query.server == OverlayDisplayServer::X11 {
        query
            .window_x11_monitor_bounds
            .or_else(|| query.x11_active_monitors.first().copied())
            .unwrap_or(base_bounds)
    } else {
        base_bounds
    };
    ResolvedHudTarget {
        display_id: target.map(|d| d.id),
        overlay_bounds,
        x11_monitor_bounds: (query.server == OverlayDisplayServer::X11).then_some(overlay_bounds),
        scale_factor: query.window_scale_factor.max(0.1),
    }
}

fn clear_opening_hud_state(
    this: &gpui::WeakEntity<BaroGuiView>,
    generation: u64,
    cx: &mut gpui::AsyncApp,
) {
    let _ = this.update(cx, |view, cx| {
        if view.is_hud_expecting_generation(generation) {
            view.active_hud_bounds = None;
            view.active_hud_target = None;
            view.hud_lifecycle = HudOverlayLifecycle::Closed;
            cx.notify();
        }
    });
}

/// Helper building pre-seeded simulated peer list for `--demo-multi-host`.
#[must_use]
pub fn demo_multi_host_collectors() -> (
    Vec<(HostId, baro_core::hosts::PeerStatus)>,
    Vec<SimCollector>,
) {
    use baro_core::hosts::PeerStatus;
    use baro_core::sim::SimScenario;

    let mut slots = Vec::new();
    let mut sims = Vec::new();
    for (scenario, seed) in baro_core::sim::DEMO_HOSTS {
        let status = match scenario {
            SimScenario::AgentsMemory => PeerStatus::Local,
            SimScenario::MlDataloader => PeerStatus::Connected {
                transport: String::from("ts"),
                rtt_ms: Some(4),
            },
            SimScenario::GamingStutter => PeerStatus::Connected {
                transport: String::from("ssh"),
                rtt_ms: Some(12),
            },
        };
        let label = HostId::new(scenario.host_name()).unwrap_or_else(|_| HostId::localhost());
        let sim = SimCollector::with_scenario(seed, scenario);
        slots.push((label, status));
        sims.push(sim);
    }
    (slots, sims)
}

/// Pre-seeds a multi-host [`GuiState`] from [`SimCollector`]s cleanly for immediate first paint.
pub fn preseed_demo_multi(state: &mut GuiState, hosts: &mut [SimCollector], frames: usize) {
    for (idx, sim) in hosts.iter_mut().enumerate() {
        for snap in sim.preseed_history(frames) {
            state.push_peer_snapshot(idx, snap);
        }
    }
}

impl BaroGuiView {
    #[must_use]
    pub fn demo_settings(&self) -> Option<SimulatedBackend> {
        match &self.settings_backend {
            SettingsBackend::Demo(demo) => Some(demo.clone()),
            _ => None,
        }
    }

    fn backend_for_active_host(&self) -> SettingsBackend {
        if matches!(self.settings_backend, SettingsBackend::Demo(_)) {
            return self.settings_backend.clone();
        }
        let active_idx = self.state.active_host_index();
        let summaries = self.state.peer_summaries();
        let Some(summary) = summaries.get(active_idx) else {
            return SettingsBackend::Local;
        };
        if matches!(
            summary.status,
            baro_core::hosts::PeerStatus::Local
                | baro_core::hosts::PeerStatus::LocalFallback { .. }
        ) {
            return SettingsBackend::Local;
        }
        let live_eps = match &self.source {
            TelemetrySource::LiveMulti(manager) => manager.peer_endpoints(active_idx),
            _ => &[],
        };
        let eps = if live_eps.is_empty() {
            self.manager
                .hosts
                .get(summary.label.as_str())
                .map_or(&[] as &[baro_core::hosts::Endpoint], |h| {
                    h.endpoints.as_slice()
                })
        } else {
            live_eps
        };
        Self::remote_backend_for_endpoints(summary.label.as_str(), eps)
    }

    fn remote_backend_for_endpoints(
        label: &str,
        endpoints: &[baro_core::hosts::Endpoint],
    ) -> SettingsBackend {
        match barod::remote_config::resolve_remote_target_from_endpoints(label, endpoints) {
            Ok(target) => SettingsBackend::Remote(target),
            Err(err) => {
                let transport = endpoints.first().map_or_else(
                    || String::from("unknown"),
                    |ep| match ep {
                        baro_core::hosts::Endpoint::Tcp { .. } => String::from("tcp://"),
                        baro_core::hosts::Endpoint::Ssh { .. } => String::from("ssh://"),
                        baro_core::hosts::Endpoint::Unix(_) => String::from("unix://"),
                        baro_core::hosts::Endpoint::Pair { .. } => String::from("pair://"),
                    },
                );
                SettingsBackend::UnsupportedRemote {
                    label: label.to_owned(),
                    transport,
                    reason: err.to_string(),
                }
            }
        }
    }

    /// Opens daemon settings locked to the currently selected host and loads off the UI thread.
    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() || self.manager.open || self.settings.open {
            return;
        }
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        let backend = self.backend_for_active_host();
        self.open_settings_with_backend(backend, cx);
    }

    /// Opens daemon settings locked to a specific saved host entry from `Manage hosts`.
    pub(super) fn open_settings_for_endpoints(
        &mut self,
        label: &str,
        endpoints: &[baro_core::hosts::Endpoint],
        cx: &mut Context<Self>,
    ) {
        let backend = if matches!(self.settings_backend, SettingsBackend::Demo(_)) {
            self.settings_backend.clone()
        } else {
            Self::remote_backend_for_endpoints(label, endpoints)
        };
        self.open_settings_with_backend(backend, cx);
    }

    fn open_settings_with_backend(&mut self, backend: SettingsBackend, cx: &mut Context<Self>) {
        self.close_palette_view();
        self.close_report_modal();
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        let is_remote = backend.is_remote();
        let is_unsupported = backend.is_unsupported();
        let label = backend.label();
        let transport = backend.transport();
        let reason = backend.unsupported_reason();
        self.active_settings_backend = backend;
        if self
            .settings
            .open_for_target(is_remote, is_unsupported, label, transport, reason)
        {
            self.reload_settings(cx);
        }
        cx.notify();
    }

    fn reload_settings(&self, cx: &mut Context<Self>) {
        let backend = self.active_settings_backend.clone();
        let generation = self.settings.generation;
        let load = cx.background_spawn(async move { backend.load_outcome() });
        cx.spawn(async move |this, cx| {
            let outcome = load.await;
            let _ = this.update(cx, |view, cx| {
                view.settings.apply_loaded_gen(generation, outcome);
                cx.notify();
            });
        })
        .detach();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let Some((expected, updated)) = self.settings.begin_save() else {
            return;
        };
        let backend = self.active_settings_backend.clone();
        let generation = self.settings.generation;
        let expected_host_id = self.settings.verified_host_id.clone();
        let save = cx.background_spawn(async move {
            backend.save(expected_host_id.as_ref(), expected, updated)
        });
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, |view, cx| {
                if view.settings.finish_save_gen(generation, updated, result) {
                    view.reload_settings(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_settings_daemon(&mut self, cx: &mut Context<Self>) {
        let Some(expected) = self.settings.begin_start() else {
            return;
        };
        self.run_lifecycle(
            cx,
            move |backend| backend.start(expected),
            SettingsEditor::finish_start,
        );
    }

    fn confirm_settings_stop(&mut self, cx: &mut Context<Self>) {
        if self.settings.confirm_stop() {
            self.run_lifecycle(cx, SettingsBackend::stop, SettingsEditor::finish_stop);
        }
    }

    fn request_settings_install_service(&mut self, cx: &mut Context<Self>) {
        if self.settings.request_install_service() {
            self.run_lifecycle(
                cx,
                SettingsBackend::install_service,
                SettingsEditor::finish_install_service,
            );
        }
    }

    fn confirm_settings_install_service(&mut self, cx: &mut Context<Self>) {
        if self.settings.confirm_install_service() {
            self.run_lifecycle(
                cx,
                SettingsBackend::install_service,
                SettingsEditor::finish_install_service,
            );
        }
    }

    fn confirm_settings_uninstall_service(&mut self, cx: &mut Context<Self>) {
        if self.settings.confirm_uninstall_service() {
            self.run_lifecycle(
                cx,
                SettingsBackend::uninstall_service,
                SettingsEditor::finish_uninstall_service,
            );
        }
    }

    fn confirm_settings_restart(&mut self, cx: &mut Context<Self>) {
        if let Some(expected) = self.settings.confirm_restart() {
            let backend = self.active_settings_backend.clone();
            let generation = self.settings.generation;
            let expected_host_id = self.settings.verified_host_id.clone();
            let task =
                cx.background_spawn(
                    async move { backend.restart(expected_host_id.as_ref(), expected) },
                );
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |view, cx| {
                    if view.settings.finish_restart_gen(generation, result) {
                        view.reload_settings(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn run_lifecycle<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&SettingsBackend) -> Result<T, String> + Send + 'static,
        finish: fn(&mut SettingsEditor, Result<T, String>),
    ) {
        let backend = self.active_settings_backend.clone();
        let generation = self.settings.generation;
        let task = cx.background_spawn(async move { action(&backend) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.settings.generation != generation {
                    return;
                }
                let failed = result.is_err();
                finish(&mut view.settings, result);
                if failed {
                    view.settings.busy = SettingsBusy::Loading;
                    view.reload_settings(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn handle_settings_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let plain = !ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt;
        if event.is_held && !matches!(ks.key.as_str(), "backspace") {
            return;
        }
        match ks.key.as_str() {
            "escape" => {
                if self.settings.confirm.is_some() {
                    self.settings.cancel_confirm();
                } else {
                    self.settings.close();
                }
            }
            "tab" => self.settings.focus_next(),
            "enter" => match self.settings.confirm {
                Some(SettingsConfirm::Restart) => self.confirm_settings_restart(cx),
                Some(SettingsConfirm::Stop) => self.confirm_settings_stop(cx),
                Some(SettingsConfirm::InstallService) => {
                    self.confirm_settings_install_service(cx);
                }
                Some(SettingsConfirm::UninstallService) => {
                    self.confirm_settings_uninstall_service(cx);
                }
                None => self.save_settings(cx),
            },
            "backspace" => {
                self.settings.backspace();
            }
            "s" if plain => self.start_settings_daemon(cx),
            "x" if plain => {
                self.settings.request_stop();
            }
            "r" if plain => {
                self.settings.request_restart();
            }
            "i" if plain => self.request_settings_install_service(cx),
            "u" if plain => {
                self.settings.request_uninstall_service();
            }
            "d" if plain => self.settings.reset_to_defaults(),
            "g" if plain && self.settings.begin_reload() => {
                self.reload_settings(cx);
            }
            _ => {
                let Some(text) = ks.key_char.as_deref() else {
                    return;
                };
                if !(plain || event.prefer_character_input) || !self.settings.type_text(text) {
                    return;
                }
            }
        }
        cx.notify();
    }

    fn render_settings_field(
        &self,
        which: SettingsField,
        pal: &GuiPalette,
        radius: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let ed = &self.settings;
        let active = ed.active.as_ref().and_then(|a| a.as_ref().ok());
        let (id, label, value, unit, saved, running): (&'static str, _, _, _, _, _) = match which {
            SettingsField::Interval => (
                "settings-interval-field",
                "Sampling interval",
                &ed.interval_draft,
                "ms",
                ed.saved.map(|s| format!("saved {} ms", s.tick_ms())),
                active.map(|a| format!("active {} ms", a.tick_ms())),
            ),
            SettingsField::History => (
                "settings-history-field",
                "History capacity",
                &ed.history_draft,
                "frames",
                ed.saved.map(|s| format!("saved {}", s.history_frames())),
                active.map(|a| format!("active {}", a.history_frames())),
            ),
        };
        let focused = ed.focus == which && ed.confirm.is_none();
        let meta = [saved, running]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let shown = if focused {
            format!("{value}▏")
        } else {
            value.clone()
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .py_1p5()
            .child(div().text_xs().text_color(pal.text_secondary).child(label))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(mono_text(&meta, pal.text_muted))
                    .child(
                        div()
                            .id(id)
                            .role(gpui::Role::TextInput)
                            .aria_value(value.clone())
                            .when_else(
                                cfg!(target_os = "linux"),
                                |el| {
                                    // Orca announces the entry name on numeric value changes.
                                    let draft = if value.is_empty() {
                                        format!("{label} · empty")
                                    } else {
                                        format!("{label} · {value} {unit}")
                                    };
                                    el.when_some(value.parse::<f64>().ok(), |el, n| {
                                        el.aria_numeric_value(n)
                                    })
                                    .aria_label(draft)
                                    .aria_description(meta.clone())
                                },
                                |el| {
                                    el.aria_label(label)
                                        .aria_description(format!("Draft {value} {unit} · {meta}"))
                                },
                            )
                            .when(
                                focused,
                                gpui::StatefulInteractiveElement::aria_active_descendant,
                            )
                            .debug_selector(move || id.to_string())
                            .w(rems(7.5))
                            .px_2()
                            .py(px(3.0))
                            .rounded(px(radius))
                            .border_1()
                            .border_color(if focused {
                                pal.accent
                            } else {
                                pal.border_hairline
                            })
                            .cursor_text()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.focus_field(which);
                                cx.notify();
                            }))
                            .child(mono_text(&shown, pal.text_primary))
                            .child(mono_text(unit, pal.text_muted)),
                    ),
            )
    }

    fn daemon_lifecycle_status(&self, pal: &GuiPalette) -> (String, Hsla) {
        let ed = &self.settings;
        let prefix = if ed.is_remote {
            format!("{} daemon", ed.target_label)
        } else {
            String::from("Local daemon")
        };
        let (state, color) = match ed.busy {
            SettingsBusy::Loading => ("Checking...", pal.text_muted),
            SettingsBusy::Starting => ("Starting...", pal.text_muted),
            SettingsBusy::Stopping => ("Stopping...", pal.text_muted),
            SettingsBusy::Restarting => ("Restarting...", pal.text_muted),
            SettingsBusy::InstallingService => ("Enabling service...", pal.text_muted),
            SettingsBusy::UninstallingService => ("Removing service...", pal.text_muted),
            SettingsBusy::Idle | SettingsBusy::Saving => match &ed.active {
                Some(Ok(_)) => ("Running", pal.text_secondary),
                Some(Err(_)) => ("Unavailable", pal.text_secondary),
                None => ("Unknown", pal.text_muted),
            },
        };
        (format!("{prefix} · {state}"), color)
    }

    fn render_daemon_controls(&self, pal: &GuiPalette, radius: f32, cx: &mut Context<Self>) -> Div {
        let ed = &self.settings;
        let (status_text, status_color) = self.daemon_lifecycle_status(pal);
        let mut btns = div().flex().flex_row().gap_2();
        if !ed.is_remote {
            btns = btns
                .child(toolbar_btn(
                    "settings-start-btn",
                    "Start  S",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.start_settings_daemon(cx);
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "settings-stop-btn",
                    "Stop  X",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.settings.request_stop();
                        cx.notify();
                    }),
                ));
        }
        if !ed.is_unsupported && (!ed.is_remote || ed.can_restart) {
            btns = btns.child(toolbar_btn(
                "settings-restart-btn",
                "Restart  R",
                false,
                pal,
                radius,
                cx.listener(|this, _, _, cx| {
                    this.settings.request_restart();
                    cx.notify();
                }),
            ));
        }
        if ed.is_remote && !ed.is_unsupported {
            btns = btns.child(toolbar_btn(
                "settings-reload-btn",
                "Reload  G",
                false,
                pal,
                radius,
                cx.listener(|this, _, _, cx| {
                    if this.settings.begin_reload() {
                        this.reload_settings(cx);
                    }
                    cx.notify();
                }),
            ));
        }
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .id("settings-daemon-status")
                    .role(gpui::Role::Status)
                    .aria_label(status_text.clone())
                    .aria_value(status_text.clone())
                    .debug_selector(|| String::from("baro-settings-daemon-status"))
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(status_color)
                    .child(status_text),
            )
            .child(btns)
    }

    fn render_service_controls(
        &self,
        pal: &GuiPalette,
        radius: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let ed = &self.settings;
        let (label, installed) = ed
            .service
            .as_ref()
            .map_or((String::from("checking..."), false), |svc| {
                (svc.short_label(), svc.is_installed())
            });
        let status_text = format!("Background service · {label}");
        let btn = if installed {
            toolbar_btn(
                "settings-service-uninstall-btn",
                "Disable service  U",
                false,
                pal,
                radius,
                cx.listener(|this, _, _, cx| {
                    this.settings.request_uninstall_service();
                    cx.notify();
                }),
            )
        } else {
            toolbar_btn(
                "settings-service-install-btn",
                "Enable at login  I",
                false,
                pal,
                radius,
                cx.listener(|this, _, _, cx| {
                    this.request_settings_install_service(cx);
                    cx.notify();
                }),
            )
        };
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .id("settings-service-status")
                    .role(gpui::Role::Status)
                    .aria_label(status_text.clone())
                    .aria_value(status_text.clone())
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(status_text),
            )
            .child(btn)
    }

    fn render_settings_actions(
        &self,
        pal: &GuiPalette,
        radius: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let ed = &self.settings;
        if let Some(confirm) = ed.confirm {
            Self::render_settings_confirm(confirm, ed, pal, radius, cx)
        } else {
            let draft = ed.draft();
            let can_save = ed.can_edit
                && !ed.is_unsupported
                && !ed.unknown_outcome
                && ed.is_dirty()
                && draft.is_ok();
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(self.render_daemon_controls(pal, radius, cx))
                .when(!ed.is_remote, |this| {
                    this.child(self.render_service_controls(pal, radius, cx))
                })
                .child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(pal.border_hairline)
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .justify_between()
                        .gap_2()
                        .child(toolbar_btn(
                            "settings-reset-btn",
                            "Defaults  D",
                            false,
                            pal,
                            radius,
                            cx.listener(|this, _, _, cx| {
                                this.settings.reset_to_defaults();
                                cx.notify();
                            }),
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .child(toolbar_btn(
                                    "settings-cancel-btn",
                                    "Cancel  Esc",
                                    false,
                                    pal,
                                    radius,
                                    cx.listener(|this, _, _, cx| {
                                        this.settings.close();
                                        cx.notify();
                                    }),
                                ))
                                .child(toolbar_btn(
                                    "settings-save-btn",
                                    "Save  Enter",
                                    can_save,
                                    pal,
                                    radius,
                                    cx.listener(|this, _, _, cx| {
                                        this.save_settings(cx);
                                        cx.notify();
                                    }),
                                )),
                        ),
                )
        }
    }

    fn settings_confirm_copy(
        confirm: SettingsConfirm,
        ed: &SettingsEditor,
    ) -> (
        &'static str,
        &'static str,
        String,
        String,
        &'static str,
        &'static str,
    ) {
        match confirm {
            SettingsConfirm::Stop => (
                "stop-warning",
                "baro-settings-stop-warning",
                String::from("Stop local daemon?"),
                String::from(
                    "Stopping clears the local daemon's in-memory history and pauses local recording. Peer connections are not affected.",
                ),
                "settings-confirm-stop-btn",
                "Stop and clear history  Enter",
            ),
            SettingsConfirm::InstallService => (
                "install-service-warning",
                "baro-settings-install-service-warning",
                String::from("Enable background service?"),
                String::from(
                    "Enabling login autostart restarts the local daemon under the service manager, clearing in-memory history (SQLite rollups are kept; peer connections are not affected).",
                ),
                "settings-confirm-install-service-btn",
                "Enable and restart  Enter",
            ),
            SettingsConfirm::UninstallService => (
                "uninstall-service-warning",
                "baro-settings-uninstall-service-warning",
                String::from("Disable background service?"),
                String::from(
                    "Removing the login service disables autostart and stops the local daemon (clearing in-memory history; SQLite rollups are kept).",
                ),
                "settings-confirm-uninstall-service-btn",
                "Disable and stop  Enter",
            ),
            SettingsConfirm::Restart if ed.is_remote => {
                let hid = ed
                    .verified_host_id
                    .as_ref()
                    .map_or("unverified", baro_core::types::HostId::as_str);
                (
                    "restart-warning",
                    "baro-settings-restart-warning",
                    format!("Restart {}?", ed.target_label),
                    format!(
                        "Restarting {} ({hid}) clears its in-memory history while keeping the pairing endpoint live.",
                        ed.target_label
                    ),
                    "settings-confirm-restart-btn",
                    "Restart and clear history  Enter",
                )
            }
            SettingsConfirm::Restart => (
                "restart-warning",
                "baro-settings-restart-warning",
                String::from("Restart local daemon?"),
                String::from(
                    "Restarting clears the local daemon's in-memory history. Peer connections are not affected.",
                ),
                "settings-confirm-restart-btn",
                "Restart and clear history  Enter",
            ),
        }
    }

    fn render_settings_confirm(
        confirm: SettingsConfirm,
        ed: &SettingsEditor,
        pal: &GuiPalette,
        radius: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let (warning_id, selector, aria_label, warning, confirm_id, confirm_label) =
            Self::settings_confirm_copy(confirm, ed);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .id(warning_id)
                    .role(gpui::Role::AlertDialog)
                    .aria_label(aria_label)
                    .aria_description(warning.clone())
                    .aria_active_descendant()
                    .debug_selector(move || String::from(selector))
                    .text_xs()
                    .text_color(pal.pressure)
                    .child(warning),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(toolbar_btn(
                        "settings-keep-running-btn",
                        "Keep running  Esc",
                        false,
                        pal,
                        radius,
                        cx.listener(|this, _, _, cx| {
                            this.settings.cancel_confirm();
                            cx.notify();
                        }),
                    ))
                    .child(toolbar_btn(
                        confirm_id,
                        confirm_label,
                        true,
                        pal,
                        radius,
                        cx.listener(move |this, _, _, cx| {
                            match confirm {
                                SettingsConfirm::Stop => this.confirm_settings_stop(cx),
                                SettingsConfirm::Restart => this.confirm_settings_restart(cx),
                                SettingsConfirm::InstallService => {
                                    this.confirm_settings_install_service(cx);
                                }
                                SettingsConfirm::UninstallService => {
                                    this.confirm_settings_uninstall_service(cx);
                                }
                            }
                            cx.notify();
                        }),
                    )),
            )
    }

    fn render_settings_header(
        target: &str,
        scope: &str,
        host_label: &str,
        pal: &GuiPalette,
    ) -> Div {
        div()
            .px_3()
            .py_2p5()
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .child(section_heading("Settings", pal))
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(format!("{host_label} · {scope}")),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| String::from("baro-settings-target"))
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child(target.to_string()),
            )
    }

    fn settings_status(&self, pal: &GuiPalette) -> Option<(String, Hsla, bool)> {
        let ed = &self.settings;
        match ed.busy {
            SettingsBusy::Loading => Some((String::from("Loading..."), pal.text_muted, false)),
            SettingsBusy::Saving => Some((String::from("Saving..."), pal.text_muted, false)),
            SettingsBusy::Starting => Some((
                String::from("Starting the local daemon..."),
                pal.text_muted,
                false,
            )),
            SettingsBusy::Stopping => Some((
                String::from("Stopping the local daemon..."),
                pal.text_muted,
                false,
            )),
            SettingsBusy::Restarting => Some((
                if ed.is_remote {
                    format!("Restarting {}...", ed.target_label)
                } else {
                    String::from("Restarting the local daemon...")
                },
                pal.text_muted,
                false,
            )),
            SettingsBusy::InstallingService => Some((
                String::from("Enabling background service..."),
                pal.text_muted,
                false,
            )),
            SettingsBusy::UninstallingService => Some((
                String::from("Removing background service..."),
                pal.text_muted,
                false,
            )),
            SettingsBusy::Idle => match (&ed.notice, &ed.active) {
                (Some(SettingsNotice::Error(e)), _) => Some((capitalize(e), pal.stall, true)),
                (Some(SettingsNotice::Info(i)), _) => {
                    Some((capitalize(i), pal.text_secondary, false))
                }
                (None, _) if ed.saved.is_some() => match ed.draft() {
                    Err(e) => Some((capitalize(&e), pal.stall, true)),
                    Ok(_) => match &ed.active {
                        Some(Err(e)) => Some((capitalize(e), pal.text_muted, false)),
                        _ if ed.restart_pending() => Some((
                            String::from("Saved settings apply after an explicit restart"),
                            pal.text_secondary,
                            false,
                        )),
                        _ => None,
                    },
                },
                (None, Some(Err(e))) => Some((capitalize(e), pal.text_muted, false)),
                (None, _) if ed.restart_pending() => Some((
                    String::from("Saved settings apply after an explicit restart"),
                    pal.text_secondary,
                    false,
                )),
                _ => None,
            },
        }
    }

    fn settings_summary(&self, pal: &GuiPalette) -> (String, Hsla) {
        let ed = &self.settings;
        if ed.is_unsupported {
            return (
                String::from("Unsupported transport (authenticated pair:// route required)"),
                pal.text_muted,
            );
        }
        if ed.is_remote && !ed.can_edit && ed.saved.is_none() && ed.busy != SettingsBusy::Loading {
            return (
                String::from("Read-only access (remote-config grant required to edit)"),
                pal.text_muted,
            );
        }
        match (&ed.draft(), ed.saved) {
            (_, None) if ed.busy == SettingsBusy::Loading => {
                (String::from("Loading saved settings..."), pal.text_muted)
            }
            (_, None) => (String::from("Saved settings unavailable"), pal.text_muted),
            (Ok(d), saved) => {
                let delta = saved.filter(|s| *s != *d).map_or_default(|s| {
                    format!(" ({} -> {})", s.retention_label(), d.retention_label())
                });
                (
                    format!(
                        "Daemon estimate {}{delta} · Current view {} of {} samples",
                        d.retention_label(),
                        self.state.history().len(),
                        self.state.history().capacity()
                    ),
                    pal.text_secondary,
                )
            }
            (Err(_), Some(saved)) => (
                format!(
                    "Saved daemon estimate {} · Current view {} of {} samples",
                    saved.retention_label(),
                    self.state.history().len(),
                    self.state.history().capacity()
                ),
                pal.text_secondary,
            ),
        }
    }

    fn settings_target_copy(&self, simulated: bool, viewing: &str) -> (String, &str) {
        let ed = &self.settings;
        if simulated {
            (
                String::from("Demo session: changes stay in memory and no daemon is touched"),
                "Local machine",
            )
        } else if ed.is_remote {
            let transport = ed.transport.as_deref().unwrap_or("pair://");
            let hid = ed
                .verified_host_id
                .as_ref()
                .map_or("unverified", baro_core::types::HostId::as_str);
            (
                format!(
                    "Locked to {} ({hid} · {transport}). Switching hosts in the background does not change this target.",
                    ed.target_label
                ),
                ed.target_label.as_str(),
            )
        } else {
            (
                format!(
                    "Applies to barod on this machine. Viewing {viewing} does not change the target."
                ),
                "Local machine",
            )
        }
    }

    fn render_settings_modal(
        &self,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        viewing: &str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let simulated = matches!(self.active_settings_backend, SettingsBackend::Demo(_));
        let radius = chrome.control_radius_px;
        let fields = [SettingsField::Interval, SettingsField::History]
            .map(|field| self.render_settings_field(field, pal, radius, cx));

        let summary = self.settings_summary(pal);
        let actions = self.render_settings_actions(pal, radius, cx);
        let ed = &self.settings;
        let (target, host_label) = self.settings_target_copy(simulated, viewing);

        div()
            .id("settings-backdrop")
            .debug_selector(|| String::from("baro-settings-backdrop"))
            .absolute()
            .inset_0()
            .occlude()
            .bg(pal.backdrop_scrim)
            .flex()
            .items_start()
            .justify_center()
            .px_4()
            .pt(px(88.0))
            .child(
                div()
                    .id("settings-dialog")
                    .max_h_full()
                    .overflow_y_scroll()
                    .role(gpui::Role::Dialog)
                    .aria_label("Daemon settings")
                    .aria_description(target.clone())
                    .debug_selector(|| String::from("baro-settings-dialog"))
                    .w_full()
                    .max_w(rems(32.5))
                    .rounded(px(chrome.modal_radius_px))
                    .border_1()
                    .border_color(pal.border_strong)
                    .bg(pal.bg_rail)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .child(Self::render_settings_header(
                        &target,
                        ed.scope_label(),
                        host_label,
                        pal,
                    ))
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_col()
                            .children(fields)
                            .child(
                                div()
                                    .pt_1()
                                    .text_xs()
                                    .id("settings-summary")
                                    .role(gpui::Role::Label)
                                    .aria_label(summary.0.clone())
                                    .aria_value(summary.0.clone())
                                    .text_color(summary.1)
                                    .child(summary.0),
                            )
                            .child({
                                // Reserve one text_xs line so notices never shift buttons under the pointer,
                                // while omitting an empty a11y Status node when idle.
                                let status = self.settings_status(pal);
                                let empty = status.is_none();
                                div()
                                    .pt_1()
                                    .min_h(rems(1.25))
                                    .when_some(status, |el, (text, color, is_error)| {
                                        el.child(LiveStatusRegion::settings_status(
                                            text, is_error, color,
                                        ))
                                    })
                                    .when(empty, |el| el.child(div().text_xs().child(" ")))
                            }),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_2p5()
                            .border_t_1()
                            .border_color(pal.border_hairline)
                            .child(actions),
                    ),
            )
    }
}

fn settings_backend_for(source: &TelemetrySource) -> SettingsBackend {
    match source {
        TelemetrySource::LiveMulti(_) => SettingsBackend::Local,
        // Demo, detached, and offline report sessions never control a real daemon or settings file.
        TelemetrySource::DemoMulti { .. }
        | TelemetrySource::DemoSingle { .. }
        | TelemetrySource::OfflineReport
        | TelemetrySource::Detached => SettingsBackend::Demo(SimulatedBackend::default()),
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

impl TelemetrySource {
    const fn is_demo(&self) -> bool {
        !matches!(self, Self::LiveMulti(_))
    }

    pub(crate) const fn is_demo_source(&self) -> bool {
        matches!(self, Self::DemoMulti { .. } | Self::DemoSingle { .. })
    }

    pub(crate) const fn is_detached(&self) -> bool {
        matches!(self, Self::Detached)
    }
}

impl BaroGuiView {
    /// Installs startup client preferences including persistence target, conflict baseline, and
    /// any non-destructive load error or one-run CLI overrides.
    pub fn set_client_preferences(&mut self, init: ClientPreferencesInit) {
        self.prefs_ui.target = init.target;
        self.prefs_ui.saved_client = init.saved;
        self.prefs_ui.sync_state = match init.load_error {
            Some(message) => PrefsSyncState::ReadError {
                message,
                has_unsaved_edits: false,
            },
            None => PrefsSyncState::Synced,
        };
        self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
        self.prefs_ui.notice = None;
        self.prefs_ui.cli_overrides = init.cli_overrides;
        self.prefs_ui.reduce_motion = init.reduce_motion;
        self.prefs_ui.last_poll = Instant::now();
        self.prefs_ui.io_generation = self.prefs_ui.io_generation.wrapping_add(1);
        self.prefs_ui.user_edit_epoch = self.prefs_ui.user_edit_epoch.wrapping_add(1);
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
        self.prefs_ui.armed_conflict_key_epoch = None;
        self.prefs_ui.pending_reload = None;
        self.prefs_ui.explicit_save_in_flight = false;
        if let Some(worker) = &self.prefs_ui.worker {
            worker.reset_baseline(self.prefs_ui.io_generation, self.prefs_ui.saved_client);
        }
        self.apply_personalization(init.active);
    }

    /// Installs saved preferences; `path` is where later changes are written.
    pub fn set_personalization(
        &mut self,
        prefs: Personalization,
        path: Option<std::path::PathBuf>,
        reduce_motion: bool,
    ) {
        let target = path.map(|p| ClientPreferencesTarget::canonical(p, None));
        let (saved_client, load_error) = match &target {
            Some(target) => match barod::preferences::load_client_preferences_for(target) {
                Ok(loaded) => (Some(loaded), None),
                Err(err) => (None, Some(err.to_string())),
            },
            None => (
                Some(prefs.apply_to_client_preferences(ClientPreferences::default())),
                None,
            ),
        };
        self.set_client_preferences(ClientPreferencesInit {
            active: prefs,
            saved: saved_client,
            target,
            load_error,
            cli_overrides: CliPreferenceOverrides::default(),
            reduce_motion,
        });
    }

    /// Sets where preference changes are saved without overriding launch flags.
    pub fn set_preferences_path(&mut self, path: Option<std::path::PathBuf>, reduce_motion: bool) {
        let target = path.map(|p| ClientPreferencesTarget::canonical(p, None));
        let (saved_client, load_error) = match &target {
            Some(target) => match barod::preferences::load_client_preferences_for(target) {
                Ok(loaded) => (Some(loaded), None),
                Err(err) => (None, Some(err.to_string())),
            },
            None => (Some(ClientPreferences::default()), None),
        };
        self.prefs_ui.target = target;
        self.prefs_ui.saved_client = saved_client;
        self.prefs_ui.sync_state = match load_error {
            Some(message) => PrefsSyncState::ReadError {
                message,
                has_unsaved_edits: false,
            },
            None => PrefsSyncState::Synced,
        };
        self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
        self.prefs_ui.notice = None;
        self.prefs_ui.reduce_motion = reduce_motion;
        self.prefs_ui.prefs.density = self.state.density;
        self.prefs_ui.last_poll = Instant::now();
        self.prefs_ui.io_generation = self.prefs_ui.io_generation.wrapping_add(1);
        self.prefs_ui.user_edit_epoch = self.prefs_ui.user_edit_epoch.wrapping_add(1);
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
        self.prefs_ui.armed_conflict_key_epoch = None;
        self.prefs_ui.pending_reload = None;
        self.prefs_ui.explicit_save_in_flight = false;
        if let Some(worker) = &self.prefs_ui.worker {
            worker.reset_baseline(self.prefs_ui.io_generation, self.prefs_ui.saved_client);
        }
    }

    /// Current local appearance and motion preferences.
    #[must_use]
    pub const fn personalization(&self) -> Personalization {
        self.prefs_ui.prefs
    }

    /// Last cleanly loaded or saved shared [`ClientPreferences`] baseline, if valid.
    #[must_use]
    pub const fn saved_client_preferences(&self) -> Option<ClientPreferences> {
        self.prefs_ui.saved_client
    }

    /// Whether a concurrent edit in another client triggered a conflict preserving unsaved edits.
    #[must_use]
    pub const fn preferences_conflict(&self) -> bool {
        matches!(self.prefs_ui.sync_state, PrefsSyncState::Conflict(_))
    }

    /// Monotonic epoch incremented each time a new conflict or write-failure baseline is surfaced.
    #[must_use]
    pub const fn preferences_conflict_epoch(&self) -> u64 {
        self.prefs_ui.conflict_epoch
    }

    /// Whether an off-UI-thread preferences save is currently running on the worker thread.
    #[must_use]
    pub fn preferences_save_in_flight(&self) -> bool {
        self.prefs_ui
            .worker
            .as_ref()
            .is_some_and(GuiPrefsWorker::is_save_in_flight)
    }

    /// Whether any preferences save is currently executing or queued on the worker thread.
    #[must_use]
    pub fn has_pending_preferences_save(&self) -> bool {
        self.prefs_ui
            .worker
            .as_ref()
            .is_some_and(GuiPrefsWorker::has_pending_save)
    }

    /// Whether any serialized preferences I/O operation (poll, reload, or save) is active or queued.
    #[must_use]
    pub fn preferences_io_in_flight(&self) -> bool {
        self.prefs_ui
            .worker
            .as_ref()
            .is_some_and(GuiPrefsWorker::is_busy)
    }

    fn worker_clean_recovery_seq(&self) -> u64 {
        self.prefs_ui
            .worker
            .as_ref()
            .map_or(0, GuiPrefsWorker::clean_recovery_seq)
    }

    /// Blocks up to `timeout` on the worker's `Condvar` until no preferences save or dirty
    /// reload-merge is executing or queued (independent of GPUI's foreground executor, safe on
    /// quit paths), returning any unresolved worker or foreground conflict, failure, or timeout.
    #[must_use]
    pub fn flush_preferences_blocking(&self, timeout: Duration) -> GuiPrefsFlushOutcome {
        let (worker_outcome, worker_clean_seq) = self
            .prefs_ui
            .worker
            .as_ref()
            .map_or((GuiPrefsFlushOutcome::Clean, 0), |worker| {
                worker.flush_blocking_with_seq(timeout)
            });
        if !worker_outcome.is_clean() {
            return worker_outcome;
        }
        // If the worker completed a clean recovery save/reload after the foreground recorded its
        // current sync error, do not fall back to that stale foreground error before event drain.
        if worker_clean_seq > self.prefs_ui.sync_error_worker_seq {
            return GuiPrefsFlushOutcome::Clean;
        }
        match &self.prefs_ui.sync_state {
            PrefsSyncState::Synced
            | PrefsSyncState::ReadError {
                has_unsaved_edits: false,
                ..
            } => GuiPrefsFlushOutcome::Clean,
            PrefsSyncState::Conflict(message) => GuiPrefsFlushOutcome::Conflict(message.clone()),
            PrefsSyncState::WriteFailed(message)
            | PrefsSyncState::ReadError {
                message,
                has_unsaved_edits: true,
            } => GuiPrefsFlushOutcome::Failed(message.clone()),
        }
    }

    /// Blocks up to `timeout` until all queued/running preferences I/O ops finish (used in tests).
    #[must_use]
    pub fn wait_preferences_idle_blocking(&self, timeout: Duration) -> bool {
        self.prefs_ui
            .worker
            .as_ref()
            .is_none_or(|worker| worker.wait_idle_blocking(timeout))
    }

    /// Blocks up to `timeout` until the worker has entered an active disk save attempt (tests).
    #[must_use]
    pub fn wait_for_preferences_save_entered(&self, timeout: Duration) -> bool {
        self.prefs_ui
            .worker
            .as_ref()
            .is_some_and(|worker| worker.wait_until_save_entered(timeout))
    }

    /// Drains any completed preferences worker events into UI state immediately.
    pub fn drain_preferences_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut drained = false;
        while let Some(event) = self.try_pop_prefs_worker_event() {
            self.apply_prefs_worker_event(event);
            drained = true;
        }
        if drained {
            cx.notify();
        }
        drained
    }

    /// Latest preference load, conflict, or save error message, if any.
    #[must_use]
    pub fn preferences_error(&self) -> Option<&str> {
        match &self.prefs_ui.sync_state {
            PrefsSyncState::Synced => None,
            PrefsSyncState::Conflict(msg)
            | PrefsSyncState::WriteFailed(msg)
            | PrefsSyncState::ReadError { message: msg, .. } => Some(msg.as_str()),
        }
    }

    /// Latest non-error preferences confirmation notice (e.g. reset or reload notice), if any.
    #[must_use]
    pub fn preferences_notice(&self) -> Option<&str> {
        self.prefs_ui.notice.as_deref()
    }

    /// Opens the appearance and motion panel, queueing an async refresh on the worker thread.
    pub fn open_preferences(&mut self, cx: &mut Context<Self>) {
        if self.manager.open || self.settings.open {
            return;
        }
        self.close_report_modal();
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        self.close_palette_view();
        if let Some(target) = self.prefs_ui.target.clone()
            && !self.preferences_io_in_flight()
            && matches!(
                self.prefs_ui.sync_state,
                PrefsSyncState::Synced
                    | PrefsSyncState::ReadError {
                        has_unsaved_edits: false,
                        ..
                    }
            )
            && self.ensure_prefs_worker(cx)
        {
            self.prefs_ui.last_poll = Instant::now();
            if let Some(worker) = &self.prefs_ui.worker {
                worker.submit_poll(
                    self.prefs_ui.io_generation,
                    self.prefs_ui.poll_invalidation_epoch,
                    target,
                );
            }
        }
        self.prefs_ui.scroll = ScrollHandle::new();
        self.prefs_ui.last_scrolled_focus.set(None);
        self.prefs_ui.armed_conflict_key_epoch = None;
        self.prefs_ui.open = true;
    }

    /// Synchronously polls `preferences.json` for external edits when the worker is idle (tests).
    pub fn poll_external_client_preferences(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.prefs_ui.target.clone() else {
            return false;
        };
        if self.preferences_io_in_flight()
            || self.prefs_ui.pending_reload.is_some()
            || matches!(
                self.prefs_ui.sync_state,
                PrefsSyncState::Conflict(_) | PrefsSyncState::WriteFailed(_)
            )
        {
            return false;
        }
        self.prefs_ui.last_poll = Instant::now();
        let result =
            barod::preferences::load_client_preferences_for(&target).map_err(|err| err.to_string());
        let changed = self.apply_external_client_preferences(result);
        self.sync_worker_polled_state(self.prefs_ui.io_generation);
        if changed {
            cx.notify();
        }
        changed
    }

    fn sync_worker_polled_state(&self, generation: u64) {
        if let Some(worker) = &self.prefs_ui.worker {
            let halted = !matches!(self.prefs_ui.sync_state, PrefsSyncState::Synced);
            let conflict = match &self.prefs_ui.sync_state {
                PrefsSyncState::Conflict(msg) => Some(msg.as_str()),
                _ => None,
            };
            worker.ack_polled_baseline(generation, self.prefs_ui.saved_client, halted, conflict);
        }
    }

    fn ensure_prefs_worker(&mut self, cx: &mut Context<Self>) -> bool {
        if self.prefs_ui.worker.is_some() {
            return true;
        }
        match GuiPrefsWorker::spawn(self.prefs_ui.io_generation, self.prefs_ui.saved_client) {
            Ok((worker, queue)) => {
                let recv_queue = queue.clone();
                let task = cx.spawn(async move |this, cx| {
                    while let Some(event) = recv_queue.recv().await {
                        let ok = this.update(cx, |view, cx| {
                            view.apply_prefs_worker_event(event);
                            while let Some(extra) = view.try_pop_prefs_worker_event() {
                                view.apply_prefs_worker_event(extra);
                            }
                            cx.notify();
                        });
                        if ok.is_err() {
                            break;
                        }
                    }
                });
                self.prefs_ui.worker = Some(worker);
                self.prefs_ui.event_queue = Some(queue);
                self.prefs_ui.event_task = Some(task);
                true
            }
            Err(err) => {
                self.prefs_ui.sync_state = PrefsSyncState::WriteFailed(format!(
                    "Couldn't start preferences worker: {err}. Changes apply only to this session."
                ));
                self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
                false
            }
        }
    }

    fn try_pop_prefs_worker_event(&self) -> Option<GuiPrefsEvent> {
        self.prefs_ui
            .event_queue
            .as_ref()
            .and_then(PrefsEventQueue::try_pop)
    }

    fn refresh_client_preferences(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.prefs_ui.target.clone() else {
            return;
        };
        if self.preferences_io_in_flight()
            || self.prefs_ui.pending_reload.is_some()
            || matches!(
                self.prefs_ui.sync_state,
                PrefsSyncState::Conflict(_) | PrefsSyncState::WriteFailed(_)
            )
            || self.prefs_ui.last_poll.elapsed() < Duration::from_secs(1)
        {
            return;
        }
        if !self.ensure_prefs_worker(cx) {
            return;
        }
        self.prefs_ui.last_poll = Instant::now();
        if let Some(worker) = &self.prefs_ui.worker {
            worker.submit_poll(
                self.prefs_ui.io_generation,
                self.prefs_ui.poll_invalidation_epoch,
                target,
            );
        }
    }

    fn apply_external_client_preferences(
        &mut self,
        result: Result<ClientPreferences, String>,
    ) -> bool {
        if self.prefs_ui.pending_reload.is_some()
            || matches!(
                self.prefs_ui.sync_state,
                PrefsSyncState::Conflict(_) | PrefsSyncState::WriteFailed(_)
            )
        {
            return false;
        }
        match result {
            Ok(latest) => {
                if matches!(
                    self.prefs_ui.sync_state,
                    PrefsSyncState::ReadError {
                        has_unsaved_edits: true,
                        ..
                    }
                ) {
                    self.prefs_ui.saved_client = Some(latest);
                    self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
                    self.prefs_ui.armed_conflict_key_epoch = None;
                    self.prefs_ui.sync_state = PrefsSyncState::Conflict(String::from(
                        "Preferences file recovered on disk. Your session edits are kept — save over disk or reload.",
                    ));
                    self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
                    return true;
                }
                if self.prefs_ui.saved_client == Some(latest)
                    && self.prefs_ui.sync_state == PrefsSyncState::Synced
                {
                    return false;
                }
                let prev_saved = self.prefs_ui.saved_client;
                self.prefs_ui.saved_client = Some(latest);
                self.prefs_ui.sync_state = PrefsSyncState::Synced;

                let next = self
                    .prefs_ui
                    .cli_overrides
                    .preserve_over_external(Personalization::from(latest), self.prefs_ui.prefs);
                let changed_visual = next != self.prefs_ui.prefs;
                if changed_visual
                    || (prev_saved.is_none() && self.prefs_ui.sync != AppearanceSync::Launch)
                {
                    self.apply_personalization(next);
                }
                true
            }
            Err(err) => {
                let had_unsaved = matches!(
                    self.prefs_ui.sync_state,
                    PrefsSyncState::ReadError {
                        has_unsaved_edits: true,
                        ..
                    }
                );
                if self.prefs_ui.saved_client.is_none()
                    && matches!(
                        &self.prefs_ui.sync_state,
                        PrefsSyncState::ReadError { message, .. } if message == &err
                    )
                {
                    return false;
                }
                self.prefs_ui.saved_client = None;
                self.prefs_ui.sync_state = PrefsSyncState::ReadError {
                    message: err,
                    has_unsaved_edits: had_unsaved,
                };
                self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
                true
            }
        }
    }

    fn record_pending_reload_edit(
        &mut self,
        dirty_mask: PersonalizationMask,
        success_notice: Option<String>,
    ) -> bool {
        let Some(pending) = &mut self.prefs_ui.pending_reload else {
            return false;
        };
        pending.dirty_mask = pending.dirty_mask.union(dirty_mask);
        let reload_id = pending.reload_id;
        let accepted = self.prefs_ui.worker.as_ref().is_none_or(|worker| {
            worker.record_reload_dirty(
                self.prefs_ui.io_generation,
                PendingReloadDelta {
                    reload_id,
                    user_edit_epoch: self.prefs_ui.user_edit_epoch,
                    dirty_mask,
                    prefs: self.prefs_ui.prefs,
                    cli_overrides: self.prefs_ui.cli_overrides,
                    success_notice,
                },
            )
        });
        if !accepted
            && dirty_mask.any()
            && let PrefsSyncState::ReadError {
                has_unsaved_edits, ..
            } = &mut self.prefs_ui.sync_state
        {
            *has_unsaved_edits = true;
            self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
        }
        true
    }

    /// Applies one preference change and persists it on the dedicated FIFO worker thread.
    pub fn update_personalization(
        &mut self,
        change: impl FnOnce(&mut Personalization),
        cx: &mut Context<Self>,
    ) {
        let before = self.prefs_ui.prefs;
        let mut next = before;
        change(&mut next);
        let dirty_mask = PersonalizationMask::diff(before, next);
        if !dirty_mask.any() {
            return;
        }
        self.prefs_ui.user_edit_epoch = self.prefs_ui.user_edit_epoch.wrapping_add(1);
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.cli_overrides.clear_changed(before, next);
        self.prefs_ui.notice = None;
        self.apply_personalization(next);
        if self.record_pending_reload_edit(dirty_mask, None) {
            cx.notify();
            return;
        }
        let _ = self.save_preferences(None, None, cx);
        cx.notify();
    }

    /// Resets shared and desktop preferences to defaults while preserving TUI `terminal_colors`.
    pub fn reset_personalization_defaults(&mut self, cx: &mut Context<Self>) {
        self.prefs_ui.user_edit_epoch = self.prefs_ui.user_edit_epoch.wrapping_add(1);
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.cli_overrides.clear_all();
        self.prefs_ui.notice = None;
        self.apply_personalization(Personalization::default());
        let notice = String::from(
            "Reset shared and desktop preferences to defaults (terminal colors kept).",
        );
        if self.record_pending_reload_edit(PersonalizationMask::ALL, Some(notice.clone())) {
            cx.notify();
            return;
        }
        let _ = self.save_preferences(None, Some(notice), cx);
        cx.notify();
    }

    /// Reloads shared preferences from disk on the serialized worker thread without racing saves.
    pub fn reload_client_preferences(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.prefs_ui.target.clone() else {
            return;
        };
        if !self.ensure_prefs_worker(cx) {
            cx.notify();
            return;
        }
        let has_unresolved_edits = matches!(
            self.prefs_ui.sync_state,
            PrefsSyncState::Conflict(_)
                | PrefsSyncState::WriteFailed(_)
                | PrefsSyncState::ReadError {
                    has_unsaved_edits: true,
                    ..
                }
        ) || self
            .prefs_ui
            .pending_reload
            .is_some_and(|pending| pending.dirty_mask.any() || pending.had_unsaved_edits);
        // Only invalidate passive polls on Reload; leave `user_edit_epoch` strictly for genuine edits.
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.reload_seq = self.prefs_ui.reload_seq.wrapping_add(1);
        let reload_id = self.prefs_ui.reload_seq;
        self.prefs_ui.last_poll = Instant::now();
        let invalidated_seq = self.prefs_ui.worker.as_ref().and_then(|worker| {
            worker.submit_reload(ReloadRequest {
                generation: self.prefs_ui.io_generation,
                reload_id,
                user_edit_epoch: self.prefs_ui.user_edit_epoch,
                target,
                has_unresolved_edits,
                sync_error_worker_seq: self.prefs_ui.sync_error_worker_seq,
            })
        });
        if let Some(invalidated_seq) = invalidated_seq {
            self.prefs_ui.sync_error_worker_seq = invalidated_seq;
        }
        let reload_has_unsaved = self
            .prefs_ui
            .worker
            .as_ref()
            .map_or(has_unresolved_edits, |_| invalidated_seq.is_some());
        if reload_has_unsaved
            && let PrefsSyncState::ReadError {
                has_unsaved_edits, ..
            } = &mut self.prefs_ui.sync_state
        {
            *has_unsaved_edits = true;
        }
        self.prefs_ui.pending_reload = Some(PendingReloadState {
            reload_id,
            dirty_mask: PersonalizationMask::EMPTY,
            had_unsaved_edits: reload_has_unsaved,
        });
        cx.notify();
    }

    /// Saves the preserved in-memory GUI edits over the exact reviewed on-disk baseline and
    /// conflict epoch captured when the user saw the banner.
    pub fn save_over_client_preferences_conflict_for(
        &mut self,
        reviewed_baseline: ClientPreferences,
        conflict_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        if self.prefs_ui.explicit_save_in_flight
            || self.prefs_ui.pending_reload.is_some()
            || self.prefs_ui.conflict_epoch != conflict_epoch
            || self.prefs_ui.saved_client != Some(reviewed_baseline)
        {
            return;
        }
        self.prefs_ui.user_edit_epoch = self.prefs_ui.user_edit_epoch.wrapping_add(1);
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.notice = None;
        let submitted = self.save_preferences(
            Some(reviewed_baseline),
            Some(String::from("Saved your edits to preferences.json.")),
            cx,
        );
        self.prefs_ui.explicit_save_in_flight = submitted;
        cx.notify();
    }

    /// Saves the preserved in-memory GUI edits over the currently displayed on-disk baseline.
    pub fn save_over_client_preferences_conflict(&mut self, cx: &mut Context<Self>) {
        if let Some(reviewed_baseline) = self.prefs_ui.saved_client {
            self.save_over_client_preferences_conflict_for(
                reviewed_baseline,
                self.prefs_ui.conflict_epoch,
                cx,
            );
        }
    }

    fn remember_appearance(&mut self, action: GuiAction, cx: &mut Context<Self>) {
        if self.prefs_ui.sync == AppearanceSync::Launch {
            return;
        }
        let before = self.prefs_ui.prefs;
        let mut next = before;
        let (cleared_overrides, full_edit_mask) = if action == GuiAction::ToggleDensity {
            next.density = self.state.density;
            let cleared = if self.prefs_ui.cli_overrides.density {
                PersonalizationMask::DENSITY
            } else {
                PersonalizationMask::EMPTY
            };
            (cleared, PersonalizationMask::DENSITY)
        } else if self.state.custom_tokens.is_none() {
            next.choose_theme(self.state.theme_mode);
            (
                self.prefs_ui
                    .cli_overrides
                    .cleared_mask_for_theme_choice(self.state.theme_mode),
                PersonalizationMask::for_theme_choice(self.state.theme_mode),
            )
        } else {
            (PersonalizationMask::EMPTY, PersonalizationMask::EMPTY)
        };
        if !PersonalizationMask::diff(before, next)
            .union(cleared_overrides)
            .any()
        {
            return;
        }
        self.prefs_ui.prefs = next;
        if action == GuiAction::ToggleDensity {
            self.prefs_ui.cli_overrides.density = false;
        } else if self.state.custom_tokens.is_none() {
            self.prefs_ui
                .cli_overrides
                .clear_for_theme_choice(self.state.theme_mode);
        }
        self.prefs_ui.user_edit_epoch = self.prefs_ui.user_edit_epoch.wrapping_add(1);
        self.prefs_ui.poll_invalidation_epoch =
            self.prefs_ui.poll_invalidation_epoch.wrapping_add(1);
        self.prefs_ui.notice = None;
        if self.record_pending_reload_edit(full_edit_mask, None) {
            return;
        }
        let _ = self.save_preferences(None, None, cx);
    }

    fn save_preferences(
        &mut self,
        reviewed_baseline: Option<ClientPreferences>,
        success_notice: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.prefs_ui.target.clone() else {
            self.prefs_ui.sync_state = PrefsSyncState::Synced;
            self.prefs_ui.explicit_save_in_flight = false;
            self.prefs_ui.notice = success_notice;
            return false;
        };
        if reviewed_baseline.is_none() && !self.prefs_ui.explicit_save_in_flight {
            match &mut self.prefs_ui.sync_state {
                PrefsSyncState::Synced => {}
                PrefsSyncState::Conflict(_) | PrefsSyncState::WriteFailed(_) => return false,
                PrefsSyncState::ReadError {
                    has_unsaved_edits, ..
                } => {
                    *has_unsaved_edits = true;
                    self.prefs_ui.sync_error_worker_seq = self.worker_clean_recovery_seq();
                    return false;
                }
            }
        }
        if !self.ensure_prefs_worker(cx) {
            self.prefs_ui.explicit_save_in_flight = false;
            return false;
        }
        let req = PendingSaveRequest {
            generation: self.prefs_ui.io_generation,
            user_edit_epoch: self.prefs_ui.user_edit_epoch,
            target,
            reviewed_baseline,
            prefs: self.prefs_ui.prefs,
            cli_overrides: self.prefs_ui.cli_overrides,
            success_notice,
        };
        self.prefs_ui
            .worker
            .as_ref()
            .is_some_and(|worker| worker.submit_save(req))
    }

    fn apply_prefs_worker_event(&mut self, event: GuiPrefsEvent) {
        let cur_gen = self.prefs_ui.io_generation;
        match event {
            GuiPrefsEvent::Polled {
                generation,
                poll_invalidation_epoch,
                result,
            } if generation == cur_gen
                && poll_invalidation_epoch == self.prefs_ui.poll_invalidation_epoch
                && !self.has_pending_preferences_save()
                && self.prefs_ui.pending_reload.is_none() =>
            {
                let _ = self.apply_external_client_preferences(result);
                self.sync_worker_polled_state(cur_gen);
            }
            GuiPrefsEvent::Reloaded {
                generation,
                reload_id,
                clean_seq,
                result,
            } if generation == cur_gen
                && self
                    .prefs_ui
                    .pending_reload
                    .is_some_and(|pending| pending.reload_id == reload_id) =>
            {
                self.apply_reloaded_prefs_event(clean_seq, result);
            }
            GuiPrefsEvent::Saved {
                generation,
                user_edit_epoch,
                saved,
                success_notice,
            } if generation == cur_gen => {
                self.prefs_ui.explicit_save_in_flight = false;
                self.prefs_ui.saved_client = Some(saved);
                self.prefs_ui.sync_state = PrefsSyncState::Synced;
                if user_edit_epoch == self.prefs_ui.user_edit_epoch
                    && let Some(pending) = &mut self.prefs_ui.pending_reload
                {
                    pending.had_unsaved_edits = false;
                }
                self.prefs_ui.last_poll = Instant::now();
                if !self.has_pending_preferences_save() && self.prefs_ui.pending_reload.is_none() {
                    self.prefs_ui.notice = success_notice;
                }
            }
            GuiPrefsEvent::Conflict {
                generation,
                clean_seq,
                latest,
            } if generation == cur_gen => {
                self.prefs_ui.explicit_save_in_flight = false;
                self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
                self.prefs_ui.armed_conflict_key_epoch = None;
                self.prefs_ui.notice = None;
                self.prefs_ui.saved_client = Some(latest);
                self.prefs_ui.sync_error_worker_seq = clean_seq;
                self.prefs_ui.sync_state = PrefsSyncState::Conflict(String::from(
                    "Preferences changed in another client. Your current edits are kept — save over disk or reload.",
                ));
            }
            GuiPrefsEvent::ReadError {
                generation,
                clean_seq,
                message,
            } if generation == cur_gen => {
                self.prefs_ui.explicit_save_in_flight = false;
                self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
                self.prefs_ui.armed_conflict_key_epoch = None;
                self.prefs_ui.saved_client = None;
                self.prefs_ui.notice = None;
                self.prefs_ui.sync_error_worker_seq = clean_seq;
                self.prefs_ui.sync_state = PrefsSyncState::ReadError {
                    message,
                    has_unsaved_edits: true,
                };
            }
            GuiPrefsEvent::WriteFailed {
                generation,
                clean_seq,
                message,
            } if generation == cur_gen => {
                self.prefs_ui.explicit_save_in_flight = false;
                self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
                self.prefs_ui.armed_conflict_key_epoch = None;
                self.prefs_ui.notice = None;
                self.prefs_ui.sync_error_worker_seq = clean_seq;
                self.prefs_ui.sync_state = PrefsSyncState::WriteFailed(message);
            }
            _ => {}
        }
    }

    fn apply_reloaded_prefs_event(
        &mut self,
        clean_seq: u64,
        result: Result<ClientPreferences, String>,
    ) {
        self.prefs_ui.explicit_save_in_flight = false;
        let pending = self.prefs_ui.pending_reload.take();
        let dirty = pending.map_or(PersonalizationMask::EMPTY, |p| p.dirty_mask);
        let carried_unsaved = pending.is_some_and(|p| p.had_unsaved_edits);
        match result {
            Ok(latest) => {
                self.prefs_ui.saved_client = Some(latest);
                self.prefs_ui.sync_state = PrefsSyncState::Synced;
                if dirty.any() {
                    // The worker already merged and queued/executed the Save directly on the
                    // worker thread; mirror the exact merged Personalization in UI state.
                    let base = self
                        .prefs_ui
                        .cli_overrides
                        .preserve_over_external(Personalization::from(latest), self.prefs_ui.prefs);
                    let merged = dirty.merge_dirty(base, self.prefs_ui.prefs);
                    self.prefs_ui.notice = None;
                    self.apply_personalization(merged);
                } else {
                    self.prefs_ui.cli_overrides.clear_all();
                    self.prefs_ui.notice = Some(String::from("Reloaded preferences from disk."));
                    self.apply_personalization(Personalization::from(latest));
                }
            }
            Err(err) => {
                let had_unsaved = dirty.any()
                    || carried_unsaved
                    || matches!(
                        self.prefs_ui.sync_state,
                        PrefsSyncState::Conflict(_)
                            | PrefsSyncState::WriteFailed(_)
                            | PrefsSyncState::ReadError {
                                has_unsaved_edits: true,
                                ..
                            }
                    );
                self.prefs_ui.conflict_epoch = self.prefs_ui.conflict_epoch.wrapping_add(1);
                self.prefs_ui.saved_client = None;
                self.prefs_ui.sync_error_worker_seq = clean_seq;
                self.prefs_ui.sync_state = PrefsSyncState::ReadError {
                    message: err,
                    has_unsaved_edits: had_unsaved,
                };
                self.prefs_ui.notice = None;
            }
        }
    }

    fn apply_personalization(&mut self, prefs: Personalization) {
        self.prefs_ui.sync = AppearanceSync::Pending;
        self.prefs_ui.prefs = prefs;
        if self.state.density != prefs.density {
            self.state.apply_action(GuiAction::ToggleDensity);
        }
        if self.state.custom_tokens.is_none() {
            let resolved = prefs.resolve_theme(self.os_appearance);
            if self.state.theme_mode != resolved.mode {
                self.state.apply_action(GuiAction::SetTheme(resolved.mode));
            }
            self.state.set_system_appearance(resolved.appearance);
        }
        if prefs.trail(self.prefs_ui.reduce_motion).is_none() {
            self.motion.trail.clear();
        }
    }

    fn close_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.prefs_ui.open = false;
        self.prefs_ui.armed_conflict_key_epoch = None;
        self.prefs_ui.last_scrolled_focus.set(None);
        self.prefs_ui.focus_handles.clear();
        cx.notify();
    }

    fn prefs_focus_scroll(
        &mut self,
        key: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> PrefsFocusScroll {
        let key = key.into();
        self.prefs_ui.mounted_focus_keys.push(key.clone());
        let next_id = self.prefs_ui.next_focus_key;
        let (focus_key, focus_handle) = self
            .prefs_ui
            .focus_handles
            .entry(key)
            .or_insert_with(|| {
                self.prefs_ui.next_focus_key = next_id.wrapping_add(1);
                (next_id, cx.focus_handle().tab_stop(true).tab_index(0))
            })
            .clone();
        PrefsFocusScroll {
            focus_key,
            banner_state: self.prefs_ui.banner_state(),
            item_slot: 0,
            focus_handle,
            scroll: self.prefs_ui.scroll.clone(),
            last_scrolled: Rc::clone(&self.prefs_ui.last_scrolled_focus),
        }
    }

    fn pref_segments<T: Copy + PartialEq + 'static>(
        &mut self,
        id: &'static str,
        options: &[(T, &'static str)],
        (active, enabled): (T, bool),
        pal: &GuiPalette,
        apply: fn(&mut Personalization, T),
        cx: &mut Context<Self>,
    ) -> Div {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .p(px(2.0))
            .gap(px(2.0))
            .rounded(px(16.0))
            .bg(pal.bg_hover)
            .when(!enabled, |el| el.opacity(0.53));
        for &(value, label) in options {
            let selected = value == active;
            let selector = format!("{id}-{}", label.to_lowercase());
            let mut seg = div()
                .id(SharedString::from(selector.clone()))
                .relative()
                .role(gpui::Role::RadioButton)
                .aria_label(label)
                .aria_toggled(selected.into())
                .debug_selector(move || selector.clone())
                .px(px(11.0))
                .py(px(3.0))
                .min_w(px(54.0))
                .flex()
                .justify_center()
                .rounded(px(14.0))
                .text_xs()
                .when(selected, |el| {
                    el.bg(pal.bg_elevated)
                        .shadow_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(pal.text_primary)
                })
                .when(!selected, |el| el.text_color(pal.text_secondary))
                .child(label);
            if enabled {
                let focus_scroll =
                    self.prefs_focus_scroll(format!("{id}-{}", label.to_lowercase()), cx);
                let track = focus_scroll.focus_handle.clone();
                seg = seg
                    .track_focus(&track)
                    .tab_index(0)
                    .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_personalization(|p| apply(p, value), cx);
                    }))
                    .child(scroll_into_view_probe(focus_scroll));
            }
            row = row.child(seg);
        }
        row
    }

    fn pref_switch(
        &mut self,
        id: &'static str,
        on: bool,
        enabled: bool,
        pal: &GuiPalette,
        apply: fn(&mut Personalization, bool),
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut knob_row = div()
            .id(id)
            .relative()
            .role(gpui::Role::Switch)
            .aria_label(if id == "prefs-trail" {
                "Cursor trail"
            } else {
                "Translucent chrome"
            })
            .aria_toggled(on.into())
            .debug_selector(move || id.to_string())
            .w(px(38.0))
            .h(px(22.0))
            .p(px(2.0))
            .flex_shrink_0()
            .rounded(px(11.0))
            .flex()
            .flex_row()
            .when(on, |el| el.justify_end().bg(pal.accent))
            .when(!on, |el| el.bg(pal.track_empty))
            .when(!enabled, |el| el.opacity(0.53))
            .child(
                div()
                    .size(px(18.0))
                    .rounded(px(9.0))
                    .bg(gpui::white())
                    .shadow_sm(),
            );
        if enabled {
            let focus_scroll = self.prefs_focus_scroll(id, cx);
            let track = focus_scroll.focus_handle.clone();
            knob_row = knob_row
                .track_focus(&track)
                .tab_index(0)
                .focus_visible(|s| s.border_2().border_color(pal.text_primary))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_personalization(|p| apply(p, !on), cx);
                }))
                .child(scroll_into_view_probe(focus_scroll));
        }
        knob_row
    }

    fn pref_row(
        label: &'static str,
        note: Option<&'static str>,
        control: impl IntoElement,
        pal: &GuiPalette,
    ) -> Div {
        div()
            .min_h(px(44.0))
            .py(px(8.0))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .text_sm()
                    .child(label)
                    .children(
                        note.map(|n| div().text_xs().text_color(pal.text_secondary).child(n)),
                    ),
            )
            .child(control)
    }

    fn pref_group(rows: Vec<Div>, pal: &GuiPalette) -> Div {
        let mut group = div()
            .rounded(px(12.0))
            .bg(pal.bg_rail)
            .px_3()
            .mb_4()
            .flex()
            .flex_col();
        for (idx, row) in rows.into_iter().enumerate() {
            group = group.child(row.when(idx > 0, |el| {
                el.border_t_1().border_color(pal.border_hairline)
            }));
        }
        group
    }

    /// Small canvas sample of a theme so a choice can be judged before it is applied.
    fn theme_swatch<T: Copy + PartialEq + 'static>(
        &mut self,
        id: &'static str,
        (value, label, mode, appearance): (T, &'static str, GuiThemeMode, SystemAppearance),
        active: bool,
        apply: fn(&mut Personalization, T),
        pal: &GuiPalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tokens = mode.tokens_for(self.state.target_os(), appearance);
        let sample = GuiPalette::from_tokens_with_chrome(&tokens, self.state.platform_chrome());
        let selector = format!("{id}-{}", label.to_lowercase());
        let group_label = match appearance {
            SystemAppearance::Light => "Light theme",
            SystemAppearance::Dark => "Dark theme",
        };
        let focus_scroll = self.prefs_focus_scroll(selector.clone(), cx);
        let track = focus_scroll.focus_handle.clone();
        div()
            .id(SharedString::from(selector.clone()))
            .relative()
            .role(gpui::Role::RadioButton)
            .aria_label(format!("{group_label} {label}"))
            .aria_toggled(active.into())
            .debug_selector(move || selector.clone())
            .track_focus(&track)
            .tab_index(0)
            .rounded(px(10.0))
            .border_2()
            .border_color(gpui::transparent_black())
            .p(px(2.0))
            .focus_visible(|s| s.border_color(pal.text_primary))
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap_1p5()
            .w(px(112.0))
            .text_xs()
            .when(active, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_personalization(|p| apply(p, value), cx);
            }))
            .child(scroll_into_view_probe(focus_scroll))
            .child(
                div()
                    .h(px(54.0))
                    .p_2()
                    .rounded(px(8.0))
                    .bg(sample.bg_canvas)
                    .border_1()
                    .border_color(if active {
                        pal.accent
                    } else {
                        pal.border_hairline
                    })
                    .when(active, Styled::border_2)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .h(px(6.0))
                            .w(px(48.0))
                            .rounded(px(1.0))
                            .bg(sample.text_primary),
                    )
                    .child(div().h(px(3.0)).w(px(80.0)).bg(sample.accent))
                    .child(div().h(px(3.0)).w(px(60.0)).bg(sample.text_muted)),
            )
            .child(label)
    }

    fn render_prefs_modal(
        &mut self,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        self.prefs_ui.mounted_focus_keys.clear();
        let close_focus_scroll = self.prefs_focus_scroll("prefs-close-btn", cx);
        let close = prefs_action_btn(
            PrefsActionSpec {
                id: "prefs-close-btn".into(),
                selector: "prefs-close-btn",
                label: "Done",
                active: false,
            },
            pal,
            chrome.control_radius_px,
            close_focus_scroll,
            cx.listener(|this, _, window, cx| {
                this.close_preferences(window, cx);
            }),
        );
        let parts = PrefsCardParts {
            close,
            motion_rows: self.prefs_motion_rows(pal, cx),
            interface_rows: self.prefs_interface_rows(pal, cx),
            status_row: self.prefs_status_banner(pal, chrome, cx),
            footer: self.render_prefs_footer(pal, chrome, cx),
            scroll: self.prefs_ui.scroll.clone(),
        };
        let mounted = std::mem::take(&mut self.prefs_ui.mounted_focus_keys);
        let mut unmounted_focused = false;
        self.prefs_ui.focus_handles.retain(|k, (_, handle)| {
            let keep = mounted.contains(k);
            if !keep && handle.is_focused(window) {
                unmounted_focused = true;
            }
            keep
        });
        if unmounted_focused {
            self.focus_handle.focus(window, cx);
        }
        Self::render_prefs_card(parts, pal, chrome, cx)
    }

    fn prefs_primary_recovery_btn(
        &mut self,
        selector: &'static str,
        label: &'static str,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let captured_baseline = self.prefs_ui.saved_client;
        let captured_epoch = self.prefs_ui.conflict_epoch;
        let focus_scroll = self.prefs_focus_scroll(format!("{selector}-{captured_epoch}"), cx);
        prefs_action_btn(
            PrefsActionSpec {
                id: (selector, captured_epoch).into(),
                selector,
                label,
                active: true,
            },
            pal,
            chrome.control_radius_px,
            focus_scroll,
            cx.listener(move |this, click: &gpui::ClickEvent, _, cx| {
                if click.click_count() > 1 {
                    return;
                }
                if matches!(click, gpui::ClickEvent::Keyboard(_))
                    && this.prefs_ui.armed_conflict_key_epoch.take() != Some(captured_epoch)
                {
                    return;
                }
                if let Some(baseline) = captured_baseline {
                    this.save_over_client_preferences_conflict_for(baseline, captured_epoch, cx);
                }
            }),
        )
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, _| {
            let stroke = &ev.keystroke;
            if (stroke.key == "enter" || stroke.key == "space") && !stroke.modifiers.modified() {
                this.prefs_ui.armed_conflict_key_epoch = Some(captured_epoch);
            }
        }))
    }

    fn prefs_status_banner(
        &mut self,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let Some(banner) = LiveStatusRegion::prefs_error_banner(
            &self.prefs_ui.sync_state,
            self.prefs_ui.conflict_epoch,
            pal,
        ) else {
            return self.prefs_ui.notice.as_ref().map(|notice| {
                div()
                    .mb_3()
                    .pt_2()
                    .border_t_1()
                    .border_color(pal.border_hairline)
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(LiveStatusRegion::prefs_notice(notice.clone()))
            });
        };
        let primary_action = match &self.prefs_ui.sync_state {
            PrefsSyncState::Conflict(_) => self
                .prefs_ui
                .saved_client
                .is_some()
                .then_some(("prefs-save-over-btn", "Save over disk")),
            PrefsSyncState::WriteFailed(_) => self
                .prefs_ui
                .saved_client
                .is_some()
                .then_some(("prefs-retry-save-btn", "Retry save")),
            PrefsSyncState::Synced | PrefsSyncState::ReadError { .. } => None,
        };
        let mut actions = div().flex().flex_row().items_center().gap_2();
        if let Some((selector, label)) = primary_action {
            actions =
                actions.child(self.prefs_primary_recovery_btn(selector, label, pal, chrome, cx));
        }
        if self.prefs_ui.target.is_some() {
            let focus_scroll = self.prefs_focus_scroll("prefs-reload-btn", cx);
            actions = actions.child(prefs_action_btn(
                PrefsActionSpec {
                    id: "prefs-reload-btn".into(),
                    selector: "prefs-reload-btn",
                    label: "Reload",
                    active: false,
                },
                pal,
                chrome.control_radius_px,
                focus_scroll,
                cx.listener(|this, _, _, cx| {
                    this.reload_client_preferences(cx);
                }),
            ));
        }
        Some(
            div()
                .mb_3()
                .pt_2()
                .border_t_1()
                .border_color(pal.border_hairline)
                .flex()
                .flex_col()
                .gap_2()
                .child(banner)
                .child(actions),
        )
    }

    fn prefs_motion_rows(&mut self, pal: &GuiPalette, cx: &mut Context<Self>) -> Vec<Div> {
        let p = self.prefs_ui.prefs;
        let motion_on = p.transition(self.prefs_ui.reduce_motion).is_some();
        let trail_on = p.trail(self.prefs_ui.reduce_motion).is_some();
        let motion_note = self
            .prefs_ui
            .reduce_motion
            .then_some("Reduce motion is on. Animations are paused.");
        let style_ctrl = self.pref_segments(
            "prefs-motion",
            &MotionStyle::ALL.map(|m| (m, m.label())),
            (p.motion, true),
            pal,
            |p, v| p.motion = v,
            cx,
        );
        let trail_ctrl = self.pref_switch(
            "prefs-trail",
            p.cursor_trail,
            motion_on,
            pal,
            |p, v| p.cursor_trail = v,
            cx,
        );
        let effect_ctrl = self.pref_segments(
            "prefs-effect",
            &CursorEffect::ALL.map(|e| (e, e.label())),
            (p.cursor_effect, trail_on),
            pal,
            |p, v| p.cursor_effect = v,
            cx,
        );
        vec![
            Self::pref_row("Style", motion_note, style_ctrl, pal),
            Self::pref_row(
                "Cursor trail",
                Some("Fades as soon as you stop moving."),
                trail_ctrl,
                pal,
            ),
            Self::pref_row(
                "Effect",
                Some("Only the cursor carries the effect. Values come from the selected sample."),
                effect_ctrl,
                pal,
            ),
        ]
    }

    fn prefs_interface_rows(&mut self, pal: &GuiPalette, cx: &mut Context<Self>) -> Vec<Div> {
        let p = self.prefs_ui.prefs;
        let os = self.os_appearance;
        let allow_appearance = self.state.custom_tokens.is_none();
        let density = self.state.density;
        let mut light = div().flex().flex_row().gap_3();
        for theme in LightTheme::ALL {
            let mode = match theme {
                LightTheme::Native => GuiThemeMode::Native,
                LightTheme::Daylight => GuiThemeMode::Daylight,
            };
            light = light.child(self.theme_swatch(
                "prefs-light",
                (theme, theme.label(), mode, SystemAppearance::Light),
                p.light_theme == theme,
                |p, v| p.light_theme = v,
                pal,
                cx,
            ));
        }
        let mut dark = div().flex().flex_row().gap_3();
        for theme in DarkTheme::ALL {
            let mode = match theme {
                DarkTheme::Native => GuiThemeMode::Native,
                DarkTheme::Instrument => GuiThemeMode::Dark,
            };
            dark = dark.child(self.theme_swatch(
                "prefs-dark",
                (theme, theme.label(), mode, SystemAppearance::Dark),
                p.dark_theme == theme,
                |p, v| p.dark_theme = v,
                pal,
                cx,
            ));
        }
        let appearance_ctrl = self.pref_segments(
            "prefs-appearance",
            &AppearanceChoice::ALL.map(|a| (a, a.label())),
            (p.appearance, allow_appearance),
            pal,
            |p, v| p.appearance = v,
            cx,
        );
        let density_ctrl = self.pref_segments(
            "prefs-density",
            &[
                (Density::Comfortable, "Comfortable"),
                (Density::Compact, "Compact"),
            ],
            (density, true),
            pal,
            |p, v| p.density = v,
            cx,
        );
        let glass_ctrl =
            self.pref_switch("prefs-glass", p.glass, true, pal, |p, v| p.glass = v, cx);
        vec![
            Self::pref_row(
                "Appearance",
                Some(match resolve_appearance(p.appearance, os) {
                    SystemAppearance::Light => "Light is in use now.",
                    SystemAppearance::Dark => "Dark is in use now.",
                }),
                appearance_ctrl,
                pal,
            ),
            Self::pref_row("Light theme", None, light, pal),
            Self::pref_row("Dark theme", None, dark, pal),
            Self::pref_row("Row spacing", None, density_ctrl, pal),
            Self::pref_row(
                "Translucent chrome",
                Some("Uses the system backdrop where available, opaque otherwise."),
                glass_ctrl,
                pal,
            ),
        ]
    }

    fn render_prefs_footer(
        &mut self,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Div {
        let focus_scroll = self.prefs_focus_scroll("prefs-reset-btn", cx);
        let reset = prefs_action_btn(
            PrefsActionSpec {
                id: "prefs-reset-btn".into(),
                selector: "prefs-reset-btn",
                label: "Reset defaults",
                active: false,
            },
            pal,
            chrome.control_radius_px,
            focus_scroll,
            cx.listener(|this, _, _, cx| {
                this.reset_personalization_defaults(cx);
            }),
        );
        div()
            .flex_shrink_0()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .min_w(px(0.0))
                    .flex_1()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child("Shared across clients · Terminal colors stay independent."),
            )
            .child(reset)
    }

    fn render_prefs_card(
        parts: PrefsCardParts,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Div {
        let body = div()
            .id("prefs-body-scroll")
            .debug_selector(|| String::from("baro-prefs-scroll"))
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&parts.scroll)
            .px_5()
            .py_3()
            .flex()
            .flex_col()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .mb_2()
                    .child("Motion"),
            )
            .child(Self::pref_group(parts.motion_rows, pal))
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .mb_2()
                    .child("Interface"),
            )
            .child(Self::pref_group(parts.interface_rows, pal))
            .children(parts.status_row);

        div()
            .absolute()
            .inset_0()
            .p_4()
            .overflow_hidden()
            .bg(pal.backdrop_scrim)
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_preferences(window, cx);
                }),
            )
            .child(
                div()
                    .id("prefs-modal")
                    .role(gpui::Role::Dialog)
                    .aria_label("Appearance and motion")
                    .debug_selector(|| String::from("baro-prefs-modal"))
                    .w(rems(35.0))
                    .max_w_full()
                    .max_h_full()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .bg(pal.bg_elevated)
                    .rounded(px(chrome.modal_radius_px))
                    .border_1()
                    .border_color(pal.border_strong)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex_shrink_0()
                            .h(rems(3.25))
                            .px_5()
                            .border_b_1()
                            .border_color(pal.border_hairline)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("Appearance and motion"),
                            )
                            .child(parts.close),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(body)
                            .child(scroll_overflow_indicator(
                                parts.scroll.clone(),
                                pal.bg_elevated,
                                pal,
                                "baro-prefs-scroll-cue",
                            )),
                    )
                    .child(parts.footer),
            )
    }
}

/// Paints the transient Wake or Ripple mark beside the history cursor.
fn paint_cursor_trail(
    bounds: Bounds<Pixels>,
    w: f32,
    h: f32,
    samples: &[RibbonSample],
    frame: TrailFrame,
    pal: &GuiPalette,
    window: &mut Window,
) {
    const SLICES: usize = 8;
    let fade = 1.0 - frame.progress.clamp(0.0, 1.0);
    let span = (w - 1.5).max(0.0);
    let to_x = frame.to_ratio * span;
    match frame.effect {
        CursorEffect::Wake => {
            let travel = (frame.to_ratio - frame.from_ratio) * span;
            let len =
                travel.abs().clamp(w * 0.008, w * 0.08) * 0.9f32.mul_add(-frame.progress, 1.0);
            let slice_w = (len / SLICES as f32).max(0.5);
            for i in 0..SLICES {
                let offset = slice_w * i as f32;
                let x = if travel > 0.0 {
                    to_x - offset - slice_w
                } else {
                    to_x + 1.5 + offset
                };
                let alpha = 0.22 * fade * (1.0 - i as f32 / SLICES as f32);
                paint_rect(
                    window,
                    Bounds {
                        origin: point(bounds.origin.x + px(x.clamp(0.0, span)), bounds.origin.y),
                        size: size(px(slice_w), bounds.size.height),
                    },
                    pal.accent.opacity(alpha),
                );
            }
        }
        CursorEffect::Ripple => {
            let last = samples.len().saturating_sub(1);
            let idx = (last as f32 * frame.to_ratio).round() as usize;
            let Some(norm) = samples.get(idx.min(last)).and_then(|s| s.norm) else {
                return;
            };
            let cy = (h - 1.0) - norm.clamp(0.0, 1.0) * (h - 2.0);
            let r = (7.0 * 2.0f32.mul_add(frame.progress, 0.7)).min(h);
            window.paint_quad(quad(
                Bounds {
                    origin: point(bounds.origin.x + px(to_x - r), bounds.origin.y + px(cy - r)),
                    size: size(px(r * 2.0), px(r * 2.0)),
                },
                Corners::all(px(r)),
                transparent_black(),
                Edges::all(px(1.5)),
                pal.accent.opacity(0.55 * fade),
                BorderStyle::Solid,
            ));
        }
    }
}

/// Live-region status/alert wrapper exposing AccessKit role, live politeness, label, and value
/// so assistive technologies announce notices and recovery banners automatically across platforms.
pub(crate) struct LiveStatusRegion {
    id: gpui::ElementId,
    role: gpui::Role,
    live: accesskit::Live,
    text: String,
    content: Div,
}

impl LiveStatusRegion {
    pub(crate) fn report_status(
        text: String,
        is_error: bool,
        epoch: u64,
        pal: &GuiPalette,
    ) -> Self {
        Self::modal_status(
            "report-status",
            "baro-report-status",
            text,
            is_error,
            epoch,
            pal,
        )
    }

    pub(crate) fn backup_status(
        text: String,
        is_error: bool,
        epoch: u64,
        pal: &GuiPalette,
    ) -> Self {
        Self::modal_status(
            "backup-status",
            "baro-backup-status",
            text,
            is_error,
            epoch,
            pal,
        )
    }

    pub(crate) fn diagnostics_status(
        text: String,
        tone: baro_core::diagnostics::DiagnosticTone,
        epoch: u64,
        pal: &GuiPalette,
    ) -> Self {
        use baro_core::diagnostics::DiagnosticTone;
        let is_error = tone == DiagnosticTone::Error;
        let color = match tone {
            DiagnosticTone::Error => pal.stall,
            DiagnosticTone::Warning => pal.pressure,
            DiagnosticTone::Normal | DiagnosticTone::Muted => pal.text_secondary,
        };
        Self {
            id: ("diagnostics-status", epoch).into(),
            role: if is_error {
                gpui::Role::Alert
            } else {
                gpui::Role::Status
            },
            live: if is_error {
                accesskit::Live::Assertive
            } else {
                accesskit::Live::Polite
            },
            text: text.clone(),
            content: div()
                .debug_selector(|| String::from("baro-diagnostics-status"))
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(pal.border_hairline)
                .bg(pal.bg_hover)
                .text_xs()
                .text_color(color)
                .child(text),
        }
    }

    /// Status strip under a modal header; `epoch` re-announces repeated text.
    fn modal_status(
        id: &'static str,
        selector: &'static str,
        text: String,
        is_error: bool,
        epoch: u64,
        pal: &GuiPalette,
    ) -> Self {
        Self {
            id: (id, epoch).into(),
            role: if is_error {
                gpui::Role::Alert
            } else {
                gpui::Role::Status
            },
            live: if is_error {
                accesskit::Live::Assertive
            } else {
                accesskit::Live::Polite
            },
            text: text.clone(),
            content: div()
                .debug_selector(move || String::from(selector))
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(pal.border_hairline)
                .bg(pal.bg_hover)
                .text_xs()
                .text_color(if is_error {
                    pal.stall
                } else {
                    pal.text_secondary
                })
                .child(text),
        }
    }

    fn settings_status(text: String, is_error: bool, color: Hsla) -> Self {
        Self {
            id: "settings-status".into(),
            role: if is_error {
                gpui::Role::Alert
            } else {
                gpui::Role::Status
            },
            live: if is_error {
                accesskit::Live::Assertive
            } else {
                accesskit::Live::Polite
            },
            text: text.clone(),
            content: div()
                .debug_selector(|| String::from("baro-settings-status"))
                .text_xs()
                .text_color(color)
                .child(text),
        }
    }

    fn prefs_notice(notice: String) -> Self {
        Self {
            id: "prefs-notice".into(),
            role: gpui::Role::Status,
            live: accesskit::Live::Polite,
            text: notice.clone(),
            content: div()
                .debug_selector(|| String::from("prefs-notice"))
                .child(notice),
        }
    }

    fn prefs_error_banner(
        sync_state: &PrefsSyncState,
        conflict_epoch: u64,
        pal: &GuiPalette,
    ) -> Option<Self> {
        let (error, color) = match sync_state {
            PrefsSyncState::Synced => return None,
            PrefsSyncState::Conflict(error) => {
                (error.clone(), pal.status_color(HealthState::Pressured))
            }
            PrefsSyncState::WriteFailed(error) => {
                (error.clone(), pal.status_color(HealthState::Stalled))
            }
            PrefsSyncState::ReadError { message, .. } => {
                (message.clone(), pal.status_color(HealthState::Stalled))
            }
        };
        // Key element identity by `conflict_epoch` so consecutive conflicts produce distinct
        // AccessKit node IDs and trigger fresh screen-reader live announcements.
        Some(Self {
            id: ("prefs-error-banner", conflict_epoch).into(),
            role: gpui::Role::Alert,
            live: accesskit::Live::Assertive,
            text: error.clone(),
            content: div()
                .debug_selector(|| String::from("prefs-error-banner"))
                .text_xs()
                .text_color(color)
                .child(error),
        })
    }
}

impl gpui::Element for LiveStatusRegion {
    type RequestLayoutState = <Div as gpui::Element>::RequestLayoutState;
    type PrepaintState = <Div as gpui::Element>::PrepaintState;

    fn id(&self) -> Option<gpui::ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.content.source_location()
    }

    fn a11y_role(&self) -> Option<gpui::Role> {
        Some(self.role)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_live(self.live);
        node.set_label(self.text.clone());
        node.set_value(self.text.clone());
    }

    fn request_layout(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        inspector: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        self.content.request_layout(id, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        inspector: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Self::PrepaintState {
        self.content
            .prepaint(id, inspector, bounds, layout, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        inspector: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        self.content
            .paint(id, inspector, bounds, layout, prepaint, window, cx);
    }
}

#[cfg(test)]
mod prefs_view_tests {
    use super::*;
    use gpui::{Entity, TestAppContext, VisualTestContext};

    #[test]
    fn live_status_region_production_builders_set_expected_role_live_and_epoch_ids() {
        let tokens =
            GuiThemeMode::Dark.tokens_for(crate::theme::TargetOs::Linux, SystemAppearance::Dark);
        let chrome = PlatformChrome::for_mode(
            crate::theme::TargetOs::Linux,
            GuiThemeMode::Dark,
            false,
            false,
        );
        let pal = GuiPalette::from_tokens_with_chrome(&tokens, chrome);
        let notice = "Reset shared and desktop preferences to defaults (terminal colors kept).";
        let notice_region = LiveStatusRegion::prefs_notice(notice.to_owned());
        assert_eq!(notice_region.a11y_role(), Some(gpui::Role::Status));
        assert_eq!(notice_region.id(), Some("prefs-notice".into()));
        let mut notice_node = accesskit::Node::new(accesskit::Role::Status);
        notice_region.write_a11y_info(&mut notice_node);
        assert_eq!(notice_node.live(), Some(accesskit::Live::Polite));
        assert_eq!(notice_node.label(), Some(notice));
        assert_eq!(notice_node.value(), Some(notice));

        assert!(LiveStatusRegion::prefs_error_banner(&PrefsSyncState::Synced, 1, &pal).is_none());

        for (epoch, sync_state, expected_text) in [
            (
                1,
                PrefsSyncState::Conflict(String::from("Preferences changed in another client.")),
                "Preferences changed in another client.",
            ),
            (
                2,
                PrefsSyncState::WriteFailed(String::from("Couldn't save preferences: disk full.")),
                "Couldn't save preferences: disk full.",
            ),
            (
                3,
                PrefsSyncState::ReadError {
                    message: String::from("Malformed preferences.json."),
                    has_unsaved_edits: true,
                },
                "Malformed preferences.json.",
            ),
        ] {
            let alert = LiveStatusRegion::prefs_error_banner(&sync_state, epoch, &pal)
                .expect("non-synced state must build alert region");
            assert_eq!(alert.a11y_role(), Some(gpui::Role::Alert));
            assert_eq!(alert.id(), Some(("prefs-error-banner", epoch).into()));
            let mut node = accesskit::Node::new(accesskit::Role::Alert);
            alert.write_a11y_info(&mut node);
            assert_eq!(node.live(), Some(accesskit::Live::Assertive));
            assert_eq!(node.label(), Some(expected_text));
            assert_eq!(node.value(), Some(expected_text));
        }

        let id1 = LiveStatusRegion::prefs_error_banner(
            &PrefsSyncState::Conflict(String::from("same text")),
            1,
            &pal,
        )
        .and_then(|region| region.id());
        let id2 = LiveStatusRegion::prefs_error_banner(
            &PrefsSyncState::Conflict(String::from("same text")),
            2,
            &pal,
        )
        .and_then(|region| region.id());
        assert_ne!(
            id1, id2,
            "consecutive conflict epochs must use distinct IDs"
        );
    }

    #[test]
    fn consecutive_conflicts_emit_distinct_accesskit_alert_node_ids() -> gpui::Result<()> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::save_client_preferences_at;

        let (dir, path, view, mut vcx) = seed_conflict_view("distinct-alert-ids")?;
        vcx.dispatch_action(crate::personalize::OpenPreferences);
        vcx.simulate_accessibility_activation();
        vcx.refresh()?;
        vcx.run_until_parked();

        let extract_alert_id = |vcx: &mut VisualTestContext| -> Option<String> {
            let raw = vcx
                .update(|window, _| window.debug_a11y_tree_json())
                .unwrap_or_default();
            let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
            parsed.get("nodes")?.as_object()?.values().find_map(|node| {
                let is_alert = node
                    .pointer("/aria/role")
                    .and_then(serde_json::Value::as_str)
                    == Some("Alert");
                let has_conflict_label = node
                    .pointer("/aria/label")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|label| label.contains("Preferences changed in another client"));
                (is_alert && has_conflict_label)
                    .then(|| node.get("accesskit_id")?.as_str().map(str::to_owned))
                    .flatten()
            })
        };

        let first_id = extract_alert_id(&mut vcx).expect("first conflict alert accesskit_id");

        // Another client updates disk again so Save over disk hits a second Conflict with identical text.
        let b1 = vcx
            .read_entity(&view, |v, _| v.saved_client_preferences())
            .expect("baseline B1");
        let b2 = ClientPreferences { glass: false, ..b1 };
        save_client_preferences_at(&path, None, &b1, &b2)?;
        vcx.update(|_, cx| {
            view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_preferences_idle_blocking(Duration::from_secs(2))
        }));
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
        assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
        vcx.refresh()?;
        vcx.run_until_parked();

        let second_id = extract_alert_id(&mut vcx).expect("second conflict alert accesskit_id");
        assert_ne!(
            first_id, second_id,
            "consecutive conflicts must produce distinct AccessKit node IDs for fresh live announcements"
        );

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn host_top_cgroup_summary_renders_for_linux_only_in_host_readings() -> gpui::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "baro-gui-host-cg-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let (view, mut vcx) = open_test_prefs_view(dir.join("preferences.json"))?;
        vcx.simulate_accessibility_activation();

        let has_host_cg_label = |vcx: &mut VisualTestContext| -> bool {
            let raw = vcx
                .update(|window, _| window.debug_a11y_tree_json())
                .unwrap_or_default();
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
                return false;
            };
            parsed
                .get("nodes")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|nodes| {
                    nodes.values().any(|node| {
                        node.pointer("/aria/role")
                            .and_then(serde_json::Value::as_str)
                            == Some("Label")
                            && node
                                .pointer("/aria/label")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|label| label.starts_with("Top host cgroup: "))
                    })
                })
        };

        // Host 0 (mbp-m4) has no cgroup telemetry.
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.select_host(0);
                cx.notify();
            });
        });
        vcx.refresh()?;
        vcx.run_until_parked();
        assert!(!has_host_cg_label(&mut vcx));

        // Host 1 (linux-ml) exposes the host-level Top host cgroup label.
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.select_host(1);
                cx.notify();
            });
        });
        vcx.refresh()?;
        vcx.run_until_parked();
        assert!(has_host_cg_label(&mut vcx));

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    fn open_test_prefs_view(
        path: std::path::PathBuf,
    ) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
        let (slots, mut sims) = demo_multi_host_collectors();
        let mut state =
            GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
        preseed_demo_multi(&mut state, &mut sims, 10);
        let source = TelemetrySource::DemoMulti {
            hosts: sims,
            tick_ms: 1_000,
            last_tick: Instant::now(),
        };
        let mut cx = TestAppContext::single();
        let window = cx.open_window(size(px(1280.0), px(720.0)), |window, cx| {
            BaroGuiView::new(state, source, window, cx)
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        vcx.background_executor.allow_parking();
        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.set_personalization(Personalization::default(), Some(path), false);
            });
        });
        Ok((view, vcx))
    }

    #[test]
    fn older_saved_does_not_clear_newer_reload_replacement_flags_or_unsaved_edits()
    -> gpui::Result<()> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::save_client_preferences_at;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-older-saved-reload-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        let lock_path = dir.join("preferences.json.lock");
        let initial = ClientPreferences::default();
        save_client_preferences_at(&path, None, &initial, &initial)?;

        let (view, mut vcx) = open_test_prefs_view(path.clone())?;
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock()?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.update_personalization(|p| p.motion = MotionStyle::Natural, cx);
            });
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_for_preferences_save_entered(Duration::from_secs(2))
        }));

        // Queue Reload A, edit Appearance = Light, then supersede with paused Reload B.
        let (entered_rx, release_tx) = vcx
            .update(|_, cx| {
                view.update(cx, |gui, cx| {
                    gui.reload_client_preferences(cx);
                    gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
                    let next_reload_id = gui.prefs_ui.reload_seq + 1;
                    let pause = gui
                        .prefs_ui
                        .worker
                        .as_ref()
                        .map(|worker| worker.pause_reload_for_test(next_reload_id));
                    gui.reload_client_preferences(cx);
                    pause
                })
            })
            .expect("worker spawned");

        // Release writer lock so older Save 1 finishes and Reload B enters pause, then drain Saved.
        drop(lock_file);
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events)));

        // Corrupt file before releasing Reload B so Reload B fails.
        std::fs::write(&path, "{broken-before-reload-b")?;
        let _ = release_tx.send(());
        let flush_outcome = vcx.read_entity(&view, |v, _| {
            v.flush_preferences_blocking(Duration::from_secs(2))
        });
        assert!(
            matches!(flush_outcome, GuiPrefsFlushOutcome::Failed(_)),
            "failed Reload B after older Save 1 must flush Failed, got {flush_outcome:?}"
        );
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));

        // File recovers on disk with Appearance = Dark; poll must preserve Light edit & raise Conflict.
        let recovered = ClientPreferences {
            appearance: AppearanceChoice::Dark,
            ..initial
        };
        std::fs::remove_file(&path)?;
        save_client_preferences_at(&path, None, &initial, &recovered)?;
        assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)));
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.personalization().appearance),
            AppearanceChoice::Light
        );
        assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
        assert!(matches!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(1))),
            GuiPrefsFlushOutcome::Conflict(_)
        ));

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    fn seed_conflict_view(
        tag: &str,
    ) -> gpui::Result<(
        std::path::PathBuf,
        std::path::PathBuf,
        Entity<BaroGuiView>,
        VisualTestContext,
    )> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::save_client_preferences_at;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-{tag}-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        let initial = ClientPreferences::default();
        let external = ClientPreferences {
            motion: MotionStyle::Off,
            ..initial
        };
        save_client_preferences_at(&path, None, &initial, &initial)?;
        let (view, mut vcx) = open_test_prefs_view(path.clone())?;
        save_client_preferences_at(&path, None, &initial, &external)?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
            });
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_preferences_idle_blocking(Duration::from_secs(2))
        }));
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
        assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
        Ok((dir, path, view, vcx))
    }

    #[test]
    fn save_over_disk_then_new_edit_displaced_by_failed_reload_keeps_edit_and_flushes_failed()
    -> gpui::Result<()> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::save_client_preferences_at;

        let (dir, path, view, mut vcx) = seed_conflict_view("displaced-save")?;
        let lock_path = dir.join("preferences.json.lock");

        // Save over disk succeeds on worker BEFORE Saved drains into foreground.
        vcx.update(|_, cx| {
            view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_preferences_idle_blocking(Duration::from_secs(2))
        }));

        // Before draining Saved, hold writer lock, start Save 1, queue Save 2 (glass = false),
        // then submit paused Reload which displaces queued Save 2 in worker.next_task.
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock()?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.update_personalization(|p| p.motion = MotionStyle::Natural, cx);
            });
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_for_preferences_save_entered(Duration::from_secs(2))
        }));
        let (entered_rx, release_tx) = vcx
            .update(|_, cx| {
                view.update(cx, |gui, cx| {
                    gui.update_personalization(|p| p.glass = false, cx);
                    let next_reload_id = gui.prefs_ui.reload_seq + 1;
                    let pause = gui
                        .prefs_ui
                        .worker
                        .as_ref()
                        .map(|worker| worker.pause_reload_for_test(next_reload_id));
                    gui.reload_client_preferences(cx);
                    pause
                })
            })
            .expect("worker spawned");

        drop(lock_file);
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events)));

        std::fs::write(&path, "{broken-displaced-reload")?;
        let _ = release_tx.send(());
        let outcome = vcx.read_entity(&view, |v, _| {
            v.flush_preferences_blocking(Duration::from_secs(2))
        });
        assert!(
            matches!(outcome, GuiPrefsFlushOutcome::Failed(_)),
            "displaced queued save followed by failed Reload must flush Failed, got {outcome:?}"
        );
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));

        // File recovers with glass = true; poll must keep displaced glass = false edit & raise Conflict.
        let recovered = ClientPreferences {
            glass: true,
            ..ClientPreferences::default()
        };
        std::fs::remove_file(&path)?;
        save_client_preferences_at(&path, None, &ClientPreferences::default(), &recovered)?;
        assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)));
        assert!(!vcx.read_entity(&view, |v, _| v.personalization().glass));
        assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn save_over_disk_then_reload_without_new_edit_fails_with_no_spurious_conflict()
    -> gpui::Result<()> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::save_client_preferences_at;

        let (dir, path, view, mut vcx) = seed_conflict_view("clean-reload-no-edit")?;
        let lock_path = dir.join("preferences.json.lock");
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock()?;

        // Save over disk blocks on writer lock; queue Reload with NO new user edit, then click the
        // already-selected appearance option (empty dirty mask) which must NOT advance user_edit_epoch.
        vcx.update(|_, cx| {
            view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_for_preferences_save_entered(Duration::from_secs(2))
        }));
        let (entered_rx, release_tx) = vcx
            .update(|_, cx| {
                view.update(cx, |gui, cx| {
                    let next_reload_id = gui.prefs_ui.reload_seq + 1;
                    let pause = gui
                        .prefs_ui
                        .worker
                        .as_ref()
                        .map(|worker| worker.pause_reload_for_test(next_reload_id));
                    gui.reload_client_preferences(cx);
                    let epoch_before_noop = gui.prefs_ui.user_edit_epoch;
                    let current_appearance = gui.prefs_ui.prefs.appearance;
                    gui.update_personalization(|p| p.appearance = current_appearance, cx);
                    assert_eq!(
                        gui.prefs_ui.user_edit_epoch, epoch_before_noop,
                        "empty dirty mask must not advance user_edit_epoch"
                    );
                    pause
                })
            })
            .expect("worker spawned");

        // Release lock: Save over disk persists cleanly, then Reload enters pause.
        drop(lock_file);
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        std::fs::write(&path, "{broken-no-new-edit")?;
        let _ = release_tx.send(());
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_preferences_idle_blocking(Duration::from_secs(2))
        }));

        // Neither before nor after draining events may flush report fake unsaved edits.
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(1))),
            GuiPrefsFlushOutcome::Clean
        );
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(1))),
            GuiPrefsFlushOutcome::Clean
        );

        // Recovery poll must adopt recovered disk state cleanly with NO spurious Conflict.
        let recovered = ClientPreferences {
            appearance: AppearanceChoice::Dark,
            ..ClientPreferences::default()
        };
        std::fs::remove_file(&path)?;
        save_client_preferences_at(&path, None, &ClientPreferences::default(), &recovered)?;
        assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::poll_external_client_preferences)));
        assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
        assert_eq!(
            vcx.read_entity(&view, |v, _| v.personalization().appearance),
            AppearanceChoice::Dark
        );

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn ack_polled_baseline_updates_worker_during_concurrent_passive_poll_and_allows_save_over()
    -> gpui::Result<()> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-concurrent-poll-ack-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        std::fs::write(&path, "{broken-start")?;

        let (view, mut vcx) = open_test_prefs_view(path.clone())?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.update_personalization(|p| p.appearance = AppearanceChoice::Light, cx);
                assert!(gui.ensure_prefs_worker(cx));
            });
        });

        // Recover file on disk and run Poll 1 on worker without draining Polled(Ok) yet.
        let recovered = ClientPreferences {
            motion: MotionStyle::Off,
            ..ClientPreferences::default()
        };
        std::fs::remove_file(&path)?;
        save_client_preferences_at(&path, None, &ClientPreferences::default(), &recovered)?;
        let target = barod::preferences::ClientPreferencesTarget::canonical(path.clone(), None);
        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                if let Some(worker) = &gui.prefs_ui.worker {
                    worker.submit_poll(
                        gui.prefs_ui.io_generation,
                        gui.prefs_ui.poll_invalidation_epoch,
                        target.clone(),
                    );
                }
            });
        });
        assert!(vcx.read_entity(&view, |v, _| {
            v.wait_preferences_idle_blocking(Duration::from_secs(2))
        }));

        // Start a second passive Poll 2 and pause it in flight while foreground drains Poll 1!
        let (entered_rx, release_tx) = vcx
            .update(|_, cx| {
                view.update(cx, |gui, _| {
                    let worker = gui.prefs_ui.worker.as_ref()?;
                    let pause = worker.pause_poll_for_test();
                    worker.submit_poll(
                        gui.prefs_ui.io_generation,
                        gui.prefs_ui.poll_invalidation_epoch,
                        target,
                    );
                    Some(pause)
                })
            })
            .expect("worker spawned");
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        // Drain Poll 1 while Poll 2 is executing: ack_polled_baseline must still update baseline
        // and Conflict outcome so immediate Save over disk succeeds without wedging explicit_save_in_flight.
        assert!(vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events)));
        assert!(vcx.read_entity(&view, |v, _| v.preferences_conflict()));
        assert!(matches!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(1))),
            GuiPrefsFlushOutcome::Conflict(_)
        ));

        vcx.update(|_, cx| {
            view.update(cx, BaroGuiView::save_over_client_preferences_conflict);
        });
        let _ = release_tx.send(());
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(2))),
            GuiPrefsFlushOutcome::Clean
        );
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
        assert!(!vcx.read_entity(&view, |v, _| v.preferences_conflict()));
        assert!(!vcx.read_entity(&view, |v, _| v.prefs_ui.explicit_save_in_flight));
        assert_eq!(
            load_client_preferences_at(&path, None)?.appearance,
            AppearanceChoice::Light
        );

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn remember_appearance_skips_noop_native_theme_and_persists_when_clearing_cli_override()
    -> gpui::Result<()> {
        use baro_core::preferences::ClientPreferences;
        use barod::preferences::{
            ClientPreferencesTarget, load_client_preferences_at, save_client_preferences_at,
        };

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-noop-theme-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");
        std::fs::write(&path, "{broken-noop-theme")?;

        // Case A: No active CLI override + already on Native theme with malformed file on disk.
        // Selecting Native theme via remember_appearance must NOT advance user_edit_epoch or flag
        // ReadError as having unsaved edits.
        let (view, mut vcx) = open_test_prefs_view(path.clone())?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.apply_action(GuiAction::SetTheme(GuiThemeMode::Native));
                let epoch_before = gui.prefs_ui.user_edit_epoch;
                gui.remember_appearance(GuiAction::SetTheme(GuiThemeMode::Native), cx);
                assert_eq!(
                    gui.prefs_ui.user_edit_epoch, epoch_before,
                    "selecting already-active Native theme without CLI override must not advance user_edit_epoch"
                );
                assert!(matches!(
                    gui.prefs_ui.sync_state,
                    PrefsSyncState::ReadError {
                        has_unsaved_edits: false,
                        ..
                    }
                ));
            });
        });
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(1))),
            GuiPrefsFlushOutcome::Clean,
            "no-op Native theme selection must not flag ReadError with unsaved edits"
        );

        // Case B: Active CLI override (`--theme native`) over saved Light/Daylight preferences.
        // Explicitly choosing Native theme clears the CLI override and persists Native to disk!
        let saved_light = ClientPreferences {
            appearance: AppearanceChoice::Light,
            light_theme: LightTheme::Daylight,
            ..ClientPreferences::default()
        };
        std::fs::remove_file(&path)?;
        save_client_preferences_at(&path, None, &ClientPreferences::default(), &saved_light)?;
        let target = ClientPreferencesTarget::canonical(path.clone(), None);
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.set_client_preferences(ClientPreferencesInit {
                    active: Personalization::default(),
                    saved: Some(saved_light),
                    target: Some(target),
                    load_error: None,
                    cli_overrides: CliPreferenceOverrides {
                        appearance: true,
                        light_theme: true,
                        dark_theme: true,
                        density: false,
                    },
                    reduce_motion: false,
                });
                gui.state.apply_action(GuiAction::SetTheme(GuiThemeMode::Native));
                let epoch_before = gui.prefs_ui.user_edit_epoch;
                gui.remember_appearance(GuiAction::SetTheme(GuiThemeMode::Native), cx);
                assert_eq!(
                    gui.prefs_ui.user_edit_epoch,
                    epoch_before + 1,
                    "explicitly choosing Native theme while CLI override is active must advance user_edit_epoch"
                );
                assert!(!gui.prefs_ui.cli_overrides.appearance);
                assert!(!gui.prefs_ui.cli_overrides.light_theme);
                assert!(!gui.prefs_ui.cli_overrides.dark_theme);
            });
        });
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(2))),
            GuiPrefsFlushOutcome::Clean
        );
        let persisted = load_client_preferences_at(&path, None)?;
        assert_eq!(persisted.appearance, AppearanceChoice::System);
        assert_eq!(persisted.light_theme, LightTheme::Native);

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn remember_appearance_preserves_full_theme_choice_across_inflight_reload() -> gpui::Result<()>
    {
        use baro_core::preferences::{ClientPreferences, DarkTheme, LightTheme};
        use barod::preferences::{load_client_preferences_at, save_client_preferences_at};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-reload-daylight-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("preferences.json");

        // Start with Dark appearance + LightTheme::Daylight already configured locally.
        let initial = ClientPreferences {
            appearance: AppearanceChoice::Dark,
            light_theme: LightTheme::Daylight,
            dark_theme: DarkTheme::Native,
            ..ClientPreferences::default()
        };
        save_client_preferences_at(&path, None, &ClientPreferences::default(), &initial)?;
        let (view, mut vcx) = open_test_prefs_view(path.clone())?;
        let target = ClientPreferencesTarget::canonical(path.clone(), None);
        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.set_client_preferences(ClientPreferencesInit {
                    active: Personalization::from(initial),
                    saved: Some(initial),
                    target: Some(target),
                    load_error: None,
                    cli_overrides: CliPreferenceOverrides::default(),
                    reduce_motion: false,
                });
            });
        });
        let starting = vcx.read_entity(&view, |v, _| v.personalization());
        assert_eq!(starting.appearance, AppearanceChoice::Dark);
        assert_eq!(starting.light_theme, LightTheme::Daylight);

        // External client writes light_theme=Native, dark_theme=Instrument, motion=Off on disk.
        let external = ClientPreferences {
            appearance: AppearanceChoice::System,
            light_theme: LightTheme::Native,
            dark_theme: DarkTheme::Instrument,
            motion: MotionStyle::Off,
            ..ClientPreferences::default()
        };
        save_client_preferences_at(&path, None, &initial, &external)?;

        // Start a paused Reload, then select Daylight while the Reload is in flight.
        // Because light_theme was already Daylight locally, only appearance differs from `before`,
        // yet the Reload merge must still keep light_theme=Daylight instead of losing it to Native!
        let (entered_rx, release_tx) = vcx
            .update(|_, cx| {
                view.update(cx, |gui, cx| {
                    assert!(gui.ensure_prefs_worker(cx));
                    let next_reload_id = gui.prefs_ui.reload_seq + 1;
                    let pause = gui
                        .prefs_ui
                        .worker
                        .as_ref()
                        .map(|worker| worker.pause_reload_for_test(next_reload_id));
                    gui.reload_client_preferences(cx);
                    pause
                })
            })
            .expect("worker spawned");
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state
                    .apply_action(GuiAction::SetTheme(GuiThemeMode::Daylight));
                gui.remember_appearance(GuiAction::SetTheme(GuiThemeMode::Daylight), cx);
            });
        });

        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));
            if vcx.read_entity(&view, |v, _| {
                !v.preferences_io_in_flight() && v.prefs_ui.pending_reload.is_none()
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            vcx.read_entity(&view, |v, _| v
                .flush_preferences_blocking(Duration::from_secs(2))),
            GuiPrefsFlushOutcome::Clean
        );
        let _ = vcx.update(|_, cx| view.update(cx, BaroGuiView::drain_preferences_events));

        let active = vcx.read_entity(&view, |v, _| v.personalization());
        assert_eq!(active.appearance, AppearanceChoice::Light);
        assert_eq!(
            active.light_theme,
            LightTheme::Daylight,
            "full theme-choice mask must preserve light_theme=Daylight across in-flight Reload"
        );
        assert_eq!(active.dark_theme, DarkTheme::Instrument);
        assert_eq!(active.motion, MotionStyle::Off);

        let persisted = load_client_preferences_at(&path, None)?;
        assert_eq!(persisted.appearance, AppearanceChoice::Light);
        assert_eq!(persisted.light_theme, LightTheme::Daylight);
        assert_eq!(persisted.dark_theme, DarkTheme::Instrument);
        assert_eq!(persisted.motion, MotionStyle::Off);

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn overlay_toolbar_clearance_uses_view_text_scale_at_startup_and_from_quick_glance()
    -> gpui::Result<()> {
        let mut cx = gpui::TestAppContext::single();
        let startup_clearance_slot = Rc::new(Cell::new(px(0.0)));
        let startup_rem_slot = Rc::new(Cell::new(px(0.0)));
        let slot_c = Rc::clone(&startup_clearance_slot);
        let slot_r = Rc::clone(&startup_rem_slot);
        let window = cx.open_window(size(px(1280.0), px(800.0)), move |window, cx| {
            let mut gui = BaroGuiView::new(
                GuiState::new(GuiThemeMode::Dark, Density::Comfortable),
                TelemetrySource::DemoSingle {
                    sim: SimCollector::new(7),
                    tick_ms: 60_000,
                    last_tick: Instant::now(),
                },
                window,
                cx,
            );
            gui.display.text_scale = 2.0;
            // Startup `--hud` path in `main.rs` runs inside the window build closure before first `render()`.
            slot_r.set(window.rem_size());
            slot_c.set(gui.overlay_toolbar_clearance(gui.main_window_id.is_some(), cx));
            gui
        });
        let view = window.root(&mut cx)?;
        let expected_2x = px(view
            .read_with(&cx, |gui, _| gui.state.platform_chrome().toolbar_height_px)
            * 2.0
            + 8.0);
        assert_eq!(startup_rem_slot.get(), px(16.0));
        assert_eq!(startup_clearance_slot.get(), expected_2x);

        // 2. Quick-Glance HUD-toggle path (passing a separate 1.0x-rem window while main view is at 2.0x):
        let qg_window = cx.open_window(size(px(340.0), px(340.0)), |_, _| gpui::Empty);
        let qg_clearance = qg_window.update(&mut cx, |_, qg_win, cx| {
            assert_eq!(qg_win.rem_size(), px(16.0));
            view.read_with(cx, |gui, cx| {
                gui.overlay_toolbar_clearance(gui.main_window_id.is_some(), cx)
            })
        })?;
        assert_eq!(qg_clearance, expected_2x);

        // 3. Changing text scale repositions active detached HUD clearance cleanly.
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        vcx.refresh()?;
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |gui, cx| {
                gui.display.text_scale = 1.0;
                gui.text_size_override = Some(1.0);
                gui.open_hud_overlay(window, cx);
            });
        });
        vcx.run_until_parked();
        let bounds_1x = vcx
            .read_entity(&view, |gui, _| gui.active_hud_bounds)
            .expect("hud bounds at 1x");
        vcx.update(|window, cx| {
            view.update(cx, |gui, cx| {
                gui.text_size_override = Some(2.0);
                gui.reposition_overlays_for_clearance(Some(window), cx);
            });
        });
        vcx.run_until_parked();
        let bounds_2x = vcx
            .read_entity(&view, |gui, _| gui.active_hud_bounds)
            .expect("hud bounds at 2x");
        assert!(
            bounds_2x.origin.y >= expected_2x && bounds_2x.origin.y > bounds_1x.origin.y,
            "HUD must reposition downward for 2x toolbar clearance: 1x={bounds_1x:?} 2x={bounds_2x:?}"
        );

        let _ = qg_window.update(&mut cx, |_, win, _| win.remove_window());
        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        Ok(())
    }

    #[test]
    fn tray_restore_at_same_2x_scale_repositions_detached_hud_below_toolbar() -> gpui::Result<()> {
        let mut cx = gpui::TestAppContext::single();
        let first_window = cx.open_window(size(px(1280.0), px(800.0)), |window, cx| {
            let mut gui = BaroGuiView::new(
                GuiState::new(GuiThemeMode::Dark, Density::Comfortable),
                TelemetrySource::DemoSingle {
                    sim: SimCollector::new(7),
                    tick_ms: 60_000,
                    last_tick: Instant::now(),
                },
                window,
                cx,
            );
            gui.display.text_scale = 2.0;
            gui.set_keep_alive_in_tray(true);
            gui
        });
        let view = first_window.root(&mut cx)?;
        let expected_2x = px(view
            .read_with(&cx, |gui, _| gui.state.platform_chrome().toolbar_height_px)
            * 2.0
            + 8.0);
        cx.run_until_parked();

        // Close the main window into the tray while keeping text scale at 2x.
        let _ = first_window.update(&mut cx, |_, win, _| win.remove_window());
        cx.run_until_parked();
        assert!(
            view.read_with(&cx, |gui, _| gui.main_window_id.is_none()),
            "closing main window in tray mode must clear main_window_id"
        );

        // Open detached HUD via Quick-Glance while main window is hidden (0 toolbar clearance).
        let qg_window = cx.open_window(size(px(340.0), px(340.0)), |_, _| gpui::Empty);
        qg_window.update(&mut cx, |_, qg_win, cx| {
            view.update(cx, |gui, cx| gui.toggle_hud_overlay(qg_win, cx));
        })?;
        cx.run_until_parked();
        let bounds_tray = view
            .read_with(&cx, |gui, _| gui.active_hud_bounds)
            .expect("hud bounds while hidden in tray");
        assert!(
            bounds_tray.origin.y < expected_2x,
            "tray-mode detached HUD should start without main toolbar clearance: {bounds_tray:?}"
        );

        // Reopen the main window at the exact same 2x text scale (mirroring main.rs tray restore).
        let view_for_reopen = view.clone();
        let restored_slot = Rc::new(Cell::new(None));
        let restored_out = Rc::clone(&restored_slot);
        cx.spawn(async move |cx| {
            if let Ok(win) = cx
                .open_window(
                    gpui::WindowOptions {
                        window_bounds: Some(gpui::WindowBounds::Windowed(Bounds::new(
                            point(px(0.0), px(0.0)),
                            size(px(1280.0), px(800.0)),
                        ))),
                        ..Default::default()
                    },
                    move |window, cx| {
                        view_for_reopen.update(cx, |gui, cx| gui.attach_main_window(window, cx));
                        view_for_reopen
                    },
                )
                .await
            {
                restored_out.set(Some(win));
            }
        })
        .detach();
        cx.run_until_parked();
        let restored_window = restored_slot.get().expect("restored main window handle");
        cx.run_until_parked();
        let bounds_restored = view
            .read_with(&cx, |gui, _| gui.active_hud_bounds)
            .expect("hud bounds after restoring main window");
        assert!(
            bounds_restored.origin.y >= expected_2x
                && bounds_restored.origin.y > bounds_tray.origin.y,
            "reopening Baro from tray at same 2x scale must reposition HUD below toolbar: tray={bounds_tray:?} restored={bounds_restored:?} expected>={expected_2x:?}"
        );

        let _ = qg_window.update(&mut cx, |_, win, _| win.remove_window());
        let _ = restored_window.update(&mut cx, |_, win, _| win.remove_window());
        cx.run_until_parked();
        Ok(())
    }

    #[test]
    fn hud_reposition_preserves_original_display_and_falls_back_when_disconnected() {
        let display_a = DisplayCandidate {
            id: 1u64,
            visible_bounds: Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0))),
        };
        let display_b = DisplayCandidate {
            id: 2u64,
            visible_bounds: Bounds::new(point(px(1920.0), px(0.0)), size(px(2560.0), px(1440.0))),
        };
        let anchor_a = HudTargetAnchor {
            display_id: Some(display_a.id),
            x11_monitor_bounds: None,
            scale_factor: 1.0,
        };

        // Workspace moved to display B while HUD was opened on display A: keep display A.
        let kept = resolve_hud_placement_target(
            Some(anchor_a),
            HudTargetQuery {
                server: OverlayDisplayServer::Wayland,
                window_display: Some(display_b),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.0,
                live_hud_scale_factor: None,
                displays: &[display_a, display_b],
                primary_display: Some(display_a),
            },
        );
        assert_eq!(kept.display_id, Some(display_a.id));
        assert_eq!(kept.overlay_bounds, display_a.visible_bounds);

        // Display A disconnected: fall back to the workspace's current display B.
        let fell_back_ws = resolve_hud_placement_target(
            Some(anchor_a),
            HudTargetQuery {
                server: OverlayDisplayServer::Wayland,
                window_display: Some(display_b),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.25,
                live_hud_scale_factor: None,
                displays: &[display_b],
                primary_display: Some(display_b),
            },
        );
        assert_eq!(fell_back_ws.display_id, Some(display_b.id));
        assert_eq!(fell_back_ws.overlay_bounds, display_b.visible_bounds);
        assert!((fell_back_ws.scale_factor - 1.25).abs() < 0.001);

        // Display A disconnected with no window (tray mode): fall back to primary display.
        let fell_back_primary = resolve_hud_placement_target(
            Some(anchor_a),
            HudTargetQuery {
                server: OverlayDisplayServer::Wayland,
                window_display: None,
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.0,
                live_hud_scale_factor: None,
                displays: &[display_b],
                primary_display: Some(display_b),
            },
        );
        assert_eq!(fell_back_primary.display_id, Some(display_b.id));
        assert_eq!(fell_back_primary.overlay_bounds, display_b.visible_bounds);

        // Fresh open (no preserved anchor): follow the window's current monitor.
        let fresh = resolve_hud_placement_target(
            None,
            HudTargetQuery {
                server: OverlayDisplayServer::Wayland,
                window_display: Some(display_b),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.5,
                live_hud_scale_factor: None,
                displays: &[display_a, display_b],
                primary_display: Some(display_a),
            },
        );
        assert_eq!(fresh.display_id, Some(display_b.id));
        assert_eq!(fresh.overlay_bounds, display_b.visible_bounds);
    }

    #[test]
    fn x11_hud_reposition_preserves_original_randr_monitor_on_same_screen() {
        let x11_screen = DisplayCandidate {
            id: 0u64,
            visible_bounds: Bounds::new(point(px(0.0), px(0.0)), size(px(3840.0), px(1080.0))),
        };
        let mon_a = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0)));
        let mon_b = Bounds::new(point(px(1920.0), px(0.0)), size(px(1920.0), px(1080.0)));

        // Open HUD on RandR monitor A within the shared X11 screen.
        let opened = resolve_hud_placement_target(
            None,
            HudTargetQuery {
                server: OverlayDisplayServer::X11,
                window_display: Some(x11_screen),
                window_x11_monitor_bounds: Some(mon_a),
                x11_active_monitors: &[mon_a, mon_b],
                window_scale_factor: 1.0,
                live_hud_scale_factor: None,
                displays: &[x11_screen],
                primary_display: Some(x11_screen),
            },
        );
        assert_eq!(opened.overlay_bounds, mon_a);
        assert_eq!(opened.x11_monitor_bounds, Some(mon_a));

        // Workspace moves to RandR monitor B (same X11 DisplayId!), then zooms: keep monitor A.
        let preserved = HudTargetAnchor {
            display_id: opened.display_id,
            x11_monitor_bounds: opened.x11_monitor_bounds,
            scale_factor: opened.scale_factor,
        };
        let repositioned = resolve_hud_placement_target(
            Some(preserved),
            HudTargetQuery {
                server: OverlayDisplayServer::X11,
                window_display: Some(x11_screen),
                window_x11_monitor_bounds: Some(mon_b),
                x11_active_monitors: &[mon_a, mon_b],
                window_scale_factor: 1.0,
                live_hud_scale_factor: Some(1.0),
                displays: &[x11_screen],
                primary_display: Some(x11_screen),
            },
        );
        assert_eq!(
            repositioned.overlay_bounds, mon_a,
            "X11 reposition on the same screen ID must preserve original RandR monitor bounds"
        );
        assert_eq!(repositioned.x11_monitor_bounds, Some(mon_a));

        // Unplug right monitor B while GPUI's cached X11Display bounds still report 3840x1080:
        // live RandR active monitors only contain left monitor A, so HUD falls back cleanly to A.
        let saved_right = HudTargetAnchor {
            display_id: Some(0u64),
            x11_monitor_bounds: Some(mon_b),
            scale_factor: 1.0,
        };
        let after_unplug_stale_screen = resolve_hud_placement_target(
            Some(saved_right),
            HudTargetQuery {
                server: OverlayDisplayServer::X11,
                window_display: Some(x11_screen),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[mon_a],
                window_scale_factor: 1.0,
                live_hud_scale_factor: None,
                displays: &[x11_screen],
                primary_display: Some(x11_screen),
            },
        );
        assert_eq!(
            after_unplug_stale_screen.overlay_bounds, mon_a,
            "live RandR unplug must fall back to surviving monitor even when cached X11Display still reports 3840x1080"
        );
        assert_eq!(after_unplug_stale_screen.x11_monitor_bounds, Some(mon_a));
    }

    #[test]
    fn windows_mixed_dpi_reposition_preserves_target_monitor_scale() {
        let display_100 = DisplayCandidate {
            id: 1u64,
            visible_bounds: Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0))),
        };
        let display_150 = DisplayCandidate {
            id: 2u64,
            visible_bounds: Bounds::new(point(px(1920.0), px(0.0)), size(px(2560.0), px(1440.0))),
        };

        // Open HUD on the 100% DPI monitor.
        let opened = resolve_hud_placement_target(
            None,
            HudTargetQuery {
                server: OverlayDisplayServer::Windows,
                window_display: Some(display_100),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.0,
                live_hud_scale_factor: None,
                displays: &[display_100, display_150],
                primary_display: Some(display_100),
            },
        );
        assert!((opened.scale_factor - 1.0).abs() < 0.001);

        // Move workspace to the 150% DPI monitor and reposition HUD on the 100% monitor.
        let preserved = HudTargetAnchor {
            display_id: opened.display_id,
            x11_monitor_bounds: opened.x11_monitor_bounds,
            scale_factor: opened.scale_factor,
        };
        let repositioned = resolve_hud_placement_target(
            Some(preserved),
            HudTargetQuery {
                server: OverlayDisplayServer::Windows,
                window_display: Some(display_150),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.5,
                live_hud_scale_factor: None,
                displays: &[display_100, display_150],
                primary_display: Some(display_100),
            },
        );
        assert_eq!(repositioned.display_id, Some(display_100.id));
        assert_eq!(repositioned.overlay_bounds, display_100.visible_bounds);
        assert!(
            (repositioned.scale_factor - 1.0).abs() < 0.001,
            "repositioning onto the 100% HUD monitor from a 150% workspace must keep 100% scale, got {}",
            repositioned.scale_factor
        );

        // HUD opened at 150% on Display A, then Display A live DPI changes to 100% while
        // workspace is on Display B (125%): live HUD scale (1.0) wins over stale 1.5 and 1.25.
        let stale_150 = HudTargetAnchor {
            display_id: Some(display_100.id),
            x11_monitor_bounds: None,
            scale_factor: 1.5,
        };
        let live_dpi_changed = resolve_hud_placement_target(
            Some(stale_150),
            HudTargetQuery {
                server: OverlayDisplayServer::Windows,
                window_display: Some(display_150),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.25,
                live_hud_scale_factor: Some(1.0),
                displays: &[display_100, display_150],
                primary_display: Some(display_100),
            },
        );
        assert_eq!(live_dpi_changed.display_id, Some(display_100.id));
        assert!(
            (live_dpi_changed.scale_factor - 1.0).abs() < 0.001,
            "live HUD window scale (1.0) must override stale anchor (1.5) and workspace (1.25), got {}",
            live_dpi_changed.scale_factor
        );

        // If the 100% monitor disconnects, fallback adopts the 150% workspace monitor scale.
        let disconnected = resolve_hud_placement_target(
            Some(preserved),
            HudTargetQuery {
                server: OverlayDisplayServer::Windows,
                window_display: Some(display_150),
                window_x11_monitor_bounds: None,
                x11_active_monitors: &[],
                window_scale_factor: 1.5,
                live_hud_scale_factor: Some(1.0),
                displays: &[display_150],
                primary_display: Some(display_150),
            },
        );
        assert_eq!(disconnected.display_id, Some(display_150.id));
        assert!((disconnected.scale_factor - 1.5).abs() < 0.001);
    }

    #[test]
    fn keyboard_palette_export_and_reopen_advance_report_status_epoch_once() -> gpui::Result<()> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("baro-gui-pal-report-epoch-{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let mut cx = gpui::TestAppContext::single();
        let mut sim = SimCollector::new(7);
        let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        for snap in sim.preseed_history(30) {
            state.push_local_snapshot(snap);
        }
        state.set_report_export_dir(dir.clone());
        let window = cx.open_window(size(px(1280.0), px(800.0)), |window, cx| {
            BaroGuiView::new(
                state,
                TelemetrySource::DemoSingle {
                    sim,
                    tick_ms: 60_000,
                    last_tick: Instant::now(),
                },
                window,
                cx,
            )
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        vcx.refresh()?;
        vcx.run_until_parked();

        let epoch_before = vcx.read_entity(&view, |gui, _| gui.report_status_epoch);
        vcx.simulate_keystrokes("ctrl-k e x p o r t space r e p o r t enter");
        let epoch_after_export = vcx.read_entity(&view, |gui, _| gui.report_status_epoch);
        let exported_files: Vec<_> = std::fs::read_dir(&dir)?.filter_map(Result::ok).collect();
        assert_eq!(
            epoch_after_export,
            epoch_before + 1,
            "keyboard palette export must advance report_status_epoch exactly once"
        );
        assert_eq!(
            exported_files.len(),
            1,
            "keyboard palette export must write exactly one report file (never double-export)"
        );

        vcx.simulate_keystrokes("escape ctrl-k r e o p e n space r e p o r t enter");
        let epoch_after_reopen = vcx.read_entity(&view, |gui, _| gui.report_status_epoch);
        assert_eq!(
            epoch_after_reopen,
            epoch_after_export + 1,
            "keyboard palette reopen must advance report_status_epoch exactly once"
        );

        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn mcp_key_normalization_preserves_workspace_c_and_x() {
        let ks = |key: &str, shift: bool, key_char: Option<&str>| gpui::Keystroke {
            modifiers: gpui::Modifiers {
                shift,
                ..gpui::Modifiers::default()
            },
            key: key.to_owned(),
            key_char: key_char.map(str::to_owned),
        };
        assert_eq!(effective_workspace_mcp_key(&ks("m", true, None)), "M");
        assert_eq!(effective_workspace_mcp_key(&ks("m", false, Some("M"))), "M");
        assert_eq!(effective_workspace_mcp_key(&ks("m", false, Some("m"))), "m");
        assert_eq!(effective_workspace_mcp_key(&ks("c", true, Some("C"))), "c");
        assert_eq!(effective_workspace_mcp_key(&ks("x", true, Some("X"))), "x");

        assert_eq!(effective_mcp_modal_key(&ks("m", true, None)), "M");
        assert_eq!(effective_mcp_modal_key(&ks("c", true, Some("C"))), "C");
        assert_eq!(effective_mcp_modal_key(&ks("c", false, Some("C"))), "C");
        assert_eq!(effective_mcp_modal_key(&ks("x", true, Some("X"))), "X");
        assert_eq!(effective_mcp_modal_key(&ks("x", false, Some("X"))), "X");
        assert_eq!(effective_mcp_modal_key(&ks("c", false, Some("c"))), "c");
        assert_eq!(effective_mcp_modal_key(&ks("x", false, Some("x"))), "x");
    }
}
