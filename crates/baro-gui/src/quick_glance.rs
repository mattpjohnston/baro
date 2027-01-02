use std::fmt;

use baro_core::hosts::{PeerOrigin, PeerStatus};
use baro_core::lens::EvaluatedView;
use baro_core::types::{HealthState, SystemSnapshot};
use gpui::{
    Bounds, Context, DisplayId, Div, FocusHandle, Focusable, KeyDownEvent, MouseButton, Pixels,
    Render, Stateful, Subscription, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds,
    WindowKind, WindowOptions, canvas, div, point, prelude::*, px, size,
};

use crate::hud::OverlayDisplayServer;
use crate::ribbon::RibbonSample;
use crate::state::{ActiveGuiView, GuiPeerSummary, GuiState};
use crate::theme::{GuiPalette, PlatformChrome, TargetOs};
use crate::tray::TrayAnchorPoint;
use crate::view::{
    BaroGuiView, MONO_FONT, SANS_FONT, build_subsystem_rows, dot_badge, paint_bullet_bar,
    tabular_features,
};

pub const QUICK_GLANCE_WIDTH_PX: f32 = 340.0;
pub const QUICK_GLANCE_MARGIN_PX: f32 = 8.0;

/// Compact vital bar shown in the tray Quick-Glance popover.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickGlanceVital {
    pub label: &'static str,
    pub detail: String,
    pub pct: Option<f32>,
    pub history: Vec<RibbonSample>,
    pub health: HealthState,
}

/// Compact clickable peer row shown in the Quick-Glance host list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickGlancePeerRow {
    pub host_idx: usize,
    pub label: String,
    pub origin: PeerOrigin,
    pub health: HealthState,
    pub status: PeerStatus,
    pub summary: String,
    pub is_active: bool,
}

/// Complete immutable Quick-Glance popover snapshot derived from [`GuiState`].
#[derive(Debug, Clone, PartialEq)]
pub struct QuickGlanceModel {
    pub active_host_idx: usize,
    pub active_host_label: String,
    pub active_lens_label: String,
    pub active_health: HealthState,
    pub active_peer_status: PeerStatus,
    pub headline: String,
    pub vitals: Vec<QuickGlanceVital>,
    pub peers: Vec<QuickGlancePeerRow>,
    pub hud_active: bool,
    pub theme_tag: &'static str,
}

fn collect_quick_glance_vitals(
    snap: &SystemSnapshot,
    ev: &EvaluatedView,
    state: &GuiState,
    end: usize,
) -> Vec<QuickGlanceVital> {
    let rows = build_subsystem_rows(snap, ev);
    let mut vitals = Vec::with_capacity(4);
    let trace = |metric| {
        crate::ribbon::recent_trace(state.history(), state.ribbon_frames(), end, ev, metric)
    };
    if let Some(cpu) = rows.iter().find(|r| r.label == "CPU") {
        vitals.push(QuickGlanceVital {
            label: "CPU",
            detail: cpu.primary.clone(),
            pct: Some(cpu.pct),
            history: trace(cpu.metric),
            health: cpu.state,
        });
    }
    if let Some(mem) = rows.iter().find(|r| r.label == "Memory") {
        vitals.push(QuickGlanceVital {
            label: "Mem",
            detail: mem.primary.clone(),
            pct: Some(mem.pct),
            history: trace(mem.metric),
            health: mem.state,
        });
    }
    if let Some(gpu_or_storage) = rows
        .iter()
        .filter(|r| !snap.gpus.is_empty() && r.metric == baro_core::profiles::Metric::Gpu)
        .max_by(|a, b| a.pct.total_cmp(&b.pct))
        .or_else(|| rows.iter().find(|r| r.label == "Storage"))
    {
        let short_label = if gpu_or_storage.label.starts_with("GPU") {
            "GPU"
        } else {
            "Disk"
        };
        vitals.push(QuickGlanceVital {
            label: short_label,
            detail: gpu_or_storage.primary.clone(),
            pct: Some(gpu_or_storage.pct),
            history: trace(gpu_or_storage.metric),
            health: gpu_or_storage.state,
        });
    }
    if let Some(net) = rows.iter().find(|r| r.label == "Network") {
        vitals.push(QuickGlanceVital {
            label: "Net",
            detail: net.primary.clone(),
            pct: None,
            history: trace(net.metric),
            health: net.state,
        });
    }

    vitals
}

