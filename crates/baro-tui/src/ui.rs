use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use baro_core::automation::attribute_workload;
use baro_core::history::HistoryStore;
use baro_core::hosts::{PeerStatus, PeerSummary};
use baro_core::lens::{EvaluatedView, evaluate_frame_health, evaluate_gpu_health};
use baro_core::presentation::{
    HistoryPeaks, history_span, network_rate, power_label, short_directory,
};
use baro_core::profiles::Metric;
use baro_core::types::{
    AttentionBucket, Celsius, GpuMetrics, HealthState, Lens, SystemSnapshot, Watts,
    format_event_count, format_rate, format_uptime,
};
use baro_core::workloads::StabilizedWorkload;

use crate::app::{AppState, ComparisonNotice, ComparisonState, InputMode, SettingsTab};
use crate::client_prefs::ClientPrefsField;
use crate::settings::{
    ActiveDaemonState, ConfirmDaemonAction, PendingSettingsOp, SettingsBannerKind, SettingsField,
    SettingsTarget,
};
use crate::theme::ThemePalette;

const SPARK_GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Renders the calm, borderless `baro` terminal dashboard across Full, Compact, and Narrow Split sizes.
pub fn render(frame: &mut Frame<'_>, state: &AppState) {
    let palette = &state.palette;
    let area = frame.area();

    if palette.bg != Color::Reset {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.bg)),
            area,
        );
    }

    if state.input_mode == InputMode::LensSwitcher {
        render_lens_switcher(frame, area, state, palette);
        return;
    }
    if state.input_mode == InputMode::LensManager {
        crate::ui_manage::render_lens_manager(frame, area, state, palette);
        return;
    }
    if state.input_mode == InputMode::HostManager {
        crate::ui_manage::render_host_manager(frame, area, state, palette);
        return;
    }
    if state.input_mode == InputMode::FleetOverview {
        crate::fleet_ui::render_fleet_overview(frame, area, state, palette);
        return;
    }
    if state.input_mode == InputMode::Settings {
        render_settings(frame, area, state, palette);
        return;
    }
    if state.input_mode == InputMode::Help {
        render_help(frame, area, state, palette);
        return;
    }
    if state.input_mode == InputMode::Backup {
        crate::backup_ui::render_backup(frame, area, &state.backup_ui, palette);
        return;
    }
    if state.input_mode == InputMode::Diagnostics {
        crate::diagnostics_ui::render_diagnostics(frame, area, &state.diagnostics, palette);
        return;
    }
    if state.input_mode == InputMode::Sizing {
        crate::sizing_ui::render_sizing_modal(frame, area, &state.sizing, palette);
        return;
    }
    if state.input_mode == InputMode::Mcp {
        crate::mcp_ui::render_mcp_panel(frame, area, &state.mcp, palette);
        return;
    }

    let Some(snap) = state.active_snapshot() else {
        if state.is_scrubbed()
            && !matches!(
                state.input_mode,
                InputMode::HostSwitcher | InputMode::ReportPreview
            )
        {
            let host = state.active_host_label().unwrap_or("local");
            let lines = vec![
                Line::styled(truncate(host, usize::from(area.width)), palette.accent),
                Line::raw("Selected sample expired."),
                Line::raw("[l] Return to live"),
            ];
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }
        render_empty_state(frame, area, state, palette);
        return;
    };

    let Some(eval) = state.evaluated() else {
        return;
    };

    let is_full = area.width >= 100 && area.height >= 26;
    let is_compact = !is_full && area.width >= 70 && area.height >= 16;

    if state.input_mode == InputMode::ReportPreview {
        render_report_preview_screen(
            frame,
            area,
            state,
            &snap,
            &eval,
            palette,
            is_narrow_layout(area),
        );
        return;
    }

    if is_full {
        render_full(frame, area, state, &snap, &eval, palette);
    } else if is_compact {
        render_compact(frame, area, state, &snap, &eval, palette);
    } else {
        render_narrow(frame, area, state, &snap, &eval, palette);
    }
}

/// Fixed-geometry borderless report preview layout anchored to constant rows so live telemetry
/// stalls, anomalies, or auto-lens switches never shift the open preview vertically.
fn render_report_preview_screen(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
    narrow: bool,
) {
    if narrow {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);
        let [hdr, preview_area, ftr] = [
            chunks.first().copied().unwrap_or(area),
            chunks.get(1).copied().unwrap_or(area),
            chunks.get(2).copied().unwrap_or(area),
        ];
        render_header(frame, hdr, state, snap, eval, palette, true);
        render_report_preview(frame, preview_area, state, palette);
        render_footer(frame, ftr, state, palette, true);
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    let [hdr, r1, preview_area, r2, ftr] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
        chunks.get(3).copied().unwrap_or(area),
        chunks.get(4).copied().unwrap_or(area),
    ];
    render_header(frame, hdr, state, snap, eval, palette, false);
    render_hairline(frame, r1, palette);
    render_report_preview(frame, preview_area, state, palette);
    render_hairline(frame, r2, palette);
    render_footer(frame, ftr, state, palette, false);
}

struct InlineBodyLayout {
    work_min: u16,
    comp_lines: Vec<Line<'static>>,
    comp_h: u16,
    comp_rule: u16,
    inline_insp_h: u16,
    insp_rule: u16,
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-27): Shared height allocator across Full, Compact, and Narrow tiers avoids duplicating comparison/inspector row-budget math.
fn compute_inline_body_layout(
    state: &AppState,
    avail: u16,
    width: u16,
    show_inline: bool,
    allow_inline_reserve: bool,
    allow_inline_show: bool,
    work_min: u16,
    comp_cap: u16,
    insp_cap: u16,
    tight_avail_threshold: u16,
    palette: &ThemePalette,
) -> InlineBodyLayout {
    let inline_reserve = if show_inline && allow_inline_reserve {
        if avail < tight_avail_threshold { 5 } else { 6 }
    } else {
        0
    };
    let comp_max = avail
        .saturating_sub(work_min + inline_reserve + 1)
        .min(comp_cap);
    let comp_lines = active_comparison_lines(state, comp_max, width, palette);
    let comp_h = u16::try_from(comp_lines.len()).unwrap_or(0);
    let comp_rule = u16::from(comp_h > 0);
    let inline_insp_h = if show_inline && allow_inline_show {
        avail
            .saturating_sub(comp_rule + comp_h + work_min + 1)
            .min(insp_cap)
    } else {
        0
    };
    let insp_rule = u16::from(inline_insp_h > 0);
    InlineBodyLayout {
        work_min,
        comp_lines,
        comp_h,
        comp_rule,
        inline_insp_h,
        insp_rule,
    }
}

fn render_top_status_line(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    if let Some(msg) = state.active_notice() {
        render_lens_notice(frame, area, msg, palette);
    } else if let Some(reason) = state.auto_reason() {
        render_auto_reason(frame, area, &reason, palette);
    }
}

fn should_collapse_multi_gpu(
    area_height: u16,
    ribbon_divider: u16,
    ribbon_h: u16,
    show_inline: bool,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
) -> bool {
    show_inline
        && state.has_comparison_state()
        && snap.gpus.len() > 1
        && area_height
            .saturating_sub(7 + ribbon_divider + ribbon_h + subsystem_line_count(snap, eval, true))
            < 9
}

fn render_optional_anomaly(
    frame: &mut Frame<'_>,
    area: Rect,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let banner = baro_core::explain::banner_verdict(eval);
    render_anomaly(
        frame,
        area,
        banner.state,
        banner.title,
        banner.detail,
        palette,
    );
}

fn render_full(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let ribbon_h = ribbon_height(eval);
    let ribbon_divider = u16::from(ribbon_h > 0);
    let show_inspector = should_show_inspector(state);
    let show_inline = show_inspector && area.width < 112;
    let collapse_multi_gpu = should_collapse_multi_gpu(
        area.height,
        ribbon_divider,
        ribbon_h,
        show_inline,
        state,
        snap,
        eval,
    );
    let sub_rows = subsystem_line_count(snap, eval, !collapse_multi_gpu);
    let base_reserved = 7 + ribbon_divider + ribbon_h + sub_rows;
    let avail = area.height.saturating_sub(base_reserved);
    let work_min = if show_inline {
        if avail <= 9 { 2 } else { 3 }
    } else {
        4
    };
    let layout = compute_inline_body_layout(
        state,
        avail,
        area.width,
        show_inline,
        true,
        true,
        work_min,
        8,
        8,
        11,
        palette,
    );

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(ribbon_divider),
        Constraint::Length(ribbon_h),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(sub_rows),
        Constraint::Length(layout.comp_rule),
        Constraint::Length(layout.comp_h),
        Constraint::Length(1),
        Constraint::Min(layout.work_min),
        Constraint::Length(layout.insp_rule),
        Constraint::Length(layout.inline_insp_h),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    let slot = |idx| chunks.get(idx).copied().unwrap_or(area);

    render_header(frame, slot(0), state, snap, eval, palette, false);
    render_top_status_line(frame, slot(1), state, palette);
    if ribbon_h > 0 {
        render_hairline(frame, slot(2), palette);
        render_pressure_ribbon(frame, slot(3), state, snap, eval, palette);
    }
    render_optional_anomaly(frame, slot(4), eval, palette);
    render_hairline(frame, slot(5), palette);
    render_subsystems(
        frame,
        slot(6),
        state,
        snap,
        eval,
        palette,
        SubsystemLayout::wide(ribbon_h, !collapse_multi_gpu),
    );
    if layout.comp_h > 0 {
        render_hairline(frame, slot(7), palette);
        frame.render_widget(Paragraph::new(layout.comp_lines), slot(8));
    }
    render_hairline(frame, slot(9), palette);
    if layout.insp_rule > 0 {
        render_hairline(frame, slot(11), palette);
    }
    render_dashboard_body(
        frame,
        DashboardBody {
            work_area: slot(10),
            insp_area: slot(12),
            side_inspector: show_inspector && area.width >= 112,
            inline_insp_h: layout.inline_insp_h,
            narrow: false,
        },
        state,
        eval,
        palette,
    );
    render_hairline(frame, slot(13), palette);
    render_footer(frame, slot(14), state, palette, false);
}

fn render_compact(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let auto_reason = state.auto_reason();
    let notice = state.active_notice();
    let auto_h = 1;
    let anomaly_h = 1;
    let sub_rows = subsystem_line_count(snap, eval, false);
    let show_inspector = should_show_inspector(state);
    let base_reserved = 1 + auto_h + 1 + anomaly_h + sub_rows + 1 + 1 + 1;
    let avail = area.height.saturating_sub(base_reserved);
    let work_min = if show_inspector && avail <= 9 { 2 } else { 3 };
    let layout = compute_inline_body_layout(
        state,
        avail,
        area.width,
        show_inspector,
        true,
        true,
        work_min,
        7,
        7,
        11,
        palette,
    );

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(auto_h),
        Constraint::Length(1),
        Constraint::Length(anomaly_h),
        Constraint::Length(sub_rows),
        Constraint::Length(layout.comp_rule),
        Constraint::Length(layout.comp_h),
        Constraint::Length(1),
        Constraint::Min(layout.work_min),
        Constraint::Length(layout.insp_rule),
        Constraint::Length(layout.inline_insp_h),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    let slot = |idx| chunks.get(idx).copied().unwrap_or(area);

    render_header(frame, slot(0), state, snap, eval, palette, false);
    if let Some(msg) = notice {
        render_lens_notice(frame, slot(1), msg, palette);
    } else if let Some(reason) = &auto_reason {
        render_auto_reason(frame, slot(1), reason, palette);
    }
    render_hairline(frame, slot(2), palette);
    render_optional_anomaly(frame, slot(3), eval, palette);
    render_subsystems(
        frame,
        slot(4),
        state,
        snap,
        eval,
        palette,
        SubsystemLayout::Compact,
    );
    if layout.comp_h > 0 {
        render_hairline(frame, slot(5), palette);
        frame.render_widget(Paragraph::new(layout.comp_lines), slot(6));
    }
    render_hairline(frame, slot(7), palette);
    if layout.insp_rule > 0 {
        render_hairline(frame, slot(9), palette);
    }
    render_dashboard_body(
        frame,
        DashboardBody {
            work_area: slot(8),
            insp_area: slot(10),
            side_inspector: false,
            inline_insp_h: layout.inline_insp_h,
            narrow: false,
        },
        state,
        eval,
        palette,
    );
    render_hairline(frame, slot(11), palette);
    render_footer(frame, slot(12), state, palette, false);
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-27): Narrow status priority helper keeps render_narrow concise with fixed row slots.
fn render_narrow_status_rows(
    frame: &mut Frame<'_>,
    primary: Rect,
    secondary: Rect,
    secondary_h: u16,
    auto_reason: Option<&str>,
    notice: Option<&str>,
    notice_first: bool,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let banner = baro_core::explain::banner_verdict(eval);
    let active_pressured =
        (banner.state >= HealthState::Pressured && !notice_first).then_some(banner);
    if let Some(active) = active_pressured {
        render_anomaly(
            frame,
            primary,
            active.state,
            active.title,
            active.detail,
            palette,
        );
        if secondary_h > 0 {
            if let Some(msg) = notice {
                render_lens_notice(frame, secondary, msg, palette);
            } else if let Some(reason) = auto_reason {
                render_auto_reason(frame, secondary, reason, palette);
            }
        }
    } else if let Some(msg) = notice {
        render_lens_notice(frame, primary, msg, palette);
        if secondary_h > 0 && banner.state != HealthState::Healthy {
            render_anomaly(
                frame,
                secondary,
                banner.state,
                banner.title,
                banner.detail,
                palette,
            );
        }
    } else if let Some(reason) = auto_reason {
        render_auto_reason(frame, primary, reason, palette);
        if secondary_h > 0 && banner.state != HealthState::Healthy {
            render_anomaly(
                frame,
                secondary,
                banner.state,
                banner.title,
                banner.detail,
                palette,
            );
        }
    } else {
        render_anomaly(
            frame,
            primary,
            banner.state,
            banner.title,
            banner.detail,
            palette,
        );
    }
}

fn render_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let notice = if area.height >= 12 {
        state.active_notice()
    } else {
        None
    };
    let auto_reason = if notice.is_none() && area.height >= 12 {
        state.auto_reason()
    } else {
        None
    };
    let primary_status_h = u16::from(area.height >= 12);
    let show_inspector = should_show_inspector(state);
    let sub_rows = narrow_subsystem_count(eval);
    // Drop the secondary `Auto:` status row first when both Comparison and inline Inspector are
    // open on a short terminal (e.g. 45x20 Gaming/Auto) so Comparison never starves to 0 rows.
    let min_height_with_secondary = 14 + primary_status_h + sub_rows;
    let secondary_fits = area.height >= 18
        && !(show_inspector
            && state.has_comparison_state()
            && area.height < min_height_with_secondary);
    // A failed debug-state write must stay visible beside an active anomaly, so it keeps its own
    // row where one fits and otherwise takes the primary row.
    let has_debug_notice = state.debug_state_notice.is_some();
    let secondary_status_h = u16::from(
        (has_debug_notice && area.height >= 15)
            || ((auto_reason.is_some() || notice.is_some()) && secondary_fits),
    );
    let debug_notice_first = has_debug_notice && secondary_status_h == 0;
    let base_reserved = 1 + primary_status_h + secondary_status_h + 1 + sub_rows + 1 + 1;
    let avail = area.height.saturating_sub(base_reserved);
    // The debug-state row would otherwise take the last comparison row on a short terminal (e.g.
    // 45x20 Gaming), so the workload list gives one up. Eight body rows is the only budget where
    // that helps: nine already fit a comparison row, and seven cannot fit one either way.
    let debug_notice_squeezes_comparison =
        has_debug_notice && show_inspector && state.has_comparison_state() && avail == 8;
    let work_min = match (show_inspector, debug_notice_squeezes_comparison) {
        (true, true) => 1,
        (true, false) => 2,
        (false, _) => 3,
    };
    let insp_cap = if avail <= 10 { 6 } else { 7 };
    let layout = compute_inline_body_layout(
        state,
        avail,
        area.width,
        show_inspector,
        area.height >= 14,
        area.height >= 13,
        work_min,
        7,
        insp_cap,
        12,
        palette,
    );
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(primary_status_h),
        Constraint::Length(secondary_status_h),
        Constraint::Length(1),
        Constraint::Length(sub_rows),
        Constraint::Length(layout.comp_rule),
        Constraint::Length(layout.comp_h),
        Constraint::Length(1),
        Constraint::Min(layout.work_min),
        Constraint::Length(layout.insp_rule),
        Constraint::Length(layout.inline_insp_h),
        Constraint::Length(1),
    ])
    .split(area);
    let slot = |idx| chunks.get(idx).copied().unwrap_or(area);

    render_header(frame, slot(0), state, snap, eval, palette, true);
    render_narrow_status_rows(
        frame,
        slot(1),
        slot(2),
        secondary_status_h,
        auto_reason.as_deref(),
        notice,
        debug_notice_first,
        eval,
        palette,
    );
    render_hairline(frame, slot(3), palette);
    render_subsystems_narrow(frame, slot(4), snap, eval, palette);
    if layout.comp_h > 0 {
        render_hairline(frame, slot(5), palette);
        frame.render_widget(Paragraph::new(layout.comp_lines), slot(6));
    }
    render_hairline(frame, slot(7), palette);
    if layout.insp_rule > 0 {
        render_hairline(frame, slot(9), palette);
    }
    render_dashboard_body(
        frame,
        DashboardBody {
            work_area: slot(8),
            insp_area: slot(10),
            side_inspector: false,
            inline_insp_h: layout.inline_insp_h,
            narrow: true,
        },
        state,
        eval,
        palette,
    );
    render_footer(frame, slot(11), state, palette, true);
}

#[derive(Clone, Copy)]
struct DashboardBody {
    work_area: Rect,
    insp_area: Rect,
    side_inspector: bool,
    inline_insp_h: u16,
    narrow: bool,
}

fn should_show_inspector(state: &AppState) -> bool {
    state.input_mode != InputMode::HostSwitcher && state.inspector_open
}

fn active_comparison_lines(
    state: &AppState,
    comp_max: u16,
    width: u16,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    if state.input_mode != InputMode::HostSwitcher && state.has_comparison_state() && comp_max > 0 {
        comparison_lines(state, usize::from(comp_max), usize::from(width), palette)
    } else {
        Vec::new()
    }
}

fn render_dashboard_body(
    frame: &mut Frame<'_>,
    body: DashboardBody,
    state: &AppState,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    if state.input_mode == InputMode::HostSwitcher {
        render_host_switcher(frame, body.work_area, state, palette);
    } else if body.side_inspector {
        let cols = Layout::horizontal([
            Constraint::Percentage(63),
            Constraint::Length(2),
            Constraint::Fill(1),
        ])
        .split(body.work_area);
        let left = cols.first().copied().unwrap_or(body.work_area);
        let right = cols.get(2).copied().unwrap_or(body.work_area);
        render_workloads(frame, left, state, eval, palette, false);
        render_inspector(frame, right, state, palette);
    } else {
        render_workloads(frame, body.work_area, state, eval, palette, body.narrow);
        if body.inline_insp_h > 0 {
            render_inspector(frame, body.insp_area, state, palette);
        }
    }
}

