//! Native GPUI Hardware Sizing modal (`S`): 48h/7d/30d rollup summary and Cede correlation view.

use baro_core::diagnostics::format_utc_timestamp_ms;
use baro_core::sizing::{RollupTier, SizingLoadState, SizingVerdictLevel, SizingWindow};
use gpui::{
    Context, Div, FontWeight, Hsla, MouseButton, Role, ScrollHandle, SharedString, Stateful, div,
    prelude::*, px,
};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{BaroGuiView, MONO_FONT, tabular_features, toolbar_btn};

/// Preset windows rendered as radio buttons inside [`SizingModalState`].
pub const SIZING_WINDOW_CHOICES: [(SizingWindow, &str, &str); 3] = [
    (SizingWindow::Hours48, "48h", "sizing-win-48h"),
    (SizingWindow::Days7, "7d", "sizing-win-7d"),
    (SizingWindow::Days30, "30d", "sizing-win-30d"),
];

/// Interactive state for the desktop GPUI Hardware Sizing modal overlay.
pub struct SizingModalState {
    pub open: bool,
    pub load: SizingLoadState,
    pub scroll: ScrollHandle,
}

impl Default for SizingModalState {
    fn default() -> Self {
        Self {
            open: false,
            load: SizingLoadState::default(),
            scroll: ScrollHandle::new(),
        }
    }
}

impl std::fmt::Debug for SizingModalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SizingModalState")
            .field("open", &self.open)
            .field("window", &self.load.window)
            .field("loading", &self.load.loading)
            .field("has_report", &self.load.report.is_some())
            .finish_non_exhaustive()
    }
}

impl SizingModalState {
    /// Closes the modal without discarding cached state.
    pub fn close(&mut self) {
        self.open = false;
    }
}

fn verdict_color(verdict: SizingVerdictLevel, pal: &GuiPalette) -> Hsla {
    match verdict {
        SizingVerdictLevel::UpgradeRecommended => pal.stall,
        SizingVerdictLevel::Watch => pal.pressure,
        SizingVerdictLevel::Headroom | SizingVerdictLevel::InsufficientData => pal.text_secondary,
    }
}

/// Renders the native GPUI Hardware Sizing overlay dialog.
pub(crate) fn render_sizing_modal(
    modal: &SizingModalState,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let radius = chrome.control_radius_px;
    let subtitle = modal.load.report.as_ref().map_or_else(
        || {
            format!(
                "Window: {} · Local SQLite rollups",
                modal.load.window.label()
            )
        },
        |r| {
            let host = r.host.as_ref().map_or("local host", |h| h.host_id.as_str());
            let tier = r.tier.map_or("none", RollupTier::as_str);
            let event_word = if r.event_count == 1 {
                "event"
            } else {
                "events"
            };
            format!(
                "{host} · {} · tier {tier} · {} buckets · {} {event_word}",
                r.overall.label(),
                r.bucket_count,
                r.event_count
            )
        },
    );

    div()
        .id("sizing-backdrop")
        .debug_selector(|| String::from("baro-sizing-backdrop"))
        .absolute()
        .inset_0()
        .occlude()
        .bg(pal.backdrop_scrim)
        .flex()
        .items_start()
        .justify_center()
        .p_4()
        .overflow_hidden()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_sizing_modal(cx)),
        )
        .child(
            div()
                .id("sizing-dialog")
                .role(Role::Dialog)
                .aria_label("Hardware sizing")
                .aria_description(subtitle.clone())
                .debug_selector(|| String::from("baro-sizing-dialog"))
                .w_full()
                .max_w(px(760.0))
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(render_header(&subtitle, pal))
                .child(render_controls(modal, pal, radius, cx))
                .child(render_body(modal, pal)),
        )
}

fn render_header(subtitle: &str, pal: &GuiPalette) -> Div {
    div()
        .px_4()
        .py_3()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_primary)
                .child("Hardware sizing"),
        )
        .child(
            div()
                .font_family(MONO_FONT)
                .font_features(tabular_features())
                .text_xs()
                .text_color(pal.text_secondary)
                .child(subtitle.to_owned()),
        )
}

fn render_controls(
    modal: &SizingModalState,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let mut group = div()
        .id("sizing-window-group")
        .role(Role::RadioGroup)
        .aria_label("Sizing window")
        .flex()
        .flex_row()
        .items_center()
        .gap_1();
    for (window, label, id) in SIZING_WINDOW_CHOICES {
        let active = modal.load.window == window;
        group = group.child(
            div()
                .id(SharedString::from(id))
                .role(Role::RadioButton)
                .aria_label(label)
                .aria_toggled(active.into())
                .px_2()
                .py_1()
                .rounded(px(radius))
                .border_1()
                .border_color(if active {
                    pal.accent
                } else {
                    pal.border_hairline
                })
                .bg(if active {
                    pal.accent_soft
                } else {
                    pal.bg_canvas
                })
                .text_xs()
                .text_color(if active {
                    pal.text_primary
                } else {
                    pal.text_secondary
                })
                .cursor_pointer()
                .hover(|s| s.bg(pal.bg_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_sizing_window(window, cx);
                }))
                .child(label),
        );
    }

    div()
        .px_4()
        .py_2()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(group)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(toolbar_btn(
                    "sizing-refresh-btn",
                    "Refresh",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| this.refresh_sizing_modal(cx)),
                ))
                .child(toolbar_btn(
                    "sizing-close-btn",
                    "Close",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| this.close_sizing_modal(cx)),
                )),
        )
}