fn format_peer_summary_line(peer: &GuiPeerSummary) -> String {
    match peer.status {
        PeerStatus::Connecting => String::from("Connecting"),
        PeerStatus::Reconnecting { .. } => String::from("Reconnecting"),
        PeerStatus::Local | PeerStatus::LocalFallback { .. } | PeerStatus::Connected { .. } => {
            let cpu = peer
                .cpu_pct
                .map_or_else(|| String::from("--"), |pct| format!("{:.0}%", pct.value()));
            if peer.power_label.is_empty() {
                format!("CPU {cpu}")
            } else {
                format!("CPU {cpu}  {}", peer.power_label)
            }
        }
    }
}

/// Builds a [`QuickGlanceModel`] from [`GuiState`] and HUD overlay status.
#[must_use]
pub fn build_quick_glance_model(state: &GuiState, hud_active: bool) -> QuickGlanceModel {
    let active: ActiveGuiView<'_> = state.active_view();
    let summaries = state.peer_summaries();
    let active_idx = state.active_host_index();
    let active_health = active
        .evaluated
        .as_ref()
        .map_or(HealthState::Healthy, |ev| ev.health);

    let headline = match active.peer_status {
        PeerStatus::Connecting => String::from("Connecting to host stream..."),
        PeerStatus::Reconnecting { .. } => active
            .last_poll_error
            .map_or_else(|| String::from("Reconnecting to host..."), str::to_string),
        PeerStatus::Local | PeerStatus::LocalFallback { .. } | PeerStatus::Connected { .. } => {
            active.evaluated.as_ref().map_or_else(
                || String::from("Collecting telemetry..."),
                |ev| {
                    let banner = baro_core::explain::banner_verdict(ev);
                    if banner.detail.is_empty() {
                        banner.title.to_owned()
                    } else {
                        format!("{} · {}", banner.title, banner.detail)
                    }
                },
            )
        }
    };

    let vitals = match (active.snapshot.as_deref(), active.evaluated.as_ref()) {
        (Some(snap), Some(ev)) => {
            collect_quick_glance_vitals(snap, ev, state, state.active_index().map_or(0, |i| i + 1))
        }
        _ => Vec::new(),
    };

    let peers = summaries
        .iter()
        .map(|peer| QuickGlancePeerRow {
            host_idx: peer.host_idx,
            label: String::from(peer.label.as_str()),
            origin: peer.origin.clone(),
            health: peer.health,
            status: peer.status.clone(),
            summary: format_peer_summary_line(peer),
            is_active: peer.host_idx == active_idx,
        })
        .collect();

    QuickGlanceModel {
        active_host_idx: active_idx,
        active_host_label: active.host_label.to_string(),
        active_lens_label: state.lens_label(),
        active_health,
        active_peer_status: active.peer_status.clone(),
        headline,
        vitals,
        peers,
        hud_active,
        theme_tag: state.effective_theme_tag(),
    }
}

/// Estimates popover height from `peer_count` and clamps bounds inside `display_bounds`.
#[must_use]
pub fn quick_glance_window_bounds(
    anchor: Option<TrayAnchorPoint>,
    display_bounds: Bounds<Pixels>,
    peer_count: usize,
    target_os: TargetOs,
) -> Bounds<Pixels> {
    quick_glance_window_bounds_with_insets(anchor, display_bounds, peer_count, target_os, px(0.0))
}

