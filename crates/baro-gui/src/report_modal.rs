use baro_core::report::{BaselineStrategy, IncidentReport};
use baro_core::types::HealthState;
use gpui::{Context, Div, MouseButton, ScrollHandle, SharedString, Stateful, div, prelude::*, px};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{BaroGuiView, MONO_FONT, mono_text, scroll_overflow_indicator, toolbar_btn};

/// Returns the baseline provenance label aligned with Notice-bearing unconstrained periods.
pub(crate) fn baseline_strategy_label(report: &IncidentReport) -> &'static str {
    if report.baseline.strategy == BaselineStrategy::PrecedingContiguousHealthy
        && (report.baseline.selected_health == Some(HealthState::Notice)
            || report.baseline.rationale.contains("Notice")
            || report.baseline.rationale.contains("unconstrained"))
    {
        "Preceding contiguous unconstrained period"
    } else {
        report.baseline.strategy.label()
    }
}

/// Inputs required to render the incident-report preview/copy/export/reopen modal.
#[derive(Clone, Copy)]
pub(crate) struct ReportModalInput<'a> {
    pub(crate) report: Option<&'a IncidentReport>,
    pub(crate) is_reopened: bool,
    pub(crate) is_offline_session: bool,
    pub(crate) status: Option<&'a str>,
    pub(crate) scroll_handle: &'a ScrollHandle,
}

/// Renders the calm, occluding desktop incident-report preview/copy/export/reopen overlay.
pub(crate) fn render_report_modal(
    input: ReportModalInput<'_>,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let title = if input.is_offline_session || input.is_reopened {
        "Reopened incident report"
    } else {
        "Redacted incident report"
    };
    let subtitle = if input.is_offline_session {
        "Offline read-only viewer · Original host not required · Zero live connections"
    } else {
        "Omits command lines, absolute paths, private IDs, and unapproved task text"
    };
    let status_text = input.status.unwrap_or(if input.is_offline_session {
        "Offline report · read-only · zero live telemetry"
    } else {
        "Strict redaction active · local only · zero automatic upload"
    });
    let status_is_error = status_text.starts_with("Copy ") && status_text.contains("failed:")
        || status_text.starts_with("Export failed:")
        || status_text.starts_with("Reopen failed:")
        || status_text.starts_with("Unable to ");

    div()
        .id("report-backdrop")
        .debug_selector(|| String::from("baro-report-backdrop"))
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
            cx.listener(|this, _, _, cx| {
                this.close_report_modal();
                cx.notify();
            }),
        )
        .child(
            div()
                .id("report-dialog")
                .role(gpui::Role::Dialog)
                .aria_label(title)
                .aria_description(subtitle)
                .aria_active_descendant()
                .debug_selector(|| String::from("baro-report-dialog"))
                .w_full()
                .max_w(px(720.0))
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
                .child(render_report_header(
                    title,
                    subtitle,
                    input.is_offline_session,
                    pal,
                    chrome.control_radius_px,
                    cx,
                ))
                .child(render_report_actions(pal, chrome.control_radius_px, cx))
                .child(render_report_status_bar(status_text, status_is_error, pal))
                .children(input.report.map(|rep| render_report_meta_strip(rep, pal)))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(render_report_body(input.report, pal, input.scroll_handle))
                        .child(scroll_overflow_indicator(
                            input.scroll_handle.clone(),
                            pal.bg_rail,
                            pal,
                            "baro-report-scroll-cue",
                        )),
                ),
        )
}

fn render_report_status_bar(
    status_text: &str,
    status_is_error: bool,
    pal: &GuiPalette,
) -> Stateful<Div> {
    div()
        .id("report-status")
        .role(if status_is_error {
            gpui::Role::Alert
        } else {
            gpui::Role::Status
        })
        .aria_label(status_text.to_owned())
        .aria_value(status_text.to_owned())
        .debug_selector(|| String::from("baro-report-status"))
        .px_3()
        .py_1p5()
        .border_b_1()
        .border_color(pal.border_hairline)
        .bg(pal.bg_hover)
        .text_xs()
        .text_color(if status_is_error {
            pal.stall
        } else {
            pal.text_secondary
        })
        .child(status_text.to_owned())
}

