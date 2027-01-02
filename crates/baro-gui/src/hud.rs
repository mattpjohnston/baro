use std::fmt;
#[cfg(target_os = "linux")]
use std::time::Duration;

use baro_core::hosts::PeerStatus;
use baro_core::lens::{evaluate_frame_health, evaluate_gpu_health};
use baro_core::types::{Celsius, GpuMetrics, HealthState};
use clap::ValueEnum;
#[cfg(target_os = "linux")]
use gpui::Task;
use gpui::{
    Bounds, Context, DisplayId, Div, Pixels, Render, Size, Stateful, Subscription, WeakEntity,
    Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, point,
    prelude::*, px, size,
};
use raw_window_handle::RawWindowHandle;

use crate::overlay_sys::{
    OverlayPlatformState, apply_overlay_click_through, dismiss_stale_overlay_immediately,
};
use crate::state::ActiveGuiView;
use crate::theme::GuiPalette;
use crate::view::{BaroGuiView, MONO_FONT, SANS_FONT, dot_badge, tabular_features};

pub const HUD_WIDTH_PX: f32 = 488.0;
pub const HUD_HEIGHT_PX: f32 = 64.0;
pub const HUD_MARGIN_PX: f32 = 16.0;
/// Off-screen staging coordinate used on X11 until empty `SK::INPUT` hit-testing is armed.
pub const X11_OFFSCREEN_STAGE_PX: f32 = -2048.0;

/// Screen corner anchor for the Gaming HUD overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum HudCorner {
    #[default]
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl HudCorner {
    /// Cycles clockwise to the next screen corner.
    #[must_use]
    pub const fn cycle(self) -> Self {
        match self {
            Self::TopRight => Self::BottomRight,
            Self::BottomRight => Self::BottomLeft,
            Self::BottomLeft => Self::TopLeft,
            Self::TopLeft => Self::TopRight,
        }
    }

    /// Concise sentence-case label for UI chrome.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TopRight => "Top right",
            Self::BottomRight => "Bottom right",
            Self::BottomLeft => "Bottom left",
            Self::TopLeft => "Top left",
        }
    }

    /// Computes clamped window bounds inside `display_bounds` with outer `margin`.
    #[must_use]
    pub fn window_bounds_for_display(
        self,
        display_bounds: Bounds<Pixels>,
        overlay_size: Size<Pixels>,
        margin: Pixels,
    ) -> Bounds<Pixels> {
        let clamped = size(
            overlay_size.width.min(display_bounds.size.width),
            overlay_size.height.min(display_bounds.size.height),
        );
        let min_x = display_bounds.origin.x;
        let max_x = (display_bounds.right() - clamped.width).max(min_x);
        let min_y = display_bounds.origin.y;
        let max_y = (display_bounds.bottom() - clamped.height).max(min_y);

        let origin = match self {
            Self::TopRight => point(
                (display_bounds.right() - clamped.width - margin).clamp(min_x, max_x),
                (display_bounds.origin.y + margin).clamp(min_y, max_y),
            ),
            Self::TopLeft => point(
                (display_bounds.origin.x + margin).clamp(min_x, max_x),
                (display_bounds.origin.y + margin).clamp(min_y, max_y),
            ),
            Self::BottomRight => point(
                (display_bounds.right() - clamped.width - margin).clamp(min_x, max_x),
                (display_bounds.bottom() - clamped.height - margin).clamp(min_y, max_y),
            ),
            Self::BottomLeft => point(
                (display_bounds.origin.x + margin).clamp(min_x, max_x),
                (display_bounds.bottom() - clamped.height - margin).clamp(min_y, max_y),
            ),
        };
        Bounds::new(origin, clamped)
    }

    /// Wayland `layer-shell` anchor bits matching this corner.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn wayland_anchor(self) -> gpui::layer_shell::Anchor {
        use gpui::layer_shell::Anchor;

        match self {
            Self::TopRight => Anchor::TOP | Anchor::RIGHT,
            Self::TopLeft => Anchor::TOP | Anchor::LEFT,
            Self::BottomRight => Anchor::BOTTOM | Anchor::RIGHT,
            Self::BottomLeft => Anchor::BOTTOM | Anchor::LEFT,
        }
    }

    /// Wayland `layer-shell` CSS-order margins `(top, right, bottom, left)` clamped to the output bounds.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn wayland_margin_for_bounds(
        self,
        display_bounds: Bounds<Pixels>,
        overlay_bounds: Bounds<Pixels>,
    ) -> (Pixels, Pixels, Pixels, Pixels) {
        let zero = px(0.0);
        let top = (overlay_bounds.origin.y - display_bounds.origin.y).max(zero);
        let right = (display_bounds.right() - overlay_bounds.right()).max(zero);
        let bottom = (display_bounds.bottom() - overlay_bounds.bottom()).max(zero);
        let left = (overlay_bounds.origin.x - display_bounds.origin.x).max(zero);
        match self {
            Self::TopRight => (top, right, zero, zero),
            Self::TopLeft => (top, zero, zero, left),
            Self::BottomRight => (zero, right, bottom, zero),
            Self::BottomLeft => (zero, zero, bottom, left),
        }
    }
}

/// Primary limiter inferred from total frametime versus GPU busy time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBound {
    CpuBound,
    GpuBound,
}