fn render_body(modal: &SizingModalState, pal: &GuiPalette) -> Stateful<Div> {
    let mut body = div()
        .id("sizing-body-scroll")
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .track_scroll(&modal.scroll)
        .px_4()
        .py_3()
        .flex()
        .flex_col()
        .gap_2();

    if modal.load.loading {
        return body.child(
            div()
                .text_xs()
                .text_color(pal.text_secondary)
                .child("Loading local SQLite rollup history…"),
        );
    }
    if let Some(ref err) = modal.load.error {
        return body.child(
            div()
                .text_xs()
                .text_color(pal.stall)
                .child(format!("Error: {err}")),
        );
    }
    let Some(ref report) = modal.load.report else {
        return body.child(
            div()
                .text_xs()
                .text_color(pal.text_secondary)
                .child("No report loaded yet. Choose Refresh to query local rollups."),
        );
    };
    if report.bucket_count == 0 {
        return body.child(div().text_xs().text_color(pal.text_secondary).child(
            "Insufficient data in this window. Keep barod running to record 10s, 1m, and 5m rollups.",
        ));
    }

    for finding in &report.findings {
        body = body.child(render_finding_row(finding, pal));
    }
    append_cgroups_and_events(body, report, pal)
}

fn render_finding_row(
    finding: &baro_core::sizing::SubsystemSizingFinding,
    pal: &GuiPalette,
) -> Div {
    div()
        .pb_2()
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
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text_primary)
                        .child(finding.subsystem.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(verdict_color(finding.verdict, pal))
                        .child(finding.verdict.label()),
                ),
        )
        .child(
            div()
                .font_family(MONO_FONT)
                .font_features(tabular_features())
                .text_xs()
                .text_color(pal.text_secondary)
                .child(finding.summary.clone()),
        )
}

fn append_cgroups_and_events(
    mut body: Stateful<Div>,
    report: &baro_core::sizing::SizingReport,
    pal: &GuiPalette,
) -> Stateful<Div> {
    if !report.top_cgroups.is_empty() {
        body = body.child(
            div()
                .pt_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_secondary)
                .child("Top cgroups"),
        );
        for cg in &report.top_cgroups {
            let cpu_p95 = cg.cpu_pct.map_or(0.0, |p| p.p95);
            body = body.child(
                div()
                    .font_family(MONO_FONT)
                    .font_features(tabular_features())
                    .text_xs()
                    .text_color(pal.text_primary)
                    .child(format!(
                        "{} · p95 CPU {cpu_p95:.0}% · peak {:.1} GiB · OOM {}",
                        cg.path, cg.memory_peak_gib, cg.oom_kills_total
                    )),
            );
        }
    }

    if !report.events.is_empty() {
        body = body.child(
            div()
                .pt_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_secondary)
                .child("Recent events"),
        );
        for ev in report.events.iter().take(10) {
            body = body.child(
                div()
                    .font_family(MONO_FONT)
                    .font_features(tabular_features())
                    .text_xs()
                    .text_color(pal.text_secondary)
                    .child(format!(
                        "{} · {} · {}",
                        format_utc_timestamp_ms(ev.ts_ms),
                        ev.kind,
                        ev.detail
                    )),
            );
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{
        GuiAction, WorkspaceKeyOutcome, build_palette_commands, map_workspace_key,
    };

    #[test]
    fn sizing_shortcut_palette_and_modal_state_transitions() {
        assert_eq!(
            map_workspace_key("S", false, false),
            WorkspaceKeyOutcome::Action(GuiAction::ToggleSizing)
        );
        assert_eq!(
            map_workspace_key("s", false, false),
            WorkspaceKeyOutcome::Action(GuiAction::ToggleSizing)
        );
        assert_eq!(
            map_workspace_key("S", false, true),
            WorkspaceKeyOutcome::Ignore
        );
        let palette = build_palette_commands(&[], false, true, &["Auto"]);
        assert!(
            palette
                .iter()
                .any(|c| c.label == "Hardware sizing report" && c.action == GuiAction::ToggleSizing)
        );

        let mut modal = SizingModalState::default();
        assert!(!modal.open);
        modal.open = true;
        modal.load.show_demo(
            baro_core::sim::SimScenario::MlDataloader,
            SizingWindow::Days7,
        );
        assert!(modal.open);
        assert_eq!(modal.load.window, SizingWindow::Days7);
        assert!(modal.load.report.is_some());

        let stale_gen = modal.load.begin_live_load(SizingWindow::Days30);
        assert!(modal.load.loading);
        modal.load.show_demo(
            baro_core::sim::SimScenario::AgentsMemory,
            SizingWindow::Hours48,
        );
        assert!(
            !modal
                .load
                .apply_result(stale_gen, Err(String::from("stale")))
        );
        assert_eq!(modal.load.error, None);
        assert_eq!(modal.load.window, SizingWindow::Hours48);

        modal.close();
        assert!(!modal.open);
    }
}