fn render_report_header(
    title: &'static str,
    subtitle: &'static str,
    is_offline_session: bool,
    pal: &GuiPalette,
    control_radius_px: f32,
    cx: &mut Context<BaroGuiView>,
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
                .flex()
                .flex_col()
                .gap_0p5()
                .min_w(px(0.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .when(is_offline_session, |el| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(pal.accent_soft)
                                    .text_xs()
                                    .text_color(pal.accent_text)
                                    .child("Offline"),
                            )
                        }),
                )
                .child(div().text_xs().text_color(pal.text_muted).child(subtitle)),
        )
        .child(toolbar_btn(
            "report-close-btn",
            "Esc",
            false,
            pal,
            control_radius_px,
            cx.listener(|this, _, _, cx| {
                this.close_report_modal();
                cx.notify();
            }),
        ))
}

fn render_report_actions(
    pal: &GuiPalette,
    control_radius_px: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    div()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .child(toolbar_btn(
                    "report-copy-json-btn",
                    "Copy JSON  c",
                    false,
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        this.copy_report_json(cx);
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "report-copy-summary-btn",
                    "Copy summary  m",
                    false,
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        this.copy_report_summary(cx);
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "report-export-btn",
                    "Export  x",
                    false,
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        this.export_report_local();
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "report-reopen-btn",
                    "Reopen  o",
                    false,
                    pal,
                    control_radius_px,
                    cx.listener(|this, _, _, cx| {
                        this.reopen_saved_report();
                        cx.notify();
                    }),
                )),
        )
        .child(
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child("j/k scroll"),
        )
}

fn render_report_meta_strip(report: &IncidentReport, pal: &GuiPalette) -> Stateful<Div> {
    let marker_note = format!(
        "Markers {} ({} rej, {} flood)",
        report.task_markers.markers.len(),
        report.task_markers.rejected_malformed_count,
        report.task_markers.dropped_flood_count,
    );
    let schema_text = format!("{} v{}", report.schema, report.schema_version);
    let host_text = format!("Host {}", report.host_alias.as_str());
    let coverage_text = format!("Coverage {}", report.coverage.status.label());
    let baseline_text = format!("Baseline {}", baseline_strategy_label(report));
    let summary =
        format!("{schema_text} · {host_text} · {coverage_text} · {baseline_text} · {marker_note}");
    div()
        .id("report-meta")
        .role(gpui::Role::Group)
        .aria_label(summary)
        .px_3()
        .py_1p5()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_3()
        .child(mono_text(&schema_text, pal.text_secondary))
        .child(mono_text(&host_text, pal.text_primary))
        .child(mono_text(&coverage_text, pal.text_secondary))
        .child(mono_text(&baseline_text, pal.text_secondary))
        .child(mono_text(&marker_note, pal.text_muted))
}

fn render_report_body(
    report: Option<&IncidentReport>,
    pal: &GuiPalette,
    scroll_handle: &ScrollHandle,
) -> Stateful<Div> {
    let mut body = div()
        .id("report-body-scroll")
        .role(gpui::Role::Group)
        .aria_label("Incident report summary")
        .debug_selector(|| String::from("baro-report-body"))
        .track_scroll(scroll_handle)
        .flex_1()
        .min_h(px(0.0))
        .max_h(px(400.0))
        .overflow_y_scroll()
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_0p5();

    let Some(report) = report else {
        return body.child(
            div()
                .id("report-empty")
                .role(gpui::Role::Label)
                .aria_label("No incident report available yet.")
                .aria_value("No incident report available yet.")
                .py_3()
                .text_xs()
                .text_color(pal.text_muted)
                .child("No incident report available yet."),
        );
    };

    for (idx, line) in report.render_text_summary().lines().enumerate() {
        let is_heading = !line.starts_with(' ') && line.ends_with(':');
        let trimmed = line.trim();
        body = body.child(
            div()
                .id(SharedString::from(format!("report-line-{idx}")))
                .when(!trimmed.is_empty(), |el| {
                    el.role(gpui::Role::Label)
                        .aria_label(trimmed.to_owned())
                        .aria_value(trimmed.to_owned())
                })
                .font_family(MONO_FONT)
                .text_xs()
                .text_color(if is_heading {
                    pal.text_primary
                } else {
                    pal.text_secondary
                })
                .when(is_heading, |el| {
                    el.pt_1p5().font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .child(if line.is_empty() {
                    String::from(" ")
                } else {
                    line.to_owned()
                }),
        );
    }

    body
}
