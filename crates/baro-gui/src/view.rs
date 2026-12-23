use std::cell::Cell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use baro_core::collector::Collector as _;
use baro_core::lens::{EvaluatedView, evaluate_gpu_health};
use baro_core::markers::MarkerKind;
use baro_core::sim::SimCollector;
use baro_core::types::{
    AttentionBucket, GpuMetrics, HealthState, HostId, Lens, SystemSnapshot, format_rate,
    format_uptime,
};
use baro_core::workloads::{ProcessEntry, StabilizedWorkload};
use barod::client::MultiHostManager;
use gpui::{
    BorderStyle, Bounds, ClipboardItem, Context, Corners, Div, Edges, FocusHandle, Focusable,
    FontFeatures, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, PathBuilder,
    Pixels, Render, ScrollHandle, SharedString, Stateful, Subscription, Task, Window,
    WindowAppearance, WindowBackgroundAppearance, WindowHandle, WindowId, canvas, div, point,
    prelude::*, px, quad, size, transparent_black,
};

use crate::actions::{
    CloseWindow, CycleHudCorner, CycleTrayReadout, GuiAction, ToggleHudOverlay, ToggleQuickGlance,
    WorkspaceKeyOutcome, map_workspace_key,
};
use crate::hud::{
    HudCorner, HudOpenResolution, HudOverlayConfig, HudOverlayView, OverlayBackendKind,
    OverlayClickThrough, OverlayDisplayServer, OverlayWindowPlan, build_hud_readout,
    build_overlay_window_plan, detect_display_server, in_window_hud_rect, render_hud_card,
    resolve_hud_open_outcome,
};
use crate::quick_glance::{
    QuickGlanceTarget, QuickGlanceView, QuickGlanceWindowPlan, build_quick_glance_window_plan,
};
use crate::report_modal::render_report_modal;
use crate::ribbon::{RibbonMarkerTick, RibbonSample, RibbonSnapshot, RibbonTrackData};
use crate::state::{
    ActiveGuiView, COLLAPSED_IDLE_WORKLOAD_LIMIT, GuiPeerSummary, GuiState,
    INSPECTOR_PROCESS_TREE_LIMIT, VisibleWorkloads, select_visible_workloads,
};
use crate::theme::{DensityMetrics, GuiPalette, GuiThemeMode, PlatformChrome, SystemAppearance};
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
const RAIL_AUTO_COLLAPSE_WIDTH_PX: f32 = 760.0;
const INSPECTOR_OVERLAY_WIDTH_PX: f32 = 960.0;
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

#[derive(Clone, Copy)]
struct UiFrameStyle {
    chrome: PlatformChrome,
    metrics: DensityMetrics,
    opacity: f32,
    is_fullscreen: bool,
}
pub(crate) const MONO_FONT: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(target_os = "windows") {
    "Consolas"
} else {
    "monospace"
};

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