impl FrameBound {
    /// Short sentence-case diagnostic badge.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CpuBound => "Likely CPU-limited",
            Self::GpuBound => "Likely GPU-limited",
        }
    }
}

/// Peer connection state surfaced in the HUD so disconnected cache stays distinct from live telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudPeerState {
    Live,
    Connecting,
    Reconnecting,
}

/// Active anomaly summary surfaced in the Gaming HUD overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudAnomaly {
    pub state: HealthState,
    pub title: String,
    pub detail: String,
}

/// Pre-formatted HUD telemetry readout extracted from the active host view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudReadout {
    pub host_label: String,
    pub health: HealthState,
    pub frame_health: HealthState,
    pub gpu_health: HealthState,
    pub cpu_health: HealthState,
    pub peer_state: HudPeerState,
    pub is_scrubbed: bool,
    pub has_frame_stream: bool,
    pub frametime_text: String,
    pub one_pct_low_text: String,
    pub gpu_busy_text: String,
    pub cpu_text: String,
    pub gpu_text: String,
    pub frame_bound: Option<FrameBound>,
    pub target_name: Option<String>,
    pub anomaly: Option<HudAnomaly>,
}

/// Pure extraction of Gaming HUD telemetry from an [`ActiveGuiView`].
#[must_use]
pub fn build_hud_readout(view: &ActiveGuiView<'_>) -> HudReadout {
    let peer_state = match view.peer_status {
        PeerStatus::Local | PeerStatus::LocalFallback { .. } | PeerStatus::Connected { .. } => {
            HudPeerState::Live
        }
        PeerStatus::Connecting => HudPeerState::Connecting,
        PeerStatus::Reconnecting { .. } => HudPeerState::Reconnecting,
    };
    let (health, cpu_health, anomaly) = if let Some(ev) = view.evaluated.as_ref() {
        let banner = baro_core::explain::banner_verdict(ev);
        let anomaly = (banner.state != HealthState::Healthy).then(|| HudAnomaly {
            state: banner.state,
            title: banner.title.to_owned(),
            detail: banner.detail.to_owned(),
        });
        (ev.health, ev.subsystems.cpu, anomaly)
    } else {
        (HealthState::Healthy, HealthState::Healthy, None)
    };

    let mut readout = HudReadout {
        host_label: String::from(view.host_label),
        health,
        frame_health: HealthState::Healthy,
        gpu_health: HealthState::Healthy,
        cpu_health,
        peer_state,
        is_scrubbed: !view.is_live,
        has_frame_stream: false,
        frametime_text: String::from("--"),
        one_pct_low_text: String::from("--"),
        gpu_busy_text: String::from("--"),
        cpu_text: String::from("--"),
        gpu_text: String::from("--"),
        frame_bound: None,
        target_name: None,
        anomaly,
    };

    let Some(ref snap) = view.snapshot else {
        return readout;
    };

    let primary_gpu = pick_primary_gpu(&snap.gpus);
    readout.gpu_health =
        primary_gpu.map_or(HealthState::Healthy, |gpu| evaluate_gpu_health(snap, gpu));
    readout.cpu_text = snap.cpu.temp_c.map_or_else(
        || format!("{:.0}%", snap.cpu.total_pct.value()),
        |t| format!("{:.0}°C", t.value()),
    );
    readout.gpu_text = primary_gpu.map_or_else(
        || String::from("--"),
        |gpu| {
            gpu.junction_temp_c.or(gpu.temp_c).map_or_else(
                || format!("{:.0}%", gpu.busy_pct.value()),
                |t| format!("{:.0}°C", t.value()),
            )
        },
    );

    if let Some(frame) = &snap.frame {
        let frametime = frame.frametime_ms.value();
        let gpu_busy = frame.gpu_busy_ms.value();
        // Mutually exclusive bands: >= 85% GPU occupancy is GPU-bound; <= 70% with >= 2 ms CPU slack is CPU-bound.
        readout.frame_bound = if frametime >= 8.0 {
            let gpu_ratio = gpu_busy / frametime;
            if gpu_ratio >= 0.85 {
                Some(FrameBound::GpuBound)
            } else if gpu_ratio <= 0.70 && (frametime - gpu_busy) >= 2.0 {
                Some(FrameBound::CpuBound)
            } else {
                None
            }
        } else {
            None
        };
        readout.target_name = if frame.target_name.is_empty() {
            None
        } else {
            Some(frame.target_name.clone())
        };
        readout.has_frame_stream = true;
        readout.frame_health = evaluate_frame_health(snap);
        readout.frametime_text = format!("{frametime:.1}ms");
        readout.one_pct_low_text = format!("{:.0} fps", frame.one_pct_low_fps.value());
        readout.gpu_busy_text = format!("{gpu_busy:.1}ms");
    } else if let Some(gpu) = primary_gpu {
        readout.gpu_busy_text = format!("{:.0}%", gpu.busy_pct.value());
    }

    readout
}

fn pick_primary_gpu(gpus: &[GpuMetrics]) -> Option<&GpuMetrics> {
    gpus.iter().max_by(|a, b| {
        a.throttled
            .cmp(&b.throttled)
            .then_with(|| a.busy_pct.value().total_cmp(&b.busy_pct.value()))
            .then_with(|| {
                let ta = a.junction_temp_c.or(a.temp_c).map_or(0.0, Celsius::value);
                let tb = b.junction_temp_c.or(b.temp_c).map_or(0.0, Celsius::value);
                ta.total_cmp(&tb)
            })
    })
}