fn render_auto_reason(frame: &mut Frame<'_>, area: Rect, reason: &str, palette: &ThemePalette) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let prefix = " Auto: ";
    let budget = width.saturating_sub(display_width(prefix));
    let line = Line::from(vec![
        Span::styled(prefix, Style::default().fg(palette.accent)),
        Span::styled(
            truncate(reason, budget),
            Style::default().fg(palette.text_secondary),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_lens_notice(frame: &mut Frame<'_>, area: Rect, notice: &str, palette: &ThemePalette) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let prefix = " Notice: ";
    let budget = width.saturating_sub(display_width(prefix));
    let line = Line::from(vec![
        Span::styled(prefix, Style::default().fg(palette.pressure)),
        Span::styled(
            truncate(notice, budget),
            Style::default().fg(palette.text_secondary),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn comparison_lines(
    state: &AppState,
    max_rows: usize,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    if max_rows == 0 || width == 0 {
        return Vec::new();
    }
    match state.comparison_state() {
        ComparisonState::Inactive => Vec::new(),
        ComparisonState::Notice(notice) => {
            vec![comparison_notice_line(notice, width, palette)]
        }
        ComparisonState::Ready { comparison, .. } => {
            if max_rows < 3
                && let Some(period) = comparison.baseline_period
            {
                let label = if comparison.partial && max_rows == 1 {
                    format!("Partial · {}", period.label())
                } else {
                    period.label()
                };
                let mut out = vec![Line::from(Span::styled(
                    truncate(&format!(" {label}"), width),
                    Style::default().fg(palette.text_secondary),
                ))];
                if max_rows == 2 {
                    let detail = if comparison.partial {
                        "Partial process data. Same members only.".to_owned()
                    } else {
                        format!(
                            "{} -> {}",
                            comparison.before_health.label(),
                            comparison.after_health.label()
                        )
                    };
                    out.push(Line::from(Span::styled(
                        truncate(&format!(" {detail}"), width),
                        Style::default().fg(palette.text_secondary),
                    )));
                }
                return out;
            }
            let base_rows = comparison.lines(0).len();
            let show_title = max_rows >= base_rows + 2;
            let limit = max_rows
                .saturating_sub(usize::from(show_title) + base_rows)
                .min(3);
            let mut out = Vec::with_capacity(max_rows);
            if show_title {
                let host = comparison.host.as_str();
                let recorded_host = if state.active_host_label() == Some(host) {
                    String::new()
                } else {
                    truncate(&format!("  Host {host}"), width.saturating_sub(22))
                };
                out.push(Line::from(vec![
                    Span::styled(
                        " Comparison",
                        Style::default()
                            .fg(palette.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("  [P] Clear", Style::default().fg(palette.text_secondary)),
                    Span::styled(recorded_host, Style::default().fg(palette.text_secondary)),
                ]));
            }
            for (idx, raw) in comparison.lines(limit).into_iter().enumerate() {
                let color = if idx == 0 {
                    palette.accent
                } else if idx == 1 {
                    match comparison.after_health {
                        HealthState::Healthy => palette.text_primary,
                        HealthState::Notice => palette.text_secondary,
                        HealthState::Pressured => palette.pressure,
                        HealthState::Stalled => palette.stall,
                    }
                } else if comparison.partial && idx + 1 == base_rows {
                    palette.text_secondary
                } else {
                    palette.text_primary
                };
                out.push(Line::from(Span::styled(
                    truncate(&format!(" {raw}"), width),
                    Style::default().fg(color),
                )));
            }
            if comparison.partial
                && out.len() > max_rows
                && let Some(warning) = out.pop()
            {
                out.truncate(max_rows.saturating_sub(1));
                out.push(warning);
            } else {
                out.truncate(max_rows);
            }
            out
        }
    }
}

fn comparison_notice_line(
    notice: ComparisonNotice,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let narrow = width < 70;
    let body = match notice {
        ComparisonNotice::SameSample { baseline_ms } if !narrow => {
            format!("baseline pinned ({baseline_ms} ms). Step ] or wait. [P] Clear")
        }
        ComparisonNotice::SameSample { .. } => {
            String::from("baseline pinned. Step ] or wait. [P] Clear")
        }
        ComparisonNotice::InvalidOrder { .. } if !narrow => {
            String::from("selected sample is before pinned baseline. Step ] or [P] Clear")
        }
        ComparisonNotice::InvalidOrder { .. } => {
            String::from("selected is before baseline. Step ] or [P] Clear")
        }
        ComparisonNotice::HostMismatch => {
            String::from("cannot compare across different hosts. [P] Clear")
        }
        ComparisonNotice::BaselineEvicted { .. } if !narrow => {
            String::from("pinned baseline rolled out of history. [p] Pin new  [P] Clear")
        }
        ComparisonNotice::BaselineEvicted { .. } => {
            String::from("baseline rolled out. [p] Pin new  [P] Clear")
        }
        ComparisonNotice::NoPrecedingHealthy => {
            String::from("no earlier clear baseline. [P] Clear")
        }
        ComparisonNotice::NoSpikeInHistory => {
            String::from("no spike in retained history. [P] Clear")
        }
    };
    let prefix = " Compare: ";
    let budget = width.saturating_sub(display_width(prefix));
    Line::from(vec![
        Span::styled(prefix, Style::default().fg(palette.accent)),
        Span::styled(
            truncate(&body, budget),
            Style::default().fg(palette.text_secondary),
        ),
    ])
}

fn ribbon_height(eval: &EvaluatedView) -> u16 {
    let tracks = ribbon_track_count(eval);
    if eval.ribbon && tracks > 0 {
        1 + tracks
    } else {
        0
    }
}

fn ribbon_track_count(eval: &EvaluatedView) -> u16 {
    u16::from(eval.shows(Metric::Cpu))
        + u16::from(eval.shows(Metric::Memory))
        + u16::from(eval.shows(Metric::Gpu) || eval.shows(Metric::Frame))
        + u16::from(eval.shows(Metric::Storage))
        + u16::from(eval.shows(Metric::Network))
}

fn subsystem_line_count(snap: &SystemSnapshot, eval: &EvaluatedView, is_full: bool) -> u16 {
    let frame_row = u16::from(eval.shows(Metric::Frame));
    let gpu_rows = if !eval.shows(Metric::Gpu) {
        0
    } else if is_full && snap.gpus.len() > 1 {
        snap.gpus.len().min(3) as u16
    } else {
        1
    };
    let io_net_rows =
        u16::from(eval.shows(Metric::Storage)) + u16::from(eval.shows(Metric::Network));
    let top_cg_row = u16::from(
        is_full && baro_core::presentation::top_active_cgroup_summary(&snap.cgroups).is_some(),
    );
    u16::from(eval.shows(Metric::Cpu))
        + u16::from(eval.shows(Metric::Memory))
        + gpu_rows
        + frame_row
        + io_net_rows
        + top_cg_row
}

fn narrow_subsystem_count(eval: &EvaluatedView) -> u16 {
    [
        Metric::Cpu,
        Metric::Memory,
        Metric::Frame,
        Metric::Gpu,
        Metric::Storage,
        Metric::Network,
    ]
    .into_iter()
    .filter(|metric| eval.shows(*metric))
    .count() as u16
}

fn header_offset_label(
    state: &AppState,
    latest_ts_ms: u64,
    disconnected: bool,
    scrubbed: bool,
    width: u16,
) -> (String, bool) {
    let recent_gap = state.active_stale_gaps().last().filter(|g| {
        g.is_recent(
            latest_ts_ms,
            baro_core::pairing::StaleGapMarker::RECENT_DISPLAY_WINDOW_MS,
        )
    });
    match (scrubbed, state.active_index()) {
        _ if disconnected => (String::from("Stale"), false),
        (true, Some(idx)) => {
            let secs = state.history.offset_secs(idx).unwrap_or(0);
            let txt = if width < 60 {
                format!("-{secs}s")
            } else {
                format!("Paused -{secs}s")
            };
            (txt, false)
        }
        _ if recent_gap.is_some() => {
            let secs = recent_gap
                .map_or(0, |g| g.duration_ms().div_ceil(1_000))
                .max(1);
            let txt = if width < 60 {
                format!("Gap {secs}s")
            } else {
                format!("Live · gap {secs}s")
            };
            (txt, true)
        }
        _ => (String::from("Live"), false),
    }
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
    narrow: bool,
) {
    let status_color = health_color(eval.health, palette);
    let scrubbed = state.is_scrubbed();
    let disconnected = state.last_poll_error.is_some()
        || state
            .active_host_status()
            .is_some_and(PeerStatus::is_waiting);
    let (offset_str, _has_live_gap) =
        header_offset_label(state, snap.timestamp_ms, disconnected, scrubbed, area.width);
    let power_str = power_label(snap);
    let display_host = state.active_host_label().unwrap_or(snap.host.id.as_str());
    let width = usize::from(area.width);
    let host_style = Style::default().fg(palette.accent);
    let mut spans = vec![Span::styled(
        if state.settings.demo_mode {
            " Demo "
        } else {
            " baro "
        },
        Style::default()
            .fg(palette.text_primary)
            .add_modifier(Modifier::BOLD),
    )];
    let lens_label = if state.is_previewing_lens() {
        format!("{} (preview)", eval.label)
    } else {
        eval.label.clone()
    };
    if let Some(PeerStatus::LocalFallback { reason }) = state.active_host_status() {
        let warning_budget = width.saturating_sub(10);
        let warning = truncate(&format!("  {reason}"), warning_budget);
        spans.push(Span::styled(
            truncate(
                display_host,
                width.saturating_sub(6 + display_width(&warning)),
            ),
            host_style,
        ));
        spans.push(Span::styled(warning, Style::default().fg(palette.pressure)));
    } else {
        let show_meta = !narrow && width >= 86;
        let host_width = if state.host_count() > 1 { 20 } else { 13 };
        let compact = width < 60;
        let lens_width = if width >= 60 {
            16
        } else if compact {
            8
        } else {
            10
        };
        let show_lens = width >= 43 && (state.host_count() <= 1 || width >= 55);
        let health_width = if compact { 12 } else { 13 };
        // Keep offset width fixed across Live / Paused / Stale / Live-gap so header anchors never shift.
        let offset_width = if compact { 9 } else { 16 };
        let suffix = if show_lens { lens_width } else { 0 } + health_width + offset_width;
        let actual_host_width = width.saturating_sub(7 + suffix).clamp(4, host_width);
        spans.extend(header_host_spans(
            state,
            display_host,
            actual_host_width,
            palette,
        ));
        if show_meta {
            let meta_width = width.saturating_sub(7 + actual_host_width + suffix);
            let meta_fields = [
                ContextField::new(format_uptime(snap.host.uptime_secs), 0),
                ContextField::new(power_str, 1),
            ];
            let meta_fit = fit_context_fields(&meta_fields, meta_width.saturating_sub(1));
            spans.push(Span::styled(
                pad_right(&meta_fit, meta_width),
                Style::default().fg(palette.text_secondary),
            ));
        }
        if show_lens {
            let lens_fit = truncate(&lens_label, lens_width.saturating_sub(1));
            spans.push(Span::styled(
                pad_right(&lens_fit, lens_width),
                Style::default().fg(palette.text_secondary),
            ));
        }
        spans.push(Span::styled(
            pad_right(&format!("● {}", eval.health.label()), health_width),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            truncate(&offset_str, offset_width),
            Style::default().fg(if scrubbed {
                palette.accent
            } else {
                palette.text_secondary
            }),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn header_host_spans(
    state: &AppState,
    display_host: &str,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Span<'static>> {
    let peer_count = if state.host_count() > 1 {
        format!(
            " ({}/{})",
            state.active_host_index() + 1,
            state.host_count()
        )
    } else {
        String::new()
    };
    let background_alert = if state.host_count() > 1 {
        state.any_background_peer_alert()
    } else {
        None
    };

    let host_style = Style::default().fg(palette.accent);
    let mut spans = Vec::new();
    let badge_width = usize::from(state.host_count() > 1) * 2;
    let name_budget = width.saturating_sub(display_width(&peer_count) + badge_width);
    let name = truncate(display_host, name_budget);
    spans.push(Span::styled(format!("{name}{peer_count}"), host_style));
    if state.host_count() > 1 {
        spans.push(Span::styled(
            if background_alert.is_some() {
                " !"
            } else {
                "  "
            },
            Style::default().fg(background_alert.map_or(palette.text_secondary, |health| {
                health_color(health, palette)
            })),
        ));
    }
    let used = display_width(&name) + display_width(&peer_count) + badge_width;
    spans.push(Span::raw(" ".repeat(width.saturating_sub(used) + 1)));

    spans
}

pub(crate) fn render_hairline(frame: &mut Frame<'_>, area: Rect, palette: &ThemePalette) {
    let rule = "─".repeat(usize::from(area.width));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            rule,
            Style::default().fg(palette.hairline),
        ))),
        area,
    );
}

struct RibbonPoint {
    value: Option<f32>,
    state: HealthState,
}

fn bucket_history_tracks(
    history: &HistoryStore,
    eval: &EvaluatedView,
    width: usize,
    active_idx: usize,
    show_frametime: bool,
) -> ([Vec<RibbonPoint>; 5], usize) {
    let len = history.len();
    if len == 0 || width == 0 {
        return (std::array::from_fn(|_| Vec::new()), 0);
    }

    let bucket_count = width.min(len);
    let mut cpu = Vec::with_capacity(bucket_count);
    let mut mem = Vec::with_capacity(bucket_count);
    let mut gpu = Vec::with_capacity(bucket_count);
    let mut io = Vec::with_capacity(bucket_count);
    let mut net = Vec::with_capacity(bucket_count);

    for b in 0..bucket_count {
        let start = (b * len) / bucket_count;
        let end = (((b + 1) * len) / bucket_count).max(start + 1).min(len);

        let mut cpu_max = (0.0_f32, HealthState::Healthy);
        let mut mem_max = (0.0_f32, HealthState::Healthy);
        let mut gpu_max = None::<(f32, HealthState)>;
        let mut io_max = (0.0_f32, HealthState::Healthy);
        let mut net_max = HealthState::Healthy;

        for idx in start..end {
            let Some(frame) = history.frame(idx) else {
                continue;
            };
            let st = eval.ribbon_subsystems_for_frame(frame);
            let cv = frame.cpu().total_pct.value();
            if st.cpu > cpu_max.1 || (st.cpu == cpu_max.1 && cv >= cpu_max.0) {
                cpu_max = (cv, st.cpu);
            }
            let mv = frame.memory().used_pct.value();
            if st.memory > mem_max.1 || (st.memory == mem_max.1 && mv >= mem_max.0) {
                mem_max = (mv, st.memory);
            }
            let gpu_sample = if show_frametime {
                frame.frame().map(|f| {
                    (
                        ((f.frametime_ms.value() / 24.0) * 100.0).min(100.0),
                        baro_core::lens::evaluate_frame_metrics_health(frame.frame()),
                    )
                })
            } else {
                busiest_gpu(frame.gpus()).map(|gpu| (gpu.busy_pct.value(), st.gpu))
            };
            if let Some((value, health)) = gpu_sample
                && gpu_max.is_none_or(|(peak, peak_health)| {
                    health > peak_health || (health == peak_health && value >= peak)
                })
            {
                gpu_max = gpu_sample;
            }
            let iv = frame.storage().busy_pct.value();
            net_max = net_max.max(st.network);
            if st.storage > io_max.1 || (st.storage == io_max.1 && iv >= io_max.0) {
                io_max = (iv, st.storage);
            }
        }

        cpu.push(RibbonPoint {
            value: Some(cpu_max.0),
            state: cpu_max.1,
        });
        mem.push(RibbonPoint {
            value: Some(mem_max.0),
            state: mem_max.1,
        });
        gpu.push(RibbonPoint {
            value: gpu_max.map(|(value, _)| value),
            state: gpu_max.map_or(HealthState::Healthy, |(_, health)| health),
        });
        io.push(RibbonPoint {
            value: Some(io_max.0),
            state: io_max.1,
        });
        net.push(RibbonPoint {
            value: Some(if net_max > HealthState::Healthy {
                100.0
            } else {
                0.0
            }),
            state: net_max,
        });
    }

    let cursor_col = ((active_idx * bucket_count) / len).min(bucket_count.saturating_sub(1));
    ([cpu, mem, gpu, io, net], cursor_col)
}

fn render_pressure_ribbon(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let active_idx = state.active_index().unwrap_or(0);
    let track_width = usize::from(area.width.saturating_sub(24)).max(12);
    let show_frametime =
        eval.shows(Metric::Frame) && (!eval.shows(Metric::Gpu) || snap.frame.is_some());
    let ([cpu_pts, mem_pts, gpu_pts, io_pts, net_pts], cursor_col) = bucket_history_tracks(
        &state.history,
        eval,
        track_width,
        active_idx,
        show_frametime,
    );
    let show_cursor = state.is_scrubbed();
    let pin_idx = state.pinned_baseline_index();
    let len = state.history.len();
    let bucket_count = track_width.min(len);
    let pin_col = pin_idx
        .filter(|_| len > 0 && bucket_count > 0)
        .map(|idx| ((idx * bucket_count) / len).min(bucket_count.saturating_sub(1)));
    let peaks = HistoryPeaks::from_history(&state.history);
    let (graphics, gpu_label) = if show_frametime {
        (Metric::Frame, "Frm ")
    } else {
        (Metric::Gpu, "GPU ")
    };

    let cursor = RibbonCursor {
        active: show_cursor.then_some(cursor_col),
        pinned: pin_col,
    };
    let mut rows = vec![ribbon_title(
        state,
        active_idx,
        pin_idx,
        area.width,
        eval.shows(Metric::Network),
        palette,
    )];
    for (metric, label, points) in [
        (Metric::Cpu, "CPU ", cpu_pts),
        (Metric::Memory, "Mem ", mem_pts),
        (graphics, gpu_label, gpu_pts),
        (Metric::Storage, "I/O ", io_pts),
        (Metric::Network, "Net ", net_pts),
    ] {
        if eval.shows(metric) {
            rows.push(ribbon_line(
                label,
                &points,
                cursor,
                track_width,
                &peaks.label(metric),
                palette,
            ));
        }
    }
    frame.render_widget(Paragraph::new(rows), area);
}

fn ribbon_title(
    state: &AppState,
    active_idx: usize,
    pin_idx: Option<usize>,
    width: u16,
    network: bool,
    palette: &ThemePalette,
) -> Line<'static> {
    let events = if network {
        " · • Net drops/errors"
    } else {
        ""
    };
    let mut title_spans = vec![
        Span::styled(
            " Pressure ribbon ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("({}) · ! constraint{events}", history_span(&state.history)),
            Style::default().fg(palette.text_secondary),
        ),
    ];
    if let Some(banner) = ribbon_cursor_banner(state, active_idx, pin_idx) {
        let occupied: usize = title_spans.iter().map(Span::width).sum();
        let remaining = usize::from(width).saturating_sub(occupied);
        title_spans.push(Span::styled(
            truncate(&banner, remaining),
            Style::default().fg(palette.accent),
        ));
    }

    Line::from(title_spans)
}

fn ribbon_cursor_banner(
    state: &AppState,
    active_idx: usize,
    pin_idx: Option<usize>,
) -> Option<String> {
    if state.is_scrubbed() {
        let secs = state.history.offset_secs(active_idx).unwrap_or(0);
        return Some(match pin_idx {
            Some(b_idx) => {
                let pin_secs = state.history.offset_secs(b_idx).unwrap_or(0);
                format!("  -{secs}s (scrubbed, pin -{pin_secs}s)")
            }
            None => format!("  -{secs}s (scrubbed)"),
        });
    }
    let b_idx = pin_idx?;
    let pin_secs = state.history.offset_secs(b_idx).unwrap_or(0);
    Some(format!("  -{pin_secs}s (pinned baseline)"))
}

#[derive(Clone, Copy)]
struct RibbonCursor {
    active: Option<usize>,
    pinned: Option<usize>,
}

fn ribbon_line<'a>(
    label: &'a str,
    points: &[RibbonPoint],
    cursor: RibbonCursor,
    width: usize,
    peak: &str,
    palette: &ThemePalette,
) -> Line<'a> {
    let mut spans = vec![Span::styled(
        format!(" {label}"),
        Style::default().fg(palette.text_secondary),
    )];

    for (pos, pt) in points.iter().enumerate() {
        let glyph = if label == "Net " {
            if pt.state == HealthState::Healthy {
                '·'
            } else {
                '•'
            }
        } else {
            pt.value.map_or(' ', |value| {
                // Four vertical levels keep a long history trace from becoming a solid area.
                let level = ((value / 100.0).clamp(0.0, 0.999) * 4.0).floor() as usize;
                ['⣀', '⠤', '⠒', '⠉'].get(level).copied().unwrap_or('⠉')
            })
        };
        let glyph = if pt.state >= HealthState::Pressured {
            '!'
        } else {
            glyph
        };
        let color = match pt.state {
            HealthState::Healthy => palette.accent,
            HealthState::Notice => palette.text_secondary,
            HealthState::Pressured => palette.pressure,
            HealthState::Stalled => palette.stall,
        };
        let style = if cursor.active == Some(pos) {
            Style::default()
                .fg(palette.text_primary)
                .bg(palette.surface_hover)
        } else if cursor.pinned == Some(pos) {
            Style::default()
                .fg(color)
                .add_modifier(Modifier::UNDERLINED)
        } else {
            Style::default().fg(color)
        };
        spans.push(Span::styled(glyph.to_string(), style));
    }

    if points.len() < width {
        spans.push(Span::styled(
            " ".repeat(width - points.len()),
            Style::default().fg(palette.track_empty),
        ));
    }

    spans.push(Span::styled(
        format!("  Peak {peak:>10}"),
        Style::default().fg(palette.text_secondary),
    ));
    Line::from(spans)
}

fn render_anomaly(
    frame: &mut Frame<'_>,
    area: Rect,
    state: HealthState,
    title: &str,
    detail: &str,
    palette: &ThemePalette,
) {
    let color = health_color(state, palette);
    let width = usize::from(area.width);
    let title = truncate(title, width.saturating_sub(3));
    let budget = width.saturating_sub(display_width(&title) + 5);
    let mut fitted = String::new();
    if display_width(detail) <= budget {
        fitted.push_str(detail);
    } else {
        for seg in detail.split(" · ") {
            let next_len = if fitted.is_empty() {
                display_width(seg)
            } else {
                display_width(&fitted) + 3 + display_width(seg)
            };
            if next_len > budget {
                break;
            }
            if !fitted.is_empty() {
                fitted.push_str(" · ");
            }
            fitted.push_str(seg);
        }
        if fitted.is_empty() {
            let fallback = [
                detail.split(", ").next().unwrap_or_default(),
                detail.split(" / ").next().unwrap_or_default(),
            ]
            .into_iter()
            .find(|text| display_width(text) <= budget)
            .unwrap_or_default();
            fitted.push_str(fallback);
        }
    }
    let title_style = if state == HealthState::Healthy {
        Style::default().fg(palette.text_secondary)
    } else {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    };
    let line = Line::from(vec![
        Span::styled(" ● ", Style::default().fg(color)),
        Span::styled(format!("{title}  "), title_style),
        Span::styled(fitted, Style::default().fg(palette.text_secondary)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubsystemLayout {
    Compact,
    Wide { expand_multi_gpu: bool },
    WithRibbon { expand_multi_gpu: bool },
}

impl SubsystemLayout {
    fn wide(ribbon_height: u16, expand_multi_gpu: bool) -> Self {
        if ribbon_height > 0 {
            Self::WithRibbon { expand_multi_gpu }
        } else {
            Self::Wide { expand_multi_gpu }
        }
    }

    fn expand_multi_gpu(self) -> bool {
        match self {
            Self::Compact => false,
            Self::Wide { expand_multi_gpu } | Self::WithRibbon { expand_multi_gpu } => {
                expand_multi_gpu
            }
        }
    }

    fn has_ribbon(self) -> bool {
        matches!(self, Self::WithRibbon { .. })
    }

    fn spark_len(self) -> usize {
        if self.has_ribbon() { 0 } else { 8 }
    }
}

fn render_subsystems(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
    layout: SubsystemLayout,
) {
    let active_idx = state.active_index().unwrap_or(0);
    let width = usize::from(area.width);
    let sub = eval.subsystems;
    let spark_len = layout.spark_len();
    let mut lines = Vec::new();

    append_frametime_row(
        &mut lines, state, snap, eval, active_idx, layout, width, palette,
    );

    let mut cpu_fields = vec![
        ContextField::new(fmt_opt_temp(snap.cpu.temp_c), 1),
        ContextField::new(fmt_opt_watts(snap.cpu.power_w), 1),
        ContextField::new(format!("runq {}", snap.cpu.run_queue_len), 2),
    ];
    if let Some(p) = snap.cpu.psi {
        cpu_fields.push(ContextField::new(
            format!("{:.1}% psi", p.primary_some().value()),
            0,
        ));
    }
    let mem_fields = format_memory_context_fields(&snap.memory, eval.effective_lens);

    let cpu_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.cpu().total_pct.value()
    });
    let mem_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.memory().used_pct.value()
    });

    if eval.shows(Metric::Cpu) {
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "CPU",
                pct: snap.cpu.total_pct.value(),
                val_label: &format!("{:5.0}%", snap.cpu.total_pct.value()),
                state: sub.cpu,
                spark: &cpu_spark,
                fields: &cpu_fields,
                layout,
                width,
            },
            palette,
        ));
    }
    if eval.shows(Metric::Memory) {
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Memory",
                pct: snap.memory.used_pct.value(),
                val_label: &format!("{:5.0}%", snap.memory.used_pct.value()),
                state: sub.memory,
                spark: &mem_spark,
                fields: &mem_fields,
                layout,
                width,
            },
            palette,
        ));
    }
    if eval.shows(Metric::Gpu) {
        append_gpu_rows(
            &mut lines, state, snap, sub.gpu, active_idx, layout, width, palette,
        );
    }
    append_io_net_rows(
        &mut lines, state, snap, eval, active_idx, layout, width, palette,
    );
    if layout.expand_multi_gpu()
        && let Some(cg) = baro_core::presentation::top_active_cgroup_summary(&snap.cgroups)
    {
        let color = if snap.cgroups.iter().any(|c| c.oom_kills_delta > 0) {
            palette.stall
        } else {
            palette.text_secondary
        };
        lines.push(Line::from(Span::styled(
            truncate(&format!(" Top host cgroup  {cg}"), width),
            Style::default().fg(color),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

struct ContextField {
    text: String,
    compact: Option<String>,
    priority: u8,
}

impl ContextField {
    fn new(text: impl Into<String>, priority: u8) -> Self {
        Self {
            text: text.into(),
            compact: None,
            priority,
        }
    }

    fn with_compact(text: impl Into<String>, compact: impl Into<String>, priority: u8) -> Self {
        Self {
            text: text.into(),
            compact: Some(compact.into()),
            priority,
        }
    }
}

fn fit_context_fields(fields: &[ContextField], budget: usize) -> String {
    let mut active: Vec<(&str, Option<&str>, u8)> = fields
        .iter()
        .filter(|f| !f.text.is_empty())
        .map(|f| (f.text.as_str(), f.compact.as_deref(), f.priority))
        .collect();

    let total_width = |items: &[(&str, Option<&str>, u8)]| -> usize {
        if items.is_empty() {
            return 0;
        }
        items
            .iter()
            .map(|(t, _, _)| display_width(t))
            .sum::<usize>()
            + 2 * items.len().saturating_sub(1)
    };

    while total_width(&active) > budget && !active.is_empty() {
        let min_prio = active.iter().map(|(_, _, p)| *p).min().unwrap_or(0);
        let max_prio = active.iter().map(|(_, _, p)| *p).max().unwrap_or(0);
        if max_prio > min_prio
            && let Some(pos) = active.iter().rposition(|(_, _, p)| *p == max_prio)
        {
            let _ = active.remove(pos);
            continue;
        }
        if let Some(item) = active.iter_mut().rev().find(|(cur, compact, _)| {
            compact.is_some_and(|c| display_width(c) < display_width(cur))
        }) && let Some(c) = item.1.take()
        {
            item.0 = c;
            continue;
        }
        let _ = active.pop();
    }

    let mut out = String::new();
    for (text, _, _) in active {
        if !out.is_empty() {
            out.push_str("  ");
        }
        out.push_str(text);
    }
    out
}

fn format_memory_context_fields(
    mem: &baro_core::types::MemoryMetrics,
    lens: Lens,
) -> Vec<ContextField> {
    let pressure = mem.psi.map_or_else(
        || format!("Pressure score {:.0}/100", mem.pressure_pct.value()),
        |psi| {
            format!(
                "Wait {:.1}% some/{:.1}% full",
                psi.primary_some().value(),
                psi.full_avg10.value()
            )
        },
    );
    let mut fields = vec![
        ContextField::new(pressure, 0),
        ContextField::new(format!("Avail {}", mem.available.format_compact()), 1),
    ];
    if let Some(comp) = mem.compressed {
        fields.push(ContextField::new(
            format!("Comp {}", comp.format_compact()),
            2,
        ));
    } else if mem.active_anon.as_u64() > 0 || mem.cache.as_u64() > 0 {
        fields.push(ContextField::new(
            format!("Anon {}", mem.active_anon.format_compact()),
            2,
        ));
        if lens != Lens::Agents {
            fields.push(ContextField::new(
                format!("Cache {}", mem.cache.format_compact()),
                3,
            ));
        }
    }
    fields.push(ContextField::new(
        format!("Swap {}", mem.swap_used.format_compact()),
        3,
    ));
    if let Some(note) = baro_core::presentation::memory_vmstat_note(mem) {
        let prio = if note.starts_with("OOM +") { 1 } else { 2 };
        fields.push(ContextField::new(note, prio));
    }
    fields
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-25): Subsystem row helper threads explicit area width for atomic field fitting.
fn append_frametime_row(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    active_idx: usize,
    layout: SubsystemLayout,
    width: usize,
    palette: &ThemePalette,
) {
    if !eval.shows(Metric::Frame) {
        return;
    }
    let spark_len = layout.spark_len();
    let ft_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.frame()
            .map(|fr| ((fr.frametime_ms.value() / 24.0) * 100.0).min(100.0))
    });
    if let Some(f) = &snap.frame {
        let fields = [
            ContextField::new(format!("1% low {:.0} fps", f.one_pct_low_fps.value()), 0),
            ContextField::new(format!("GPU busy {:.1}ms", f.gpu_busy_ms.value()), 1),
            ContextField::new(f.target_name.as_str(), 2),
        ];
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Frametime",
                pct: ((f.frametime_ms.value() / 24.0) * 100.0).min(100.0),
                val_label: &format!("{:>4.1}ms", f.frametime_ms.value()),
                state: evaluate_frame_health(snap),
                spark: &ft_spark,
                fields: &fields,
                layout,
                width,
            },
            palette,
        ));
    } else {
        let fields = [ContextField::new("Waiting for active frame stream", 0)];
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Frametime",
                pct: 0.0,
                val_label: "    --",
                state: HealthState::Healthy,
                spark: &ft_spark,
                fields: &fields,
                layout,
                width,
            },
            palette,
        ));
    }
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-25): Subsystem row helper threads explicit area width for atomic field fitting.
fn append_io_net_rows(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    active_idx: usize,
    layout: SubsystemLayout,
    width: usize,
    palette: &ThemePalette,
) {
    let sub = eval.subsystems;
    let spark_len = layout.spark_len();
    let io_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.storage().busy_pct.value()
    });
    let show_storage = eval.shows(Metric::Storage);
    let show_network = eval.shows(Metric::Network);
    if show_storage {
        let io_ctx = baro_core::presentation::storage_context(&snap.storage);
        let io_fields: Vec<ContextField> = io_ctx
            .split("  ")
            .enumerate()
            .map(|(i, s)| ContextField::new(s, u8::try_from(i).unwrap_or(3)))
            .collect();
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Storage",
                pct: snap.storage.busy_pct.value(),
                val_label: &format!("{:5.0}%", snap.storage.busy_pct.value()),
                state: sub.storage,
                spark: &io_spark,
                fields: &io_fields,
                layout,
                width,
            },
            palette,
        ));
    }
    if show_network {
        let net_fields = network_context_fields(snap);
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Network",
                pct: 0.0,
                val_label: &format!("{:>6}", format_rate(network_rate(snap))),
                state: sub.network,
                spark: "",
                fields: &net_fields,
                layout,
                width,
            },
            palette,
        ));
    }
}