/// Root GPUI view rendering the Baro instrument window.
pub struct BaroGuiView {
    pub state: GuiState,
    source: TelemetrySource,
    focus_handle: FocusHandle,
    ribbon_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    palette_scroll: ScrollHandle,
    report_scroll: ScrollHandle,
    hud_lifecycle: HudOverlayLifecycle,
    hud_generation: u64,
    quick_glance_lifecycle: QuickGlanceLifecycle,
    quick_glance_generation: u64,
    last_quick_glance_blur: Option<Instant>,
    main_window_id: Option<WindowId>,
    keep_alive_in_tray: bool,
    wayland_layer_shell_unsupported: bool,
    last_window_background: WindowBackgroundAppearance,
    last_app_appearance: AppAppearanceCache,
    open_main_window_cb: Option<AppCallback>,
    quit_app_cb: Option<AppCallback>,
    window_subs: Vec<Subscription>,
    _poll_task: Task<()>,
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
        state.set_system_appearance(SystemAppearance::from_window_appearance(
            cx.window_appearance(),
        ));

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
            let hud_win = this.take_hud_for_shutdown();
            let qg_win = this.take_quick_glance_for_shutdown();
            close_deferred_windows(hud_win, qg_win, cx);
        })
        .detach();

        let poll_task = match &source {
            TelemetrySource::OfflineReport => cx.spawn(async move |_, _| {}),
            TelemetrySource::LiveMulti(_) => {
                let initial_delay = compute_live_poll_delay(
                    state.history().is_empty(),
                    if window.is_window_active() {
                        LiveWindowVisibility::Active
                    } else {
                        LiveWindowVisibility::Inactive
                    },
                    false,
                );
                spawn_poll_loop(cx, initial_delay)
            }
            TelemetrySource::DemoMulti {
                tick_ms, last_tick, ..
            }
            | TelemetrySource::DemoSingle {
                tick_ms, last_tick, ..
            } => {
                let initial_delay = compute_demo_poll_delay(*tick_ms, last_tick.elapsed());
                spawn_poll_loop(cx, initial_delay)
            }
        };

        let mut view = Self {
            state,
            source,
            focus_handle,
            ribbon_bounds: Rc::new(Cell::new(None)),
            palette_scroll: ScrollHandle::new(),
            report_scroll: ScrollHandle::new(),
            hud_lifecycle: HudOverlayLifecycle::Closed,
            hud_generation: 0,
            quick_glance_lifecycle: QuickGlanceLifecycle::Closed,
            quick_glance_generation: 0,
            last_quick_glance_blur: None,
            main_window_id: None,
            keep_alive_in_tray: false,
            wayland_layer_shell_unsupported: false,
            last_window_background: init_bg,
            last_app_appearance: AppAppearanceCache::from_option(init_app_appearance),
            open_main_window_cb: None,
            quit_app_cb: None,
            window_subs: Vec::new(),
            _poll_task: poll_task,
            _window_closed_sub: window_closed_sub,
        };
        view.attach_main_window(window, cx);
        view
    }

    /// Binds activation, appearance, and focus listeners to a newly opened main workspace window.
    pub fn attach_main_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_subs.clear();
        crate::overlay_sys::configure_macos_metal_layer_memory(window);
        let _ = self.poll_sources();
        self.main_window_id = Some(gpui::Window::window_handle(window).window_id());
        self.focus_handle.focus(window, cx);
        self.state.set_window_active(window.is_window_active());
        self.last_window_background = self.state.platform_chrome().window_background;
        let next_app = self.state.desired_app_appearance();
        self.last_app_appearance = AppAppearanceCache::from_option(next_app);
        window.set_background_appearance(self.last_window_background);
        cx.set_window_appearance(next_app);
        let _ = self
            .state
            .sync_os_appearance(SystemAppearance::from_window_appearance(
                cx.window_appearance(),
            ));
        crate::overlay_sys::sync_windows_caption_appearance(
            window,
            next_app,
            self.state.system_appearance,
            self.last_window_background,
        );

        let act_sub = cx.observe_window_activation(window, |this, window, cx| {
            this.state.set_window_active(window.is_window_active());
            cx.notify();
        });
        let app_sub = cx.observe_window_appearance(window, |this, window, cx| {
            let next = SystemAppearance::from_window_appearance(window.appearance());
            let changed = this.state.sync_os_appearance(next);
            crate::overlay_sys::sync_windows_caption_appearance(
                window,
                this.state.desired_app_appearance(),
                this.state.system_appearance,
                this.state.platform_chrome().window_background,
            );
            if changed {
                cx.notify();
            }
        });
        self.window_subs.push(act_sub);
        self.window_subs.push(app_sub);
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
            cx.defer(|cx| cx.quit());
        }
    }

    /// Last window background appearance applied to the GPUI platform window.
    #[must_use]
    pub const fn active_window_background(&self) -> WindowBackgroundAppearance {
        self.last_window_background
    }

    fn sync_platform_appearance(&mut self, window: &Window, cx: &mut Context<Self>) {
        let next_bg = self.state.platform_chrome().window_background;
        if self.last_window_background != next_bg {
            window.set_background_appearance(next_bg);
            self.last_window_background = next_bg;
        }
        let next_app = self.state.desired_app_appearance();
        let next_cache = AppAppearanceCache::from_option(next_app);
        if self.last_app_appearance != next_cache {
            cx.set_window_appearance(next_app);
            self.last_app_appearance = next_cache;
        }
        if self.state.theme_mode == GuiThemeMode::Native && self.state.custom_tokens.is_none() {
            let live = SystemAppearance::from_window_appearance(cx.window_appearance());
            let _ = self.state.sync_os_appearance(live);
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
        if self.is_hud_active() {
            self.close_hud_overlay(cx);
        } else {
            self.open_hud_overlay_inner(window, cx);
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
        if self.is_quick_glance_open() {
            self.close_quick_glance(cx);
        } else {
            self.last_quick_glance_blur = None;
            self.open_quick_glance(None, window, cx);
        }
    }

    /// Opens (or re-anchors) the Quick-Glance tray popover window.
    pub fn open_quick_glance(
        &mut self,
        anchor: Option<TrayAnchorPoint>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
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
        let plan = build_quick_glance_window_plan(target);
        let main_entity = cx.entity();
        self.quick_glance_lifecycle = QuickGlanceLifecycle::Opening { generation };
        cx.notify();

        cx.spawn(async move |this, cx| {
            run_quick_glance_open_task(this, main_entity, target, plan, generation, cx).await;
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
        self.open_hud_overlay_inner(Some(window), cx);
    }

    fn open_hud_overlay_inner(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        if let Some(old_win) = self.take_hud_for_shutdown() {
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
        }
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
        let probe = match window {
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
        };
        match probe {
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

        let display = window
            .and_then(|win| win.display(cx))
            .or_else(|| cx.primary_display());
        let display_id = display.as_ref().map(|d| d.id());
        let display_bounds = display.map_or_else(
            || Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0))),
            |d| d.visible_bounds(),
        );
        let overlay_bounds = if server == OverlayDisplayServer::X11
            && let Some(win) = window
        {
            crate::overlay_sys::resolve_x11_monitor_bounds(win).unwrap_or(display_bounds)
        } else {
            display_bounds
        };
        let corner = self.state.hud_corner;
        let Some(plan) = build_overlay_window_plan(server, corner, overlay_bounds, display_id)
        else {
            self.open_hud_in_window(cx);
            return;
        };
        let target_scale = window.map_or(1.0, |win| win.scale_factor().max(0.1));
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
        if let Some(old_win) = self.take_hud_for_shutdown() {
            cx.defer(move |cx| {
                let _ = old_win.update(cx, |_, win, _| win.remove_window());
            });
        }
        self.hud_lifecycle = HudOverlayLifecycle::InWindow;
        if self.main_window_id.is_none() {
            self.request_open_main_window(cx);
        }
        cx.notify();
    }

    /// Cycles the Gaming HUD corner and re-anchors an active detached HUD from global menus or the main window.
    pub fn cycle_hud_corner_from_app(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        self.state.apply_action(GuiAction::CycleHudCorner);
        if self.is_hud_active() && !self.is_hud_in_window() {
            self.open_hud_overlay_inner(window, cx);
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
            self.quick_glance_lifecycle = QuickGlanceLifecycle::Closed;
            cx.notify();
        }
    }

    fn take_hud_for_shutdown(&mut self) -> Option<WindowHandle<HudOverlayView>> {
        self.hud_generation = self.hud_generation.wrapping_add(1);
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
            self.hud_lifecycle = HudOverlayLifecycle::Closed;
            cx.notify();
        }
    }

    fn reanchor_hud_after_corner_change(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.is_hud_active() && !self.is_hud_in_window() {
            self.open_hud_overlay(window, cx);
        }
    }

    fn dispatch_gui_action(&mut self, action: GuiAction, window: &Window, cx: &mut Context<Self>) {
        match action {
            GuiAction::ToggleHudOverlay => self.toggle_hud_overlay(window, cx),
            GuiAction::ToggleQuickGlance => self.toggle_quick_glance(Some(window), cx),
            GuiAction::CycleHudCorner => {
                self.state.apply_action(GuiAction::CycleHudCorner);
                self.reanchor_hud_after_corner_change(window, cx);
                cx.notify();
            }
            GuiAction::ToggleTheme | GuiAction::SetTheme(_) => {
                self.state.apply_action(action);
                self.sync_platform_appearance(window, cx);
                cx.notify();
            }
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

    pub(crate) fn open_report_modal(&mut self) {
        self.state.open_report_preview();
        self.report_scroll = ScrollHandle::new();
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
    }

    pub(crate) fn export_report_local(&mut self) {
        self.state.apply_action(GuiAction::ExportReport);
    }

    pub(crate) fn reopen_saved_report(&mut self) {
        self.state.apply_action(GuiAction::ReopenReport);
        self.report_scroll = ScrollHandle::new();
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
            TelemetrySource::OfflineReport => Duration::from_secs(3_600),
        }
    }

    fn poll_sources(&mut self) -> bool {
        let mut changed = false;
        match &mut self.source {
            TelemetrySource::LiveMulti(manager) => {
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
            TelemetrySource::OfflineReport => {}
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

    fn handle_key_down(&mut self, event: &KeyDownEvent, window: &Window, cx: &mut Context<Self>) {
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
            return;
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
        match map_workspace_key(ks.key.as_str(), has_shortcut_modifier, event.is_held) {
            WorkspaceKeyOutcome::Ignore => return,
            WorkspaceKeyOutcome::Action(action) => self.dispatch_gui_action(action, window, cx),
            WorkspaceKeyOutcome::StepScrub(delta) => self.state.step_scrub(delta),
            WorkspaceKeyOutcome::MoveWorkload(delta) => self.state.move_workload_selection(delta),
            WorkspaceKeyOutcome::ToggleInspector => self.state.toggle_inspector(),
            WorkspaceKeyOutcome::CycleHost => self.state.cycle_host(),
            WorkspaceKeyOutcome::Escape => {
                if self.state.inspector_open {
                    self.state.apply_action(GuiAction::CloseInspector);
                } else if self.state.is_scrubbed() {
                    self.state.return_to_live();
                } else {
                    return;
                }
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
            "enter" if !event.is_held => {
                let executed = self.state.execute_selected_palette_command();
                self.reset_palette_scroll();
                match executed {
                    Some(GuiAction::ToggleHudOverlay) => self.toggle_hud_overlay(window, cx),
                    Some(GuiAction::ToggleQuickGlance) => {
                        self.toggle_quick_glance(Some(window), cx);
                    }
                    Some(GuiAction::CycleHudCorner) => {
                        self.reanchor_hud_after_corner_change(window, cx);
                    }
                    Some(GuiAction::ToggleTheme | GuiAction::SetTheme(_)) => {
                        self.sync_platform_appearance(window, cx);
                    }
                    Some(GuiAction::CopyReportJson) => self.copy_report_json(cx),
                    Some(GuiAction::CopyReportSummary) => self.copy_report_summary(cx),
                    Some(GuiAction::OpenReportPreview | GuiAction::ReopenReport) => {
                        self.report_scroll = ScrollHandle::new();
                    }
                    _ => {}
                }
            }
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
    fn frame_style(&self, peers: &[GuiPeerSummary], window: &Window) -> UiFrameStyle {
        UiFrameStyle {
            chrome: self.state.platform_chrome(),
            metrics: self.state.density.metrics(),
            opacity: self.state.effective_opacity_for(peers),
            is_fullscreen: window.is_fullscreen(),
        }
    }
}

impl BaroGuiView {
    fn render_workspace_shell(
        &mut self,
        pal: &GuiPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let peers = self.state.peer_summaries();
        let style = self.frame_style(&peers, window);
        let viewport_w = window.viewport_size().width / px(1.0);
        let rail_auto_collapsed = viewport_w < RAIL_AUTO_COLLAPSE_WIDTH_PX;
        let filtered_palette = self
            .state
            .sync_rail_viewport_and_palette(rail_auto_collapsed, &peers);
        let hide_rail = self.state.rail_collapsed || rail_auto_collapsed;
        let inspector_w = style
            .metrics
            .inspector_width_px
            .min((viewport_w - 24.0).max(220.0));

        let view = self.state.active_view();
        let hud_active = self.is_hud_active();
        let toolbar = self.render_toolbar(&view, pal, style, hud_active, cx);
        let rail = (!hide_rail).then(|| self.render_left_rail(&view, &peers, pal, style, cx));
        let workspace = self.render_workspace(&view, pal, style, cx);
        let inspector_overlay = viewport_w < INSPECTOR_OVERLAY_WIDTH_PX;
        let inspector = self
            .state
            .inspector_open
            .then(|| Self::render_inspector(&view, pal, inspector_w, inspector_overlay, style, cx));
        let (inline_inspector, overlay_inspector) = if inspector_overlay {
            (None, inspector)
        } else {
            (inspector, None)
        };

        let in_window_hud = self
            .is_hud_in_window()
            .then(|| self.render_in_window_hud(&view, pal, style.chrome, window));

        let mut content = div()
            .relative()
            .flex_1()
            .size_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(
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
                    .children(overlay_inspector),
            );

        if self.state.palette_open {
            content = content.child(Self::render_palette_modal(
                pal,
                style.chrome,
                &self.state.palette_query,
                self.state.palette_selected,
                &filtered_palette,
                &self.palette_scroll,
                cx,
            ));
        }

        if self.state.is_report_modal_open() && !self.state.palette_open {
            content = content.child(render_report_modal(
                self.state.report_preview(),
                self.state.is_report_reopened(),
                self.state.report_status.as_deref(),
                pal,
                style.chrome,
                &self.report_scroll,
                cx,
            ));
        }

        content
    }
}

impl Render for BaroGuiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = self.state.resolved_palette();
        let content = self.render_workspace_shell(&pal, window, cx);

        div()
            .id("baro-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(pal.bg_window)
            .text_color(pal.text_primary)
            .font_features(tabular_features())
            .track_focus(&self.focus_handle)
            .on_action::<CloseWindow>(cx.listener(|this, _, window, cx| {
                if !this.keep_alive_in_tray {
                    this.close_hud_overlay(cx);
                    this.close_quick_glance(cx);
                }
                window.remove_window();
            }))
            .on_action::<ToggleHudOverlay>(cx.listener(|this, _, window, cx| {
                this.toggle_hud_overlay(window, cx);
            }))
            .on_action::<ToggleQuickGlance>(cx.listener(|this, _, window, cx| {
                this.toggle_quick_glance(Some(window), cx);
            }))
            .on_action::<CycleTrayReadout>(cx.listener(|this, _, window, cx| {
                this.dispatch_gui_action(GuiAction::CycleTrayReadout, window, cx);
            }))
            .on_action::<CycleHudCorner>(cx.listener(|this, _, window, cx| {
                this.dispatch_gui_action(GuiAction::CycleHudCorner, window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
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

    fn render_toolbar(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        hud_active: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let chrome = style.chrome;
        let density_label = self.state.density.label();
        let theme_label = self.state.toolbar_theme_label();
        let health = view
            .evaluated
            .as_ref()
            .map_or(HealthState::Healthy, |ev| ev.health);

        let rail_auto_collapsed = self.state.is_rail_auto_collapsed();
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
            left = left.child(toolbar_btn(
                "toggle-rail-btn",
                "Rail b",
                false,
                pal,
                chrome.control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.state.apply_action(GuiAction::ToggleRail);
                    cx.notify();
                }),
            ));
        }

        // AppKit handles dragging natively in the transparent titlebar band when `app_owns_titlebar_drag` is false.
        let title_drag = div()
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
                    .whitespace_nowrap()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("baro"),
            )
            .child(
                div()
                    .min_w(px(0.0))
                    .truncate()
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(format!(
                        "{}  ({})",
                        view.host_label,
                        format_peer_status(view.peer_status)
                    )),
            );

        div()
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
                    .child(Self::render_toolbar_actions(
                        health,
                        pal,
                        chrome.control_radius_px,
                        (density_label, theme_label),
                        hud_active,
                        self.state.is_report_modal_open(),
                        cx,
                    )),
            )
    }

    fn render_toolbar_actions(
        health: HealthState,
        pal: &GuiPalette,
        control_radius_px: f32,
        labels: (&'static str, &'static str),
        hud_active: bool,
        report_open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let (density_label, theme_label) = labels;
        let status_col = pal.status_color(health);
        let palette_shortcut = if cfg!(target_os = "macos") {
            "Cmd+K"
        } else {
            "Ctrl+K"
        };

        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .px_2()
                    .py(px(3.0))
                    .rounded(px(control_radius_px))
                    .border_1()
                    .border_color(pal.border_hairline)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .child(dot_badge(status_col))
                    .child(health.label()),
            )
            .child(toolbar_btn(
                "toggle-density-btn",
                density_label,
                false,
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.state.apply_action(GuiAction::ToggleDensity);
                    cx.notify();
                }),
            ))
            .child(toolbar_btn(
                "toggle-theme-btn",
                theme_label,
                false,
                pal,
                control_radius_px,
                cx.listener(|this, _, window, cx| {
                    this.dispatch_gui_action(GuiAction::ToggleTheme, window, cx);
                }),
            ))
            .child(toolbar_btn(
                "toggle-hud-btn",
                "HUD",
                hud_active,
                pal,
                control_radius_px,
                cx.listener(|this, _, window, cx| {
                    this.toggle_hud_overlay(window, cx);
                }),
            ))
            .child(toolbar_btn(
                "open-report-btn",
                "Report",
                report_open,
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
            .child(toolbar_btn(
                "open-palette-btn",
                &format!("Commands  {palette_shortcut}"),
                false,
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.toggle_palette_view();
                    cx.notify();
                }),
            ))
    }

    fn render_left_rail(
        &self,
        view: &ActiveGuiView<'_>,
        peers: &[GuiPeerSummary],
        pal: &GuiPalette,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let active_idx = self.state.active_host_index();
        let active_lens = self.state.lens;
        let resolved_lens = view
            .evaluated
            .as_ref()
            .map_or(active_lens, |ev| ev.effective_lens);
        let retained_frames = self.state.history().len();
        let capacity = self.state.history().capacity();

        let mut host_col = div().flex().flex_col().gap_0p5();
        for peer in peers {
            host_col = host_col.child(Self::render_rail_host_row(
                peer,
                peer.host_idx == active_idx,
                pal,
                style.chrome,
                cx,
            ));
        }

        let mut lens_col = div().flex().flex_col().gap_0p5();
        for (idx, (lens, key_label)) in [
            (Lens::Auto, "1"),
            (Lens::Agents, "2"),
            (Lens::MlCompute, "3"),
            (Lens::Gaming, "4"),
        ]
        .into_iter()
        .enumerate()
        {
            lens_col = lens_col.child(Self::render_rail_lens_row(
                (idx, lens, key_label),
                active_lens,
                resolved_lens,
                pal,
                style.chrome,
                cx,
            ));
        }

        div()
            .debug_selector(|| String::from("baro-left-rail"))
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
                    .flex()
                    .flex_col()
                    .justify_between()
                    .opacity(style.opacity)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(section_heading("Hosts", pal))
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
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(pal.border_hairline)
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(mono_text(
                                &format!("Ring {retained_frames}/{capacity} frames"),
                                pal.text_muted,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .child("Space pause  Enter inspect  r report"),
                            ),
                    ),
            )
    }

    fn render_rail_host_row(
        peer: &GuiPeerSummary,
        is_active: bool,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let host_idx = peer.host_idx;
        let watts_label = peer
            .total_power_w
            .map_or_else(|| String::from("--"), |w| format!("{:.0}W", w.value()));
        let row_bg = if is_active {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        };

        div()
            .id(SharedString::from(format!("rail-host-{host_idx}")))
            .relative()
            .px_2()
            .py(px(6.0))
            .rounded(px(chrome.row_radius_px))
            .bg(row_bg)
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.select_host(host_idx);
                cx.notify();
            }))
            .when(chrome.fluent_active_indicator && is_active, |el| {
                el.child(fluent_active_pill(pal.accent, "baro-fluent-active-host"))
            })
            .child(
                div()
                    .debug_selector(move || format!("baro-rail-host-content-{host_idx}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.0))
                    .child(dot_badge(pal.status_color(peer.health)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .truncate()
                                    .child(peer.label.as_str().to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_muted)
                                    .truncate()
                                    .child(format_peer_status(&peer.status)),
                            ),
                    ),
            )
            .child(mono_text(&watts_label, pal.text_secondary))
    }

    fn render_rail_lens_row(
        spec: (usize, Lens, &'static str),
        active_lens: Lens,
        resolved_lens: Lens,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (idx, lens, key_label) = spec;
        let selected = active_lens == lens;
        let auto_target = active_lens == Lens::Auto && resolved_lens == lens && lens != Lens::Auto;
        let row_bg = if selected {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        };

        div()
            .id(SharedString::from(format!("rail-lens-{idx}")))
            .relative()
            .px_2()
            .py(px(5.0))
            .rounded(px(chrome.row_radius_px))
            .bg(row_bg)
            .hover(|s| s.bg(pal.bg_hover))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.set_lens(lens);
                cx.notify();
            }))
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
                    .child(
                        div()
                            .px_1()
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(pal.border_hairline)
                            .font_family(MONO_FONT)
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(key_label),
                    )
                    .child(div().text_xs().child(lens.label())),
            )
            .when(auto_target, |el| {
                el.child(div().text_xs().text_color(pal.accent_text).child("Active"))
            })
    }

    fn render_workspace(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let pad_x = px(style.metrics.section_pad_x);
        let pad_y = px(style.metrics.section_pad_y);

        let mut col = div()
            .id("workspace-scroll")
            .flex_1()
            .flex()
            .flex_col()
            .min_w(px(0.0))
            .overflow_y_scroll()
            .opacity(style.opacity)
            .child(self.render_host_header(view, pal, pad_x, pad_y));

        if let Some(err) = view.last_poll_error {
            col = col.child(
                div()
                    .px(pad_x)
                    .py_1p5()
                    .bg(pal.pressure_bg)
                    .border_b_1()
                    .border_color(pal.border_hairline)
                    .text_xs()
                    .text_color(pal.pressure)
                    .child(format!("Peer status: {err}")),
            );
        }

        if let Some(ev) = &view.evaluated
            && let Some(anomaly) = &ev.anomaly
        {
            col = col.child(Self::render_anomaly_banner(
                anomaly.state,
                &anomaly.title,
                &anomaly.detail,
                &view.ribbon.offset_label,
                pal,
                pad_x,
            ));
        }

        col = col.child(self.render_ribbon_section(view, pal, style, cx));

        if let (Some(snap), Some(ev)) = (view.snapshot, view.evaluated.as_ref()) {
            col = col
                .child(render_subsystems_section(snap, ev, pal, style.metrics))
                .child(self.render_workloads_section(view, ev, pal, style.metrics, cx));
        } else {
            col = col.child(
                div()
                    .px(pad_x)
                    .py_6()
                    .text_sm()
                    .text_color(pal.text_secondary)
                    .child(format!(
                        "Waiting for telemetry from {} ({})...",
                        view.host_label,
                        format_peer_status(view.peer_status)
                    )),
            );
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

    fn render_host_header(
        &self,
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        pad_x: Pixels,
        pad_y: Pixels,
    ) -> Div {
        let (hw, uptime) = view.snapshot.map_or_else(
            || (String::from("Collecting metadata"), String::from("--")),
            |s| {
                (
                    format!("{}  {}", s.host.os_name, s.host.hardware_summary),
                    format_uptime(s.host.uptime_secs),
                )
            },
        );
        let watts = view
            .evaluated
            .as_ref()
            .and_then(|ev| ev.total_power_w)
            .map_or_else(|| String::from("--"), |w| format!("{:.0}W", w.value()));
        let lens_desc = view.evaluated.as_ref().map_or_else(
            || String::from(self.state.lens.label()),
            |ev| {
                if self.state.lens == Lens::Auto {
                    format!("Auto ({})", ev.effective_lens.label())
                } else {
                    String::from(ev.effective_lens.label())
                }
            },
        );

        div()
            .px(pad_x)
            .py(pad_y)
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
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
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(view.host_label.to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_secondary)
                                    .truncate()
                                    .child(hw),
                            ),
                    )
                    .child(div().text_xs().text_color(pal.text_muted).child(lens_desc)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(mono_text(&uptime, pal.text_secondary))
                    .child(mono_text(&watts, pal.text_primary)),
            )
    }

    fn render_anomaly_banner(
        state: HealthState,
        title: &str,
        detail: &str,
        offset_label: &str,
        pal: &GuiPalette,
        pad_x: Pixels,
    ) -> Div {
        let accent = pal.status_color(state);
        let bg = if state == HealthState::Stalled {
            pal.stall_bg
        } else {
            pal.pressure_bg
        };

        div()
            .bg(bg)
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_stretch()
            .child(div().w(px(3.0)).bg(accent))
            .child(
                div()
                    .flex_1()
                    .px(pad_x)
                    .py_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(accent)
                                    .child(title.to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_primary)
                                    .child(detail.to_string()),
                            ),
                    )
                    .child(mono_text(offset_label, pal.text_secondary)),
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

        let mut tracks_box = div()
            .id("ribbon-tracks-hit")
            .flex()
            .flex_col()
            .gap_1()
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
        for (idx, track) in ribbon.tracks.iter().enumerate() {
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
            .px(pad_x)
            .py(pad_y)
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_col()
            .gap_2()
            .child(Self::render_ribbon_header(
                ribbon,
                has_spike,
                pal,
                style.chrome.control_radius_px,
                cx,
            ))
            .child(tracks_box)
    }

    fn render_ribbon_header(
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
                    .child(section_heading("Pressure ribbon", pal))
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .child("Drag timeline to scrub history"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .px_2()
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(if ribbon.is_live {
                                pal.bg_hover
                            } else {
                                pal.accent_soft
                            })
                            .font_family(MONO_FONT)
                            .text_xs()
                            .text_color(if ribbon.is_live {
                                pal.text_secondary
                            } else {
                                pal.accent_text
                            })
                            .child(ribbon.offset_label.clone()),
                    )
                    .when(has_spike, |el| {
                        el.child(toolbar_btn(
                            "jump-spike-btn",
                            "Peak spike",
                            false,
                            pal,
                            control_radius_px,
                            cx.listener(|this, _, _, cx| {
                                this.state.jump_to_peak_spike();
                                cx.notify();
                            }),
                        ))
                    })
                    .child(toolbar_btn(
                        "pause-ribbon-btn",
                        if ribbon.is_live { "Pause" } else { "Live" },
                        false,
                        pal,
                        control_radius_px,
                        cx.listener(|this, _, _, cx| {
                            this.state.toggle_pause();
                            cx.notify();
                        }),
                    )),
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
        let is_primary = track_idx == 0;
        let shared_bounds = if is_primary {
            Some(Rc::clone(&self.ribbon_bounds))
        } else {
            None
        };
        let state_color = if track.state == HealthState::Healthy {
            pal.text_primary
        } else {
            pal.status_color(track.state)
        };
        let note_color = if track.state == HealthState::Healthy {
            pal.text_muted
        } else {
            pal.status_color(track.state)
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
                    .w(px(54.0))
                    .flex_shrink_0()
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
                                    &pal_copy,
                                    window,
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .w(px(152.0))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(mono_text(&track.readout, state_color))
                    .child(mono_text(&track.note, note_color)),
            )
    }

    fn render_workloads_section(
        &self,
        view: &ActiveGuiView<'_>,
        ev: &EvaluatedView,
        pal: &GuiPalette,
        metrics: DensityMetrics,
        cx: &mut Context<Self>,
    ) -> Div {
        let pad_x = px(metrics.section_pad_x);
        let pad_y = px(metrics.section_pad_y);
        let frozen = self.state.stabilizer.is_hover_frozen();
        let selected_id = self.state.selected_workload_id.as_deref();
        let extra_header = ev.extra_col.header();

        let mut list = div()
            .id("workloads-hover-region")
            .debug_selector(|| String::from("baro-workloads-hover"))
            .flex()
            .flex_col()
            .on_hover(cx.listener(|this, &hovered, _, cx| {
                this.state.set_hover_frozen(hovered);
                cx.notify();
            }));

        let visible =
            select_visible_workloads(view.workloads, selected_id, self.state.show_all_idle());
        let mut row_idx = 0_usize;
        for (bucket, group_items) in [
            (AttentionBucket::Pressured, visible.pressured.as_slice()),
            (AttentionBucket::Active, visible.active.as_slice()),
            (AttentionBucket::Idle, visible.idle.as_slice()),
        ] {
            if group_items.is_empty() {
                continue;
            }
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
                .pt_2()
                .pb_1()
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
            list = list.child(bucket_header);

            for item in group_items {
                let is_sel = selected_id == Some(item.group.id.as_str());
                list = list.child(Self::render_workload_row(
                    row_idx, item, is_sel, ev, pal, metrics, cx,
                ));
                row_idx += 1;
            }

            if bucket == AttentionBucket::Idle {
                list = Self::append_idle_bucket_controls(list, &visible, pal, metrics, cx);
            }
        }

        let aged_partial = view
            .snapshot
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
                pal,
                pad_x,
            ))
            .child(list)
    }

    fn append_idle_bucket_controls(
        mut list: Stateful<Div>,
        visible: &VisibleWorkloads<'_>,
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
                    "Show {} more idle ({} total)",
                    visible.expandable_idle, visible.total_idle
                )
            } else {
                let unit = if visible.expandable_idle == 1 {
                    "workload"
                } else {
                    "workloads"
                };
                format!("Show {} more idle {unit}", visible.expandable_idle)
            };
            list = list.child(
                div()
                    .id("workloads-toggle-idle")
                    .debug_selector(|| String::from("baro-workloads-toggle-idle"))
                    .h(px(metrics.row_height_px))
                    .px(pad_x)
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
                    .child(toggle_label),
            );
        } else if visible.show_all_idle && visible.total_idle > COLLAPSED_IDLE_WORKLOAD_LIMIT {
            list = list.child(
                div()
                    .id("workloads-toggle-idle")
                    .debug_selector(|| String::from("baro-workloads-toggle-idle"))
                    .h(px(metrics.row_height_px))
                    .px(pad_x)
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
                    .child("Show fewer idle workloads"),
            );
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
        pal: &GuiPalette,
        pad_x: Pixels,
    ) -> Div {
        let mut title_group = div()
            .flex()
            .flex_row()
            .items_baseline()
            .gap_2()
            .child(section_heading("Workloads", pal))
            .child(
                div()
                    .text_xs()
                    .text_color(if frozen {
                        pal.accent_text
                    } else {
                        pal.text_muted
                    })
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
                    .child(format!("Aged: top {kept} procs ({omitted} omitted)")),
            );
        }

        div()
            .px(pad_x)
            .pb_2()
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
                    .child(fixed_mono_cell("CPU", 56.0, pal.text_muted))
                    .child(fixed_mono_cell("Memory", 64.0, pal.text_muted))
                    .child(fixed_mono_cell(extra_header, 68.0, pal.text_muted)),
            )
    }

    fn render_workload_row(
        row_idx: usize,
        item: &StabilizedWorkload,
        is_sel: bool,
        ev: &EvaluatedView,
        pal: &GuiPalette,
        metrics: DensityMetrics,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let pad_x = px(metrics.section_pad_x);
        let row_id = item.group.id.clone();
        let extra_val = match ev.extra_col {
            baro_core::lens::ExtraWorkloadColumn::Vram => item.group.vram.format_compact(),
            baro_core::lens::ExtraWorkloadColumn::Io
            | baro_core::lens::ExtraWorkloadColumn::Footprint => {
                format_rate(item.group.io_bytes_per_sec)
            }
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

        div()
            .id(SharedString::from(format!("wl-row-{row_id}")))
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
                            .truncate()
                            .child(item.group.label.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .truncate()
                            .child(item.group.directory.clone()),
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
                        56.0,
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

    fn render_inspector(
        view: &ActiveGuiView<'_>,
        pal: &GuiPalette,
        width_px: f32,
        overlay: bool,
        style: UiFrameStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(selected) = view.selected_workload else {
            return div();
        };

        let container = if overlay {
            div()
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .w(px(width_px))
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
            div().w(px(width_px)).flex_shrink_0()
        };

        container
            .debug_selector(|| String::from("baro-inspector"))
            .flex()
            .flex_col()
            .bg(pal.bg_rail)
            .border_l_1()
            .border_color(pal.border_hairline)
            .p_3()
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .opacity(style.opacity)
                    .child(Self::render_inspector_header(
                        selected,
                        pal,
                        style.chrome.control_radius_px,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .pb_2()
                            .border_b_1()
                            .border_color(pal.border_hairline)
                            .child(mono_text(
                                &format!("{} procs", selected.group.proc_count),
                                pal.text_secondary,
                            ))
                            .child(mono_text(
                                &format!("{:.0}% CPU", selected.group.cpu_pct.value()),
                                pal.text_primary,
                            ))
                            .child(mono_text(
                                &selected.group.rss.format_compact(),
                                pal.text_primary,
                            )),
                    )
                    .child(section_heading("Process tree", pal))
                    .child(Self::render_inspector_process_tree(
                        &selected.group.members,
                        pal,
                    )),
            )
    }

    fn render_inspector_header(
        selected: &StabilizedWorkload,
        pal: &GuiPalette,
        control_radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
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
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .truncate()
                            .child(selected.group.label.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .truncate()
                            .child(selected.group.directory.clone()),
                    ),
            )
            .child(toolbar_btn(
                "close-inspector-btn",
                "Close",
                false,
                pal,
                control_radius_px,
                cx.listener(|this, _, _, cx| {
                    this.state.apply_action(GuiAction::CloseInspector);
                    cx.notify();
                }),
            ))
    }

    fn render_inspector_process_tree(members: &[ProcessEntry], pal: &GuiPalette) -> Stateful<Div> {
        let mut tree_list = div()
            .id("inspector-tree-scroll")
            .flex_1()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .gap_1();

        for proc_item in members.iter().take(INSPECTOR_PROCESS_TREE_LIMIT) {
            tree_list = tree_list.child(
                div()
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
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .truncate()
                                    .child(format!("{}  {}", proc_item.pid.get(), proc_item.name)),
                            )
                            .child(mono_text(
                                &format!(
                                    "{:.0}%  {}",
                                    proc_item.cpu_pct.value(),
                                    proc_item.rss.format_compact()
                                ),
                                pal.text_secondary,
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_muted)
                            .truncate()
                            .child(proc_item.cmdline.as_ref().to_string()),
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
            tree_list = tree_list.child(
                div()
                    .debug_selector(|| String::from("baro-inspector-tree-overflow"))
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .child(format!("and {hidden_procs} more {unit}")),
            );
        }

        tree_list
    }

    fn render_palette_modal(
        pal: &GuiPalette,
        chrome: PlatformChrome,
        query: &str,
        selected_idx: usize,
        commands: &[crate::actions::CommandEntry],
        scroll_handle: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut items_col = div()
            .id("palette-items-scroll")
            .track_scroll(scroll_handle)
            .max_h(px(320.0))
            .overflow_y_scroll()
            .p_1p5()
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
                    .child("No matching commands"),
            );
        } else {
            for (idx, cmd) in commands.iter().enumerate() {
                items_col = items_col.child(Self::render_palette_row(
                    idx,
                    cmd,
                    idx == selected_idx,
                    pal,
                    chrome.row_radius_px,
                    cx,
                ));
            }
        }

        let (input_text, input_color) = if query.is_empty() {
            (
                String::from("Type to filter hosts, lenses, timeline, or appearance..."),
                pal.text_muted,
            )
        } else {
            (query.to_string(), pal.text_primary)
        };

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
            .pt(px(88.0))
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
                    .debug_selector(|| String::from("baro-palette-dialog"))
                    .w_full()
                    .max_w(px(520.0))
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
                        &input_text,
                        input_color,
                        pal,
                        chrome.control_radius_px,
                        cx,
                    ))
                    .child(items_col),
            )
    }

    fn render_palette_header(
        input_text: &str,
        input_color: Hsla,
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
                    .text_color(input_color)
                    .child(input_text.to_string()),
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
                this.close_palette_view();
                if !matches!(
                    action,
                    GuiAction::OpenReportPreview
                        | GuiAction::CloseReportPreview
                        | GuiAction::CopyReportJson
                        | GuiAction::CopyReportSummary
                        | GuiAction::ExportReport
                        | GuiAction::ReopenReport
                ) {
                    this.state.close_report_preview();
                }
                this.dispatch_gui_action(action, window, cx);
                cx.notify();
            }))
            .child(div().text_xs().child(cmd.label.clone()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(mono_text(cmd.group, pal.text_muted))
                    .when(!cmd.shortcut.is_empty(), |el| {
                        el.child(mono_text(cmd.shortcut, pal.text_secondary))
                    }),
            )
    }
}