/// Active windowing server inferred from the parent GPUI window handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayDisplayServer {
    Wayland,
    X11,
    MacOs,
    Windows,
    Headless,
}

/// Native GPUI window mechanism used for the detached overlay window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayBackendKind {
    WaylandLayerShell,
    X11PopUp,
    MacOsPanel,
    WindowsPopUp,
    HeadlessPopUp,
}

impl OverlayBackendKind {
    /// Whether this backend must prove OS pointer pass-through before remaining open as a detached window.
    #[must_use]
    pub const fn requires_native_click_through(self) -> bool {
        !matches!(self, Self::HeadlessPopUp)
    }
}

/// Whether OS-level pointer click-through succeeded on this platform/compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayClickThrough {
    Native,
    Unsupported,
}

/// GPUI [`WindowOptions`] and native backend selection for opening a detached HUD overlay.
#[derive(Debug)]
pub struct OverlayWindowPlan {
    pub options: WindowOptions,
    pub target_bounds: Bounds<Pixels>,
    pub backend: OverlayBackendKind,
}

/// Selects the active monitor containing `window_rect` (X11 root coordinates), or falls back to primary.
#[must_use]
pub fn pick_containing_monitor(
    window_rect: (i32, i32, i32, i32),
    monitors: &[(i32, i32, i32, i32, bool)],
) -> Option<(i32, i32, i32, i32)> {
    let (wx, wy, ww, wh) = window_rect;
    let cx = i64::from(wx) + i64::from(ww) / 2;
    let cy = i64::from(wy) + i64::from(wh) / 2;
    if let Some(&(mx, my, mw, mh, _)) = monitors.iter().find(|&&(mx, my, mw, mh, _)| {
        mw > 0
            && mh > 0
            && cx >= i64::from(mx)
            && cx < i64::from(mx) + i64::from(mw)
            && cy >= i64::from(my)
            && cy < i64::from(my) + i64::from(mh)
    }) {
        return Some((mx, my, mw, mh));
    }

    let wx2 = i64::from(wx) + i64::from(ww).max(1);
    let wy2 = i64::from(wy) + i64::from(wh).max(1);
    if let Some((mx, my, mw, mh, _)) = monitors
        .iter()
        .filter(|&&(_, _, mw, mh, _)| mw > 0 && mh > 0)
        .filter_map(|&(mx, my, mw, mh, _)| {
            let ix1 = i64::from(wx).max(i64::from(mx));
            let iy1 = i64::from(wy).max(i64::from(my));
            let ix2 = wx2.min(i64::from(mx) + i64::from(mw));
            let iy2 = wy2.min(i64::from(my) + i64::from(mh));
            let area = (ix2 - ix1).max(0) * (iy2 - iy1).max(0);
            (area > 0).then_some((mx, my, mw, mh, area))
        })
        .max_by_key(|m| m.4)
    {
        return Some((mx, my, mw, mh));
    }

    monitors
        .iter()
        .find(|&&(_, _, mw, mh, primary)| primary && mw > 0 && mh > 0)
        .or_else(|| monitors.iter().find(|&&(_, _, mw, mh, _)| mw > 0 && mh > 0))
        .map(|&(mx, my, mw, mh, _)| (mx, my, mw, mh))
}

/// Classifies the active platform windowing backend from a raw GPUI window handle.
#[must_use]
pub fn detect_display_server(raw: Option<RawWindowHandle>) -> OverlayDisplayServer {
    match raw {
        Some(RawWindowHandle::Wayland(_)) => OverlayDisplayServer::Wayland,
        Some(RawWindowHandle::Xcb(_) | RawWindowHandle::Xlib(_)) => OverlayDisplayServer::X11,
        Some(RawWindowHandle::AppKit(_)) => OverlayDisplayServer::MacOs,
        Some(RawWindowHandle::Win32(_)) => OverlayDisplayServer::Windows,
        _ => OverlayDisplayServer::Headless,
    }
}

fn base_overlay_window_options(
    bounds: Bounds<Pixels>,
    display_id: Option<DisplayId>,
    kind: WindowKind,
) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: false,
        show: true,
        kind,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id,
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(String::from("baro-hud")),
        ..Default::default()
    }
}

/// Returns `true` when two axis-aligned screen rectangles overlap in area.
#[must_use]
pub fn bounds_overlap(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    a.origin.x < b.right()
        && b.origin.x < a.right()
        && a.origin.y < b.bottom()
        && b.origin.y < a.bottom()
}

/// Computes detached [`WindowOptions`] for the HUD corner overlay, or `None` when in-window mode is required.
#[must_use]
pub fn build_overlay_window_plan(
    server: OverlayDisplayServer,
    corner: HudCorner,
    display_bounds: Bounds<Pixels>,
    display_id: Option<DisplayId>,
) -> Option<OverlayWindowPlan> {
    build_overlay_window_plan_avoiding(server, corner, display_bounds, display_id, px(0.0), None)
}