fn network_context_fields(snap: &SystemSnapshot) -> [ContextField; 4] {
    let rx = format_rate(snap.network.recv_bytes_per_sec);
    let tx = format_rate(snap.network.send_bytes_per_sec);
    let drops = format_event_count(snap.network.drops_per_sec);
    let errs = format_event_count(snap.network.errs_per_sec);
    // Reserve fixed tabular widths (`Rx {:>7}`, `Tx {:>7}`, `{:>4}/s drops`, `{:>4}/s errors`)
    // and width-only priorities (`drops`/`errors` > `Rx` > `Tx`) so readings never shift
    // horizontally across digit growth or independent zero/non-zero counter transitions.
    // Compact forms (`{:>4}d/s`, `{:>4}e/s`) keep both drops and errors visible below 45 cols.
    [
        ContextField::new(format!("Rx {rx:>7}"), 1),
        ContextField::new(format!("Tx {tx:>7}"), 2),
        ContextField::with_compact(format!("{drops:>4}/s drops"), format!("{drops:>4}d/s"), 0),
        ContextField::with_compact(format!("{errs:>4}/s errors"), format!("{errs:>4}e/s"), 0),
    ]
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-25): Subsystem row helper threads explicit area width for atomic field fitting.
fn append_gpu_rows(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    snap: &SystemSnapshot,
    gpu_state: HealthState,
    active_idx: usize,
    layout: SubsystemLayout,
    width: usize,
    palette: &ThemePalette,
) {
    let spark_len = layout.spark_len();
    let gpu_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.gpus().iter().map(|g| g.busy_pct.value()).reduce(f32::max)
    });

    if snap.gpus.is_empty() {
        let fields = [ContextField::new("GPU telemetry unavailable", 0)];
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "GPU",
                pct: 0.0,
                val_label: "    --",
                state: HealthState::Healthy,
                spark: &gpu_spark,
                fields: &fields,
                layout,
                width,
            },
            palette,
        ));
        return;
    }

    if layout.expand_multi_gpu() && snap.gpus.len() > 1 {
        let extra_gpus = snap.gpus.len().saturating_sub(3);
        let hidden_throttled = throttled_gpu_indices(snap.gpus.get(3..).unwrap_or(&[]));
        for (idx, g) in snap.gpus.iter().take(3).enumerate() {
            let gpu_index = g.index;
            let label = format!("GPU {gpu_index}");
            let single_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
                s.gpus()
                    .iter()
                    .find(|gpu| gpu.index == gpu_index)
                    .map(|gpu| gpu.busy_pct.value())
            });
            let mut fields = Vec::with_capacity(6);
            if g.throttled {
                fields.push(ContextField::new("Throttling", 0));
            }
            if idx == 2 && extra_gpus > 0 {
                if hidden_throttled.is_empty() {
                    fields.push(ContextField::new(format!("(+{extra_gpus} more)"), 0));
                } else {
                    let full = format!(
                        "(+{extra_gpus} more: GPU {} throttling)",
                        format_gpu_index_list(&hidden_throttled)
                    );
                    let short = format!(
                        "(+{extra_gpus}: {})",
                        compact_throttled_label(&hidden_throttled)
                    );
                    fields.push(ContextField::with_compact(full, short, 0));
                }
            }
            fields.push(ContextField::new(g.name.as_str(), 2));
            fields.push(ContextField::new(
                format!(
                    "{}/{}",
                    g.vram_used.format_compact(),
                    g.vram_total.format_compact()
                ),
                1,
            ));
            push_gpu_power_temp_fields(&mut fields, g, 2);
            let st = evaluate_gpu_health(snap, g);
            lines.push(subsystem_line(
                &SubsystemRow {
                    name: &label,
                    pct: g.busy_pct.value(),
                    val_label: &format!("{:5.0}%", g.busy_pct.value()),
                    state: st,
                    spark: &single_spark,
                    fields: &fields,
                    layout,
                    width,
                },
                palette,
            ));
        }
    } else if let Some(g) = busiest_gpu(&snap.gpus) {
        lines.push(compact_gpu_row(
            snap, g, gpu_state, &gpu_spark, layout, width, palette,
        ));
    }
}

fn push_gpu_power_temp_fields(fields: &mut Vec<ContextField>, g: &GpuMetrics, priority: u8) {
    let pt = gpu_power_temp_str(g);
    for part in pt.split("  ").filter(|s| !s.is_empty()) {
        fields.push(ContextField::new(part, priority));
    }
}

fn compact_throttled_label(throttled: &[u32]) -> String {
    match throttled {
        [] => String::new(),
        [only] => format!("GPU {only} thr"),
        [first, rest @ ..] => format!("GPU {first} (+{}) thr", rest.len()),
    }
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-25): Compact GPU builder takes explicit width for atomic field fitting.
fn compact_gpu_row(
    snap: &SystemSnapshot,
    busiest: &GpuMetrics,
    gpu_state: HealthState,
    gpu_spark: &str,
    layout: SubsystemLayout,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let throttled = throttled_gpu_indices(&snap.gpus);
    let mut fields = Vec::with_capacity(7);
    if snap.gpus.len() > 1 {
        fields.push(ContextField::new(format!("{} GPUs", snap.gpus.len()), 1));
        if !throttled.is_empty() {
            fields.push(ContextField::with_compact(
                format!("GPU {} throttling", format_gpu_index_list(&throttled)),
                compact_throttled_label(&throttled),
                0,
            ));
        }
        fields.push(ContextField::new(format!("GPU {}", busiest.index), 0));
    } else if busiest.throttled {
        fields.push(ContextField::new("Throttling", 0));
    }
    fields.push(ContextField::new(busiest.name.as_str(), 3));
    fields.push(ContextField::new(
        format!(
            "{}/{}",
            busiest.vram_used.format_compact(),
            busiest.vram_total.format_compact()
        ),
        2,
    ));
    push_gpu_power_temp_fields(&mut fields, busiest, 3);
    subsystem_line(
        &SubsystemRow {
            name: "GPU",
            pct: busiest.busy_pct.value(),
            val_label: &format!("{:5.0}%", busiest.busy_pct.value()),
            state: gpu_state,
            spark: gpu_spark,
            fields: &fields,
            layout,
            width,
        },
        palette,
    )
}

fn throttled_gpu_indices(gpus: &[GpuMetrics]) -> Vec<u32> {
    gpus.iter()
        .filter(|g| g.throttled)
        .map(|g| g.index)
        .collect()
}

fn format_gpu_index_list(indices: &[u32]) -> String {
    indices
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn busiest_gpu(gpus: &[GpuMetrics]) -> Option<&GpuMetrics> {
    gpus.iter().reduce(|best, g| {
        if g.busy_pct.value() > best.busy_pct.value() {
            g
        } else {
            best
        }
    })
}

struct SubsystemRow<'a> {
    name: &'a str,
    pct: f32,
    val_label: &'a str,
    state: HealthState,
    spark: &'a str,
    fields: &'a [ContextField],
    layout: SubsystemLayout,
    width: usize,
}

fn subsystem_line(row: &SubsystemRow<'_>, palette: &ThemePalette) -> Line<'static> {
    let bar_cols = if row.layout == SubsystemLayout::Compact {
        10
    } else {
        14
    };
    let filled = ((row.pct / 100.0) * (bar_cols as f32))
        .round()
        .clamp(0.0, bar_cols as f32) as usize;
    let bar_fill = "█".repeat(filled);
    let bar_empty = "░".repeat(bar_cols - filled);
    let color = match row.state {
        HealthState::Healthy => palette.accent,
        HealthState::Notice => palette.text_secondary,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    };

    let mut spans = vec![
        Span::styled(
            format!(" {:<9}", row.name),
            Style::default().fg(palette.text_primary),
        ),
        Span::styled(
            format!("{:>7} ", row.val_label.trim()),
            Style::default().fg(palette.text_primary),
        ),
    ];
    if row.name == "Network" || row.val_label.trim() == "--" {
        spans.push(Span::raw(" ".repeat(bar_cols + 4)));
    } else {
        spans.extend([
            Span::styled("[", Style::default().fg(palette.hairline)),
            Span::styled(bar_fill, Style::default().fg(color)),
            Span::styled(bar_empty, Style::default().fg(palette.track_empty)),
            Span::styled("]  ", Style::default().fg(palette.hairline)),
        ]);
    }
    if !row.spark.is_empty() {
        spans.push(Span::styled(
            format!("{}  ", row.spark),
            Style::default().fg(palette.text_secondary),
        ));
    } else if !row.layout.has_ribbon() {
        spans.push(Span::raw(" ".repeat(10)));
    }
    let prefix_width: usize = spans.iter().map(Span::width).sum();
    let fitted = fit_context_fields(row.fields, row.width.saturating_sub(prefix_width));
    spans.push(Span::styled(
        fitted,
        Style::default().fg(if row.state <= HealthState::Notice {
            palette.text_secondary
        } else {
            color
        }),
    ));
    Line::from(spans)
}

fn narrow_bar(pct: f32) -> String {
    let filled = ((pct / 100.0) * 10.0).round().clamp(0.0, 10.0) as usize;
    format!("[{}{}]", "█".repeat(filled), "░".repeat(10 - filled))
}

fn narrow_row_text(prefix: &str, fields: &[ContextField], width: usize) -> String {
    let budget = width.saturating_sub(display_width(prefix) + 2);
    let fitted = fit_context_fields(fields, budget);
    if fitted.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}  {fitted}")
    }
}

fn narrow_gpu_line(snap: &SystemSnapshot, width: usize) -> String {
    let Some(primary) = busiest_gpu(&snap.gpus) else {
        return narrow_row_text(
            " GPU       --",
            &[ContextField::new("Unavailable", 0)],
            width,
        );
    };
    let pct = primary.busy_pct.value();
    let vram = primary.vram_used.format_compact();
    let prefix = format!(" GPU     {pct:3.0}%  {}", narrow_bar(pct));
    let mut fields = Vec::with_capacity(3);
    if snap.gpus.len() > 1 {
        let throttled = throttled_gpu_indices(&snap.gpus);
        if !throttled.is_empty() {
            fields.push(ContextField::with_compact(
                format!("GPU {} throttling", format_gpu_index_list(&throttled)),
                compact_throttled_label(&throttled),
                0,
            ));
        }
        fields.push(ContextField::new(format!("{} GPUs", snap.gpus.len()), 1));
        fields.push(ContextField::new(vram, 2));
    } else {
        if primary.throttled {
            fields.push(ContextField::new("Throttling", 0));
        }
        fields.push(ContextField::new(vram, 1));
    }
    narrow_row_text(&prefix, &fields, width)
}

fn narrow_network_line(snap: &SystemSnapshot, width: usize) -> String {
    let total = format_rate(network_rate(snap));
    let prefix = format!(" Network {total:>7}");
    let budget = width.saturating_sub(display_width(&prefix) + 2);
    let mut fields = network_context_fields(snap);
    // Only when even compact `drops + errors` (16 cells) cannot fit, prefer active errors over
    // idle drops so errors never vanish silently.
    if budget < 16 && snap.network.drops_per_sec == 0 && snap.network.errs_per_sec > 0 {
        let [rx, tx, drops, _errs] = &mut fields;
        drops.priority = 1;
        rx.priority = 2;
        tx.priority = 3;
    }
    narrow_row_text(&prefix, &fields, width)
}