/// Precomputed subsystem utilization bar row exposed for testing.
#[derive(Debug, Clone, PartialEq)]
pub struct SubsystemRowView {
    pub label: String,
    pub primary: String,
    pub pct: f32,
    pub state: HealthState,
    pub context: String,
}

fn render_subsystems_section(
    snap: &SystemSnapshot,
    ev: &EvaluatedView,
    pal: &GuiPalette,
    metrics: DensityMetrics,
) -> Div {
    let pad_x = px(metrics.section_pad_x);
    let pad_y = px(metrics.section_pad_y);
    let rows = build_subsystem_rows(snap, ev);

    let mut container = div()
        .px(pad_x)
        .py(pad_y)
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_1()
        .child(section_heading("Subsystems", pal));

    for (idx, row) in rows.into_iter().enumerate() {
        let fill_color = if row.state == HealthState::Healthy {
            pal.accent
        } else {
            pal.status_color(row.state)
        };
        let ratio = (row.pct / 100.0).clamp(0.0, 1.0);
        let track_empty = pal.track_empty;

        container = container.child(
            div()
                .id(SharedString::from(format!("subsys-row-{idx}")))
                .h(px(metrics.row_height_px))
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .w(px(76.0))
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(pal.text_secondary)
                        .child(row.label),
                )
                .child(
                    div().w(px(136.0)).h(px(8.0)).child(
                        canvas(
                            |bounds, _, _| bounds,
                            move |bounds, _, window, _| {
                                paint_bullet_bar(bounds, ratio, track_empty, fill_color, window);
                            },
                        )
                        .size_full(),
                    ),
                )
                .child(fixed_mono_cell(&row.primary, 58.0, pal.text_primary))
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
                        .truncate()
                        .child(row.context),
                ),
        );
    }

    container
}