/// Computes detached [`WindowOptions`] for the HUD corner overlay while clearing top toolbar or side popover insets.
#[must_use]
pub fn build_overlay_window_plan_with_insets(
    server: OverlayDisplayServer,
    corner: HudCorner,
    display_bounds: Bounds<Pixels>,
    display_id: Option<DisplayId>,
    top_clearance: Pixels,
    right_clearance: Pixels,
) -> Option<OverlayWindowPlan> {
    let avoid_rect = (right_clearance > px(0.0)).then(|| {
        let avoid_x = (display_bounds.right() - right_clearance).max(display_bounds.origin.x);
        let avoid_y = display_bounds.origin.y + top_clearance.max(px(0.0));
        Bounds::new(
            point(avoid_x, avoid_y),
            size(right_clearance, px(HUD_HEIGHT_PX)),
        )
    });
    build_overlay_window_plan_avoiding(
        server,
        corner,
        display_bounds,
        display_id,
        top_clearance,
        avoid_rect,
    )
}

fn resolve_hud_bounds_avoiding(
    corner: HudCorner,
    display_bounds: Bounds<Pixels>,
    top_clearance: Pixels,
    avoid_rect: Option<Bounds<Pixels>>,
) -> Bounds<Pixels> {
    let overlay_size = size(px(HUD_WIDTH_PX), px(HUD_HEIGHT_PX));
    let margin = px(HUD_MARGIN_PX);
    let mut bounds = corner.window_bounds_for_display(display_bounds, overlay_size, margin);
    let min_x = display_bounds.origin.x;
    let max_x = (display_bounds.right() - bounds.size.width).max(min_x);
    let min_y = display_bounds.origin.y;
    let max_y = (display_bounds.bottom() - bounds.size.height).max(min_y);
    if matches!(corner, HudCorner::TopRight | HudCorner::TopLeft) && top_clearance > px(0.0) {
        bounds.origin.y = bounds
            .origin
            .y
            .max(display_bounds.origin.y + top_clearance)
            .clamp(min_y, max_y);
    }

    let Some(avoid) = avoid_rect else {
        return bounds;
    };
    if !bounds_overlap(bounds, avoid) {
        return bounds;
    }

    let gap = px(8.0);
    let horizontal_x = match corner {
        HudCorner::TopRight | HudCorner::BottomRight => {
            let cand_x = avoid.origin.x - bounds.size.width - gap;
            (cand_x >= min_x + margin).then_some(cand_x.clamp(min_x, max_x))
        }
        HudCorner::TopLeft | HudCorner::BottomLeft => {
            let cand_x = avoid.right() + gap;
            (cand_x <= max_x).then_some(cand_x.clamp(min_x, max_x))
        }
    };
    if let Some(next_x) = horizontal_x {
        let candidate = Bounds::new(point(next_x, bounds.origin.y), bounds.size);
        if !bounds_overlap(candidate, avoid) {
            return candidate;
        }
    }

    // Horizontal shift did not fit (e.g., 800 px display): fall back vertically clear of `avoid`.
    let below_y = avoid.bottom() + gap;
    if below_y <= max_y {
        let candidate = Bounds::new(point(bounds.origin.x, below_y), bounds.size);
        if !bounds_overlap(candidate, avoid) {
            return candidate;
        }
    }
    let above_y = avoid.origin.y - bounds.size.height - gap;
    if above_y >= min_y {
        let candidate = Bounds::new(point(bounds.origin.x, above_y), bounds.size);
        if !bounds_overlap(candidate, avoid) {
            return candidate;
        }
    }
    bounds
}