/// Estimates popover height from `peer_count` while honoring a minimum top inset when unanchored
/// (for example to stay clear of the main window toolbar or a top-right Gaming HUD).
#[must_use]
pub fn quick_glance_window_bounds_with_insets(
    anchor: Option<TrayAnchorPoint>,
    display_bounds: Bounds<Pixels>,
    peer_count: usize,
    target_os: TargetOs,
    top_clearance: Pixels,
) -> Bounds<Pixels> {
    let margin = QUICK_GLANCE_MARGIN_PX;
    let disp_w = f32::from(display_bounds.size.width).max(0.0);
    let disp_h = f32::from(display_bounds.size.height).max(0.0);
    let max_w = (disp_w - margin * 2.0).max(disp_w.min(200.0));
    let max_h = (disp_h - margin * 2.0).max(disp_h.min(200.0));
    let visible_peers = peer_count.clamp(1, 5) as f32;
    let wanted_h = 258.0 + visible_peers * 30.0;
    let width = QUICK_GLANCE_WIDTH_PX.min(max_w);
    let height = wanted_h.min(max_h);

    let left = f32::from(display_bounds.origin.x);
    let top = f32::from(display_bounds.origin.y);
    let right = left + disp_w;
    let bottom = top + disp_h;
    let inset_x = margin.min((disp_w - width).max(0.0) * 0.5);
    let inset_y = margin.min((disp_h - height).max(0.0) * 0.5);
    let min_x = left + inset_x;
    let max_x = (right - width - inset_x).max(min_x);
    let min_y = top + inset_y;
    let max_y = (bottom - height - inset_y).max(min_y);
    let clearance = f32::from(top_clearance).max(0.0);

    let (x, y) = if let Some(pt) = anchor {
        let x = (pt.x - width * 0.5).clamp(min_x, max_x);
        let vertical_mid = f32::midpoint(top, bottom);
        let below = target_os == TargetOs::MacOs || pt.y < vertical_mid;
        let raw_y = if below {
            pt.y + 6.0
        } else {
            pt.y - height - 8.0
        };
        (x, raw_y.clamp(min_y, max_y))
    } else {
        let unanchored_y = (top + clearance).max(min_y).clamp(min_y, max_y);
        ((right - width - margin).clamp(min_x, max_x), unanchored_y)
    };

    Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
}

/// Platform [`WindowOptions`] plan for opening the Quick-Glance popover.
#[derive(Debug)]
pub struct QuickGlanceWindowPlan {
    pub options: WindowOptions,
    pub target_bounds: Bounds<Pixels>,
}

/// Platform inputs required to plan native [`WindowOptions`] for Quick-Glance.
#[derive(Debug, Clone, Copy)]
pub struct QuickGlanceTarget {
    pub server: OverlayDisplayServer,
    pub anchor: Option<TrayAnchorPoint>,
    pub display_bounds: Bounds<Pixels>,
    pub display_id: Option<DisplayId>,
    pub peer_count: usize,
    pub target_os: TargetOs,
    pub chrome: PlatformChrome,
    pub wayland_layer_shell: bool,
}

/// Computes native [`WindowOptions`] matching the host OS/compositor for Quick-Glance.
#[must_use]
pub fn build_quick_glance_window_plan(spec: QuickGlanceTarget) -> QuickGlanceWindowPlan {
    build_quick_glance_window_plan_with_insets(spec, px(0.0))
}

/// Estimates popover height from `peer_count` while honoring `top_clearance` and avoiding `avoid_rect`
/// (both for unanchored top-right opens and tray-anchored opens that intersect an active HUD).
#[must_use]
pub fn quick_glance_window_bounds_avoiding(
    anchor: Option<TrayAnchorPoint>,
    display_bounds: Bounds<Pixels>,
    peer_count: usize,
    target_os: TargetOs,
    top_clearance: Pixels,
    avoid_rect: Option<Bounds<Pixels>>,
) -> Bounds<Pixels> {
    let bounds = quick_glance_window_bounds_with_insets(
        anchor,
        display_bounds,
        peer_count,
        target_os,
        top_clearance,
    );
    let Some(avoid) = avoid_rect else {
        return bounds;
    };
    if !crate::hud::bounds_overlap(bounds, avoid) {
        return bounds;
    }

    let margin = QUICK_GLANCE_MARGIN_PX;
    let disp_w = f32::from(display_bounds.size.width).max(0.0);
    let disp_h = f32::from(display_bounds.size.height).max(0.0);
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    let left = f32::from(display_bounds.origin.x);
    let top = f32::from(display_bounds.origin.y);
    let inset_x = margin.min((disp_w - width).max(0.0) * 0.5);
    let inset_y = margin.min((disp_h - height).max(0.0) * 0.5);
    let min_x = px(left + inset_x);
    let max_x = px((left + disp_w - width - inset_x).max(left + inset_x));
    let min_y = px(top + inset_y);
    let max_y = px((top + disp_h - height - inset_y).max(top + inset_y));
    let gap = px(margin);

    let candidates = [
        (avoid.bottom() + gap <= max_y).then(|| point(bounds.origin.x, avoid.bottom() + gap)),
        (avoid.origin.y - bounds.size.height - gap >= min_y)
            .then(|| point(bounds.origin.x, avoid.origin.y - bounds.size.height - gap)),
        (avoid.origin.x - bounds.size.width - gap >= min_x)
            .then(|| point(avoid.origin.x - bounds.size.width - gap, bounds.origin.y)),
        (avoid.right() + gap <= max_x).then(|| point(avoid.right() + gap, bounds.origin.y)),
    ];
    for origin in candidates.into_iter().flatten() {
        let candidate = Bounds::new(origin, bounds.size);
        if !crate::hud::bounds_overlap(candidate, avoid) {
            return candidate;
        }
    }
    bounds
}