fn render_subsystems_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let width = usize::from(area.width);
    let cpu_temp = fmt_opt_temp(snap.cpu.temp_c);
    let frame_row = snap.frame.as_ref().map_or_else(
        || {
            narrow_row_text(
                " Frame        --",
                &[ContextField::new("Waiting for frame stream", 0)],
                width,
            )
        },
        |f| {
            let prefix = format!(" Frame   {:>5.1}ms", f.frametime_ms.value());
            let fields = [
                ContextField::new(format!("GPU busy {:.1}ms", f.gpu_busy_ms.value()), 0),
                ContextField::new(format!("{:.0}fps", f.one_pct_low_fps.value()), 1),
            ];
            narrow_row_text(&prefix, &fields, width)
        },
    );
    let sub_color = |st: HealthState| match st {
        HealthState::Healthy => palette.text_primary,
        HealthState::Notice => palette.text_secondary,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    };

    let sub = eval.subsystems;
    let mem_detail = snap.memory.psi.map_or_else(
        || format!("{:.0}/100 pressure", snap.memory.pressure_pct.value()),
        |psi| format!("{:.1}% wait", psi.primary_some().value()),
    );
    let candidates = [
        (
            Metric::Cpu,
            narrow_row_text(
                &format!(
                    " CPU     {:3.0}%  {}",
                    snap.cpu.total_pct.value(),
                    narrow_bar(snap.cpu.total_pct.value())
                ),
                &[ContextField::new(cpu_temp, 0)],
                width,
            ),
            sub.cpu,
        ),
        (
            Metric::Memory,
            narrow_row_text(
                &format!(
                    " Memory  {:3.0}%  {}",
                    snap.memory.used_pct.value(),
                    narrow_bar(snap.memory.used_pct.value())
                ),
                &[ContextField::new(mem_detail, 0)],
                width,
            ),
            sub.memory,
        ),
        (Metric::Frame, frame_row, evaluate_frame_health(snap)),
        (Metric::Gpu, narrow_gpu_line(snap, width), sub.gpu),
        (
            Metric::Storage,
            narrow_row_text(
                &format!(
                    " I/O     {:3.0}%  {}",
                    snap.storage.busy_pct.value(),
                    narrow_bar(snap.storage.busy_pct.value())
                ),
                &[ContextField::new(
                    format!("{:.1}ms", snap.storage.await_ms.value()),
                    0,
                )],
                width,
            ),
            sub.storage,
        ),
        (
            Metric::Network,
            narrow_network_line(snap, width),
            sub.network,
        ),
    ];
    let lines: Vec<_> = candidates
        .into_iter()
        .filter(|(metric, _, _)| eval.shows(*metric))
        .map(|(_, label, state)| {
            Line::from(Span::styled(label, Style::default().fg(sub_color(state))))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn aged_omitted_line(
    state: &AppState,
    narrow: bool,
    palette: &ThemePalette,
) -> Option<Line<'static>> {
    let snap = state.active_snapshot()?;
    if snap.compacted_omitted_procs == 0 {
        return None;
    }
    let text = if narrow {
        format!(
            " aged: top {} (-{})",
            snap.processes.len(),
            snap.compacted_omitted_procs
        )
    } else {
        format!(
            "  aged: top {} procs ({} omitted)",
            snap.processes.len(),
            snap.compacted_omitted_procs
        )
    };
    Some(Line::from(Span::styled(
        text,
        Style::default().fg(palette.text_secondary),
    )))
}

fn render_workloads(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    eval: &EvaluatedView,
    palette: &ThemePalette,
    narrow: bool,
) {
    let rows = state.display_workloads();
    let sel_idx = state.selected_display_index();
    render_workloads_rows(frame, area, state, eval, &rows, sel_idx, palette, narrow);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionAbsence {
    Present,
    FilteredOut,
    HiddenByLens,
    CompactedHistory,
    AbsentFromSample,
}

fn classify_selection_absence(state: &AppState, rows: &[&StabilizedWorkload]) -> SelectionAbsence {
    let Some(sel_id) = state.selected_workload_id.as_deref() else {
        return SelectionAbsence::Present;
    };
    if rows.iter().any(|w| w.group.id == sel_id) {
        return SelectionAbsence::Present;
    }
    if !state.filter_text.trim().is_empty() && state.has_unfiltered_workload(sel_id) {
        return SelectionAbsence::FilteredOut;
    }
    if let Some(snap) = state.active_snapshot() {
        if baro_core::workloads::contains_workload_id(&snap.processes, sel_id) {
            return SelectionAbsence::HiddenByLens;
        }
        if baro_core::comparison::partial_processes(&snap) {
            return SelectionAbsence::CompactedHistory;
        }
    }
    SelectionAbsence::AbsentFromSample
}

fn workload_header_notes(
    state: &AppState,
    rows: &[&StabilizedWorkload],
) -> (&'static str, &'static str) {
    if state.stabilizer.is_hover_frozen() {
        return ("  (order frozen)", " (frozen)");
    }
    match classify_selection_absence(state, rows) {
        SelectionAbsence::Present | SelectionAbsence::FilteredOut => ("", ""),
        SelectionAbsence::HiddenByLens => ("  (hidden by lens)", " (hidden)"),
        SelectionAbsence::CompactedHistory => ("  (partial history)", " (partial)"),
        SelectionAbsence::AbsentFromSample => ("  (selection absent)", " (absent)"),
    }
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-27): Extracted row formatter keeps render_workloads_rows concise without duplicating width math.
fn format_workload_body_line(
    wl: &StabilizedWorkload,
    is_sel: bool,
    name_w: usize,
    dir_w: usize,
    eval: &EvaluatedView,
    pressured_color: Color,
    palette: &ThemePalette,
) -> Line<'static> {
    let row_bg = if is_sel {
        palette.surface_hover
    } else {
        palette.bg
    };
    let name_color = if wl.bucket == AttentionBucket::Pressured {
        pressured_color
    } else {
        palette.text_primary
    };
    let extra_val = match eval.extra_col {
        baro_core::lens::ExtraWorkloadColumn::Io => format_rate(wl.group.io_bytes_per_sec),
        baro_core::lens::ExtraWorkloadColumn::Vram => wl.group.vram.format_compact(),
    };
    let text = format!(
        "  {} {} {} {:>5} {:>7.0}% {:>7} {:>7}",
        if is_sel { "▶" } else { " " },
        pad_right(wl.group.application_name(), name_w),
        pad_right(
            &wl.group
                .project_name()
                .unwrap_or_else(|| short_directory(&wl.group.directory, dir_w)),
            dir_w,
        ),
        wl.group.proc_count,
        wl.group.cpu_pct.value(),
        wl.group.rss.format_compact(),
        extra_val
    );
    Line::from(Span::styled(
        text,
        Style::default().fg(name_color).bg(row_bg),
    ))
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-19): Shared renderer accepts explicit workload rows for non-mutating live draft preview.
fn render_workloads_rows(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    eval: &EvaluatedView,
    rows: &[&StabilizedWorkload],
    sel_idx: Option<usize>,
    palette: &ThemePalette,
    narrow: bool,
) {
    let (header_note, narrow_note) = workload_header_notes(state, rows);
    let aged_notice = aged_omitted_line(state, narrow, palette);
    let pressured_color = if eval.health == HealthState::Stalled {
        palette.stall
    } else {
        palette.pressure
    };

    if narrow {
        render_workloads_narrow(
            frame,
            area,
            state,
            rows,
            sel_idx,
            narrow_note,
            pressured_color,
            palette,
            aged_notice,
        );
        return;
    }

    let fixed_cols = 36_usize;
    let flex = usize::from(area.width).saturating_sub(fixed_cols).max(20);
    let name_w = (flex * 46 / 100)
        .clamp(18, 22)
        .min(flex.saturating_sub(8).max(12));
    let dir_w = flex.saturating_sub(name_w).clamp(8, 28);

    let header = workload_header(
        usize::from(area.width),
        name_w,
        dir_w,
        eval,
        header_note,
        narrow_note,
        palette,
    );

    let mut body_lines: Vec<(Option<usize>, Line<'_>)> = Vec::new();
    let mut prev_bucket: Option<AttentionBucket> = None;

    for (row_idx, wl) in rows.iter().enumerate() {
        if prev_bucket != Some(wl.bucket) {
            let bucket_color = match wl.bucket {
                AttentionBucket::Pressured => pressured_color,
                AttentionBucket::Active | AttentionBucket::Idle => palette.text_secondary,
            };
            body_lines.push((
                None,
                Line::from(Span::styled(
                    format!(" {}", wl.bucket.label()),
                    Style::default().fg(bucket_color),
                )),
            ));
            prev_bucket = Some(wl.bucket);
        }
        body_lines.push((
            Some(row_idx),
            format_workload_body_line(
                wl,
                sel_idx == Some(row_idx),
                name_w,
                dir_w,
                eval,
                pressured_color,
                palette,
            ),
        ));
    }

    if body_lines.is_empty() {
        let header_rows = 1 + usize::from(aged_notice.is_some());
        let visible_body = usize::from(area.height).saturating_sub(header_rows);
        body_lines = empty_filter_body_lines(state, usize::from(area.width), visible_body, palette);
    }

    render_workloads_lines(
        frame,
        area,
        header,
        aged_notice,
        body_lines,
        sel_idx,
        !rows.is_empty(),
    );
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-25): Header layout needs both trailing and compact notes so absence/freeze badges never clip at 82 or 100 cols.
fn workload_header(
    area_width: usize,
    name_w: usize,
    dir_w: usize,
    eval: &EvaluatedView,
    wide_note: &'static str,
    compact_note: &'static str,
    palette: &ThemePalette,
) -> Line<'static> {
    let base_width = 36_usize + name_w + dir_w;
    let fits_trailing =
        !wide_note.is_empty() && base_width + display_width(wide_note) <= area_width;
    let inline_note = if fits_trailing { "" } else { compact_note };
    let mut spans = vec![Span::styled(
        "    ",
        Style::default().fg(palette.text_secondary),
    )];
    if inline_note.is_empty() {
        spans.push(Span::styled(
            pad_right("Workload", name_w),
            Style::default().fg(palette.text_secondary),
        ));
    } else {
        let base_label = truncate("Workload", name_w);
        let note_room = name_w.saturating_sub(display_width(&base_label));
        let note_fit = truncate(inline_note, note_room);
        let tail_pad = name_w.saturating_sub(display_width(&base_label) + display_width(&note_fit));
        spans.push(Span::styled(
            base_label,
            Style::default().fg(palette.text_secondary),
        ));
        spans.push(Span::styled(note_fit, Style::default().fg(palette.accent)));
        if tail_pad > 0 {
            spans.push(Span::raw(" ".repeat(tail_pad)));
        }
    }
    spans.push(Span::styled(
        format!(
            " {} {:>5} {:>8} {:>7} {:>7}",
            pad_right(
                if dir_w >= 17 {
                    "Project/Directory"
                } else {
                    "Directory"
                },
                dir_w
            ),
            "Procs",
            "CPU/core",
            "Memory",
            eval.extra_col.header()
        ),
        Style::default().fg(palette.text_secondary),
    ));
    if fits_trailing {
        spans.push(Span::styled(wide_note, Style::default().fg(palette.accent)));
    }
    Line::from(spans)
}

fn empty_filter_recovery_hint(state: &AppState) -> Option<(&'static str, &'static str)> {
    match state.input_mode {
        InputMode::Filtering => Some(("press [Esc] to cancel", "[Esc] cancel")),
        InputMode::Normal if state.inspector_open => {
            Some(("press [Esc] to close inspector", "[Esc] close insp."))
        }
        InputMode::Normal => Some(("press [Esc] to clear", "[Esc] clear")),
        InputMode::LensSwitcher if state.is_previewing_lens() => {
            Some(("press [Esc] to cancel preview", "[Esc] cancel"))
        }
        InputMode::LensSwitcher => Some(("press [Esc] to close lenses", "[Esc] close")),
        _ => None,
    }
}

fn fit_empty_filter_wrapped(
    prefix: &str,
    query: &str,
    suffix: &str,
    width: usize,
    visible_rows: usize,
) -> Option<Vec<String>> {
    let line_budget = width.saturating_sub(1).max(1);
    let max_inner_w = line_budget.saturating_sub(2);
    let full = format!("{prefix}{query}{suffix}");
    if full
        .split_whitespace()
        .all(|w| display_width(w) <= line_budget)
    {
        let full_lines = wrap_lines(" ", &full, width);
        if full_lines.len() <= visible_rows {
            return Some(full_lines);
        }
    }
    let max_q = display_width(query).min(max_inner_w).min(36);
    for q_budget in (4..=max_q).rev() {
        let inner = truncate(query, q_budget);
        let candidate = format!("{prefix}{inner}{suffix}");
        if !candidate
            .split_whitespace()
            .all(|w| display_width(w) <= line_budget)
        {
            continue;
        }
        let wrapped = wrap_lines(" ", &candidate, width);
        if wrapped.len() <= visible_rows {
            return Some(wrapped);
        }
    }
    None
}

fn empty_filter_body_lines(
    state: &AppState,
    width: usize,
    visible_rows: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    let query = state.filter_text.trim();
    if query.is_empty() || visible_rows == 0 || width == 0 {
        return Vec::new();
    }
    let recovery = empty_filter_recovery_hint(state);
    let full = match recovery {
        Some((full_hint, _)) => format!("No workloads match filter \"{query}\" — {full_hint}"),
        None => format!("No workloads match filter \"{query}\""),
    };
    if visible_rows == 1 {
        let line = if display_width(&full) < width {
            format!(" {full}")
        } else {
            let suffix = match recovery {
                Some((_, short_hint)) => format!("\" — {short_hint}"),
                None => String::from("\""),
            };
            let prefix = " No workloads match \"";
            let needed = display_width(prefix) + display_width(&suffix);
            if width >= needed + 4 {
                format!("{prefix}{}{suffix}", truncate(query, width - needed))
            } else {
                let compact = match recovery {
                    Some((_, short_hint)) => format!(" No match — {short_hint}"),
                    None => String::from(" No workloads match"),
                };
                truncate(&compact, width)
            }
        };
        return vec![(
            None,
            Line::from(Span::styled(
                line,
                Style::default().fg(palette.text_secondary),
            )),
        )];
    }

    let full_suffix = match recovery {
        Some((full_hint, _)) => format!("\" — {full_hint}"),
        None => String::from("\""),
    };
    let short_suffix = match recovery {
        Some((_, short_hint)) => format!("\" — {short_hint}"),
        None => String::from("\""),
    };
    let wrapped = fit_empty_filter_wrapped(
        "No workloads match filter \"",
        query,
        &full_suffix,
        width,
        visible_rows,
    )
    .or_else(|| {
        fit_empty_filter_wrapped(
            "No workloads match \"",
            query,
            &short_suffix,
            width,
            visible_rows,
        )
    })
    .unwrap_or_else(|| {
        let fallback = match recovery {
            Some((_, short_hint)) => format!("No match — {short_hint}"),
            None => String::from("No workloads match"),
        };
        wrap_lines(" ", &fallback, width)
            .into_iter()
            .take(visible_rows)
            .collect()
    });
    wrapped
        .into_iter()
        .map(|line| {
            (
                None,
                Line::from(Span::styled(
                    line,
                    Style::default().fg(palette.text_secondary),
                )),
            )
        })
        .collect()
}

fn render_workloads_lines(
    frame: &mut Frame<'_>,
    area: Rect,
    header: Line<'_>,
    aged_notice: Option<Line<'static>>,
    body_lines: Vec<(Option<usize>, Line<'_>)>,
    sel_idx: Option<usize>,
    trim_trailing_bucket: bool,
) {
    let mut lines = vec![header];
    if let Some(notice) = aged_notice {
        lines.push(notice);
    }
    let visible_body = usize::from(area.height).saturating_sub(lines.len());
    let mut windowed = windowed_body_items(body_lines, sel_idx, visible_body);
    if trim_trailing_bucket {
        while windowed
            .last()
            .is_some_and(|(row_idx, _)| row_idx.is_none())
        {
            windowed.pop();
        }
    }
    lines.extend(windowed.into_iter().map(|(_, line)| line));
    frame.render_widget(Paragraph::new(lines), area);
}

fn narrow_workload_identity(group: &baro_core::workloads::WorkloadGroup, width: usize) -> String {
    let application = group.application_name();
    let Some(project) = group.project_name() else {
        return truncate(application, width);
    };
    let project_width = width.saturating_sub(display_width(application) + 3);
    if project_width < 4 {
        return truncate(application, width);
    }
    format!("{application} · {}", truncate(&project, project_width))
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-25): Narrow table shares selection/note/color context from render_workloads_rows without duplicating layout state.
fn render_workloads_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    rows: &[&StabilizedWorkload],
    sel_idx: Option<usize>,
    header_note: &str,
    pressured_color: Color,
    palette: &ThemePalette,
    aged_notice: Option<Line<'static>>,
) {
    let name_w = usize::from(area.width).saturating_sub(24).max(10);
    let heading = format!("Workload{header_note}");
    let header = Line::from(Span::styled(
        format!(
            "   {} {:>5} {:>5} {:>7}",
            pad_right(&truncate(&heading, name_w), name_w),
            "Procs",
            "CPU/c",
            "Mem"
        ),
        Style::default().fg(palette.text_secondary),
    ));

    let mut body_lines: Vec<(Option<usize>, Line<'_>)> = rows
        .iter()
        .enumerate()
        .map(|(row_idx, wl)| {
            let is_sel = sel_idx == Some(row_idx);
            let row_bg = if is_sel {
                palette.surface_hover
            } else {
                palette.bg
            };
            let color = if wl.bucket == AttentionBucket::Pressured {
                pressured_color
            } else {
                palette.text_primary
            };
            let text = format!(
                "{}{} {} {:>5} {:>4.0}% {:>7}",
                if wl.bucket == AttentionBucket::Pressured {
                    "!"
                } else {
                    " "
                },
                if is_sel { "▶" } else { " " },
                pad_right(&narrow_workload_identity(&wl.group, name_w), name_w),
                wl.group.proc_count,
                wl.group.cpu_pct.value(),
                wl.group.rss.format_compact()
            );
            (
                Some(row_idx),
                Line::from(Span::styled(text, Style::default().fg(color).bg(row_bg))),
            )
        })
        .collect();

    if body_lines.is_empty() {
        let header_rows = 1 + usize::from(aged_notice.is_some());
        let visible_body = usize::from(area.height).saturating_sub(header_rows);
        body_lines = empty_filter_body_lines(state, usize::from(area.width), visible_body, palette);
    }

    render_workloads_lines(frame, area, header, aged_notice, body_lines, sel_idx, false);
}

fn windowed_body_items(
    items: Vec<(Option<usize>, Line<'_>)>,
    sel_idx: Option<usize>,
    visible_cap: usize,
) -> Vec<(Option<usize>, Line<'_>)> {
    if visible_cap == 0 {
        return Vec::new();
    }
    if items.len() <= visible_cap {
        return items;
    }
    let sel_line_pos = sel_idx
        .and_then(|target| items.iter().position(|(r, _)| *r == Some(target)))
        .or_else(|| items.iter().position(|(r, _)| r.is_some()))
        .unwrap_or(0);
    let half = visible_cap / 2;
    let max_start = items.len().saturating_sub(visible_cap);
    let start = sel_line_pos.saturating_sub(half).min(max_start);

    items.into_iter().skip(start).take(visible_cap).collect()
}

pub(crate) fn windowed_body_lines(
    items: Vec<(Option<usize>, Line<'_>)>,
    sel_idx: Option<usize>,
    visible_cap: usize,
) -> Vec<Line<'_>> {
    windowed_body_items(items, sel_idx, visible_cap)
        .into_iter()
        .map(|(_, line)| line)
        .collect()
}

fn render_empty_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    max_cols: usize,
    palette: &ThemePalette,
) {
    let rows = state.display_workloads();
    let action_hint = if state.input_mode == InputMode::Filtering {
        None
    } else if rows.is_empty() {
        Some(" Enter to close.")
    } else {
        Some(" j/k to select, Enter to close.")
    };
    match classify_selection_absence(state, &rows) {
        SelectionAbsence::HiddenByLens => {
            let lines = vec![
                Line::from(Span::styled(
                    truncate(" Inspector: Workload hidden", max_cols),
                    Style::default()
                        .fg(palette.text_primary)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    truncate(" Selected workload is hidden or", max_cols),
                    Style::default().fg(palette.text_secondary),
                )),
                Line::from(Span::styled(
                    truncate(" regrouped by the current lens.", max_cols),
                    Style::default().fg(palette.text_secondary),
                )),
            ];
            frame.render_widget(Paragraph::new(lines), area);
        }
        SelectionAbsence::CompactedHistory => {
            let detail_line = if state
                .active_snapshot()
                .is_some_and(|snap| snap.compacted_omitted_procs > 0)
            {
                " Not kept in compacted sample."
            } else {
                " Not kept in partial sample."
            };
            let mut lines = vec![
                Line::from(Span::styled(
                    truncate(" Inspector: Partial sample", max_cols),
                    Style::default()
                        .fg(palette.text_primary)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    truncate(detail_line, max_cols),
                    Style::default().fg(palette.text_secondary),
                )),
            ];
            if let Some(hint) = action_hint {
                lines.push(Line::from(Span::styled(
                    truncate(hint, max_cols),
                    Style::default().fg(palette.text_secondary),
                )));
            }
            frame.render_widget(Paragraph::new(lines), area);
        }
        SelectionAbsence::AbsentFromSample => {
            let mut lines = vec![
                Line::from(Span::styled(
                    truncate(" Inspector: Workload unavailable", max_cols),
                    Style::default()
                        .fg(palette.text_primary)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    truncate(" Workload absent in this sample.", max_cols),
                    Style::default().fg(palette.text_secondary),
                )),
            ];
            if let Some(hint) = action_hint {
                lines.push(Line::from(Span::styled(
                    truncate(hint, max_cols),
                    Style::default().fg(palette.text_secondary),
                )));
            }
            frame.render_widget(Paragraph::new(lines), area);
        }
        SelectionAbsence::Present | SelectionAbsence::FilteredOut => {
            frame.render_widget(
                Paragraph::new(truncate(
                    " Inspector: No matching workload",
                    usize::from(area.width),
                ))
                .style(Style::default().fg(palette.text_secondary)),
                area,
            );
        }
    }
}

fn push_inspector_metadata(
    lines: &mut Vec<Line<'static>>,
    wl: &StabilizedWorkload,
    session: &str,
    meta_budget: usize,
    max_cols: usize,
    palette: &ThemePalette,
) {
    const SPLIT_STATE_MAX_COLS: usize = 54;
    if meta_budget == 0 {
        return;
    }
    let full_state = format!(
        " State: {}  Procs: {}  CPU (100%=1 core): {:.0}%  RSS: {}  I/O: {}",
        wl.bucket.label(),
        wl.group.proc_count,
        wl.group.cpu_pct.value(),
        wl.group.rss.format_compact(),
        format_rate(wl.group.io_bytes_per_sec)
    );
    let compact_state = format!(
        " State: {}  {}p  {:.0}%  {}  {}",
        wl.bucket.label(),
        wl.group.proc_count,
        wl.group.cpu_pct.value(),
        wl.group.rss.format_compact(),
        format_rate(wl.group.io_bytes_per_sec)
    );
    let tight_state = format!(
        " {} · {}p · {:.0}% · {} · {}",
        wl.bucket.label(),
        wl.group.proc_count,
        wl.group.cpu_pct.value(),
        wl.group.rss.format_compact(),
        format_rate(wl.group.io_bytes_per_sec)
    );
    // Decide metadata row count purely from pane geometry so live state/metric changes
    // (e.g. Active -> Pressured or 60% -> 680%) never shift `Process tree` rows vertically.
    // The session row is always present (standalone workloads say so), so whether a workload
    // carries a tag never changes the layout either.
    let split_state = max_cols <= SPLIT_STATE_MAX_COLS && meta_budget >= 4;
    let state_rows = if split_state { 2 } else { 1 };
    let extra_meta = meta_budget.saturating_sub(state_rows);
    let show_session = extra_meta >= 1;
    let show_dir = extra_meta >= 2;
    let sec = Style::default().fg(palette.text_secondary);

    if show_dir {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" Directory: {}", wl.group.directory), max_cols),
            sec,
        )));
    }
    if show_session {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" Session: {session}"), max_cols),
            sec,
        )));
    }
    if split_state {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " State: {}  Procs: {}",
                    wl.bucket.label(),
                    wl.group.proc_count
                ),
                max_cols,
            ),
            sec,
        )));
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " CPU: {:.0}%  RSS: {}  I/O: {}",
                    wl.group.cpu_pct.value(),
                    wl.group.rss.format_compact(),
                    format_rate(wl.group.io_bytes_per_sec)
                ),
                max_cols,
            ),
            sec,
        )));
    } else {
        let state_text = if display_width(&full_state) <= max_cols {
            full_state
        } else if display_width(&compact_state) <= max_cols {
            compact_state
        } else {
            tight_state
        };
        lines.push(Line::from(Span::styled(
            truncate(&state_text, max_cols),
            sec,
        )));
    }
}