/// Computes detached [`WindowOptions`] for the HUD overlay while clearing top toolbar and avoiding `avoid_rect`.
#[must_use]
pub fn build_overlay_window_plan_avoiding(
    server: OverlayDisplayServer,
    corner: HudCorner,
    display_bounds: Bounds<Pixels>,
    display_id: Option<DisplayId>,
    top_clearance: Pixels,
    avoid_rect: Option<Bounds<Pixels>>,
) -> Option<OverlayWindowPlan> {
    let bounds = resolve_hud_bounds_avoiding(corner, display_bounds, top_clearance, avoid_rect);
    let popup_options = |kind| base_overlay_window_options(bounds, display_id, kind);

    match server {
        OverlayDisplayServer::Wayland => {
            #[cfg(target_os = "linux")]
            {
                use gpui::layer_shell::{KeyboardInteractivity, Layer, LayerShellOptions};

                let layer_opts = LayerShellOptions {
                    namespace: String::from("baro-hud"),
                    layer: Layer::Overlay,
                    anchor: corner.wayland_anchor(),
                    exclusive_zone: None,
                    exclusive_edge: None,
                    margin: Some(corner.wayland_margin_for_bounds(display_bounds, bounds)),
                    keyboard_interactivity: KeyboardInteractivity::None,
                };
                Some(OverlayWindowPlan {
                    options: popup_options(WindowKind::LayerShell(layer_opts)),
                    target_bounds: bounds,
                    backend: OverlayBackendKind::WaylandLayerShell,
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = popup_options;
                None
            }
        }
        OverlayDisplayServer::X11 => {
            let mut options = popup_options(WindowKind::PopUp);
            // Stage off-screen because GPUI 0.3 X11 maps popup windows before `build_root_view` can arm `SK::INPUT`.
            options.window_bounds = Some(WindowBounds::Windowed(Bounds::new(
                point(px(X11_OFFSCREEN_STAGE_PX), px(X11_OFFSCREEN_STAGE_PX)),
                bounds.size,
            )));
            Some(OverlayWindowPlan {
                options,
                target_bounds: bounds,
                backend: OverlayBackendKind::X11PopUp,
            })
        }
        OverlayDisplayServer::MacOs => {
            let mut options = popup_options(WindowKind::PopUp);
            // Reveal AppKit `NSPanel` only after click-through and non-deactivation properties are applied.
            options.show = false;
            Some(OverlayWindowPlan {
                options,
                target_bounds: bounds,
                backend: OverlayBackendKind::MacOsPanel,
            })
        }
        OverlayDisplayServer::Windows => {
            let mut options = popup_options(WindowKind::PopUp);
            // Reveal Win32 popup only after `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST` is active.
            options.show = false;
            Some(OverlayWindowPlan {
                options,
                target_bounds: bounds,
                backend: OverlayBackendKind::WindowsPopUp,
            })
        }
        OverlayDisplayServer::Headless => Some(OverlayWindowPlan {
            options: popup_options(WindowKind::PopUp),
            target_bounds: bounds,
            backend: OverlayBackendKind::HeadlessPopUp,
        }),
    }
}

/// Computes `(width, height, inset)` for the in-window HUD card, clamped strictly inside `viewport`.
#[must_use]
pub fn in_window_hud_rect(viewport: Size<Pixels>) -> (Pixels, Pixels, Pixels) {
    let margin = px(HUD_MARGIN_PX)
        .min((viewport.width * 0.08).max(px(0.0)))
        .min((viewport.height * 0.08).max(px(0.0)));
    let max_w = (viewport.width - margin * 2.0).max(px(0.0));
    let max_h = (viewport.height - margin * 2.0).max(px(0.0));
    (
        px(HUD_WIDTH_PX).min(max_w),
        px(HUD_HEIGHT_PX).min(max_h),
        margin,
    )
}

/// Lifecycle transition computed from attempting to open a detached overlay window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudOpenResolution {
    OpenDetached { click_through: OverlayClickThrough },
    FallbackInWindow { cache_layer_shell_unsupported: bool },
    StayClosed,
}

/// Resolves whether a HUD open attempt remains detached, falls back in-window, or stays closed.
#[must_use]
pub const fn resolve_hud_open_outcome(
    backend: OverlayBackendKind,
    open_result: Result<OverlayClickThrough, bool>,
) -> HudOpenResolution {
    match open_result {
        Ok(click_through) => {
            if backend.requires_native_click_through()
                && !matches!(click_through, OverlayClickThrough::Native)
            {
                HudOpenResolution::FallbackInWindow {
                    cache_layer_shell_unsupported: false,
                }
            } else {
                HudOpenResolution::OpenDetached { click_through }
            }
        }
        Err(layer_shell_unsupported) => {
            if backend.requires_native_click_through() {
                HudOpenResolution::FallbackInWindow {
                    cache_layer_shell_unsupported: layer_shell_unsupported,
                }
            } else {
                HudOpenResolution::StayClosed
            }
        }
    }
}

/// Translucent, click-through Gaming HUD corner overlay synced to [`BaroGuiView`].
pub struct HudOverlayView {
    main_view: WeakEntity<BaroGuiView>,
    corner: HudCorner,
    backend: OverlayBackendKind,
    click_through: OverlayClickThrough,
    dismissed: bool,
    #[cfg(target_os = "linux")]
    platform_state: OverlayPlatformState,
    _observe_sub: Subscription,
    #[cfg(target_os = "linux")]
    _restack_task: Option<Task<()>>,
}

impl fmt::Debug for HudOverlayView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HudOverlayView")
            .field("corner", &self.corner)
            .field("backend", &self.backend)
            .field("click_through", &self.click_through)
            .finish_non_exhaustive()
    }
}

/// Launch configuration required when initializing [`HudOverlayView`].
#[derive(Debug, Clone, Copy)]
pub struct HudOverlayConfig {
    pub corner: HudCorner,
    pub backend: OverlayBackendKind,
    pub expected_generation: u64,
    pub target_bounds: Bounds<Pixels>,
    pub target_scale: f32,
}