/// Computes native [`WindowOptions`] for Quick-Glance while avoiding `top_clearance` when unanchored.
#[must_use]
pub fn build_quick_glance_window_plan_with_insets(
    spec: QuickGlanceTarget,
    top_clearance: Pixels,
) -> QuickGlanceWindowPlan {
    build_quick_glance_window_plan_avoiding(spec, top_clearance, None)
}

/// Computes native [`WindowOptions`] for Quick-Glance while avoiding `top_clearance` and `avoid_rect`.
#[must_use]
pub fn build_quick_glance_window_plan_avoiding(
    spec: QuickGlanceTarget,
    top_clearance: Pixels,
    avoid_rect: Option<Bounds<Pixels>>,
) -> QuickGlanceWindowPlan {
    let bounds = quick_glance_window_bounds_avoiding(
        spec.anchor,
        spec.display_bounds,
        spec.peer_count,
        spec.target_os,
        top_clearance,
        avoid_rect,
    );

    let (kind, window_background) = match spec.server {
        OverlayDisplayServer::MacOs | OverlayDisplayServer::Windows => {
            (WindowKind::PopUp, spec.chrome.window_background)
        }
        OverlayDisplayServer::Wayland if spec.wayland_layer_shell => {
            #[cfg(target_os = "linux")]
            {
                use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};

                let top_margin = (bounds.origin.y - spec.display_bounds.origin.y).max(px(0.0));
                let right_margin = (spec.display_bounds.right() - bounds.right()).max(px(0.0));
                let layer_opts = LayerShellOptions {
                    namespace: String::from("baro-quick-glance"),
                    layer: Layer::Overlay,
                    anchor: Anchor::TOP | Anchor::RIGHT,
                    exclusive_zone: None,
                    exclusive_edge: None,
                    margin: Some((top_margin, right_margin, px(0.0), px(0.0))),
                    keyboard_interactivity: KeyboardInteractivity::OnDemand,
                };
                (
                    WindowKind::LayerShell(layer_opts),
                    WindowBackgroundAppearance::Opaque,
                )
            }
            #[cfg(not(target_os = "linux"))]
            {
                (WindowKind::Floating, WindowBackgroundAppearance::Opaque)
            }
        }
        OverlayDisplayServer::Wayland
        | OverlayDisplayServer::X11
        | OverlayDisplayServer::Headless => {
            (WindowKind::Floating, WindowBackgroundAppearance::Opaque)
        }
    };

    QuickGlanceWindowPlan {
        options: WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: true,
            show: true,
            kind,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            display_id: spec.display_id,
            window_background,
            app_id: Some(String::from("baro-quick-glance")),
            ..Default::default()
        },
        target_bounds: bounds,
    }
}

/// Whether Quick-Glance uses an OS-native macOS `NSPanel` frame that owns outer corner rounding.
#[must_use]
pub const fn uses_native_panel_frame(server: OverlayDisplayServer) -> bool {
    matches!(server, OverlayDisplayServer::MacOs)
}