fn render_inspector(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    let max_cols = usize::from(area.width).saturating_sub(1);
    let height = usize::from(area.height);
    if height == 0 || area.width == 0 {
        return;
    }
    let Some(wl) = state.selected_workload() else {
        render_empty_inspector(frame, area, state, max_cols, palette);
        return;
    };

    // Always reserve room for `Inspector:`, `Process tree`, and at least 2 member PID rows
    // (fixed by geometry so member count changes never shift metadata/tree rows vertically).
    let meta_budget = height.saturating_sub(4);
    let title_text = if meta_budget == 0 {
        format!(
            " Inspector: {} ({} · {:.0}% · {})",
            wl.group.display_name(),
            wl.bucket.label(),
            wl.group.cpu_pct.value(),
            wl.group.rss.format_compact()
        )
    } else {
        format!(" Inspector: {}", wl.group.display_name())
    };
    let mut lines = vec![Line::from(Span::styled(
        truncate(&title_text, max_cols),
        Style::default()
            .fg(palette.text_primary)
            .add_modifier(Modifier::BOLD),
    ))];
    let active_snap = state.active_snapshot();
    let processes = active_snap
        .as_deref()
        .map_or(&[][..], |snap| snap.processes.as_slice());
    let session = attribute_workload(&wl.group, processes).summary();
    push_inspector_metadata(&mut lines, wl, &session, meta_budget, max_cols, palette);
    if lines.len() < height {
        let mut header_spans = vec![Span::styled(
            " Process tree",
            Style::default().fg(palette.accent),
        )];
        if max_cols >= 28 {
            header_spans.push(Span::styled(
                "  [d] Diagnose",
                Style::default().fg(palette.text_secondary),
            ));
        }
        lines.push(Line::from(header_spans));
    }

    let max_members = height.saturating_sub(lines.len());
    let name_w = usize::from(area.width).saturating_sub(25).clamp(8, 16);
    for member in wl.group.members.iter().take(max_members) {
        let row = format!(
            "  {:<7} {} {:>5.0}%  {:>6}",
            member.pid.get(),
            pad_right(&member.name, name_w),
            member.cpu_pct.value(),
            member.rss.format_compact()
        );
        lines.push(Line::from(Span::styled(
            truncate(&row, usize::from(area.width)),
            Style::default().fg(palette.text_primary),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn filter_input_footer_line(
    filter_text: &str,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let prefix = " Filter: ";
    let prefix_w = display_width(prefix);
    if width <= prefix_w {
        return Line::from(Span::styled(
            truncate(prefix, width),
            Style::default().fg(palette.accent),
        ));
    }
    let suffix = if width >= 72 {
        "  (Enter apply, Esc cancel, Ctrl+U clear)"
    } else if width >= 54 {
        "  (Enter apply, Esc cancel)"
    } else if width >= 36 {
        "  (Enter/Esc/^U)"
    } else {
        ""
    };
    let input_avail = width.saturating_sub(prefix_w + display_width(suffix));
    let with_caret = format!("{filter_text}_");
    let rendered_input = truncate_left(&with_caret, input_avail);
    let mut spans = vec![
        Span::styled(prefix, Style::default().fg(palette.accent)),
        Span::styled(rendered_input, Style::default().fg(palette.text_primary)),
    ];
    if !suffix.is_empty() {
        spans.push(Span::styled(
            suffix,
            Style::default().fg(palette.text_secondary),
        ));
    }
    Line::from(spans)
}

fn normal_footer_line(
    state: &AppState,
    width: usize,
    narrow: bool,
    palette: &ThemePalette,
) -> Line<'static> {
    let err_suffix = if state.last_poll_error.is_some() {
        "  Poll err"
    } else {
        ""
    };
    let err_w = display_width(err_suffix);
    let filter_suffix = if state.filter_text.is_empty() {
        String::new()
    } else {
        format!("  Filter: \"{}\"", state.filter_text)
    };
    let filter_w = display_width(&filter_suffix);
    let candidates =
        normal_footer_candidates(state.host_count(), narrow, state.has_comparison_state());
    let full_filter_hint = (!filter_suffix.is_empty()).then(|| {
        candidates
            .iter()
            .copied()
            .find(|h| h.len() + filter_w + err_w <= width)
    });
    let (hint, shown_filter) = if let Some(Some(matched)) = full_filter_hint {
        (matched, filter_suffix)
    } else if !state.filter_text.is_empty() && (err_w == 0 || width >= 40) {
        let esc_hint = if state.inspector_open {
            " [Esc] Close  [q] Quit"
        } else {
            " [Esc] Clear  [q] Quit"
        };
        let base_hint = if esc_hint.len() + 14 + err_w <= width {
            esc_hint
        } else {
            " [q] Quit"
        };
        let wrapper_w = display_width("  Filter: \"\"");
        let inner_avail = width.saturating_sub(base_hint.len() + err_w + wrapper_w);
        if inner_avail >= 2 {
            (
                base_hint,
                format!(
                    "  Filter: \"{}\"",
                    truncate(&state.filter_text, inner_avail)
                ),
            )
        } else {
            let fallback = candidates
                .iter()
                .copied()
                .find(|h| h.len() + err_w <= width)
                .unwrap_or(" [q] Quit");
            (fallback, String::new())
        }
    } else {
        let fallback = candidates
            .iter()
            .copied()
            .find(|h| h.len() + err_w <= width)
            .unwrap_or(" [q] Quit");
        (fallback, String::new())
    };
    let mut used_w = hint.len();
    let mut spans = vec![Span::styled(
        hint,
        Style::default().fg(palette.text_secondary),
    )];
    let shown_filter_w = display_width(&shown_filter);
    if !shown_filter.is_empty() && used_w + shown_filter_w + err_w <= width {
        used_w += shown_filter_w;
        spans.push(Span::styled(
            shown_filter,
            Style::default().fg(palette.accent),
        ));
    }
    if !err_suffix.is_empty() && used_w + err_w <= width {
        spans.push(Span::styled(
            err_suffix,
            Style::default().fg(palette.pressure),
        ));
    }
    Line::from(spans)
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
    narrow: bool,
) {
    let width = usize::from(area.width);
    let line = if state.input_mode == InputMode::Filtering {
        filter_input_footer_line(&state.filter_text, width, palette)
    } else if state.input_mode == InputMode::HostSwitcher {
        let hint = if width >= 101 {
            "[j/k] Select  [Enter] Switch  [c] Config  [d] Diagnose  [m] Manage  [Tab] Next  [Esc/h] Close"
        } else if width >= 56 {
            "[j/k] [Enter] [c]Cfg [d]Diag [m] Manage [Esc]"
        } else {
            "[j/k] [Enter] [c]Cfg [d]Diag [m]Mgr [Esc]"
        };
        Line::from(vec![
            Span::styled(" Hosts: ", Style::default().fg(palette.accent)),
            Span::styled(
                truncate(hint, width.saturating_sub(8)),
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else if state.input_mode == InputMode::ReportPreview {
        let hint = if width >= 90 {
            "[j/k] Scroll  [PgUp/Dn] Page  [x] Export local  [o] Reopen  [Esc] Close  [q] Quit"
        } else if width >= 74 {
            "[j/k] Scroll  [x] Export local  [o] Reopen  [Esc] Close  [q] Quit"
        } else if width >= 58 {
            "[j/k] [x] Export  [o] Open  [Esc] Close  [q] Quit"
        } else if width >= 43 {
            "[j/k] [x] Export  [Esc] Close  [q]"
        } else {
            "[x] Export  [Esc] Close"
        };
        Line::from(vec![
            Span::styled(" Report: ", Style::default().fg(palette.accent)),
            Span::styled(
                truncate(hint, width.saturating_sub(9)),
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else {
        normal_footer_line(state, width, narrow, palette)
    };
    frame.render_widget(Paragraph::new(line), area);
}

const FULL_HINT: &str = " [v] Lenses  [/] Filter  [Space] Pause  [[/]] Scrub  [p] Pin  [c] Compare  [r] Report  [s] Spike  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const WIDE_HINT: &str = " [v] Lens  [Space] Pause  [[/]] Scrub  [p/c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const MEDIUM_HINT: &str = " [v] Lens  [Space] Pause  [p] Pin  [c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const COMPACT_HINT: &str =
    " [v] Lens  [p] Pin  [c] Compare  [r] Report  [,] Settings  [?] Help  [q] Quit";
const COMPACT_SHORT_HINT: &str =
    " [v] Lens  [p/c] Compare  [r] Report  [,] Settings  [?] Help  [q] Quit";
const NARROW_COMPARE_HINT: &str = " [v] Lens  [p/c] Compare  [,] Settings  [?] Help  [q] Quit";
const NARROW_HINT: &str = " [v] Lens  [,] Settings  [?] Help  [q] Quit";
const MIN_HINT: &str = " [q] Quit";

const FULL_PIN_HINT: &str = " [v] Lenses  [[/]] Scrub  [p] Repin  [P] Clear  [c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const MEDIUM_PIN_HINT: &str = " [v] Lens  [p] Repin  [P] Clear  [c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const COMPACT_PIN_HINT: &str =
    " [v] Lens  [p] Repin  [P] Clear  [r] Report  [,] Settings  [?] Help  [q] Quit";
const NARROW_PIN_REPORT_HINT: &str =
    " [v] Lens  [P] Clear  [r] Report  [,] Settings  [?] Help  [q] Quit";
const NARROW_PIN_HINT: &str = " [v] Lens  [P] Clear  [,] Settings  [?] Help  [q] Quit";
const TINY_PIN_HINT: &str = " [v] Lens [P] Clear [?] Help [q] Quit";

const MULTI_FULL_HINT: &str = " [v] Lenses  [h] Hosts  [/] Filter  [Space] Pause  [[/]] Scrub  [p] Pin  [c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const MULTI_WIDE_HINT: &str = " [v] Lens  [h] Hosts  [Space] Pause  [p/c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const MULTI_MEDIUM_HINT: &str = " [v] Lens  [h] Hosts  [[/]] Scrub  [p/c] Compare  [r] Report  [,] Settings  [?] Help  [q] Quit";
const MULTI_COMPACT_HINT: &str =
    " [v] Lens [h] Hosts [p/c] Compare [r] Report [,] Settings [?] Help [q] Quit";
const MULTI_NARROW_COMPARE_HINT: &str = " [v]Lens [h]Hosts [p/c] Compare [,] Settings [?] [q] Quit";
const MULTI_TINY_HINT: &str = " [v]Lens [h]Hosts [,]Cfg [?]Help [q] Quit";

const MULTI_FULL_PIN_HINT: &str = " [v] Lenses  [h] Hosts  [[/]] Scrub  [p] Repin  [P] Clear  [c] Compare  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const MULTI_MEDIUM_PIN_HINT: &str = " [v] Lens  [h] Hosts  [p] Repin  [P] Clear  [r] Report  [Enter] Inspect  [,] Settings  [?] Help  [q] Quit";
const MULTI_COMPACT_PIN_HINT: &str =
    " [v] Lens  [h] Hosts  [P] Clear  [r] Report  [,] Settings  [?] Help  [q] Quit";
const MULTI_NARROW_PIN_HINT: &str = " [v]Lens [h]Hosts [P] Clear [,] Settings [?] [q] Quit";
const MULTI_TINY_PIN_HINT: &str = " [v]Lens [h]Hosts [P]Clr [?]Help [q] Quit";

fn normal_footer_candidates(
    host_count: usize,
    narrow: bool,
    has_comparison: bool,
) -> &'static [&'static str] {
    match (host_count > 1, has_comparison, narrow) {
        (true, true, true) => &[
            MULTI_NARROW_PIN_HINT,
            MULTI_TINY_PIN_HINT,
            MULTI_TINY_HINT,
            MIN_HINT,
        ],
        (true, true, false) => &[
            MULTI_FULL_PIN_HINT,
            MULTI_MEDIUM_PIN_HINT,
            MULTI_COMPACT_PIN_HINT,
            MULTI_NARROW_PIN_HINT,
            MULTI_TINY_PIN_HINT,
            MULTI_TINY_HINT,
            MIN_HINT,
        ],
        (true, false, true) => &[MULTI_NARROW_COMPARE_HINT, MULTI_TINY_HINT, MIN_HINT],
        (true, false, false) => &[
            MULTI_FULL_HINT,
            MULTI_WIDE_HINT,
            MULTI_MEDIUM_HINT,
            MULTI_COMPACT_HINT,
            MULTI_NARROW_COMPARE_HINT,
            MULTI_TINY_HINT,
            MIN_HINT,
        ],
        (false, true, true) => &[
            NARROW_PIN_REPORT_HINT,
            NARROW_PIN_HINT,
            TINY_PIN_HINT,
            NARROW_HINT,
            MIN_HINT,
        ],
        (false, true, false) => &[
            FULL_PIN_HINT,
            MEDIUM_PIN_HINT,
            COMPACT_PIN_HINT,
            NARROW_PIN_REPORT_HINT,
            NARROW_PIN_HINT,
            TINY_PIN_HINT,
            NARROW_HINT,
            MIN_HINT,
        ],
        (false, false, true) => &[
            COMPACT_SHORT_HINT,
            NARROW_COMPARE_HINT,
            NARROW_HINT,
            MIN_HINT,
        ],
        (false, false, false) => &[
            FULL_HINT,
            WIDE_HINT,
            MEDIUM_HINT,
            COMPACT_HINT,
            COMPACT_SHORT_HINT,
            NARROW_COMPARE_HINT,
            NARROW_HINT,
            MIN_HINT,
        ],
    }
}

fn render_lens_switcher(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(snap) = state.active_snapshot() else {
        render_lens_switcher_list_only(frame, area, state, palette);
        return;
    };
    let Some(eval) = state.evaluated() else {
        render_lens_switcher_list_only(frame, area, state, palette);
        return;
    };
    if area.height < 10 {
        render_lens_switcher_list_only(frame, area, state, palette);
        return;
    }

    let narrow = area.width < 70;
    let notice = if area.height >= 12 {
        state.active_notice()
    } else {
        None
    };
    let auto_reason = if notice.is_none() && area.height >= 12 {
        state.auto_reason()
    } else {
        None
    };
    let auto_h = u16::from(auto_reason.is_some() || notice.is_some());
    let visible_count = state.lenses.visible().count().max(1);
    let max_list_rows = if area.height >= 26 {
        5
    } else if area.height >= 19 {
        4
    } else {
        3
    };
    let picker_list_h = u16::try_from(visible_count.min(max_list_rows)).unwrap_or(3);
    let picker_h = 1 + picker_list_h;
    let bot_rule_h = u16::from(!narrow);

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(auto_h),
        Constraint::Length(1),
        Constraint::Length(picker_h),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(bot_rule_h),
        Constraint::Length(1),
    ])
    .split(area);

    let [hdr, auto_area, r1, picker_area, r2, preview_area, r3, ftr] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
        chunks.get(3).copied().unwrap_or(area),
        chunks.get(4).copied().unwrap_or(area),
        chunks.get(5).copied().unwrap_or(area),
        chunks.get(6).copied().unwrap_or(area),
        chunks.get(7).copied().unwrap_or(area),
    ];

    render_header(frame, hdr, state, &snap, &eval, palette, narrow);
    if let Some(msg) = notice {
        render_lens_notice(frame, auto_area, msg, palette);
    } else if let Some(reason) = &auto_reason {
        render_auto_reason(frame, auto_area, reason, palette);
    }
    render_hairline(frame, r1, palette);
    render_lens_picker_panel(frame, picker_area, state, palette);
    render_hairline(frame, r2, palette);
    render_lens_preview_workspace(frame, preview_area, state, &snap, &eval, palette);
    if bot_rule_h > 0 {
        render_hairline(frame, r3, palette);
    }
    render_lens_switcher_footer(frame, ftr, palette);
}

fn render_lens_picker_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    let width = usize::from(area.width);
    let preview_label = state.lenses.label(state.lens_picker_idx);
    let committed_label = state.lenses.label(state.lens);
    let title = if state.is_previewing_lens() {
        format!(" Lenses  Previewing {preview_label} (active: {committed_label})")
    } else {
        format!(" Lenses  {committed_label} (active)")
    };
    let mut lines = vec![Line::from(Span::styled(
        truncate(&title, width),
        Style::default()
            .fg(if state.is_previewing_lens() {
                palette.accent
            } else {
                palette.text_primary
            })
            .add_modifier(Modifier::BOLD),
    ))];
    let candidates = lens_picker_rows(state, width, palette);
    let visible_body = usize::from(area.height.saturating_sub(1));
    lines.extend(windowed_body_lines(
        candidates,
        Some(state.lens_picker_idx),
        visible_body,
    ));
    frame.render_widget(Paragraph::new(lines), area);
}

fn lens_picker_rows(
    state: &AppState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    state
        .lenses
        .visible()
        .enumerate()
        .map(|(idx, label)| {
            let focused = idx == state.lens_picker_idx;
            let cursor = if focused { '▸' } else { ' ' };
            let active = if idx == state.lens { '●' } else { ' ' };
            let shortcut = if idx < 9 {
                format!("  {}", idx + 1)
            } else {
                String::new()
            };
            let text = format!(" {cursor} {active} {label}{shortcut}");
            (
                Some(idx),
                Line::from(Span::styled(
                    truncate(&text, width),
                    Style::default().fg(palette.text_primary).bg(if focused {
                        palette.surface_hover
                    } else {
                        palette.bg
                    }),
                )),
            )
        })
        .collect()
}

fn render_lens_preview_workspace(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let rows = state.display_workloads();
    render_lens_preview_with_rows_and_sel(
        frame,
        area,
        state,
        snap,
        eval,
        &rows,
        state.selected_display_index(),
        palette,
    );
}

pub(crate) fn render_lens_preview_with_rows(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    rows: &[&StabilizedWorkload],
    palette: &ThemePalette,
) {
    render_lens_preview_with_rows_and_sel(frame, area, state, snap, eval, rows, None, palette);
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-19): Shared workspace preview helper avoids duplicating full/compact/narrow layout logic.
fn render_lens_preview_with_rows_and_sel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    rows: &[&StabilizedWorkload],
    sel_idx: Option<usize>,
    palette: &ThemePalette,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let narrow = area.width < 70;
    let is_full = area.width >= 100 && area.height >= 12;
    if is_full {
        let raw_ribbon_h = ribbon_height(eval);
        let sub_rows = subsystem_line_count(snap, eval, true);
        let ribbon_h = if raw_ribbon_h > 0 && area.height >= raw_ribbon_h + 1 + sub_rows + 1 + 3 {
            raw_ribbon_h
        } else {
            0
        };
        let ribbon_rule = u16::from(ribbon_h > 0);
        let chunks = Layout::vertical([
            Constraint::Length(ribbon_h),
            Constraint::Length(ribbon_rule),
            Constraint::Length(sub_rows),
            Constraint::Length(1),
            Constraint::Min(2),
        ])
        .split(area);
        let [ribbon_area, r1, subs_area, r2, work_area] = [
            chunks.first().copied().unwrap_or(area),
            chunks.get(1).copied().unwrap_or(area),
            chunks.get(2).copied().unwrap_or(area),
            chunks.get(3).copied().unwrap_or(area),
            chunks.get(4).copied().unwrap_or(area),
        ];
        if ribbon_h > 0 {
            render_pressure_ribbon(frame, ribbon_area, state, snap, eval, palette);
            render_hairline(frame, r1, palette);
        }
        render_subsystems(
            frame,
            subs_area,
            state,
            snap,
            eval,
            palette,
            SubsystemLayout::wide(ribbon_h, true),
        );
        render_hairline(frame, r2, palette);
        render_workloads_rows(frame, work_area, state, eval, rows, sel_idx, palette, false);
        return;
    }

    let sub_rows = if narrow {
        narrow_subsystem_count(eval)
    } else {
        subsystem_line_count(snap, eval, false)
    };
    let capped_subs = sub_rows.min(area.height.saturating_sub(3).max(1));
    let show_work = area.height > capped_subs + 1;
    let rule_h = u16::from(show_work);
    let chunks = Layout::vertical([
        Constraint::Length(capped_subs),
        Constraint::Length(rule_h),
        Constraint::Min(0),
    ])
    .split(area);
    let [subs_area, rule_area, work_area] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
    ];
    if narrow {
        render_subsystems_narrow(frame, subs_area, snap, eval, palette);
    } else {
        render_subsystems(
            frame,
            subs_area,
            state,
            snap,
            eval,
            palette,
            SubsystemLayout::Compact,
        );
    }
    if show_work {
        render_hairline(frame, rule_area, palette);
        render_workloads_rows(
            frame, work_area, state, eval, rows, sel_idx, palette, narrow,
        );
    }
}

fn render_lens_switcher_footer(frame: &mut Frame<'_>, area: Rect, palette: &ThemePalette) {
    let width = usize::from(area.width);
    let hint = if width >= 74 {
        " [j/k] Preview  [Enter] Apply  [m] Manage  [u] Undo  [Esc] Cancel"
    } else if width >= 54 {
        " [j/k]Prev [Enter]Use [m]Manage [u]Undo [Esc]Back"
    } else {
        " [Enter] Apply  [m] Manage  [Esc] Cancel"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(hint, width),
            Style::default().fg(palette.text_secondary),
        ))),
        area,
    );
}

fn render_lens_switcher_list_only(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    let width = usize::from(area.width);
    let mut lines = vec![Line::from(Span::styled(
        " Lenses",
        Style::default()
            .fg(palette.text_primary)
            .add_modifier(Modifier::BOLD),
    ))];
    let candidates = lens_picker_rows(state, width, palette);
    let visible_body = usize::from(area.height.saturating_sub(2));
    lines.extend(windowed_body_lines(
        candidates,
        Some(state.lens_picker_idx),
        visible_body,
    ));
    let hint = if width >= 54 {
        " [j/k]Prev [Enter]Use [m]Manage [u]Undo [Esc]Back"
    } else {
        " [Enter] Apply  [m] Manage  [Esc]"
    };
    lines.push(Line::from(Span::styled(
        truncate(hint, width),
        Style::default().fg(palette.text_secondary),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

const fn is_narrow_layout(area: Rect) -> bool {
    area.width < 70 || area.height < 16
}

fn render_empty_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
    subtitle: &str,
    render_body: impl FnOnce(&mut Frame<'_>, Rect, &AppState, &ThemePalette),
) {
    if area.height < 5 {
        render_body(frame, area, state, palette);
        return;
    }
    let title = Line::from(vec![
        Span::styled(
            " baro  ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(subtitle.to_owned(), Style::default().fg(palette.accent)),
    ]);
    if is_narrow_layout(area) {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);
        let [hdr, body, ftr] = [
            chunks.first().copied().unwrap_or(area),
            chunks.get(1).copied().unwrap_or(area),
            chunks.get(2).copied().unwrap_or(area),
        ];
        frame.render_widget(Paragraph::new(title), hdr);
        render_body(frame, body, state, palette);
        render_footer(frame, ftr, state, palette, true);
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    let [hdr, r1, body, r2, ftr] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
        chunks.get(3).copied().unwrap_or(area),
        chunks.get(4).copied().unwrap_or(area),
    ];
    frame.render_widget(Paragraph::new(title), hdr);
    render_hairline(frame, r1, palette);
    render_body(frame, body, state, palette);
    render_hairline(frame, r2, palette);
    render_footer(frame, ftr, state, palette, false);
}

fn find_endpoint_scheme_prefix(s: &str) -> Option<(usize, &'static str)> {
    const SCHEMES: [(&str, &str); 4] = [
        ("unix://", "unix endpoint"),
        ("tcp://", "tcp endpoint"),
        ("ssh://", "ssh endpoint"),
        ("pair://", "pair endpoint"),
    ];
    for (prefix, label) in SCHEMES {
        if let Some(head) = s.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
        {
            return Some((prefix.len(), label));
        }
    }
    None
}

fn starts_with_bare_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.first() == Some(&b'/') {
        return bytes
            .get(1)
            .is_some_and(|&b| !b.is_ascii_whitespace() && b != b'/');
    }
    if s.starts_with(r"\\.\") {
        return true;
    }
    matches!(bytes, [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
}

fn find_earliest_endpoint_or_path(s: &str) -> Option<(usize, &'static str)> {
    let mut prev_char: Option<char> = None;
    for (idx, ch) in s.char_indices() {
        let rest = s.get(idx..).unwrap_or("");
        if let Some((_, label)) = find_endpoint_scheme_prefix(rest) {
            return Some((idx, label));
        }
        let at_boundary = prev_char.is_none_or(|c| {
            c.is_whitespace() || matches!(c, '(' | '[' | '\'' | '"' | '`' | '=' | ':')
        });
        if at_boundary && starts_with_bare_path(rest) {
            return Some((idx, "local endpoint"));
        }
        prev_char = Some(ch);
    }
    None
}

fn contains_cause_token(haystack: &str, needle: &str) -> bool {
    for (idx, _) in haystack.match_indices(needle) {
        let before = haystack.get(..idx).and_then(|s| s.chars().next_back());
        let before_ok = before.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-'));
        let after_slice = haystack.get(idx + needle.len()..).unwrap_or("");
        let mut after_chars = after_slice.chars();
        let after = after_chars.next();
        let after_next = after_chars.next();
        let after_ok = match after {
            None => true,
            Some('.') => after_next.is_none_or(|c| !c.is_alphanumeric()),
            Some(c) => !c.is_alphanumeric() && !matches!(c, '_' | '-'),
        };
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn classify_poll_error_cause(text: &str) -> Option<&'static str> {
    const CAUSES: [(&str, &str); 26] = [
        ("dns lookup capacity reached", "DNS lookup capacity reached"),
        ("no such file or directory", "No such file or directory"),
        ("permission denied", "Permission denied"),
        ("access is denied", "Permission denied"),
        ("connection refused", "Connection refused"),
        ("connection reset", "Connection reset"),
        ("timed out", "Connection timed out"),
        ("timeout", "Connection timed out"),
        ("network is unreachable", "Network is unreachable"),
        ("host is unreachable", "Host is unreachable"),
        ("address not available", "Address not available"),
        ("broken pipe", "Broken pipe"),
        ("unexpected eof", "Connection closed"),
        ("eof", "Connection closed"),
        ("i/o error", "I/O error"),
        ("protocol version mismatch", "Protocol version mismatch"),
        ("protocol", "Protocol error"),
        ("authentication", "Authentication failed"),
        ("handshake", "Handshake failed"),
        ("unknown host", "Unknown host"),
        ("failed to resolve", "Unknown host"),
        ("name or service not known", "Unknown host"),
        ("no address associated with hostname", "Unknown host"),
        ("temporary failure in name resolution", "Unknown host"),
        ("daemon stopped", "Daemon stopped"),
        ("too many active subscribers", "Too many active subscribers"),
    ];
    let lower = text.to_ascii_lowercase();
    CAUSES
        .iter()
        .find_map(|&(needle, label)| contains_cause_token(&lower, needle).then_some(label))
}

fn find_sanitized_transport_prefix(s: &str) -> Option<(&'static str, &str)> {
    const PREFIXES: [(&str, &str); 6] = [
        ("unix:", "unix endpoint"),
        ("tcp:", "tcp endpoint"),
        ("ssh:", "ssh endpoint"),
        ("paired:", "pair endpoint"),
        ("pair:", "pair endpoint"),
        ("pipe:", "local endpoint"),
    ];
    for (prefix, label) in PREFIXES {
        if let Some(head) = s.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
            && let Some(rest) = s.get(prefix.len()..)
            && !rest.starts_with("//")
        {
            return Some((label, rest.trim_start()));
        }
    }
    None
}

fn sanitize_poll_error_for_display(raw: &str) -> String {
    // Pure static allowlist: zero bytes from `raw` are ever echoed into the UI.
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned();
    if let Some((start, ep)) = find_earliest_endpoint_or_path(&cleaned) {
        let tail = cleaned.get(start..).unwrap_or("");
        let cause = tail
            .rfind(": ")
            .max(tail.rfind(". "))
            .and_then(|pos| tail.get(pos + 2..))
            .and_then(classify_poll_error_cause);
        return match cause {
            Some(c) => format!("{ep}: {c}"),
            None => ep.to_owned(),
        };
    }
    if let Some((ep, rest)) = find_sanitized_transport_prefix(&cleaned) {
        let cause = rest
            .rfind(": ")
            .max(rest.rfind(". "))
            .and_then(|pos| rest.get(pos + 2..))
            .map_or_else(
                || classify_poll_error_cause(rest),
                classify_poll_error_cause,
            );
        return match cause {
            Some(c) => format!("{ep}: {c}"),
            None => ep.to_owned(),
        };
    }
    if cleaned.eq_ignore_ascii_case("ssh permission denied") {
        return String::from("ssh permission denied");
    }
    if cleaned.eq_ignore_ascii_case("collector startup timeout") {
        return String::from("collector startup timeout");
    }
    classify_poll_error_cause(&cleaned)
        .unwrap_or("Connection failed")
        .to_owned()
}

fn empty_state_parts(
    state: &AppState,
    width: usize,
    palette: &ThemePalette,
) -> (Line<'static>, &'static str, &'static str) {
    if state.host_count() > 1 {
        let summaries = state.peer_summaries();
        let active_summary = summaries.get(state.active_host_index());
        let label = active_summary.map_or("peer", |s| s.label.as_str());
        let active_transport = state.peer_transport(state.active_host_index());
        let (_, status_str, status_color) = active_summary.map_or(
            ("○", String::from("connecting"), palette.text_secondary),
            |s| match &s.status {
                PeerStatus::Connecting => (
                    "○",
                    match active_transport {
                        Some(t) => format!("{t} · connecting"),
                        None => String::from("connecting"),
                    },
                    palette.text_secondary,
                ),
                PeerStatus::Reconnecting { .. } => (
                    "●",
                    match active_transport {
                        Some(t) => format!("{t} · reconnecting"),
                        None => String::from("reconnecting"),
                    },
                    palette.pressure,
                ),
                _ => peer_status_meta_with_transport(
                    &s.status,
                    active_transport,
                    width >= 56,
                    palette,
                ),
            },
        );
        let peer_idx = format!(
            " ({}/{})",
            state.active_host_index() + 1,
            state.host_count()
        );
        let status_badge = format!("● {status_str}");
        let fixed_w = 7 + display_width(&peer_idx) + 2 + display_width(&status_badge);
        let label_fit = truncate(label, width.saturating_sub(fixed_w).max(4));
        let header = Line::from(vec![
            Span::styled(
                " baro  ",
                Style::default()
                    .fg(palette.text_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{label_fit}{peer_idx}"),
                Style::default().fg(palette.accent),
            ),
            Span::raw("  "),
            Span::styled(status_badge, Style::default().fg(status_color)),
        ]);
        let footer = if width >= 70 {
            " [h] Hosts  [d] Diagnose  [Tab] Next  [,] Settings  [?] Help  [q] Quit"
        } else if width >= 56 {
            " [h] Hosts  [d] Diag  [,] Settings  [?] Help  [q] Quit"
        } else if width >= 40 {
            " [h]Hosts [d]Diag [,]Cfg [?] [q] Quit"
        } else {
            " [h] Hosts  [?] Help  [q] Quit"
        };
        (
            header,
            "Press [h] then [m] to edit hosts, or [d] to diagnose.",
            footer,
        )
    } else {
        (
            Line::styled("Collecting initial telemetry...", palette.text_secondary),
            "Press [d] to diagnose, [,] for local daemon settings, and [?] for help.",
            " [d] Diagnose  [,] Settings  [?] Help  [q] Quit",
        )
    }
}

fn render_empty_state(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    if state.input_mode == InputMode::ReportPreview {
        render_empty_overlay(
            frame,
            area,
            state,
            palette,
            "Redacted incident report",
            render_report_preview,
        );
        return;
    }
    if state.input_mode == InputMode::HostSwitcher {
        let subtitle = format!(
            "Hosts ({}/{})",
            state.active_host_index() + 1,
            state.host_count()
        );
        render_empty_overlay(frame, area, state, palette, &subtitle, render_host_switcher);
        return;
    }
    if area.width == 0 || area.height == 0 {
        return;
    }

    let width = usize::from(area.width);
    let (header, recovery, footer) = empty_state_parts(state, width, palette);
    let mut body_lines = Vec::new();
    if let Some(notice) = state.active_notice() {
        body_lines.extend(
            wrap_lines(" Notice: ", notice, width)
                .into_iter()
                .map(|line| Line::styled(line, palette.pressure)),
        );
    }
    if let Some(err) = &state.last_poll_error {
        let sanitized = sanitize_poll_error_for_display(err);
        for (message, color) in [
            (sanitized.as_str(), palette.pressure),
            (recovery, palette.text_secondary),
        ] {
            body_lines.extend(
                wrap_lines(" ", message, width)
                    .into_iter()
                    .map(|line| Line::styled(line, color)),
            );
        }
    }

    if area.height == 1 {
        frame.render_widget(Paragraph::new(header), area);
        return;
    }
    let ftr_line = Line::styled(truncate(footer, width), palette.text_secondary);
    if area.height >= 5 && !is_narrow_layout(area) {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);
        let [hdr, r1, body, r2, ftr] = [
            chunks.first().copied().unwrap_or(area),
            chunks.get(1).copied().unwrap_or(area),
            chunks.get(2).copied().unwrap_or(area),
            chunks.get(3).copied().unwrap_or(area),
            chunks.get(4).copied().unwrap_or(area),
        ];
        frame.render_widget(Paragraph::new(header), hdr);
        render_hairline(frame, r1, palette);
        body_lines.truncate(usize::from(body.height));
        frame.render_widget(Paragraph::new(body_lines), body);
        render_hairline(frame, r2, palette);
        frame.render_widget(Paragraph::new(ftr_line), ftr);
        return;
    }

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(area);
    let [hdr, body, ftr] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
    ];
    frame.render_widget(Paragraph::new(header), hdr);
    if body.height > 0 {
        body_lines.truncate(usize::from(body.height));
        frame.render_widget(Paragraph::new(body_lines), body);
    }
    frame.render_widget(Paragraph::new(ftr_line), ftr);
}

fn render_settings(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let narrow = area.width < 70;
    let width = usize::from(area.width);
    let show_chrome = area.height >= 6;
    let (hdr_area, top_rule, body_area, bot_rule, ftr_area) = if show_chrome {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(2),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);
        (
            Some(chunks.first().copied().unwrap_or(area)),
            Some(chunks.get(1).copied().unwrap_or(area)),
            chunks.get(2).copied().unwrap_or(area),
            Some(chunks.get(3).copied().unwrap_or(area)),
            Some(chunks.get(4).copied().unwrap_or(area)),
        )
    } else {
        (None, None, area, None, None)
    };

    if let Some(hdr) = hdr_area {
        match state.settings_tab {
            SettingsTab::Daemon => render_settings_header(frame, hdr, state, narrow, palette),
            SettingsTab::Preferences => {
                render_client_prefs_header(frame, hdr, state, narrow, palette);
            }
        }
    }
    if let Some(rule) = top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut lines = Vec::new();
    match state.settings_tab {
        SettingsTab::Daemon => {
            push_settings_field_lines(&mut lines, state, narrow, width, palette);
            push_settings_status_lines(&mut lines, state, body_area.height, width, palette);
            let editor = &state.settings;
            if !(editor.target.is_unsupported() || editor.demo_mode && editor.target.is_local())
                && editor.confirm_action.is_none()
            {
                let actions = if editor.target.is_remote() {
                    if editor.target.can_restart() && !editor.unknown_outcome {
                        " Daemon: [r] Restart  [g] Reload"
                    } else {
                        " Daemon: [g] Reload (read-only)"
                    }
                } else if width >= 54 {
                    " Daemon: [s] Start  [x] Stop  [r] Restart  [g] Reload"
                } else {
                    " Daemon: [s]Start [x]Stop [r]Restart [g]Reload"
                };
                lines.push(Line::from(Span::styled(
                    truncate(actions, width),
                    Style::default().fg(palette.text_secondary),
                )));
            }
            push_settings_notice_lines(&mut lines, state, body_area.height, width, palette);
        }
        SettingsTab::Preferences => {
            push_client_prefs_lines(&mut lines, state, narrow, body_area.height, width, palette);
        }
    }
    lines.truncate(usize::from(body_area.height));
    frame.render_widget(Paragraph::new(lines), body_area);

    if let Some(rule) = bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = ftr_area {
        match state.settings_tab {
            SettingsTab::Daemon => render_settings_footer(frame, ftr, state, width, palette),
            SettingsTab::Preferences => {
                render_client_prefs_footer(frame, ftr, state, width, palette);
            }
        }
    }
}

fn render_client_prefs_header(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    narrow: bool,
    palette: &ThemePalette,
) {
    let title = if narrow {
        "Client preferences"
    } else {
        "Settings — Client preferences"
    };
    let mut spans = vec![
        Span::styled(
            " baro  ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate(title, usize::from(area.width).saturating_sub(18)),
            Style::default().fg(palette.accent),
        ),
    ];
    if let Some(label) = state.client_prefs.pending_label() {
        spans.push(Span::styled(
            format!("  {label}"),
            Style::default().fg(palette.accent),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn build_client_prefs_banner_lines(
    state: &AppState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let editor = &state.client_prefs;
    if let Some(banner) = &editor.banner {
        let color = match banner.kind {
            SettingsBannerKind::Info => palette.accent,
            SettingsBannerKind::Warning => palette.pressure,
            SettingsBannerKind::Error => palette.stall,
        };
        return wrap_lines(" ", &banner.text, width)
            .into_iter()
            .map(|wrapped| Line::from(Span::styled(wrapped, Style::default().fg(color))))
            .collect();
    }
    if editor.is_dirty() {
        return wrap_lines(" ", "Unsaved changes — [Enter] save, [Esc] cancel.", width)
            .into_iter()
            .map(|wrapped| Line::from(Span::styled(wrapped, Style::default().fg(palette.pressure))))
            .collect();
    }
    Vec::new()
}

fn push_client_prefs_lines(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    narrow: bool,
    body_height: u16,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.client_prefs;
    let body_rows = usize::from(body_height);
    let mut banner_lines = build_client_prefs_banner_lines(state, width, palette);
    let has_alert = editor.conflict
        || editor.external_changed
        || editor.load_error.is_some()
        || editor
            .banner
            .as_ref()
            .is_some_and(|b| b.kind != SettingsBannerKind::Info);

    // Reserve at least 1 focused field row and (when body_rows >= 3) 1 Saved status row,
    // while giving wrapped conflict/recovery banners priority over secondary chrome lines.
    let min_non_banner = if body_rows >= 3 { 2 } else { 1 };
    banner_lines.truncate(body_rows.saturating_sub(min_non_banner));
    let mut rem = body_rows.saturating_sub(banner_lines.len());

    let show_saved = rem >= 2;
    if show_saved {
        rem = rem.saturating_sub(1);
    }
    let show_target = (!has_alert && rem >= 3) || rem >= 10;
    if show_target {
        rem = rem.saturating_sub(1);
    }
    let show_density = (!has_alert && rem >= 3) || rem >= 9;
    if show_density {
        rem = rem.saturating_sub(1);
    }
    let show_spacer = body_rows >= 15 && rem > ClientPrefsField::ALL.len();
    if show_spacer {
        rem = rem.saturating_sub(1);
    }
    let visible_field_rows = rem.clamp(1, ClientPrefsField::ALL.len());

    if show_target {
        let target_text = if narrow {
            " Target: shared preferences.json"
        } else {
            " Target: shared preferences.json (this device)"
        };
        lines.push(Line::from(Span::styled(
            truncate(target_text, width),
            Style::default().fg(palette.text_secondary),
        )));
    }
    push_client_prefs_fields(lines, state, narrow, visible_field_rows, width, palette);
    if show_spacer {
        lines.push(Line::from(""));
    }
    if show_saved {
        let (saved_line, saved_color) = if editor.load_error.is_some() {
            (
                String::from(" Saved:  unreadable preferences.json (file preserved)"),
                palette.stall,
            )
        } else if let Some(saved) = editor.saved {
            (
                format!(
                    " Saved:  {} · Motion {} · Colors {}",
                    saved.appearance.label(),
                    saved.motion.label(),
                    saved.terminal_colors.label()
                ),
                palette.text_primary,
            )
        } else {
            (
                String::from(" Saved:  defaults (not yet written)"),
                palette.text_secondary,
            )
        };
        lines.push(Line::from(Span::styled(
            truncate(&saved_line, width),
            Style::default().fg(saved_color),
        )));
    }
    if show_density {
        let gui_density = editor.saved.unwrap_or(editor.draft).window_density.label();
        let density_note = if editor.cli_theme_override {
            format!(" GUI density: {gui_density} · CLI --theme override active")
        } else {
            format!(" GUI density: {gui_density} (independent from terminal colors)")
        };
        lines.push(Line::from(Span::styled(
            truncate(&density_note, width),
            Style::default().fg(palette.text_secondary),
        )));
    }
    lines.extend(banner_lines);
}

fn push_client_prefs_fields(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    narrow: bool,
    visible_field_rows: usize,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.client_prefs;
    let all_fields = ClientPrefsField::ALL;
    let focused_idx = editor.focused.index();
    let window_start = (focused_idx + 1).saturating_sub(visible_field_rows);
    let label_width = if narrow { 18 } else { 22 };

    for field in all_fields
        .iter()
        .skip(window_start)
        .take(visible_field_rows)
    {
        let focused = *field == editor.focused;
        let cursor = if focused { '▸' } else { ' ' };
        let bg = if focused {
            palette.surface_hover
        } else {
            palette.bg
        };
        let raw_val = field.value_label(&editor.draft);
        let value = if focused {
            format!("< {raw_val} >")
        } else {
            String::from(raw_val)
        };
        let suffix = if *field == ClientPrefsField::TerminalColors && width >= 50 {
            "  (TUI)"
        } else {
            ""
        };
        let prefix = format!(" {cursor} {}", pad_right(field.label(narrow), label_width));
        let avail = width.saturating_sub(display_width(&prefix) + 1);
        let val_color = if focused {
            palette.accent
        } else {
            palette.text_primary
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, Style::default().fg(palette.text_primary).bg(bg)),
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(
                truncate(&format!("{value}{suffix}"), avail),
                Style::default()
                    .fg(val_color)
                    .bg(bg)
                    .add_modifier(if focused {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ]));
    }
}

fn render_client_prefs_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.client_prefs;
    let has_recovery = editor.conflict || editor.external_changed || editor.load_error.is_some();
    let hint = if width >= 96 {
        " [←/→] Change  [↑/↓] Field  [Enter] Save  [d] Defaults  [g] Reload  [p] Daemon  [Esc] Cancel"
    } else if width >= 70 {
        " [←/→]Change [Enter]Save [d]Reset [g]Reload [p]Daemon [Esc]Cancel"
    } else if width >= 55 {
        " [←/→]Set [Enter]Save [d]Reset [g]Load [p]Daemon [Esc]"
    } else if has_recovery {
        " [Enter]Save [g]Reload [p]Daemon [Esc]"
    } else {
        " [←/→] [Enter]Save [g]Load [p]Dmn [Esc]"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(hint, width),
            Style::default().fg(palette.text_secondary),
        ))),
        area,
    );
}

fn render_settings_header(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    narrow: bool,
    palette: &ThemePalette,
) {
    let editor = &state.settings;
    let title = match &editor.target {
        SettingsTarget::Local if narrow => String::from("Local daemon settings"),
        SettingsTarget::Local => String::from("Settings — Local daemon"),
        SettingsTarget::Remote { label, .. } | SettingsTarget::UnsupportedRemote { label, .. }
            if narrow =>
        {
            format!("Daemon: {label}")
        }
        SettingsTarget::Remote { label, .. } | SettingsTarget::UnsupportedRemote { label, .. } => {
            format!("Settings — Remote daemon ({label})")
        }
    };
    let mut spans = vec![
        Span::styled(
            " baro  ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate(&title, usize::from(area.width).saturating_sub(18)),
            Style::default().fg(palette.accent),
        ),
    ];
    if editor.demo_mode && editor.target.is_local() {
        spans.push(Span::styled(
            "  (demo)",
            Style::default().fg(palette.text_secondary),
        ));
    } else if let Some(op) = editor.pending_op {
        let label = match op {
            PendingSettingsOp::Loading => "  loading…",
            PendingSettingsOp::Saving => "  saving…",
            PendingSettingsOp::Starting => "  starting…",
            PendingSettingsOp::Stopping => "  stopping…",
            PendingSettingsOp::Restarting => "  restarting…",
            PendingSettingsOp::InstallingService => "  enabling service…",
            PendingSettingsOp::UninstallingService => "  removing service…",
        };
        spans.push(Span::styled(label, Style::default().fg(palette.accent)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn push_settings_field_entry(
    lines: &mut Vec<Line<'_>>,
    row: &SettingsFieldRow<'_>,
    error: Option<&str>,
    narrow: bool,
    width: usize,
    palette: &ThemePalette,
) {
    lines.push(settings_field_line(row, narrow, width, palette));
    if let Some(err) = error {
        for wrapped in wrap_lines("   ! ", err, width) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.stall),
            )));
        }
    }
}

const fn settings_field_mode(
    unsupported: bool,
    editable: bool,
    focused: bool,
) -> SettingsFieldMode {
    if unsupported {
        SettingsFieldMode::Unavailable
    } else if editable {
        SettingsFieldMode::Editable { focused }
    } else {
        SettingsFieldMode::ReadOnly { focused }
    }
}

fn push_settings_field_lines(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    narrow: bool,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.settings;
    let validation = editor.validate();
    let target_text = match &editor.target {
        SettingsTarget::Local if editor.demo_mode => {
            String::from(" Target: local daemon (disabled in demo mode)")
        }
        SettingsTarget::Local if state.host_count() > 1 => {
            let peer_label = state.active_host_label().unwrap_or("peer");
            let is_remote = !matches!(
                state.active_host_status(),
                Some(PeerStatus::Local | PeerStatus::LocalFallback { .. })
            );
            if is_remote {
                format!(" Target: local daemon (viewing peer: {peer_label})")
            } else {
                format!(" Target: local daemon (this machine · viewing {peer_label})")
            }
        }
        SettingsTarget::Local => String::from(" Target: local daemon (this machine)"),
        SettingsTarget::Remote {
            label,
            target,
            verified_host_id,
            ..
        } => {
            let hid = verified_host_id
                .as_ref()
                .map_or("unverified", baro_core::types::HostId::as_str);
            format!(" Target: {label} ({hid} · {})", target.transport_label())
        }
        SettingsTarget::UnsupportedRemote {
            label, transport, ..
        } => format!(" Target: {label} ({transport} · unsupported)"),
    };
    lines.push(Line::from(Span::styled(
        truncate(&target_text, width),
        Style::default().fg(palette.text_secondary),
    )));
    let scope_line = match editor.target.instance_id() {
        Some(id) => format!(" Access: {} (instance {id})", editor.target.scope_label()),
        None => format!(" Access: {}", editor.target.scope_label()),
    };
    lines.push(Line::from(Span::styled(
        truncate(&scope_line, width),
        Style::default().fg(palette.text_secondary),
    )));

    let unsupported = editor.target.is_unsupported();
    let confirming = editor.confirm_action.is_some();
    let editable = editor.can_edit_target() && editor.pending_op.is_none() && !confirming;
    let tick_error = (!unsupported).then_some(validation.tick_error).flatten();
    let frames_error = (!unsupported).then_some(validation.frames_error).flatten();
    push_settings_field_entry(
        lines,
        &SettingsFieldRow {
            mode: settings_field_mode(
                unsupported,
                editable,
                editor.focused == SettingsField::TickMs && !confirming,
            ),
            label: if narrow {
                "Interval (ms):"
            } else {
                "Sampling interval (ms):"
            },
            draft: &editor.tick_draft,
            has_error: tick_error.is_some(),
        },
        tick_error,
        narrow,
        width,
        palette,
    );
    push_settings_field_entry(
        lines,
        &SettingsFieldRow {
            mode: settings_field_mode(
                unsupported,
                editable,
                editor.focused == SettingsField::HistoryFrames && !confirming,
            ),
            label: if narrow {
                "History (frames):"
            } else {
                "History capacity (frames):"
            },
            draft: &editor.frames_draft,
            has_error: frames_error.is_some(),
        },
        frames_error,
        narrow,
        width,
        palette,
    );
}

fn unavailable_reading(reason: &str, width: usize) -> String {
    let full = format!(" Active: offline ({reason})");
    if display_width(&full) <= width {
        return full;
    }
    let cause = reason
        .rsplit(": ")
        .find(|s| !s.is_empty())
        .unwrap_or(reason);
    format!(" Active: {cause}")
}

fn push_settings_status_lines(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    body_height: u16,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.settings;
    let validation = editor.validate();
    if body_height >= 12 {
        lines.push(Line::from(""));
    }

    let saved_line = match editor.saved {
        Some(saved) => format!(
            " Saved:  {} ms · {} frames (est. {})",
            saved.tick_ms(),
            saved.history_frames(),
            saved.retention_label()
        ),
        None if editor.target.is_unsupported() => String::from(" Saved:  unavailable"),
        None if editor.target.is_remote() && !editor.can_edit_target() => {
            String::from(" Saved:  requires remote-config grant")
        }
        None if editor.load_error.is_some() => String::from(" Saved:  unreadable daemon.json"),
        None => String::from(" Saved:  loading…"),
    };
    let saved_color = if editor.load_error.is_some() {
        palette.stall
    } else {
        palette.text_primary
    };
    lines.push(Line::from(Span::styled(
        truncate(&saved_line, width),
        Style::default().fg(saved_color),
    )));

    let (active_line, active_color) = match &editor.active {
        ActiveDaemonState::Unknown | ActiveDaemonState::Loading => (
            if editor.target.is_remote() {
                String::from(" Active: checking remote daemon…")
            } else {
                String::from(" Active: checking local daemon…")
            },
            palette.text_secondary,
        ),
        ActiveDaemonState::Running(active) => (
            format!(
                " Active: {} ms · {} frames (est. {})",
                active.tick_ms(),
                active.history_frames(),
                active.retention_label()
            ),
            palette.text_primary,
        ),
        ActiveDaemonState::Offline(reason) => {
            (unavailable_reading(reason, width), palette.text_secondary)
        }
        ActiveDaemonState::Unavailable(reason) => {
            (format!(" Active: {reason}"), palette.text_secondary)
        }
    };
    lines.push(Line::from(Span::styled(
        truncate(&active_line, width),
        Style::default().fg(active_color),
    )));

    let (draft_line, draft_color) = format_settings_draft_line(editor, validation.parsed, palette);
    lines.push(Line::from(Span::styled(
        truncate(&draft_line, width),
        Style::default().fg(draft_color),
    )));

    if editor.target.is_local()
        && let Some(ref service) = editor.service
    {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" Service: {}", service.short_label()), width),
            Style::default().fg(palette.text_secondary),
        )));
    }

    if editor.target.is_local()
        && let Some(local_frames) = state.local_buffer_frames()
        && local_frames > 0
    {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(" Local buffer: {local_frames} frames inspectable now"),
                width,
            ),
            Style::default().fg(palette.text_secondary),
        )));
    }

    if editor.restart_required() && editor.confirm_action.is_none() {
        lines.push(Line::from(Span::styled(
            truncate(
                " Restart required to apply saved settings ([r] restart).",
                width,
            ),
            Style::default().fg(palette.pressure),
        )));
    }
}