impl HudOverlayView {
    /// Initializes the overlay view, applies OS click-through attributes, and subscribes to main-view state updates.
    pub fn new(
        main_view: &gpui::Entity<BaroGuiView>,
        config: HudOverlayConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let stale_open = main_view.read_with(cx, |main, _| {
            !main.is_hud_expecting_generation(config.expected_generation)
        });
        let (click_through, platform_state) = if stale_open {
            dismiss_stale_overlay_immediately(window, config.backend);
            let hud_handle = gpui::Window::window_handle(window);
            cx.defer(move |cx| {
                let _ = hud_handle.update(cx, |_, win, _| win.remove_window());
            });
            (
                OverlayClickThrough::Unsupported,
                OverlayPlatformState::default(),
            )
        } else {
            window.set_window_title("Baro Gaming HUD");
            let applied = apply_overlay_click_through(
                window,
                config.backend,
                config.target_bounds,
                config.target_scale,
            );
            // Synchronize `Window::viewport_size` after `SetWindowPos` resizes a hidden Win32 HWND before layout.
            if config.backend == OverlayBackendKind::WindowsPopUp
                && applied.0 == OverlayClickThrough::Native
            {
                window.bounds_changed(cx);
            }
            applied
        };
        #[cfg(not(target_os = "linux"))]
        let _ = platform_state;
        let observe_sub = cx.observe(main_view, |_, _, cx| {
            cx.notify();
        });
        #[cfg(target_os = "linux")]
        let restack_task = if config.backend == OverlayBackendKind::X11PopUp
            && click_through == OverlayClickThrough::Native
        {
            let hud_handle = gpui::Window::window_handle(window);
            let weak_main = main_view.downgrade();
            Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let Ok(platform) = this.read_with(cx, |hud, _| hud.platform_state.clone())
                    else {
                        break;
                    };
                    let keep_running = cx
                        .background_executor()
                        .spawn(async move { platform.keep_above_if_composited() })
                        .await;
                    if this.read_with(cx, |_, _| ()).is_err() {
                        break;
                    }
                    if !keep_running {
                        let _ = weak_main.update(cx, |main, cx| {
                            main.fallback_hud_to_in_window_if_matching(hud_handle.window_id(), cx);
                        });
                        let _ = hud_handle.update(cx, |_, win, _| win.remove_window());
                        break;
                    }
                }
            }))
        } else {
            None
        };

        Self {
            main_view: main_view.downgrade(),
            corner: config.corner,
            backend: config.backend,
            click_through,
            dismissed: stale_open,
            #[cfg(target_os = "linux")]
            platform_state,
            _observe_sub: observe_sub,
            #[cfg(target_os = "linux")]
            _restack_task: restack_task,
        }
    }

    /// Underlying GPUI window backend driving this overlay.
    #[must_use]
    pub const fn backend(&self) -> OverlayBackendKind {
        self.backend
    }

    /// Whether OS pointer click-through was applied successfully.
    #[must_use]
    pub const fn click_through(&self) -> OverlayClickThrough {
        self.click_through
    }

    /// Screen corner configured when opening this overlay.
    #[must_use]
    pub const fn corner(&self) -> HudCorner {
        self.corner
    }
}

impl Render for HudOverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.dismissed
            || (self.backend.requires_native_click_through()
                && self.click_through != OverlayClickThrough::Native)
        {
            return div().id("hud-dismissed");
        }
        let Some(main_entity) = self.main_view.upgrade() else {
            let hud_handle = window.window_handle();
            cx.defer(move |cx| {
                let _ = hud_handle.update(cx, |_, win, _| win.remove_window());
            });
            return div().id("hud-closing");
        };

        let (pal, readout, theme_tag, hud_radius) = main_entity.read_with(cx, |main, _| {
            let pal = main.palette();
            let active = main.state.active_view();
            let theme_tag = main.state.effective_theme_tag();
            let hud_radius = px(main.state.platform_chrome().hud_radius_px);
            (pal, build_hud_readout(&active), theme_tag, hud_radius)
        });

        let frame_radius = if self.backend == OverlayBackendKind::MacOsPanel {
            None
        } else {
            Some(hud_radius)
        };
        render_hud_card(
            &readout,
            &pal,
            window.viewport_size(),
            theme_tag,
            frame_radius,
            None,
        )
    }
}

/// Builds the concise accessible AT-SPI / AccessKit summary label for a Gaming HUD readout.
#[must_use]
pub fn hud_a11y_label(readout: &HudReadout) -> String {
    let status = match readout.peer_state {
        HudPeerState::Connecting => "Connecting",
        HudPeerState::Reconnecting => "Stale · Reconnecting",
        HudPeerState::Live => readout.health.label(),
    };
    if readout.has_frame_stream {
        format!(
            "Gaming HUD · {} · {} · Frame {} · 1% low {} · GPU busy {} · CPU {} · GPU {}",
            readout.host_label,
            status,
            readout.frametime_text,
            readout.one_pct_low_text,
            readout.gpu_busy_text,
            readout.cpu_text,
            readout.gpu_text,
        )
    } else {
        format!(
            "Gaming HUD · {} · {} · Waiting for active frame stream · GPU busy {} · CPU {} · GPU {}",
            readout.host_label, status, readout.gpu_busy_text, readout.cpu_text, readout.gpu_text,
        )
    }
}

/// Builds secondary accessible context (anomaly diagnosis, target app, or frame limiter) for the HUD.
#[must_use]
pub fn hud_a11y_description(readout: &HudReadout) -> String {
    let mut parts = Vec::new();
    if let Some(target) = &readout.target_name {
        parts.push(target.clone());
    }
    if let Some(anomaly) = &readout.anomaly {
        parts.push(format!("{} · {}", anomaly.title, anomaly.detail));
    }
    if let Some(bound) = readout.frame_bound {
        parts.push(bound.label().to_owned());
    }
    if readout.is_scrubbed {
        parts.push(String::from("Paused"));
    }
    parts.join(" · ")
}

