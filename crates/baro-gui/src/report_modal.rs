use baro_core::report::IncidentReport;
use gpui::{Context, Div, MouseButton, ScrollHandle, SharedString, Stateful, div, prelude::*, px};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{BaroGuiView, MONO_FONT, mono_text, toolbar_btn};

/// Renders the calm, occluding desktop incident-report preview/copy/export/reopen overlay.
pub(crate) fn render_report_modal(
    report: Option<&IncidentReport>,
    is_reopened: bool,
    status: Option<&str>,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    scroll_handle: &ScrollHandle,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let title = if is_reopened {
        "Reopened incident report"
    } else {
        "Redacted incident report"
    };
    let status_text =
        status.unwrap_or("Strict redaction active · local only · zero automatic upload");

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
                    pal,
                    chrome.control_radius_px,
                    cx,
                ))
                .child(render_report_actions(pal, chrome.control_radius_px, cx))
                .child(
                    div()
                        .debug_selector(|| String::from("baro-report-status"))
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(pal.border_hairline)
                        .bg(pal.bg_hover)
                        .text_xs()
                        .text_color(pal.text_secondary)
                        .child(status_text.to_owned()),
                )
                .children(report.map(|rep| render_report_meta_strip(rep, pal)))
                .child(render_report_body(report, pal, scroll_handle)),
        )
}

fn render_report_header(
    title: &'static str,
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
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(div().text_xs().text_color(pal.text_muted).child(
                    "Omits command lines, absolute paths, private IDs, and unapproved task text",
                )),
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

fn render_report_meta_strip(report: &IncidentReport, pal: &GuiPalette) -> Div {
    let marker_note = format!(
        "Markers {} ({} rej, {} flood)",
        report.task_markers.markers.len(),
        report.task_markers.rejected_malformed_count,
        report.task_markers.dropped_flood_count,
    );
    div()
        .px_3()
        .py_1p5()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_3()
        .child(mono_text(
            &format!("{} v{}", report.schema, report.schema_version),
            pal.text_secondary,
        ))
        .child(mono_text(
            &format!("Host {}", report.host_alias.as_str()),
            pal.text_primary,
        ))
        .child(mono_text(
            &format!("Coverage {}", report.coverage.status.label()),
            pal.text_secondary,
        ))
        .child(mono_text(
            &format!("Baseline {}", report.baseline.strategy.label()),
            pal.text_secondary,
        ))
        .child(mono_text(&marker_note, pal.text_muted))
}

fn render_report_body(
    report: Option<&IncidentReport>,
    pal: &GuiPalette,
    scroll_handle: &ScrollHandle,
) -> Stateful<Div> {
    let mut body = div()
        .id("report-body-scroll")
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
                .py_3()
                .text_xs()
                .text_color(pal.text_muted)
                .child("No incident report available yet."),
        );
    };

    for (idx, line) in report.render_text_summary().lines().enumerate() {
        let is_heading = !line.starts_with(' ') && line.ends_with(':');
        body = body.child(
            div()
                .id(SharedString::from(format!("report-line-{idx}")))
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