/// Interactive GPUI Quick-Glance tray popover anchored near the system tray / menu bar.
pub struct QuickGlanceView {
    main_view: WeakEntity<BaroGuiView>,
    focus_handle: FocusHandle,
    has_been_active: bool,
    native_panel_frame: bool,
    _observe_sub: Subscription,
    _activation_sub: Subscription,
}

impl fmt::Debug for QuickGlanceView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickGlanceView")
            .field("has_been_active", &self.has_been_active)
            .finish_non_exhaustive()
    }
}

impl Focusable for QuickGlanceView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl QuickGlanceView {
    /// Initializes Quick-Glance, focuses it for `Escape`, and closes when activation leaves it.
    pub fn new(
        main_view: &gpui::Entity<BaroGuiView>,
        native_panel_frame: bool,
        layer_shell: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::overlay_sys::configure_macos_metal_layer_memory(window);
        window.set_window_title("Baro Quick-Glance");
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let has_been_active = window.is_window_active();
        let observe_sub = cx.observe(main_view, |_, _, cx| cx.notify());
        let activation_sub = cx.observe_window_activation(window, move |this, window, cx| {
            if window.is_window_active() && layer_shell {
                // Sway can enter and leave a newly mapped layer in one event batch.
                cx.on_next_frame(window, |view, window, _| {
                    view.has_been_active = window.is_window_active();
                });
                cx.notify();
            } else if window.is_window_active() {
                this.has_been_active = true;
            } else if this.has_been_active
                && let Some(main) = this.main_view.upgrade()
            {
                main.update(cx, BaroGuiView::dismiss_quick_glance_on_blur);
            }
        });

        Self {
            main_view: main_view.downgrade(),
            focus_handle,
            has_been_active,
            native_panel_frame,
            _observe_sub: observe_sub,
            _activation_sub: activation_sub,
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        if event.is_held
            || stroke.modifiers.control
            || stroke.modifiers.platform
            || stroke.modifiers.alt
        {
            return;
        }
        let Some(main) = self.main_view.upgrade() else {
            return;
        };
        match stroke.key.as_str() {
            "escape" => main.update(cx, BaroGuiView::close_quick_glance),
            "enter" => main.update(cx, |gui, cx| {
                gui.close_quick_glance(cx);
                gui.request_open_main_window(cx);
            }),
            "h" => main.update(cx, |gui, cx| {
                gui.cycle_host_flushing_deferred();
                cx.notify();
            }),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for QuickGlanceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(main) = self.main_view.upgrade() else {
            let win_handle = window.window_handle();
            cx.defer(move |cx| {
                let _ = win_handle.update(cx, |_, win, _| win.remove_window());
            });
            return div().id("quick-glance-empty");
        };

        let (pal, chrome, model) = main.read_with(cx, |gui, _| {
            let pal = gui.palette();
            let chrome = gui.state.platform_chrome();
            let model = build_quick_glance_model(&gui.state, gui.is_hud_active());
            (pal, chrome, model)
        });

        let tag = model.theme_tag;
        // On macOS, GPUI's titled `NSPanel` clips to the native OS continuous corner mask and draws
        // the native rim; drawing a smaller GPUI rounded border gets sliced off at all four corners.
        let mut root = div()
            .id("quick-glance-root")
            .role(gpui::Role::Dialog)
            .aria_label(format!(
                "Quick-Glance · {} · {}",
                model.active_host_label, model.headline
            ))
            .aria_description("Press H to switch host, Enter to open Baro or Escape to dismiss.")
            .debug_selector(|| String::from("baro-quick-glance"))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .p_3()
            .bg(pal.bg_rail_surface)
            .text_color(pal.text_primary)
            .font_family(SANS_FONT)
            .font_features(tabular_features())
            .flex()
            .flex_col()
            .gap_2();
        if !self.native_panel_frame {
            root = root
                .rounded(px(chrome.modal_radius_px))
                .border_1()
                .border_color(pal.border_strong);
        }
        root.child(div().debug_selector(move || format!("baro-qg-theme-{tag}")))
            .child(Self::render_header(&model, &pal))
            .child(render_headline(&model, &pal))
            .child(Self::render_vitals(&model, &pal))
            .child(Self::render_peers(&model, &pal, chrome, cx))
            .child(Self::render_footer(
                &model,
                &pal,
                chrome.control_radius_px,
                cx,
            ))
    }
}

impl QuickGlanceView {
    fn render_header(model: &QuickGlanceModel, pal: &GuiPalette) -> Div {
        let stale = matches!(model.active_peer_status, PeerStatus::Reconnecting { .. });
        let status_color = if stale {
            pal.text_muted
        } else {
            pal.status_color(model.active_health)
        };
        let status_text = match model.active_peer_status {
            PeerStatus::Connecting => "Connecting",
            PeerStatus::Reconnecting { .. } => "Reconnecting",
            PeerStatus::Local | PeerStatus::LocalFallback { .. } | PeerStatus::Connected { .. } => {
                match model.active_health {
                    HealthState::Healthy => "Healthy",
                    HealthState::Notice => "Notice",
                    HealthState::Pressured => "Pressured",
                    HealthState::Stalled => "Stalled",
                }
            }
        };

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
                    .min_w_0()
                    .child(dot_badge(status_color))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .truncate()
                            .child(model.active_host_label.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(model.active_lens_label.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(status_color)
                            .child(status_text),
                    ),
            )
    }

    fn render_vitals(model: &QuickGlanceModel, pal: &GuiPalette) -> Div {
        let mut col = div()
            .py_1()
            .border_t_1()
            .border_b_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_col()
            .gap_1();

        if model.vitals.is_empty() {
            return col.child(
                div()
                    .text_xs()
                    .text_color(pal.text_muted)
                    .py_2()
                    .child("Waiting for active telemetry snapshot..."),
            );
        }

        for vital in &model.vitals {
            let fill = if vital.health == HealthState::Healthy {
                pal.accent
            } else {
                pal.status_color(vital.health)
            };
            let history = vital.history.clone();
            let show_trace = history.iter().filter(|s| s.norm.is_some()).take(2).count() == 2;
            let palette = *pal;
            let track_empty = pal.track_empty;
            let ratio = vital.pct.map(|pct| (pct / 100.0).clamp(0.0, 1.0));

            col = col.child(
                div()
                    .id(vital.label)
                    .role(gpui::Role::Group)
                    .aria_label(format!("{} {}", vital.label, vital.detail))
                    .h(px(20.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(42.0))
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(vital.label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(if show_trace { 16.0 } else { 6.0 }))
                            .child(
                                canvas(
                                    |bounds, _, _| bounds,
                                    move |bounds, _, window, _| {
                                        if show_trace {
                                            crate::view::paint_ribbon_series(
                                                bounds,
                                                bounds.size.width.into(),
                                                bounds.size.height.into(),
                                                &history,
                                                &palette,
                                                window,
                                            );
                                        } else if let Some(ratio) = ratio {
                                            paint_bullet_bar(
                                                bounds,
                                                ratio,
                                                track_empty,
                                                fill,
                                                window,
                                            );
                                        }
                                    },
                                )
                                .size_full(),
                            ),
                    )
                    .child(
                        div()
                            .w(px(58.0))
                            .text_right()
                            .font_family(MONO_FONT)
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .font_features(tabular_features())
                            .text_xs()
                            .text_color(pal.text_primary)
                            .child(vital.detail.clone()),
                    ),
            );
        }

        col
    }

    fn render_peers(
        model: &QuickGlanceModel,
        pal: &GuiPalette,
        chrome: PlatformChrome,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut list = div()
            .id("quick-glance-peers-scroll")
            .max_h(px(156.0))
            .overflow_y_scroll()
            .flex_1()
            .flex()
            .flex_col()
            .gap_0p5();

        for peer in &model.peers {
            let idx = peer.host_idx;
            let dot = if matches!(peer.status, PeerStatus::Reconnecting { .. }) {
                pal.text_muted
            } else {
                pal.status_color(peer.health)
            };
            let bg_active = pal.bg_hover;
            let text_color = if peer.is_active {
                pal.text_primary
            } else {
                pal.text_secondary
            };

            list = list.child(
                div()
                    .id(gpui::SharedString::from(format!("qg-host-row-{idx}")))
                    .role(gpui::Role::RadioButton)
                    .aria_label(format!("{} {}", peer.label, peer.summary))
                    .aria_toggled(peer.is_active.into())
                    .debug_selector(move || format!("baro-qg-host-{idx}"))
                    .relative()
                    .h(px(28.0))
                    .px_2()
                    .rounded(px(chrome.row_radius_px))
                    .when(peer.is_active, |el| el.bg(bg_active))
                    .hover(|s| s.bg(bg_active))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .when(chrome.fluent_active_indicator && peer.is_active, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(0.0))
                                .top(px(6.0))
                                .w(px(3.0))
                                .h(px(16.0))
                                .rounded(px(1.5))
                                .bg(pal.accent),
                        )
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let origin = peer.origin.clone();
                            move |this, _, _, cx| {
                                if let Some(main) = this.main_view.upgrade() {
                                    main.update(cx, |gui, cx| {
                                        let _ =
                                            gui.select_host_by_origin_flushing_deferred(&origin);
                                        cx.notify();
                                    });
                                }
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(dot_badge(dot))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(if peer.is_active {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(text_color)
                                    .truncate()
                                    .child(peer.label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .font_features(tabular_features())
                            .text_xs()
                            .text_color(pal.text_muted)
                            .flex_shrink_0()
                            .child(peer.summary.clone()),
                    ),
            );
        }

        list
    }

    fn render_footer(
        model: &QuickGlanceModel,
        pal: &GuiPalette,
        radius_px: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let hud_label = if model.hud_active {
            "HUD On"
        } else {
            "HUD Off"
        };

        div()
            .pt_1()
            .border_t_1()
            .border_color(pal.border_hairline)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(qg_button(
                "qg-open-btn",
                "baro-qg-open",
                "Open Baro",
                true,
                pal,
                radius_px,
                cx.listener(|this, _, _, cx| {
                    if let Some(main) = this.main_view.upgrade() {
                        main.update(cx, |gui, cx| {
                            gui.close_quick_glance(cx);
                            gui.request_open_main_window(cx);
                        });
                    }
                }),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(qg_button(
                        "qg-hud-btn",
                        "baro-qg-hud",
                        hud_label,
                        model.hud_active,
                        pal,
                        radius_px,
                        cx.listener(|this, _, window, cx| {
                            if let Some(main) = this.main_view.upgrade() {
                                main.update(cx, |gui, cx| gui.toggle_hud_overlay(window, cx));
                            }
                        }),
                    ))
                    .child(qg_button(
                        "qg-quit-btn",
                        "baro-qg-quit",
                        "Quit",
                        false,
                        pal,
                        radius_px,
                        cx.listener(|this, _, _, cx| {
                            if let Some(main) = this.main_view.upgrade() {
                                main.update(cx, |gui, cx| gui.request_quit_app(cx));
                            }
                        }),
                    )),
            )
    }
}

fn render_headline(model: &QuickGlanceModel, pal: &GuiPalette) -> Div {
    let text_color = if matches!(model.active_peer_status, PeerStatus::Reconnecting { .. }) {
        pal.text_muted
    } else if model.active_health == HealthState::Healthy {
        pal.text_secondary
    } else {
        pal.status_color(model.active_health)
    };
    div()
        .text_xs()
        .text_color(text_color)
        .truncate()
        .child(model.headline.clone())
}

fn qg_button(
    id: &'static str,
    debug_name: &'static str,
    label: &'static str,
    accent: bool,
    pal: &GuiPalette,
    radius_px: f32,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .debug_selector(move || String::from(debug_name))
        .whitespace_nowrap()
        .px_2p5()
        .py_1()
        .rounded(px(radius_px))
        .border_1()
        .border_color(if accent {
            pal.accent
        } else {
            pal.border_hairline
        })
        .bg(if accent {
            pal.accent_soft
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(pal.bg_hover).border_color(pal.border_strong))
        .cursor_pointer()
        .text_xs()
        .text_color(if accent {
            pal.accent_text
        } else {
            pal.text_secondary
        })
        .on_click(on_click)
        .child(label)
}