/// Renders the compact translucent Gaming HUD card (shared between detached window and in-window fallback).
pub(crate) fn render_hud_card(
    readout: &HudReadout,
    pal: &GuiPalette,
    card_size: Size<Pixels>,
    theme_tag: &'static str,
    frame_radius: Option<Pixels>,
    in_window_badge: Option<&'static str>,
) -> Stateful<Div> {
    let viewport_width = card_size.width;
    let compact_vertical = card_size.height < px(56.0);
    let metrics_only = card_size.height < px(44.0);
    let stale = readout.peer_state == HudPeerState::Reconnecting;
    let status_color = if stale {
        pal.text_muted
    } else {
        pal.status_color(readout.health)
    };
    let border_color = if stale {
        pal.text_muted.opacity(0.55)
    } else if readout.health == HealthState::Healthy {
        pal.border_strong
    } else {
        status_color.opacity(0.65)
    };
    let background = pal.bg_canvas.opacity(if in_window_badge.is_some() {
        0.92
    } else {
        0.84
    });
    let host_selector = format!("baro-hud-host-{}", readout.host_label);
    let theme_selector = format!("baro-hud-theme-{theme_tag}");
    let a11y_label = hud_a11y_label(readout);
    let a11y_desc = hud_a11y_description(readout);

    // Detached macOS `NSPanel` HUDs rely on the OS window mask/rim so smaller GPUI borders are not clipped.
    let mut card = div()
        .id("baro-hud-card")
        .role(gpui::Role::Status)
        .aria_label(a11y_label)
        .when(!a11y_desc.is_empty(), |el| el.aria_description(a11y_desc))
        .relative()
        .debug_selector(|| String::from("baro-hud-root"))
        .size_full()
        .overflow_hidden()
        .bg(background)
        .font_family(SANS_FONT)
        .font_features(tabular_features())
        .flex()
        .flex_col();
    card = if let Some(corner_radius) = frame_radius {
        card.px_3()
            .rounded(corner_radius)
            .border_1()
            .border_color(border_color)
    } else {
        card.px(px(13.0))
    };
    card = if compact_vertical {
        card.py_0p5()
    } else {
        card.py_1p5()
    };
    card = if metrics_only {
        card.justify_center()
    } else {
        card.justify_between()
    };
    card = card.child(
        div()
            .absolute()
            .size(px(0.0))
            .debug_selector(move || theme_selector.clone()),
    );

    if in_window_badge.is_some() {
        card = card.child(
            div()
                .absolute()
                .size(px(0.0))
                .debug_selector(|| String::from("baro-hud-in-window")),
        );
    }

    if !metrics_only {
        card = card.child(render_hud_status_row(
            readout,
            pal,
            status_color,
            host_selector,
            viewport_width,
            in_window_badge,
        ));
    }
    card.child(render_hud_metrics_row(readout, pal, viewport_width))
}

fn hud_pill(
    label: &'static str,
    bg: gpui::Hsla,
    fg: gpui::Hsla,
    selector: Option<&'static str>,
) -> Div {
    let mut pill = div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .px_1()
        .rounded(px(3.0))
        .bg(bg)
        .text_xs()
        .text_color(fg);
    if let Some(sel) = selector {
        pill = pill.debug_selector(move || String::from(sel));
    }
    pill.child(label)
}

fn render_hud_status_right(readout: &HudReadout, pal: &GuiPalette) -> Div {
    let mut right = div()
        .debug_selector(|| String::from("baro-hud-status-right"))
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap_1p5();

    if let Some(anomaly) = &readout.anomaly {
        let col = if readout.peer_state == HudPeerState::Reconnecting {
            pal.text_secondary
        } else {
            pal.status_color(anomaly.state)
        };
        right = right.child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_right()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(col)
                .child(anomaly.title.clone()),
        );
        if let Some(bound) = readout.frame_bound {
            right = right.child(hud_pill(
                bound.label(),
                pal.bg_elevated,
                pal.text_secondary,
                Some("baro-hud-limiter"),
            ));
        } else if !readout.has_frame_stream {
            right = right.child(hud_pill(
                "No frames",
                pal.bg_elevated,
                pal.text_muted,
                Some("baro-hud-no-frames"),
            ));
        }
    } else if readout.has_frame_stream {
        let label = readout
            .target_name
            .clone()
            .unwrap_or_else(|| String::from("Active frame stream"));
        right = right.child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_right()
                .text_xs()
                .text_color(pal.text_secondary)
                .child(label),
        );
        if let Some(bound) = readout.frame_bound {
            right = right.child(hud_pill(
                bound.label(),
                pal.bg_elevated,
                pal.text_secondary,
                Some("baro-hud-limiter"),
            ));
        }
    } else {
        right = right.child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_right()
                .text_xs()
                .text_color(pal.text_muted)
                .child("Waiting for active frame stream"),
        );
    }
    right
}