/// Builds subsystem utilization bar view models for one snapshot.
#[must_use]
pub fn build_subsystem_rows(snap: &SystemSnapshot, ev: &EvaluatedView) -> Vec<SubsystemRowView> {
    let mut rows = Vec::with_capacity(6);
    if ev.effective_lens == Lens::Gaming
        && let Some(fm) = &snap.frame
    {
        let ft = fm.frametime_ms.value();
        let gpu_b = fm.gpu_busy_ms.value();
        let low = fm.one_pct_low_fps.value();
        rows.push(SubsystemRowView {
            label: String::from("Frametime"),
            primary: format!("{ft:.1}ms"),
            pct: ((ft / 24.0) * 100.0).clamp(0.0, 100.0),
            state: ev.subsystems.gpu,
            context: format!(
                "1% low {low:.0} fps  GPU busy {gpu_b:.1}ms  {}",
                fm.target_name
            ),
        });
    }

    rows.push(build_cpu_subsystem_row(snap, ev.subsystems.cpu));
    rows.push(SubsystemRowView {
        label: String::from("Memory"),
        primary: format!("{:.0}%", snap.memory.used_pct.value()),
        pct: snap.memory.used_pct.value(),
        state: ev.subsystems.memory,
        context: format!(
            "Avail {} / {}  press {:.0}%",
            snap.memory.available.format_compact(),
            snap.memory.total.format_compact(),
            snap.memory.pressure_pct.value()
        ),
    });

    for (idx, gpu) in snap.gpus.iter().enumerate() {
        rows.push(build_gpu_subsystem_row(
            idx,
            snap.gpus.len(),
            gpu,
            evaluate_gpu_health(snap, gpu),
        ));
    }

    rows.push(SubsystemRowView {
        label: String::from("Storage"),
        primary: format!("{:.0}%", snap.storage.busy_pct.value()),
        pct: snap.storage.busy_pct.value(),
        state: ev.subsystems.storage,
        context: format!(
            "R {}  W {}  {:.1}ms wait",
            format_rate(snap.storage.read_bytes_per_sec),
            format_rate(snap.storage.write_bytes_per_sec),
            snap.storage.await_ms.value()
        ),
    });

    rows.push(build_network_subsystem_row(snap, ev.subsystems.network));
    rows
}