fn format_settings_draft_line(
    editor: &crate::settings::DaemonSettingsEditor,
    parsed: Option<baro_core::settings::DaemonSettings>,
    palette: &ThemePalette,
) -> (String, Color) {
    match parsed {
        Some(draft) => {
            let dirty = !(editor.demo_mode && editor.target.is_local())
                && editor.can_edit_target()
                && editor.is_dirty();
            let baseline = editor.saved.or(match &editor.active {
                ActiveDaemonState::Running(live) => Some(*live),
                _ => None,
            });
            let delta = baseline
                .filter(|base| *base != draft)
                .map_or_default(|base| {
                    format!(
                        " ({} -> {})",
                        base.retention_label(),
                        draft.retention_label()
                    )
                });
            let dirty_note = if dirty { " · unsaved" } else { "" };
            (
                format!(
                    " Draft:  est. retention {}{delta}{dirty_note}",
                    draft.retention_label()
                ),
                palette.text_secondary,
            )
        }
        None if editor.target.is_unsupported() => {
            (String::from(" Draft:  unavailable"), palette.text_secondary)
        }
        None => (
            String::from(" Draft:  invalid (fix highlighted field)"),
            palette.pressure,
        ),
    }
}

fn push_settings_confirm_block(
    lines: &mut Vec<Line<'_>>,
    body_height: u16,
    width: usize,
    palette: &ThemePalette,
    heading: &str,
    summary: &str,
    warning: &str,
) {
    if body_height >= 12 {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        truncate(heading, width),
        Style::default()
            .fg(palette.pressure)
            .add_modifier(Modifier::BOLD),
    )));
    for wrapped in wrap_lines(" ", summary, width) {
        lines.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(palette.text_primary),
        )));
    }
    for wrapped in wrap_lines(" Warning: ", warning, width) {
        lines.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(palette.pressure),
        )));
    }
}