fn render_hud_status_row(
    readout: &HudReadout,
    pal: &GuiPalette,
    status_color: gpui::Hsla,
    host_selector: String,
    viewport_width: Pixels,
    in_window_badge: Option<&'static str>,
) -> Div {
    let right = render_hud_status_right(readout, pal);

    let left_cap = (viewport_width * 0.48).min(px(230.0));
    let show_in_window_badge = in_window_badge.filter(|_| {
        viewport_width >= px(360.0)
            && !(readout.peer_state != HudPeerState::Live && readout.is_scrubbed)
    });
    let mut left = div()
        .min_w(px(0.0))
        .max_w(left_cap)
        .overflow_hidden()
        .debug_selector(move || host_selector.clone())
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(dot_badge(status_color))
        .child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(pal.text_primary)
                .child(readout.host_label.clone()),
        );
    match readout.peer_state {
        HudPeerState::Live => {}
        HudPeerState::Connecting => {
            left = left.child(hud_pill(
                "Connecting",
                pal.bg_elevated,
                pal.text_muted,
                None,
            ));
        }
        HudPeerState::Reconnecting => {
            let stale_label = if viewport_width < px(440.0)
                || readout.is_scrubbed
                || show_in_window_badge.is_some()
            {
                "Stale"
            } else {
                "Stale · Reconnecting"
            };
            left = left.child(hud_pill(
                stale_label,
                pal.status_color(HealthState::Pressured).opacity(0.18),
                pal.status_color(HealthState::Pressured),
                Some("baro-hud-stale"),
            ));
        }
    }
    if readout.is_scrubbed {
        left = left.child(hud_pill(
            "Paused",
            pal.accent_soft,
            pal.accent_text,
            Some("baro-hud-paused"),
        ));
    }
    if let Some(badge) = show_in_window_badge {
        left = left.child(hud_pill(badge, pal.bg_elevated, pal.text_muted, None));
    }

    div()
        .debug_selector(|| String::from("baro-hud-status"))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(left)
        .child(right)
}

fn metric_value_color(readout: &HudReadout, health: HealthState, pal: &GuiPalette) -> gpui::Hsla {
    if readout.peer_state == HudPeerState::Reconnecting {
        pal.text_secondary
    } else if health == HealthState::Healthy {
        pal.text_primary
    } else {
        pal.status_color(health)
    }
}

fn estimate_metric_cell_px(label: &str, value: &str) -> f32 {
    (label.chars().count() as f32) * 6.5 + (value.chars().count() as f32) * 7.5 + 4.5
}

fn render_hud_metrics_row(readout: &HudReadout, pal: &GuiPalette, viewport_width: Pixels) -> Div {
    let frame_color = metric_value_color(readout, readout.frame_health, pal);
    let gpu_color = metric_value_color(readout, readout.gpu_health, pal);
    let cpu_color = metric_value_color(readout, readout.cpu_health, pal);
    let neutral_color = metric_value_color(readout, HealthState::Healthy, pal);

    // Inner row width subtracts 26px total horizontal inset (`px_3` + `border_1`, or `px(13.0)` frameless).
    let inner_w = (f32::from(viewport_width) - 26.0).max(0.0);
    let cell_gap = 6.0;
    let frame_w = estimate_metric_cell_px("Frame", &readout.frametime_text);
    let low_w = estimate_metric_cell_px("1% low", &readout.one_pct_low_text);
    let gpu_busy_w = estimate_metric_cell_px("GPU busy", &readout.gpu_busy_text);
    let cpu_w = estimate_metric_cell_px("CPU", &readout.cpu_text);
    let gpu_w = estimate_metric_cell_px("GPU", &readout.gpu_text);

    let frame_fits = frame_w <= inner_w;
    let mut used = frame_w;
    let show_low = frame_fits && used + cell_gap + low_w <= inner_w;
    if show_low {
        used += cell_gap + low_w;
    }
    let show_gpu_busy = show_low && used + cell_gap + gpu_busy_w <= inner_w;
    if show_gpu_busy {
        used += cell_gap + gpu_busy_w;
    }
    let show_cpu_gpu = show_gpu_busy && used + cell_gap * 2.0 + cpu_w + gpu_w <= inner_w;

    let mut row = div()
        .debug_selector(|| String::from("baro-hud-metrics"))
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5();

    if frame_fits {
        row = row.child(hud_metric_cell(
            "Frame",
            &readout.frametime_text,
            frame_color,
            pal,
            "baro-hud-cell-frame",
        ));
    } else {
        // Ultra-narrow HUDs drop the label and truncate the reading inside `baro-hud-metrics`.
        row = row.child(
            div()
                .debug_selector(|| String::from("baro-hud-cell-frame"))
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .font_family(MONO_FONT)
                .font_features(tabular_features())
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .truncate()
                .text_color(frame_color)
                .child(readout.frametime_text.clone()),
        );
    }

    if show_low {
        row = row.child(hud_metric_cell(
            "1% low",
            &readout.one_pct_low_text,
            neutral_color,
            pal,
            "baro-hud-cell-low",
        ));
    }
    if show_gpu_busy {
        row = row.child(hud_metric_cell(
            "GPU busy",
            &readout.gpu_busy_text,
            gpu_color,
            pal,
            "baro-hud-cell-gpu-busy",
        ));
    }
    if show_cpu_gpu {
        row = row
            .child(hud_metric_cell(
                "CPU",
                &readout.cpu_text,
                cpu_color,
                pal,
                "baro-hud-cell-cpu",
            ))
            .child(hud_metric_cell(
                "GPU",
                &readout.gpu_text,
                gpu_color,
                pal,
                "baro-hud-cell-gpu",
            ));
    }
    row
}

fn hud_metric_cell(
    label: &'static str,
    value: &str,
    value_color: gpui::Hsla,
    pal: &GuiPalette,
    selector: &'static str,
) -> Div {
    div()
        .debug_selector(move || String::from(selector))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_baseline()
        .gap_1()
        .child(
            div()
                .whitespace_nowrap()
                .text_xs()
                .text_color(pal.text_secondary)
                .child(label),
        )
        .child(
            div()
                .whitespace_nowrap()
                .font_family(MONO_FONT)
                .font_features(tabular_features())
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(value_color)
                .child(value.to_string()),
        )
}