fn build_cpu_subsystem_row(snap: &SystemSnapshot, state: HealthState) -> SubsystemRowView {
    let mut parts = vec![
        format!("{} cores", snap.cpu.per_core_pct.len()),
        format!("q{}", snap.cpu.run_queue_len),
    ];
    if let Some(temp) = snap.cpu.temp_c {
        parts.push(format!("{:.0}C", temp.value()));
    }
    if let Some(power) = snap.cpu.power_w {
        parts.push(format!("{:.0}W", power.value()));
    }
    SubsystemRowView {
        label: String::from("CPU"),
        primary: format!("{:.0}%", snap.cpu.total_pct.value()),
        pct: snap.cpu.total_pct.value(),
        state,
        context: parts.join("  "),
    }
}

fn build_network_subsystem_row(snap: &SystemSnapshot, state: HealthState) -> SubsystemRowView {
    const ONE_GBPS_BYTES: f32 = 125_000_000.0;
    let total_bps = snap
        .network
        .recv_bytes_per_sec
        .saturating_add(snap.network.send_bytes_per_sec);
    let pct = if total_bps == 0 {
        0.0
    } else {
        ((total_bps as f32 / ONE_GBPS_BYTES) * 100.0).clamp(2.0, 100.0)
    };
    let mut context = format!(
        "Rx {}  Tx {}  {} drops",
        format_rate(snap.network.recv_bytes_per_sec),
        format_rate(snap.network.send_bytes_per_sec),
        snap.network.drops_per_sec
    );
    if snap.network.errs_per_sec > 0 {
        let _ = write!(context, "  {} errs", snap.network.errs_per_sec);
    }
    SubsystemRowView {
        label: String::from("Network"),
        primary: format_rate(snap.network.recv_bytes_per_sec),
        pct,
        state,
        context,
    }
}