fn push_settings_notice_lines(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    body_height: u16,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.settings;
    match editor.confirm_action {
        Some(ConfirmDaemonAction::Restart) => {
            let heading = if editor.target.is_remote() {
                format!(" Confirm restart of {}", editor.target.label())
            } else {
                String::from(" Confirm local daemon restart")
            };
            let summary = editor.saved.map_or_else(String::new, |saved| {
                let target_desc = match editor.target.verified_host_id() {
                    Some(hid) => format!("on {} ({})", editor.target.label(), hid.as_str()),
                    None => String::from("on this machine"),
                };
                format!(
                    "Applies {} ms interval and {} frames (est. {}) {target_desc}.",
                    saved.tick_ms(),
                    saved.history_frames(),
                    saved.retention_label()
                )
            });
            push_settings_confirm_block(
                lines,
                body_height,
                width,
                palette,
                &heading,
                &summary,
                "restarting clears buffered in-memory history.",
            );
        }
        Some(ConfirmDaemonAction::Stop) => {
            push_settings_confirm_block(
                lines,
                body_height,
                width,
                palette,
                " Confirm local daemon stop",
                "Stops the local barod daemon on this machine.",
                "stopping clears buffered in-memory history.",
            );
        }
        Some(ConfirmDaemonAction::InstallService) => {
            push_settings_confirm_block(
                lines,
                body_height,
                width,
                palette,
                " Confirm background service install",
                "Restarts the local barod daemon under login autostart.",
                "restarting clears buffered in-memory history (SQLite rollups are kept).",
            );
        }
        Some(ConfirmDaemonAction::UninstallService) => {
            push_settings_confirm_block(
                lines,
                body_height,
                width,
                palette,
                " Confirm background service removal",
                "Disables login autostart and stops the local barod daemon.",
                "stopping clears buffered in-memory history (SQLite rollups are kept).",
            );
        }
        None => {
            if let Some(banner) = &editor.banner {
                if body_height >= 13 {
                    lines.push(Line::from(""));
                }
                let color = match banner.kind {
                    SettingsBannerKind::Info => palette.accent,
                    SettingsBannerKind::Warning => palette.pressure,
                    SettingsBannerKind::Error => palette.stall,
                };
                for wrapped in wrap_lines(" ", &banner.text, width) {
                    lines.push(Line::from(Span::styled(
                        wrapped,
                        Style::default().fg(color),
                    )));
                }
            }
        }
    }
}

fn render_settings_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    width: usize,
    palette: &ThemePalette,
) {
    let editor = &state.settings;
    let hint = match editor.confirm_action {
        Some(ConfirmDaemonAction::Restart) => " [y/Enter] Confirm restart  [n/Esc] Cancel",
        Some(ConfirmDaemonAction::Stop) => " [y/Enter] Confirm stop  [n/Esc] Cancel",
        Some(ConfirmDaemonAction::InstallService) => " [y/Enter] Enable service  [n/Esc] Cancel",
        Some(ConfirmDaemonAction::UninstallService) => " [y/Enter] Remove service  [n/Esc] Cancel",
        None if editor.demo_mode && editor.target.is_local() => {
            " Demo mode (read-only)  [p] Prefs  [Esc] Close"
        }
        None if editor.target.is_unsupported() => " Unsupported transport  [p] Prefs  [Esc] Close",
        None if editor.target.is_remote() && !editor.target.can_restart() => {
            " Read-only  [g] Reload  [p] Prefs  [Esc] Close"
        }
        None if editor.target.is_remote() && editor.unknown_outcome => {
            " Unknown outcome  [g] Reload  [p] Prefs  [Esc] Close"
        }
        None if editor.target.is_remote() && width >= 96 => {
            " [0-9] Edit  [Tab/j/k] Field  [Enter] Save  [d] Defaults  [r] Restart  [g] Reload  [p] Prefs  [Esc] Close"
        }
        None if editor.target.is_remote() => {
            " [Enter]Save [d]Reset [r]Restart [g]Reload [p]Prefs [Esc]"
        }
        None if width >= 120 => {
            " [0-9] Edit  [Enter] Save  [d] Defaults  [s] Start  [x] Stop  [r] Restart  [i] Service  [u] Remove  [g] Reload  [Esc]"
        }
        None if width >= 96 => {
            " [Enter]Save [d]Def [s]Start [x]Stop [r]Rest [i]Svc [u]Rm [g]Reload [p]Prefs [Esc]"
        }
        None if width >= 70 => {
            " [Enter]Save [d]Def [s]Start [x]Stop [r]Rest [i]Svc [u]Rm [p]Prefs [Esc]"
        }
        None => " [0-9]Edit [Enter]Save [i]Svc [u]Rm [p]Prefs [Esc]Back",
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(hint, width),
            Style::default().fg(palette.text_secondary),
        ))),
        area,
    );
}

#[derive(Clone, Copy)]
enum SettingsFieldMode {
    Editable { focused: bool },
    ReadOnly { focused: bool },
    Unavailable,
}

struct SettingsFieldRow<'a> {
    mode: SettingsFieldMode,
    label: &'a str,
    draft: &'a str,
    has_error: bool,
}

fn settings_field_line(
    row: &SettingsFieldRow<'_>,
    narrow: bool,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let (focused, editable, unavailable) = match row.mode {
        SettingsFieldMode::Editable { focused } => (focused, true, false),
        SettingsFieldMode::ReadOnly { focused } => (focused, false, false),
        SettingsFieldMode::Unavailable => (false, false, true),
    };
    let cursor = if focused { '▸' } else { ' ' };
    let bg = if focused {
        palette.surface_hover
    } else {
        palette.bg
    };
    let label_width = if narrow { 18 } else { 27 };
    let caret = if focused && editable { "_" } else { "" };
    let value_str = if unavailable {
        String::from("unavailable")
    } else if row.draft.is_empty() && !focused {
        String::from("(empty)")
    } else {
        format!("{}{caret}", row.draft)
    };
    let val_color = if row.has_error {
        palette.stall
    } else if unavailable {
        palette.text_secondary
    } else if focused {
        palette.accent
    } else {
        palette.text_primary
    };
    let prefix = format!(" {cursor} {}", pad_right(row.label, label_width));
    let avail = width.saturating_sub(display_width(&prefix) + 1);
    Line::from(vec![
        Span::styled(prefix, Style::default().fg(palette.text_primary).bg(bg)),
        Span::styled(" ", Style::default().bg(bg)),
        Span::styled(
            truncate(&value_str, avail),
            Style::default()
                .fg(val_color)
                .bg(bg)
                .add_modifier(if focused {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ])
}

fn render_help(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let show_chrome = area.height >= 6;
    let body = if show_chrome {
        Rect::new(area.x, area.y + 2, area.width, area.height - 4)
    } else {
        area
    };
    let lines = help_body_lines(width, palette);
    let rows = usize::from(body.height);
    let total = lines.len();
    let max_scroll = total.saturating_sub(rows);
    let offset = state.clamp_help_viewport(max_scroll, rows);
    if show_chrome {
        let row = |y| Rect::new(area.x, y, area.width, 1);
        let mut title = format!(" baro v{}  Keyboard controls", env!("CARGO_PKG_VERSION"));
        if max_scroll > 0 {
            let range = format!("  {}–{}/{total}", offset + 1, offset + rows);
            if display_width(&title) + display_width(&range) <= width {
                title.push_str(&range);
            }
        }
        frame.render_widget(
            Line::styled(
                truncate(&title, width),
                Style::default()
                    .fg(palette.text_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            row(area.y),
        );
        render_hairline(frame, row(area.y + 1), palette);
        render_hairline(frame, row(area.bottom() - 2), palette);
        let hint = if max_scroll > 0 {
            " Esc Close  ↑↓ Scroll  PgUp/PgDn Page  Home/End Jump"
        } else {
            " Esc Close  v Lenses  h Hosts  , Settings  q Quit"
        };
        frame.render_widget(
            Line::styled(truncate(hint, width), palette.text_secondary),
            row(area.bottom() - 1),
        );
    }
    for (line, y) in lines.into_iter().skip(offset).zip(body.y..body.bottom()) {
        frame.render_widget(line, Rect::new(body.x, y, body.width, 1));
    }
}

fn help_body_lines(width: usize, palette: &ThemePalette) -> Vec<Line<'static>> {
    let control_entries: [(&str, &str); 21] = [
        (", / a", "Local daemon settings; [a] client prefs"),
        ("b", "Back up or restore portable settings"),
        ("d / h -> d", "Diagnose this host or the highlighted host"),
        ("v / V / 1-9", "Preview lenses, cycle, jump ([u] undo)"),
        ("v -> m", "Create, edit, move, hide, restore lenses"),
        ("F", "Compare all hosts in fleet overview"),
        ("S", "Hardware sizing report (48h / 7d / 30d)"),
        ("M", "MCP read-only access (opt-in stdio grants)"),
        ("h / Tab", "Choose a host or cycle through hosts"),
        ("h -> m", "Add, edit, probe, remove saved hosts"),
        ("Space / [/]", "Pause or resume, step through history"),
        ("p / P", "Pin baseline / clear pinned baseline"),
        ("c", "Compare spike vs earlier clear baseline"),
        ("r", "Preview or export redacted incident report"),
        ("s / l", "Jump to peak pressure spike / live"),
        ("/", "Filter workloads by name, dir, or proc"),
        ("f", "Freeze or unfreeze workload row order"),
        ("j/k / ↑/↓", "Move selection or scroll help"),
        ("Enter / Esc", "Inspect a workload or go back"),
        ("?", "Toggle this keyboard help screen"),
        ("q / Ctrl+C", "Quit baro"),
    ];
    let version_info = format!(
        "baro {} ({} · {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let recovery_entries: [(&str, &str); 8] = [
        ("CPU%", "100% per logical core for workloads"),
        ("Peer !", "A background host needs attention"),
        ("Missing --", "No reading. [d] shows why and how to recover"),
        (
            "Daemon",
            "[,] Settings, [s/x/r/g] start/stop/restart/reload",
        ),
        ("Fallback", "Local sampling continues without barod"),
        ("Peer err", "[h] then [d] to diagnose, [m] to manage"),
        ("History", "[l] returns to live readings"),
        ("Version", version_info.as_str()),
    ];

    let mut lines = Vec::with_capacity(control_entries.len() + recovery_entries.len() + 2);
    for (keys, desc) in control_entries {
        push_help_entry(&mut lines, keys, desc, width, palette);
    }
    lines.push(Line::from(Span::styled(
        truncate(" Reading & recovery", width),
        Style::default()
            .fg(palette.text_secondary)
            .add_modifier(Modifier::BOLD),
    )));
    for (label, desc) in recovery_entries {
        push_help_entry(&mut lines, label, desc, width, palette);
    }
    lines
}

fn push_help_entry(
    lines: &mut Vec<Line<'static>>,
    keys: &str,
    desc: &str,
    width: usize,
    palette: &ThemePalette,
) {
    if width < 30 {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" {keys}"), width),
            Style::default().fg(palette.accent),
        )));
        for wrapped in wrap_lines("  ", desc, width) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.text_primary),
            )));
        }
        return;
    }

    let key_col = if width < 70 { 13 } else { 15 };
    let key_part = format!(" {} ", pad_right(keys, key_col));
    let prefix_w = display_width(&key_part);
    let desc_budget = width.saturating_sub(prefix_w).max(1);
    let wrapped = wrap_lines("", desc, desc_budget);
    for (idx, segment) in wrapped.into_iter().enumerate() {
        if idx == 0 {
            lines.push(Line::from(vec![
                Span::styled(key_part.clone(), Style::default().fg(palette.accent)),
                Span::styled(segment, Style::default().fg(palette.text_primary)),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(prefix_w)),
                Span::styled(segment, Style::default().fg(palette.text_primary)),
            ]));
        }
    }
}