fn build_gpu_subsystem_row(
    idx: usize,
    gpu_count: usize,
    gpu: &GpuMetrics,
    gpu_state: HealthState,
) -> SubsystemRowView {
    let label = if gpu_count > 1 {
        format!("GPU {idx}")
    } else {
        String::from("GPU")
    };
    let watts = gpu
        .power_w
        .map_or_else(String::new, |w| format!("{:.0}W  ", w.value()));
    let temp = gpu
        .junction_temp_c
        .or(gpu.temp_c)
        .map_or_else(String::new, |t| format!("{:.0}C", t.value()));
    SubsystemRowView {
        label,
        primary: format!("{:.0}%", gpu.busy_pct.value()),
        pct: gpu.busy_pct.value(),
        state: gpu_state,
        context: format!(
            "{}  VRAM {}/{}  {watts}{temp}",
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

    if let Some(only) = samples.first().filter(|_| samples.len() == 1) {
        let dot_col = if only.state == HealthState::Healthy {
            pal.accent
        } else {
            pal.status_color(only.state)
        };
        let dot_x = bounds.origin.x + px((w - 3.0).max(0.0));
        let dot_y = bounds.origin.y + px(((h - 2.0) - only.norm * (h - 4.0) - 1.5).max(0.0));
        paint_rect(
            window,
            Bounds {
                origin: point(dot_x, dot_y),
                size: gpui::size(px(3.0), px(3.0)),
            },
            dot_col,
        );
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

fn paint_ribbon_series(
    bounds: Bounds<Pixels>,
    w: f32,
    h: f32,
    samples: &[RibbonSample],
    pal: &GuiPalette,
    window: &mut Window,
) {
    let last_idx = samples.len().saturating_sub(1) as f32;
    let mut active_color: Option<Hsla> = None;
    let mut builder: Option<PathBuilder> = None;

    for (idx, pair) in samples.windows(2).enumerate() {
        let (Some(a), Some(b)) = (pair.first(), pair.get(1)) else {
            continue;
        };
        let x1 = bounds.origin.x + px((idx as f32 / last_idx) * w);
        let x2 = bounds.origin.x + px(((idx + 1) as f32 / last_idx) * w);
        let y1 = bounds.origin.y + px((h - 2.0) - a.norm * (h - 4.0));
        let y2 = bounds.origin.y + px((h - 2.0) - b.norm * (h - 4.0));

        let seg_state = a.state.max(b.state);
        let stroke_col = if seg_state == HealthState::Healthy {
            pal.accent
        } else {
            pal.status_color(seg_state)
        };

        if active_color == Some(stroke_col)
            && let Some(path_builder) = builder.as_mut()
        {
            path_builder.line_to(point(x2, y2));
        } else {
            flush_ribbon_path(window, builder.take(), active_color);
            let mut next_builder = PathBuilder::stroke(px(1.5));
            next_builder.move_to(point(x1, y1));
            next_builder.line_to(point(x2, y2));
            active_color = Some(stroke_col);
            builder = Some(next_builder);
        }
    }

    flush_ribbon_path(window, builder, active_color);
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

pub(crate) fn toolbar_btn(
    id: &'static str,
    label: &str,
    active: bool,
    pal: &GuiPalette,
    radius_px: f32,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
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
        .left(px(0.0))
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
        .w(px(width_px))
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

fn format_peer_status(status: &baro_core::hosts::PeerStatus) -> String {
    match status {
        baro_core::hosts::PeerStatus::Local => String::from("local"),
        baro_core::hosts::PeerStatus::Connected { transport, rtt_ms } => match rtt_ms {
            Some(ms) => format!("{transport} {ms}ms"),
            None => transport.clone(),
        },
        baro_core::hosts::PeerStatus::Connecting => String::from("connecting"),
        baro_core::hosts::PeerStatus::Reconnecting { .. } => String::from("reconnecting"),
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
        if let Ok(ct) = handle.read_with(cx, |hud, _| hud.click_through()) {
            (Some(handle), Ok(ct))
        } else {
            let _ = handle.update(cx, |_, win, _| win.remove_window());
            (None, Err(false))
        }
    } else {
        (None, Err(failed_layer_shell))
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
    generation: u64,
    cx: &mut gpui::AsyncApp,
) {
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
                cx.new(|cx| QuickGlanceView::new(&main_clone, native_panel_frame, win, cx))
            }
        })
        .await;
    #[cfg(not(target_os = "linux"))]
    let opened = cx
        .open_window(plan.options, move |win, cx| {
            cx.new(|cx| QuickGlanceView::new(&main_entity, native_panel_frame, win, cx))
        })
        .await;

    #[cfg(target_os = "linux")]
    if let Err(err) = &opened
        && target.wayland_layer_shell
        && err
            .downcast_ref::<gpui::layer_shell::LayerShellNotSupportedError>()
            .is_some()
    {
        let _ = this.update(cx, |view, _| view.wayland_layer_shell_unsupported = true);
        let fallback = build_quick_glance_window_plan(QuickGlanceTarget {
            wayland_layer_shell: false,
            ..target
        });
        let main_fallback = main_entity;
        opened = cx
            .open_window(fallback.options, move |win, cx| {
                cx.new(|cx| QuickGlanceView::new(&main_fallback, native_panel_frame, win, cx))
            })
            .await;
    }

    let Ok(handle) = opened else {
        let _ = this.update(cx, |view, cx| {
            if view.is_quick_glance_expecting_generation(generation) {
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

fn clear_opening_hud_state(
    this: &gpui::WeakEntity<BaroGuiView>,
    generation: u64,
    cx: &mut gpui::AsyncApp,
) {
    let _ = this.update(cx, |view, cx| {
        if view.is_hud_expecting_generation(generation) {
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

    let specs = [
        (
            "mbp-m4",
            PeerStatus::Local,
            SimScenario::AgentsMemory,
            11_u64,
        ),
        (
            "linux-ml",
            PeerStatus::Connected {
                transport: String::from("ts"),
                rtt_ms: Some(4),
            },
            SimScenario::MlDataloader,
            22_u64,
        ),
        (
            "win-gaming",
            PeerStatus::Connected {
                transport: String::from("ssh"),
                rtt_ms: Some(12),
            },
            SimScenario::GamingStutter,
            33_u64,
        ),
    ];

    let mut slots = Vec::with_capacity(specs.len());
    let mut sims = Vec::with_capacity(specs.len());
    for (name, status, scenario, seed) in specs {
        let label = HostId::new(name).unwrap_or_else(|_| HostId::localhost());
        let sim = SimCollector::with_scenario(seed, scenario);
        slots.push((label, status));
        sims.push(sim);
    }
    (slots, sims)
}

fn spawn_poll_loop(cx: &mut Context<BaroGuiView>, initial_delay: Duration) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let mut next_delay = initial_delay;
        loop {
            cx.background_executor().timer(next_delay).await;
            let next = this.update(cx, |view, cx| {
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

/// Pre-seeds a multi-host [`GuiState`] from [`SimCollector`]s cleanly for immediate first paint.
pub fn preseed_demo_multi(state: &mut GuiState, hosts: &mut [SimCollector], frames: usize) {
    for (idx, sim) in hosts.iter_mut().enumerate() {
        for snap in sim.preseed_history(frames) {
            state.push_peer_snapshot(idx, snap);
        }
    }
}