pub(crate) fn wrap_lines(prefix: &str, text: &str, max_cols: usize) -> Vec<String> {
    if max_cols == 0 {
        return Vec::new();
    }
    let prefix_w = display_width(prefix);
    let cont_prefix = " ".repeat(prefix_w.min(max_cols.saturating_sub(1)));
    let budget = max_cols.saturating_sub(prefix_w).max(1);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut cur_w = 0_usize;

    for word in text.split_whitespace() {
        let word_w = display_width(word);
        if cur_w == 0 {
            if word_w <= budget {
                current.push_str(word);
                cur_w = word_w;
            } else {
                current = truncate(word, budget);
                cur_w = display_width(&current);
            }
        } else if cur_w + 1 + word_w <= budget {
            current.push(' ');
            current.push_str(word);
            cur_w += 1 + word_w;
        } else {
            let lead = if out.is_empty() {
                prefix
            } else {
                cont_prefix.as_str()
            };
            out.push(format!("{lead}{current}"));
            current = if word_w <= budget {
                word.to_string()
            } else {
                truncate(word, budget)
            };
            cur_w = display_width(&current);
        }
    }

    if !current.is_empty() || out.is_empty() {
        let lead = if out.is_empty() {
            prefix
        } else {
            cont_prefix.as_str()
        };
        out.push(format!("{lead}{current}"));
    }
    out
}

/// Status rows below the report title: the report's own status, then any debug-state warning on a
/// separate row. The two share one row only when a single row is available.
fn report_status_lines(
    state: &AppState,
    visible: usize,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    if visible < 2 {
        return Vec::new();
    }
    let error_style = Style::default().fg(palette.pressure);
    let row =
        |text: &str, style| Line::from(Span::styled(format!(" {}", truncate(text, width)), style));
    let debug_notice = state.debug_state_notice.as_deref();
    let report_status = state.report_status.as_deref();
    if visible == 2
        && let Some(warning) = debug_notice
    {
        let combined = report_status.map_or_else(
            || warning.to_owned(),
            |status| format!("{warning} · {status}"),
        );
        return vec![row(&combined, error_style)];
    }
    let status = report_status.unwrap_or("local only · zero upload");
    let status_is_error = ["Export failed", "Reopen failed", "Unable to"]
        .iter()
        .any(|prefix| status.starts_with(prefix));
    let status_style = if status_is_error {
        error_style
    } else {
        Style::default().fg(palette.text_secondary)
    };
    let mut lines = vec![row(status, status_style)];
    lines.extend(debug_notice.map(|warning| row(warning, error_style)));
    lines
}

fn render_report_preview(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    let width = usize::from(area.width).saturating_sub(2).max(1);
    let visible = usize::from(area.height);
    if visible == 0 {
        return;
    }
    let status_lines = report_status_lines(state, visible, width, palette);

    let Some(report) = &state.report_preview else {
        state.set_report_max_scroll(0);
        let mut empty_lines = vec![Line::from(Span::styled(
            truncate(" No incident report available.", width.saturating_add(1)),
            Style::default().fg(palette.text_secondary),
        ))];
        empty_lines.extend(status_lines);
        frame.render_widget(Paragraph::new(empty_lines), area);
        return;
    };

    let summary = report.render_text_summary();
    let wrapped: Vec<(String, bool)> = wrap_report_summary_lines(&summary, width);
    let header_rows = status_lines.len().saturating_add(1);
    let body_rows = visible.saturating_sub(header_rows);
    let max_start = wrapped.len().saturating_sub(body_rows);
    state.set_report_max_scroll(max_start);
    let start = state.report_scroll.min(max_start);

    let mut lines = Vec::with_capacity(visible);
    let header_text = format!("Redacted incident report · {}", report.host_alias.as_str());
    lines.push(Line::from(Span::styled(
        format!(" {}", truncate(&header_text, width)),
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    )));
    lines.extend(status_lines);
    for (text_line, is_heading) in wrapped.into_iter().skip(start).take(body_rows) {
        let style = if is_heading {
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.text_secondary)
        };
        lines.push(Line::from(Span::styled(format!(" {text_line}"), style)));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn find_range_separator(word: &str) -> Option<(usize, usize)> {
    for sep in ["..=", "..", "->", "—", "–"] {
        if let Some(idx) = word.find(sep)
            && idx > 0
            && idx + sep.len() < word.len()
        {
            return Some((idx, sep.len()));
        }
    }
    let bytes = word.as_bytes();
    let mut fallback = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'-' || idx == 0 || idx + 1 >= bytes.len() {
            continue;
        }
        let prev_is_digit = bytes.get(idx - 1).is_some_and(u8::is_ascii_digit);
        let next_is_digit = bytes.get(idx + 1).is_some_and(u8::is_ascii_digit);
        if !prev_is_digit || !next_is_digit {
            continue;
        }
        let left_digits = bytes
            .get(..idx)
            .unwrap_or(&[])
            .iter()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let right_digits = bytes
            .get(idx + 1..)
            .unwrap_or(&[])
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if left_digits >= 4 && right_digits >= 4 {
            return Some((idx, 1));
        }
        if fallback.is_none() {
            fallback = Some((idx, 1));
        }
    }
    fallback
}

fn split_oversized_range_token(word: &str, max_piece_w: usize) -> Option<Vec<&str>> {
    let (idx, sep_len) = find_range_separator(word)?;
    let left = word.get(..idx)?;
    let sep = word.get(idx..idx + sep_len)?;
    let right = word.get(idx + sep_len..)?;
    if left.is_empty() || right.is_empty() {
        return None;
    }
    if display_width(left) + display_width(sep) <= max_piece_w {
        Some(vec![word.get(..idx + sep_len)?, right])
    } else if display_width(left) <= max_piece_w
        && display_width(sep) + display_width(right) <= max_piece_w
    {
        Some(vec![left, word.get(idx..)?])
    } else {
        Some(vec![left, sep, right])
    }
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-27): Helper avoids duplicating line-flush/char-fallback logic across normal words and split range pieces.
fn push_report_wrapped_piece(
    piece: &str,
    cap: usize,
    cont_indent: &str,
    is_heading: bool,
    out: &mut Vec<(String, bool)>,
    current: &mut String,
    current_w: &mut usize,
    line_has_word: &mut bool,
) {
    let piece_w = display_width(piece);
    if *line_has_word && *current_w + 1 + piece_w <= cap {
        current.push(' ');
        current.push_str(piece);
        *current_w += 1 + piece_w;
        return;
    }
    if *line_has_word {
        out.push((std::mem::take(current), is_heading));
        current.push_str(cont_indent);
        *current_w = display_width(current);
        *line_has_word = false;
    }
    if *current_w + piece_w <= cap {
        current.push_str(piece);
        *current_w += piece_w;
        *line_has_word = true;
    } else {
        for grapheme in Span::raw(piece).styled_graphemes(Style::default()) {
            let gw = grapheme_cell_width(grapheme.symbol);
            if *current_w + gw > cap && *line_has_word {
                out.push((std::mem::take(current), is_heading));
                current.push_str(cont_indent);
                *current_w = display_width(current);
            }
            current.push_str(grapheme.symbol);
            *current_w = current_w.saturating_add(gw);
            *line_has_word = true;
        }
    }
}

fn wrap_report_summary_lines(summary: &str, max_width: usize) -> Vec<(String, bool)> {
    let cap = max_width.max(1);
    let mut out = Vec::new();
    for raw in summary.lines() {
        let is_heading = !raw.starts_with(' ') && raw.ends_with(':');
        if raw.is_empty() {
            out.push((String::new(), false));
            continue;
        }
        if display_width(raw) <= cap {
            out.push((raw.to_owned(), is_heading));
            continue;
        }
        let indent_len = raw.chars().take_while(|&ch| ch == ' ').count().min(cap / 2);
        let indent = " ".repeat(indent_len);
        let content = raw.get(indent_len..).unwrap_or("").trim_start();
        let cont_indent = if content.starts_with("- ") && indent_len + 2 <= cap / 2 {
            " ".repeat(indent_len + 2)
        } else {
            indent.clone()
        };
        let cont_budget = cap.saturating_sub(display_width(&cont_indent)).max(1);
        let mut current = indent;
        let mut current_w = display_width(&current);
        let mut line_has_word = false;

        for word in content.split_whitespace() {
            let word_w = display_width(word);
            let avail_line_w = if line_has_word {
                cont_budget
            } else {
                cap.saturating_sub(current_w).max(1)
            };
            if word_w > avail_line_w
                && let Some(pieces) = split_oversized_range_token(word, cont_budget)
            {
                for piece in pieces {
                    push_report_wrapped_piece(
                        piece,
                        cap,
                        &cont_indent,
                        is_heading,
                        &mut out,
                        &mut current,
                        &mut current_w,
                        &mut line_has_word,
                    );
                }
            } else {
                push_report_wrapped_piece(
                    word,
                    cap,
                    &cont_indent,
                    is_heading,
                    &mut out,
                    &mut current,
                    &mut current_w,
                    &mut line_has_word,
                );
            }
        }
        out.push((current, is_heading));
    }
    out
}

fn compact_host_switcher_widths(width: usize) -> (usize, usize) {
    let flex = width.saturating_sub(19);
    let host_w = (flex * 54 / 100)
        .clamp(6, 14)
        .min(flex.saturating_sub(4).max(1));
    let trans_w = flex.saturating_sub(host_w).clamp(4, 14);
    (host_w, trans_w)
}

fn render_host_switcher(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let summaries = state.peer_summaries();
    let active_idx = state.active_host_index();
    let width = usize::from(area.width);
    let wide = width >= 75;
    let hdr_text = if wide {
        format!(
            "    {:<20}  {:<18}  {:<9}  {:>4}  {:>5}",
            "Host", "Transport", "Health", "CPU", "Buf"
        )
    } else {
        let (host_w, trans_w) = compact_host_switcher_widths(width);
        format!(
            "   {} {} {:<9} {:>4}",
            pad_right("Host", host_w),
            pad_right("Transport", trans_w),
            "Health",
            "CPU"
        )
    };
    let header = Line::from(Span::styled(
        truncate(&hdr_text, width),
        Style::default()
            .fg(palette.text_secondary)
            .add_modifier(Modifier::BOLD),
    ));

    let body_rows: Vec<(Option<usize>, Line<'_>)> = summaries
        .iter()
        .enumerate()
        .map(|(idx, peer)| {
            (
                Some(idx),
                host_switcher_row_line(
                    idx,
                    peer,
                    state.peer_transport(idx),
                    active_idx,
                    state.host_picker_idx,
                    width,
                    palette,
                ),
            )
        })
        .collect();

    let visible_body = usize::from(area.height.saturating_sub(1));
    let mut lines = vec![header];
    lines.extend(windowed_body_lines(
        body_rows,
        Some(state.host_picker_idx),
        visible_body,
    ));
    frame.render_widget(Paragraph::new(lines), area);
}

fn host_switcher_row_line(
    idx: usize,
    peer: &PeerSummary,
    configured_transport: Option<&str>,
    active_idx: usize,
    picker_idx: usize,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let wide = width >= 75;
    let cursor = if idx == picker_idx { '▸' } else { ' ' };
    let active = if idx == active_idx { '*' } else { ' ' };
    let row_bg = if idx == picker_idx {
        palette.surface_hover
    } else {
        palette.bg
    };
    let (dot, transport_str, status_color) =
        peer_status_meta_with_transport(&peer.status, configured_transport, wide, palette);
    let health_str = if peer.frame_count == 0 {
        "--"
    } else {
        peer.health.label()
    };
    let h_color = if peer.frame_count == 0 {
        palette.text_secondary
    } else {
        health_color(peer.health, palette)
    };
    let cpu_str = peer
        .cpu_pct
        .map_or_else(|| String::from("--"), |c| format!("{:.0}%", c.value()));
    let row_style = Style::default().fg(palette.text_primary).bg(row_bg);
    let sec_style = Style::default().fg(palette.text_secondary).bg(row_bg);

    if wide {
        Line::from(vec![
            Span::styled(
                format!(" {cursor}{active} "),
                Style::default().fg(palette.accent).bg(row_bg),
            ),
            Span::styled(pad_right(peer.label.as_str(), 20), row_style),
            Span::styled("  ", row_style),
            Span::styled(
                format!("{dot} "),
                Style::default().fg(status_color).bg(row_bg),
            ),
            Span::styled(pad_right(&transport_str, 16), sec_style),
            Span::styled("  ", row_style),
            Span::styled(
                pad_right(health_str, 9),
                Style::default().fg(h_color).bg(row_bg),
            ),
            Span::styled("  ", row_style),
            Span::styled(format!("{cpu_str:>4}  "), row_style),
            Span::styled(format!("{:>4}f", peer.frame_count), sec_style),
        ])
    } else {
        let (host_w, trans_w) = compact_host_switcher_widths(width);
        let trans_text_w = trans_w.saturating_sub(2);
        Line::from(vec![
            Span::styled(
                format!("{cursor}{active} "),
                Style::default().fg(palette.accent).bg(row_bg),
            ),
            Span::styled(pad_right(peer.label.as_str(), host_w), row_style),
            Span::styled(" ", row_style),
            Span::styled(
                format!("{dot} "),
                Style::default().fg(status_color).bg(row_bg),
            ),
            Span::styled(pad_right(&transport_str, trans_text_w), sec_style),
            Span::styled(" ", row_style),
            Span::styled(
                pad_right(health_str, 9),
                Style::default().fg(h_color).bg(row_bg),
            ),
            Span::styled(format!(" {cpu_str:>4}"), row_style),
        ])
    }
}

fn peer_status_meta_with_transport(
    status: &PeerStatus,
    configured_transport: Option<&str>,
    wide: bool,
    palette: &ThemePalette,
) -> (&'static str, String, Color) {
    match status {
        PeerStatus::Local => ("●", String::from("local"), palette.healthy),
        PeerStatus::LocalFallback { reason } => {
            ("●", format!("local · {reason}"), palette.pressure)
        }
        PeerStatus::Connecting => {
            let label = match configured_transport {
                Some(t) if wide => format!("{t} connecting"),
                Some(t) => format!("{t} · conn"),
                None => String::from("connecting"),
            };
            ("○", label, palette.text_secondary)
        }
        PeerStatus::Connected { rtt_ms, transport } => {
            let desc = rtt_ms.map_or_else(|| transport.clone(), |ms| format!("{transport} {ms}ms"));
            ("●", desc, palette.healthy)
        }
        PeerStatus::Reconnecting { .. } => {
            let label = match configured_transport {
                Some(t) if wide => format!("{t} retrying"),
                Some(t) => format!("{t} · retry"),
                None => String::from("reconnecting"),
            };
            ("●", label, palette.pressure)
        }
    }
}

fn gpu_power_temp_str(gpu: &GpuMetrics) -> String {
    let pwr = fmt_opt_watts(gpu.power_w);
    let temp = fmt_opt_temp(gpu.junction_temp_c.or(gpu.temp_c));
    format!("{pwr}  {temp}")
}

fn fmt_opt_temp(temp: Option<Celsius>) -> String {
    temp.map_or_else(|| String::from("--"), |t| format!("{:.0}C", t.value()))
}

fn fmt_opt_watts(watts: Option<Watts>) -> String {
    watts.map_or_else(|| String::from("--"), |w| format!("{:.0}W", w.value()))
}

pub(crate) fn health_color(health: HealthState, palette: &ThemePalette) -> Color {
    match health {
        HealthState::Healthy => palette.healthy,
        HealthState::Notice => palette.text_secondary,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    }
}

fn spark_char(pct: f32) -> char {
    let norm = (pct / 100.0).clamp(0.0, 0.999);
    let idx = (norm * 8.0).floor() as usize;
    SPARK_GLYPHS.get(idx).copied().unwrap_or('█')
}

fn recent_spark<V: Into<Option<f32>>>(
    history: &HistoryStore,
    end_idx: usize,
    len: usize,
    extract: impl Fn(baro_core::history::HistoryFrameRef<'_>) -> V,
) -> String {
    let end = (end_idx + 1).min(history.len());
    let start = end.saturating_sub(len);
    let mut out = String::with_capacity(len);
    for idx in start..end {
        if let Some(frame) = history.frame(idx) {
            out.push(extract(frame).into().map_or(' ', spark_char));
        }
    }
    while out.chars().count() < len {
        out.insert(0, ' ');
    }
    out
}

fn grapheme_cell_width(symbol: &str) -> usize {
    // Match `ratatui-core::buffer::cell_width::CellWidth`: halfwidth katakana dakuten/handakuten
    // (`U+FF9E`/`U+FF9F`) occupy one extra terminal cell each beyond `unicode-width`.
    let sound_marks = symbol
        .chars()
        .filter(|&c| matches!(c, '\u{FF9E}' | '\u{FF9F}'))
        .count();
    Span::raw(symbol).width().saturating_add(sound_marks)
}

pub(crate) fn display_width(input: &str) -> usize {
    Span::raw(input)
        .styled_graphemes(Style::default())
        .map(|g| grapheme_cell_width(g.symbol))
        .sum()
}

pub(crate) fn pad_right(input: &str, width: usize) -> String {
    let trunc = truncate(input, width);
    let w = display_width(&trunc);
    if w < width {
        format!("{trunc}{}", " ".repeat(width - w))
    } else {
        trunc
    }
}

pub(crate) fn truncate(input: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(input) <= max_cols {
        return input.to_string();
    }
    let budget = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0_usize;
    for grapheme in Span::raw(input).styled_graphemes(Style::default()) {
        let w = grapheme_cell_width(grapheme.symbol);
        if used + w > budget {
            break;
        }
        out.push_str(grapheme.symbol);
        used += w;
    }
    out.push('…');
    out
}

/// Tail-preserves active text inputs (such as filters and long URIs) when they exceed narrow widths.
pub(crate) fn truncate_left(input: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(input) <= max_cols {
        return input.to_owned();
    }
    let budget = max_cols.saturating_sub(1);
    let span = Span::raw(input);
    let graphemes: Vec<&str> = span
        .styled_graphemes(Style::default())
        .map(|g| g.symbol)
        .collect();
    let mut kept = Vec::new();
    let mut used = 0_usize;
    for symbol in graphemes.into_iter().rev() {
        let w = grapheme_cell_width(symbol);
        if used + w > budget {
            break;
        }
        kept.push(symbol);
        used += w;
    }
    while kept.last().is_some_and(|sym| grapheme_cell_width(sym) == 0) {
        kept.pop();
    }
    kept.reverse();
    let mut out = String::with_capacity(kept.iter().map(|s| s.len()).sum::<usize>() + 3);
    out.push('…');
    for sym in kept {
        out.push_str(sym);
    }
    out
}
