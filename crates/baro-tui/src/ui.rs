use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::UnicodeWidthChar;

use baro_core::history::HistoryStore;
use baro_core::hosts::{PeerStatus, PeerSummary};
use baro_core::lens::{EvaluatedView, evaluate_gpu_health, evaluate_subsystems};
use baro_core::types::{
    AttentionBucket, Celsius, GpuMetrics, HealthState, Lens, SystemSnapshot, Watts, format_rate,
    format_uptime,
};
use baro_core::workloads::StabilizedWorkload;

use crate::app::{AppState, InputMode};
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

    let Some(snap) = state.active_snapshot() else {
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
            snap,
            &eval,
            palette,
            is_narrow_layout(area),
        );
        return;
    }

    if is_full {
        render_full(frame, area, state, snap, &eval, palette);
    } else if is_compact {
        render_compact(frame, area, state, snap, &eval, palette);
    } else {
        render_narrow(frame, area, state, snap, &eval, palette);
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

fn render_full(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let has_anomaly = eval.anomaly.is_some();
    let scrub_banner = u16::from(state.is_scrubbed());
    let ribbon_h = 5 + scrub_banner;
    let sub_rows = subsystem_line_count(snap, eval, true);
    let show_inspector = state.input_mode != InputMode::HostSwitcher
        && state.inspector_open
        && state.selected_workload().is_some();
    let reserved = 1 + 1 + ribbon_h + u16::from(has_anomaly) + 1 + sub_rows + 1 + 1 + 1;
    let inline_insp_h = if show_inspector && area.width < 112 {
        area.height.saturating_sub(reserved + 4).min(8)
    } else {
        0
    };

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(ribbon_h),
        Constraint::Length(u16::from(has_anomaly)),
        Constraint::Length(1),
        Constraint::Length(sub_rows),
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(inline_insp_h),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);

    let [
        hdr,
        r1,
        ribbon,
        anom,
        r2,
        subs,
        r3,
        work_area,
        insp_area,
        r4,
        ftr,
    ] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
        chunks.get(3).copied().unwrap_or(area),
        chunks.get(4).copied().unwrap_or(area),
        chunks.get(5).copied().unwrap_or(area),
        chunks.get(6).copied().unwrap_or(area),
        chunks.get(7).copied().unwrap_or(area),
        chunks.get(8).copied().unwrap_or(area),
        chunks.get(9).copied().unwrap_or(area),
        chunks.get(10).copied().unwrap_or(area),
    ];

    render_header(frame, hdr, state, snap, eval, palette, false);
    render_hairline(frame, r1, palette);
    render_pressure_ribbon(frame, ribbon, state, snap, eval, palette);
    if let Some(anomaly) = &eval.anomaly {
        render_anomaly(
            frame,
            anom,
            anomaly.state,
            &anomaly.title,
            &anomaly.detail,
            palette,
        );
    }
    render_hairline(frame, r2, palette);
    render_subsystems(frame, subs, state, snap, eval, palette, true);
    render_hairline(frame, r3, palette);

    if state.input_mode == InputMode::HostSwitcher {
        render_host_switcher(frame, work_area, state, palette);
    } else if show_inspector && area.width >= 112 {
        let cols = Layout::horizontal([Constraint::Percentage(65), Constraint::Percentage(35)])
            .split(work_area);
        let left = cols.first().copied().unwrap_or(work_area);
        let right = cols.get(1).copied().unwrap_or(work_area);
        render_workloads(frame, left, state, eval, palette, false);
        render_inspector(frame, right, state, palette);
    } else {
        render_workloads(frame, work_area, state, eval, palette, false);
        if inline_insp_h > 0 {
            render_inspector(frame, insp_area, state, palette);
        }
    }

    render_hairline(frame, r4, palette);
    render_footer(frame, ftr, state, palette, false);
}

fn render_compact(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let has_anomaly = eval.anomaly.is_some();
    let sub_rows = subsystem_line_count(snap, eval, false);
    let show_inspector = state.input_mode != InputMode::HostSwitcher
        && state.inspector_open
        && state.selected_workload().is_some();
    let reserved = 1 + 1 + u16::from(has_anomaly) + sub_rows + 1 + 1 + 1;
    let inline_insp_h = if show_inspector {
        area.height.saturating_sub(reserved + 3).min(6)
    } else {
        0
    };

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(u16::from(has_anomaly)),
        Constraint::Length(sub_rows),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(inline_insp_h),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);

    let [hdr, r1, anom, subs, r2, work_area, insp_area, r3, ftr] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
        chunks.get(3).copied().unwrap_or(area),
        chunks.get(4).copied().unwrap_or(area),
        chunks.get(5).copied().unwrap_or(area),
        chunks.get(6).copied().unwrap_or(area),
        chunks.get(7).copied().unwrap_or(area),
        chunks.get(8).copied().unwrap_or(area),
    ];

    render_header(frame, hdr, state, snap, eval, palette, false);
    render_hairline(frame, r1, palette);
    if let Some(anomaly) = &eval.anomaly {
        render_anomaly(
            frame,
            anom,
            anomaly.state,
            &anomaly.title,
            &anomaly.detail,
            palette,
        );
    }
    render_subsystems(frame, subs, state, snap, eval, palette, false);
    render_hairline(frame, r2, palette);
    if state.input_mode == InputMode::HostSwitcher {
        render_host_switcher(frame, work_area, state, palette);
    } else {
        render_workloads(frame, work_area, state, eval, palette, false);
        if inline_insp_h > 0 {
            render_inspector(frame, insp_area, state, palette);
        }
    }
    render_hairline(frame, r3, palette);
    render_footer(frame, ftr, state, palette, false);
}

fn render_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let show_inspector = state.input_mode != InputMode::HostSwitcher
        && state.inspector_open
        && state.selected_workload().is_some();
    let inline_insp_h = if show_inspector && area.height >= 13 {
        area.height.saturating_sub(10).min(4)
    } else {
        0
    };
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(4),
        Constraint::Length(1),
        Constraint::Min(2),
        Constraint::Length(inline_insp_h),
        Constraint::Length(1),
    ])
    .split(area);

    let [hdr, r1, subs, r2, work_area, insp_area, ftr] = [
        chunks.first().copied().unwrap_or(area),
        chunks.get(1).copied().unwrap_or(area),
        chunks.get(2).copied().unwrap_or(area),
        chunks.get(3).copied().unwrap_or(area),
        chunks.get(4).copied().unwrap_or(area),
        chunks.get(5).copied().unwrap_or(area),
        chunks.get(6).copied().unwrap_or(area),
    ];

    render_header(frame, hdr, state, snap, eval, palette, true);
    render_hairline(frame, r1, palette);
    render_subsystems_narrow(frame, subs, snap, eval, palette);
    render_hairline(frame, r2, palette);
    if state.input_mode == InputMode::HostSwitcher {
        render_host_switcher(frame, work_area, state, palette);
    } else {
        render_workloads(frame, work_area, state, eval, palette, true);
        if inline_insp_h > 0 {
            render_inspector(frame, insp_area, state, palette);
        }
    }
    render_footer(frame, ftr, state, palette, true);
}

fn subsystem_line_count(snap: &SystemSnapshot, eval: &EvaluatedView, is_full: bool) -> u16 {
    let frame_row = u16::from(eval.effective_lens == Lens::Gaming);
    let gpu_rows = if is_full && snap.gpus.len() > 1 {
        snap.gpus.len().min(3) as u16
    } else {
        1
    };
    // CPU + Memory + GPU(s) + (Storage & Network separate in Full, merged in Compact).
    2 + gpu_rows + frame_row + if is_full { 2 } else { 1 }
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
    let offset_str = match (scrubbed, state.active_index()) {
        (true, Some(idx)) => {
            let secs = state.history.offset_secs(idx).unwrap_or(0);
            format!("Paused -{secs}s")
        }
        _ => String::from("Live"),
    };
    let power_str = eval
        .total_power_w
        .map_or_else(String::new, |w| format!("{:.0}W", w.value()));

    let display_host = if state.host_count() > 1 {
        state.active_host_label().unwrap_or(snap.host.id.as_str())
    } else {
        snap.host.id.as_str()
    };
    let mut spans = vec![
        Span::styled(
            " baro  ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(display_host, Style::default().fg(palette.accent)),
    ];
    if state.host_count() > 1 {
        spans.push(Span::styled(
            format!(
                " ({}/{})",
                state.active_host_index() + 1,
                state.host_count()
            ),
            Style::default().fg(palette.text_secondary),
        ));
        if let Some(bg_alert) = state.any_background_peer_alert() {
            spans.push(Span::styled(
                " ●",
                Style::default().fg(health_color(bg_alert, palette)),
            ));
        }
    }
    spans.push(Span::raw("   "));
    if !narrow {
        spans.push(Span::styled(
            format_uptime(snap.host.uptime_secs),
            Style::default().fg(palette.text_secondary),
        ));
        spans.push(Span::raw("   "));
    }
    if !power_str.is_empty() {
        spans.push(Span::styled(
            power_str,
            Style::default().fg(palette.text_secondary),
        ));
        spans.push(Span::raw("   "));
    }
    spans.push(Span::styled(
        eval.effective_lens.label(),
        Style::default().fg(palette.text_secondary),
    ));
    spans.push(Span::raw("   "));
    spans.push(Span::styled("● ", Style::default().fg(status_color)));
    spans.push(Span::styled(
        eval.health.label(),
        Style::default()
            .fg(status_color)
            .add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::raw("   "));
    spans.push(Span::styled(
        offset_str,
        Style::default().fg(if scrubbed {
            palette.accent
        } else {
            palette.text_secondary
        }),
    ));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_hairline(frame: &mut Frame<'_>, area: Rect, palette: &ThemePalette) {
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
    value: f32,
    state: HealthState,
}

fn bucket_history_tracks(
    history: &HistoryStore,
    width: usize,
    active_idx: usize,
    show_frametime: bool,
) -> ([Vec<RibbonPoint>; 4], usize) {
    let len = history.len();
    if len == 0 || width == 0 {
        return ([Vec::new(), Vec::new(), Vec::new(), Vec::new()], 0);
    }

    let bucket_count = width.min(len);
    let mut cpu = Vec::with_capacity(bucket_count);
    let mut mem = Vec::with_capacity(bucket_count);
    let mut gpu = Vec::with_capacity(bucket_count);
    let mut io = Vec::with_capacity(bucket_count);

    for b in 0..bucket_count {
        let start = (b * len) / bucket_count;
        let end = (((b + 1) * len) / bucket_count).max(start + 1).min(len);

        let mut cpu_max = (0.0_f32, HealthState::Healthy);
        let mut mem_max = (0.0_f32, HealthState::Healthy);
        let mut gpu_max = (0.0_f32, HealthState::Healthy);
        let mut io_max = (0.0_f32, HealthState::Healthy);

        for idx in start..end {
            let Some(frame) = history.get(idx) else {
                continue;
            };
            let st = evaluate_subsystems(frame);
            let cv = frame.cpu.total_pct.value();
            if st.cpu > cpu_max.1 || (st.cpu == cpu_max.1 && cv >= cpu_max.0) {
                cpu_max = (cv, st.cpu);
            }
            let mv = frame.memory.pressure_pct.value();
            if st.memory > mem_max.1 || (st.memory == mem_max.1 && mv >= mem_max.0) {
                mem_max = (mv, st.memory);
            }
            let gv = frame.frame.as_ref().filter(|_| show_frametime).map_or_else(
                || {
                    frame
                        .gpus
                        .iter()
                        .map(|g| g.busy_pct.value())
                        .fold(0.0_f32, f32::max)
                },
                |f| ((f.frametime_ms.value() / 24.0) * 100.0).min(100.0),
            );
            if st.gpu > gpu_max.1 || (st.gpu == gpu_max.1 && gv >= gpu_max.0) {
                gpu_max = (gv, st.gpu);
            }
            let iv = frame
                .storage
                .busy_pct
                .value()
                .max(frame.storage.psi.map_or(0.0, |p| p.primary_some().value()));
            if st.storage > io_max.1 || (st.storage == io_max.1 && iv >= io_max.0) {
                io_max = (iv, st.storage);
            }
        }

        cpu.push(RibbonPoint {
            value: cpu_max.0,
            state: cpu_max.1,
        });
        mem.push(RibbonPoint {
            value: mem_max.0,
            state: mem_max.1,
        });
        gpu.push(RibbonPoint {
            value: gpu_max.0,
            state: gpu_max.1,
        });
        io.push(RibbonPoint {
            value: io_max.0,
            state: io_max.1,
        });
    }

    let cursor_col = ((active_idx * bucket_count) / len).min(bucket_count.saturating_sub(1));
    ([cpu, mem, gpu, io], cursor_col)
}

fn ribbon_notes_and_gpu(
    snap: &SystemSnapshot,
    show_frametime: bool,
) -> (String, String, &'static str, String, String, String) {
    let cpu_note = snap.cpu.psi.map_or_else(
        || String::from("no psi"),
        |p| format!("{:.1}% psi", p.primary_some().value()),
    );
    let mem_note = snap.memory.psi.map_or_else(
        || format!("{:.0}% press", snap.memory.pressure_pct.value()),
        |p| {
            format!(
                "{:.1}% some  {:.1}% full",
                p.primary_some().value(),
                p.full_avg10.value()
            )
        },
    );
    let gpu_label = if show_frametime { "Frm " } else { "GPU " };
    let (gpu_val, gpu_note) = if let Some(f) = snap.frame.as_ref().filter(|_| show_frametime) {
        (
            format!("{:>4.1}ms", f.frametime_ms.value()),
            format!("busy {:.1}ms", f.gpu_busy_ms.value()),
        )
    } else {
        let primary = busiest_gpu(&snap.gpus);
        let pct = primary.map_or(0.0, |g| g.busy_pct.value());
        let note = primary.map_or_else(|| String::from("none"), gpu_power_temp_str);
        (format!("{pct:3.0}%"), note)
    };
    let io_note = snap.storage.psi.map_or_else(
        || format!("{:.1}ms wait", snap.storage.await_ms.value()),
        |p| {
            format!(
                "{:.1}% psi  {:.1}ms",
                p.primary_some().value(),
                snap.storage.await_ms.value()
            )
        },
    );
    (cpu_note, mem_note, gpu_label, gpu_val, gpu_note, io_note)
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
    let track_width = usize::from(area.width.saturating_sub(38)).clamp(12, 64);
    let show_frametime = eval.effective_lens == Lens::Gaming && snap.frame.is_some();
    let ([cpu_pts, mem_pts, gpu_pts, io_pts], cursor_col) =
        bucket_history_tracks(&state.history, track_width, active_idx, show_frametime);
    let show_cursor = state.is_scrubbed();
    let (cpu_note, mem_note, gpu_label, gpu_val, gpu_note, io_note) =
        ribbon_notes_and_gpu(snap, show_frametime);

    let title_line = Line::from(vec![
        Span::styled(
            " Pressure ribbon ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("({} frames)", state.history.len()),
            Style::default().fg(palette.text_secondary),
        ),
    ]);

    let cursor_opt = show_cursor.then_some(cursor_col);
    let mut rows = vec![
        title_line,
        ribbon_line(
            "CPU ",
            &cpu_pts,
            cursor_opt,
            track_width,
            format!("{:3.0}%", snap.cpu.total_pct.value()),
            cpu_note,
            palette,
        ),
        ribbon_line(
            "Mem ",
            &mem_pts,
            cursor_opt,
            track_width,
            format!("{:3.0}%", snap.memory.pressure_pct.value()),
            mem_note,
            palette,
        ),
        ribbon_line(
            gpu_label,
            &gpu_pts,
            cursor_opt,
            track_width,
            gpu_val,
            gpu_note,
            palette,
        ),
        ribbon_line(
            "I/O ",
            &io_pts,
            cursor_opt,
            track_width,
            format!("{:3.0}%", snap.storage.busy_pct.value()),
            io_note,
            palette,
        ),
    ];

    if show_cursor {
        let secs = state.history.offset_secs(active_idx).unwrap_or(0);
        let pad = " ".repeat(5 + cursor_col);
        rows.push(Line::from(Span::styled(
            format!("{pad}▲ -{secs}s (scrubbed)"),
            Style::default().fg(palette.accent),
        )));
    }

    frame.render_widget(Paragraph::new(rows), area);
}

fn ribbon_line<'a>(
    label: &'a str,
    points: &[RibbonPoint],
    cursor_col: Option<usize>,
    width: usize,
    val_text: String,
    note: String,
    palette: &ThemePalette,
) -> Line<'a> {
    let mut spans = vec![Span::styled(
        format!(" {label}"),
        Style::default().fg(palette.text_secondary),
    )];

    for (pos, pt) in points.iter().enumerate() {
        let glyph = spark_char(pt.value);
        let color = match pt.state {
            HealthState::Healthy => palette.accent,
            HealthState::Pressured => palette.pressure,
            HealthState::Stalled => palette.stall,
        };
        let style = if cursor_col == Some(pos) {
            Style::default()
                .fg(palette.text_primary)
                .bg(palette.surface_hover)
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

    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        val_text,
        Style::default().fg(palette.text_primary),
    ));
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        note,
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
    let line = Line::from(vec![
        Span::styled(" ● ", Style::default().fg(color)),
        Span::styled(
            format!("{title}  "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(detail, Style::default().fg(palette.text_secondary)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_subsystems(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
    is_full: bool,
) {
    let active_idx = state.active_index().unwrap_or(0);
    let sub = eval.subsystems;
    let spark_len = if is_full { 10 } else { 8 };
    let mut lines = Vec::new();

    append_frametime_row(&mut lines, state, snap, eval, active_idx, is_full, palette);

    let cpu_temp = fmt_opt_temp(snap.cpu.temp_c);
    let cpu_pwr = fmt_opt_watts(snap.cpu.power_w);
    let cpu_ctx = format!(
        "{cpu_temp}  {cpu_pwr}  runq {}  {}",
        snap.cpu.run_queue_len,
        snap.cpu.psi.map_or_else(String::new, |p| format!(
            "{:.1}% psi",
            p.primary_some().value()
        ))
    );
    let mem_ctx = format_memory_context(&snap.memory, eval.effective_lens);

    let cpu_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.cpu.total_pct.value()
    });
    let mem_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.memory.pressure_pct.value()
    });

    lines.push(subsystem_line(
        &SubsystemRow {
            name: "CPU",
            pct: snap.cpu.total_pct.value(),
            val_label: &format!("{:5.0}%", snap.cpu.total_pct.value()),
            state: sub.cpu,
            spark: &cpu_spark,
            context: &cpu_ctx,
            is_full,
        },
        palette,
    ));
    lines.push(subsystem_line(
        &SubsystemRow {
            name: "Memory",
            pct: snap.memory.pressure_pct.value(),
            val_label: &format!("{:5.0}%", snap.memory.pressure_pct.value()),
            state: sub.memory,
            spark: &mem_spark,
            context: &mem_ctx,
            is_full,
        },
        palette,
    ));

    append_gpu_rows(
        &mut lines, state, snap, sub.gpu, active_idx, is_full, palette,
    );
    append_io_net_rows(&mut lines, state, snap, eval, active_idx, is_full, palette);

    frame.render_widget(Paragraph::new(lines), area);
}

fn format_memory_context(mem: &baro_core::types::MemoryMetrics, lens: Lens) -> String {
    let anon_unavailable =
        mem.active_anon.as_u64() == 0 && mem.cache.as_u64() == 0 && mem.total.as_u64() > 0;
    let used_bytes =
        baro_core::types::Bytes(mem.total.as_u64().saturating_sub(mem.available.as_u64()));

    if lens == Lens::Agents {
        if let Some(comp) = mem.compressed {
            format!(
                "Used {:.0}%  Comp {}  Swap {}",
                mem.used_pct.value(),
                comp.format_compact(),
                mem.swap_used.format_compact()
            )
        } else if anon_unavailable {
            format!(
                "Used {:.0}% ({})  Swap {}",
                mem.used_pct.value(),
                used_bytes.format_compact(),
                mem.swap_used.format_compact()
            )
        } else {
            format!(
                "Used {:.0}%  Anon {}  Swap {}",
                mem.used_pct.value(),
                mem.active_anon.format_compact(),
                mem.swap_used.format_compact()
            )
        }
    } else if anon_unavailable {
        format!(
            "Used {:.0}% ({}/{})  Swap {}",
            mem.used_pct.value(),
            used_bytes.format_compact(),
            mem.total.format_compact(),
            mem.swap_used.format_compact()
        )
    } else {
        format!(
            "Used {:.0}%  Anon {}  Cache {}  Swap {}",
            mem.used_pct.value(),
            mem.active_anon.format_compact(),
            mem.cache.format_compact(),
            mem.swap_used.format_compact()
        )
    }
}

fn append_frametime_row(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    active_idx: usize,
    is_full: bool,
    palette: &ThemePalette,
) {
    if eval.effective_lens != Lens::Gaming {
        return;
    }
    let spark_len = if is_full { 10 } else { 8 };
    let ft_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.frame.as_ref().map_or(0.0, |fr| {
            ((fr.frametime_ms.value() / 24.0) * 100.0).min(100.0)
        })
    });
    if let Some(f) = &snap.frame {
        let ft_ctx = format!(
            "1% low {:.0} fps  GPU busy {:.1}ms  {}",
            f.one_pct_low_fps.value(),
            f.gpu_busy_ms.value(),
            f.target_name
        );
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Frametime",
                pct: ((f.frametime_ms.value() / 24.0) * 100.0).min(100.0),
                val_label: &format!("{:>4.1}ms", f.frametime_ms.value()),
                state: eval.subsystems.gpu,
                spark: &ft_spark,
                context: &ft_ctx,
                is_full,
            },
            palette,
        ));
    } else {
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Frametime",
                pct: 0.0,
                val_label: "    --",
                state: HealthState::Healthy,
                spark: &ft_spark,
                context: "Waiting for active frame stream",
                is_full,
            },
            palette,
        ));
    }
}

fn append_io_net_rows(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    active_idx: usize,
    is_full: bool,
    palette: &ThemePalette,
) {
    let sub = eval.subsystems;
    let spark_len = if is_full { 10 } else { 8 };
    let io_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.storage.busy_pct.value()
    });
    if is_full {
        let io_ctx = format!(
            "R {}  W {}  {:.1}ms wait",
            format_rate(snap.storage.read_bytes_per_sec),
            format_rate(snap.storage.write_bytes_per_sec),
            snap.storage.await_ms.value()
        );
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Storage",
                pct: snap.storage.busy_pct.value(),
                val_label: &format!("{:5.0}%", snap.storage.busy_pct.value()),
                state: sub.storage,
                spark: &io_spark,
                context: &io_ctx,
                is_full: true,
            },
            palette,
        ));

        let net_peak = history_net_peak(&state.history);
        let net_total = snap
            .network
            .recv_bytes_per_sec
            .saturating_add(snap.network.send_bytes_per_sec);
        let net_pct = ((net_total as f64 / net_peak as f64) * 100.0).min(100.0) as f32;
        let net_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
            let t = s
                .network
                .recv_bytes_per_sec
                .saturating_add(s.network.send_bytes_per_sec);
            ((t as f64 / net_peak as f64) * 100.0).min(100.0) as f32
        });
        let net_ctx = format!(
            "Rx {}  Tx {}  {}/s drops",
            format_rate(snap.network.recv_bytes_per_sec),
            format_rate(snap.network.send_bytes_per_sec),
            snap.network.drops_per_sec
        );
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "Network",
                pct: net_pct,
                val_label: &format!("{:>6}", format_rate(net_total)),
                state: sub.network,
                spark: &net_spark,
                context: &net_ctx,
                is_full: true,
            },
            palette,
        ));
    } else {
        let io_net_ctx = format!(
            "R {}  W {}  Rx {}  Tx {}",
            format_rate(snap.storage.read_bytes_per_sec),
            format_rate(snap.storage.write_bytes_per_sec),
            format_rate(snap.network.recv_bytes_per_sec),
            format_rate(snap.network.send_bytes_per_sec),
        );
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "I/O & Net",
                pct: snap.storage.busy_pct.value(),
                val_label: &format!("{:5.0}%", snap.storage.busy_pct.value()),
                state: sub.storage.max(sub.network),
                spark: &io_spark,
                context: &io_net_ctx,
                is_full: false,
            },
            palette,
        ));
    }
}

fn append_gpu_rows(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    snap: &SystemSnapshot,
    gpu_state: HealthState,
    active_idx: usize,
    is_full: bool,
    palette: &ThemePalette,
) {
    let spark_len = if is_full { 10 } else { 8 };
    let gpu_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
        s.gpus
            .iter()
            .map(|g| g.busy_pct.value())
            .fold(0.0_f32, f32::max)
    });

    if snap.gpus.is_empty() {
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "GPU",
                pct: 0.0,
                val_label: "    --",
                state: HealthState::Healthy,
                spark: &gpu_spark,
                context: "No discrete GPU",
                is_full,
            },
            palette,
        ));
        return;
    }

    if is_full && snap.gpus.len() > 1 {
        let extra_gpus = snap.gpus.len().saturating_sub(3);
        for (idx, g) in snap.gpus.iter().take(3).enumerate() {
            let label = format!("GPU {idx}");
            let single_spark = recent_spark(&state.history, active_idx, spark_len, |s| {
                s.gpus.get(idx).map_or(0.0, |gpu| gpu.busy_pct.value())
            });
            let more = if idx == 2 && extra_gpus > 0 {
                format!("  (+{extra_gpus} more)")
            } else {
                String::new()
            };
            let ctx = format!(
                "{}  {}/{}  {}{more}",
                g.name,
                g.vram_used.format_compact(),
                g.vram_total.format_compact(),
                gpu_power_temp_str(g)
            );
            let st = evaluate_gpu_health(snap, g);
            lines.push(subsystem_line(
                &SubsystemRow {
                    name: &label,
                    pct: g.busy_pct.value(),
                    val_label: &format!("{:5.0}%", g.busy_pct.value()),
                    state: st,
                    spark: &single_spark,
                    context: &ctx,
                    is_full: true,
                },
                palette,
            ));
        }
    } else if let Some(g) = busiest_gpu(&snap.gpus) {
        let prefix = if snap.gpus.len() > 1 {
            format!("{} GPUs  ", snap.gpus.len())
        } else {
            String::new()
        };
        let ctx = format!(
            "{prefix}{}  {}/{}  {}",
            g.name,
            g.vram_used.format_compact(),
            g.vram_total.format_compact(),
            gpu_power_temp_str(g)
        );
        lines.push(subsystem_line(
            &SubsystemRow {
                name: "GPU",
                pct: g.busy_pct.value(),
                val_label: &format!("{:5.0}%", g.busy_pct.value()),
                state: gpu_state,
                spark: &gpu_spark,
                context: &ctx,
                is_full,
            },
            palette,
        ));
    }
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
    context: &'a str,
    is_full: bool,
}

fn subsystem_line(row: &SubsystemRow<'_>, palette: &ThemePalette) -> Line<'static> {
    let bar_cols = if row.is_full { 14 } else { 10 };
    let filled = ((row.pct / 100.0) * (bar_cols as f32))
        .round()
        .clamp(0.0, bar_cols as f32) as usize;
    let bar_fill = "█".repeat(filled);
    let bar_empty = "░".repeat(bar_cols - filled);
    let color = match row.state {
        HealthState::Healthy => palette.accent,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    };

    Line::from(vec![
        Span::styled(
            format!(" {:<9}", row.name),
            Style::default().fg(palette.text_primary),
        ),
        Span::styled(
            format!("{} ", row.val_label),
            Style::default().fg(palette.text_primary),
        ),
        Span::styled("[", Style::default().fg(palette.hairline)),
        Span::styled(bar_fill, Style::default().fg(color)),
        Span::styled(bar_empty, Style::default().fg(palette.track_empty)),
        Span::styled("]  ", Style::default().fg(palette.hairline)),
        Span::styled(
            format!("{}  ", row.spark),
            Style::default().fg(palette.text_secondary),
        ),
        Span::styled(
            row.context.to_string(),
            Style::default().fg(if row.state == HealthState::Healthy {
                palette.text_secondary
            } else {
                color
            }),
        ),
    ])
}

fn render_subsystems_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let bar = |pct: f32| {
        let filled = ((pct / 100.0) * 10.0).round().clamp(0.0, 10.0) as usize;
        format!("[{}{}]", "█".repeat(filled), "░".repeat(10 - filled))
    };
    let primary_gpu = busiest_gpu(&snap.gpus);
    let gpu_pct = primary_gpu.map_or(0.0, |g| g.busy_pct.value());
    let gpu_vram = primary_gpu.map_or_else(|| String::from("--"), |g| g.vram_used.format_compact());
    let cpu_temp = fmt_opt_temp(snap.cpu.temp_c);

    let gpu_or_frame_row = if eval.effective_lens == Lens::Gaming
        && let Some(f) = &snap.frame
    {
        format!(
            " Frame   {:4.1}ms  GPU busy {:.1}ms  {:.0}fps",
            f.frametime_ms.value(),
            f.gpu_busy_ms.value(),
            f.one_pct_low_fps.value()
        )
    } else {
        format!(" GPU     {gpu_pct:3.0}%  {}  {gpu_vram}", bar(gpu_pct))
    };

    let sub_color = |st: HealthState| match st {
        HealthState::Healthy => palette.text_primary,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    };

    let lines = vec![
        Line::from(Span::styled(
            format!(
                " CPU     {:3.0}%  {}  {cpu_temp}",
                snap.cpu.total_pct.value(),
                bar(snap.cpu.total_pct.value()),
            ),
            Style::default().fg(sub_color(eval.subsystems.cpu)),
        )),
        Line::from(Span::styled(
            format!(
                " Memory  {:3.0}%  {}  Used {:.0}%",
                snap.memory.pressure_pct.value(),
                bar(snap.memory.pressure_pct.value()),
                snap.memory.used_pct.value(),
            ),
            Style::default().fg(sub_color(eval.subsystems.memory)),
        )),
        Line::from(Span::styled(
            gpu_or_frame_row,
            Style::default().fg(sub_color(eval.subsystems.gpu)),
        )),
        Line::from(Span::styled(
            format!(
                " I/O     {:3.0}%  {}  {:.1}ms",
                snap.storage.busy_pct.value(),
                bar(snap.storage.busy_pct.value()),
                snap.storage.await_ms.value()
            ),
            Style::default().fg(sub_color(eval.subsystems.storage)),
        )),
    ];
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
    let frozen_note = if state.stabilizer.is_hover_frozen() {
        "  (order frozen)"
    } else {
        ""
    };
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
            &rows,
            sel_idx,
            pressured_color,
            palette,
            aged_notice,
        );
        return;
    }

    // Fixed non-flex cols: "  ▸ " (4) + " " (1) + "Procs"(6) + "CPU"(7) + "Memory"(8) + "Extra"(8) = 34.
    let fixed_cols = 34_usize;
    let flex = usize::from(area.width).saturating_sub(fixed_cols).max(20);
    let name_w = (flex * 46 / 100).clamp(12, 22);
    let dir_w = flex.saturating_sub(name_w).clamp(8, 28);

    let header = Line::from(vec![
        Span::styled(
            format!(
                "    {} {} {:>5} {:>6} {:>7} {:>7}",
                pad_right("Workload", name_w),
                pad_right("Directory", dir_w),
                "Procs",
                "CPU",
                "Memory",
                eval.extra_col.header()
            ),
            Style::default().fg(palette.text_secondary),
        ),
        Span::styled(frozen_note, Style::default().fg(palette.accent)),
    ]);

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

        let is_sel = sel_idx == Some(row_idx);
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
            baro_core::lens::ExtraWorkloadColumn::Io
            | baro_core::lens::ExtraWorkloadColumn::Footprint => {
                format_rate(wl.group.io_bytes_per_sec)
            }
            baro_core::lens::ExtraWorkloadColumn::Vram => wl.group.vram.format_compact(),
        };

        let text = format!(
            "  ▸ {} {} {:>5} {:>5.0}% {:>7} {:>7}",
            pad_right(&wl.group.label, name_w),
            pad_right(&wl.group.directory, dir_w),
            wl.group.proc_count,
            wl.group.cpu_pct.value(),
            wl.group.rss.format_compact(),
            extra_val
        );

        body_lines.push((
            Some(row_idx),
            Line::from(Span::styled(
                text,
                Style::default().fg(name_color).bg(row_bg),
            )),
        ));
    }

    render_workloads_lines(frame, area, header, aged_notice, body_lines, sel_idx);
}

fn render_workloads_lines(
    frame: &mut Frame<'_>,
    area: Rect,
    header: Line<'_>,
    aged_notice: Option<Line<'static>>,
    body_lines: Vec<(Option<usize>, Line<'_>)>,
    sel_idx: Option<usize>,
) {
    let mut lines = vec![header];
    if let Some(notice) = aged_notice {
        lines.push(notice);
    }
    let visible_body = usize::from(area.height).saturating_sub(lines.len());
    lines.extend(windowed_body_lines(body_lines, sel_idx, visible_body));
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_workloads_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &[&StabilizedWorkload],
    sel_idx: Option<usize>,
    pressured_color: Color,
    palette: &ThemePalette,
    aged_notice: Option<Line<'static>>,
) {
    let name_w = usize::from(area.width).saturating_sub(24).clamp(10, 20);
    let header = Line::from(Span::styled(
        format!(
            "   {} {:>5} {:>5} {:>7}",
            pad_right("Workload", name_w),
            "Procs",
            "CPU",
            "Mem"
        ),
        Style::default().fg(palette.text_secondary),
    ));

    let body_lines: Vec<(Option<usize>, Line<'_>)> = rows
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
                " ▸ {} {:>5} {:>4.0}% {:>7}",
                pad_right(&wl.group.label, name_w),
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

    render_workloads_lines(frame, area, header, aged_notice, body_lines, sel_idx);
}

fn windowed_body_lines(
    items: Vec<(Option<usize>, Line<'_>)>,
    sel_idx: Option<usize>,
    visible_cap: usize,
) -> Vec<Line<'_>> {
    if visible_cap == 0 {
        return Vec::new();
    }
    if items.len() <= visible_cap {
        return items.into_iter().map(|(_, line)| line).collect();
    }
    let sel_line_pos = sel_idx
        .and_then(|target| items.iter().position(|(r, _)| *r == Some(target)))
        .unwrap_or(0);
    let half = visible_cap / 2;
    let max_start = items.len().saturating_sub(visible_cap);
    let start = sel_line_pos.saturating_sub(half).min(max_start);

    items
        .into_iter()
        .skip(start)
        .take(visible_cap)
        .map(|(_, line)| line)
        .collect()
}

fn render_inspector(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    let Some(wl) = state.selected_workload() else {
        return;
    };

    let max_cols = usize::from(area.width).saturating_sub(1);
    let mut lines = vec![
        Line::from(Span::styled(
            truncate(&format!(" Inspector: {}", wl.group.label), max_cols),
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            truncate(&format!(" Directory: {}", wl.group.directory), max_cols),
            Style::default().fg(palette.text_secondary),
        )),
    ];
    if let Some(tag) = &wl.group.session_tag {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" Session: {tag}"), max_cols),
            Style::default().fg(palette.text_secondary),
        )));
    }
    lines.push(Line::from(Span::styled(
        truncate(
            &format!(
                " State: {}  Procs: {}  CPU: {:.0}%  RSS: {}  I/O: {}",
                wl.bucket.label(),
                wl.group.proc_count,
                wl.group.cpu_pct.value(),
                wl.group.rss.format_compact(),
                format_rate(wl.group.io_bytes_per_sec)
            ),
            max_cols,
        ),
        Style::default().fg(palette.text_secondary),
    )));
    lines.push(Line::from(Span::styled(
        " Process tree",
        Style::default().fg(palette.accent),
    )));

    let max_members = usize::from(area.height).saturating_sub(lines.len());
    for member in wl.group.members.iter().take(max_members) {
        lines.push(Line::from(Span::styled(
            format!(
                "  {:<7} {} {:>5.0}%  {:>6}",
                member.pid.get(),
                pad_right(&member.name, 14),
                member.cpu_pct.value(),
                member.rss.format_compact()
            ),
            Style::default().fg(palette.text_primary),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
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
        Line::from(vec![
            Span::styled(" Filter: ", Style::default().fg(palette.accent)),
            Span::styled(
                &state.filter_text,
                Style::default().fg(palette.text_primary),
            ),
            Span::styled(
                "  (Enter/Esc confirm, Ctrl+U clear)",
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else if state.input_mode == InputMode::HostSwitcher {
        Line::from(vec![
            Span::styled(" Hosts: ", Style::default().fg(palette.accent)),
            Span::styled(
                truncate(
                    "[j/k] Select  [Enter] Switch  [Tab] Next  [Esc/h] Close",
                    width.saturating_sub(8),
                ),
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else if state.input_mode == InputMode::ReportPreview {
        Line::from(vec![
            Span::styled(" Report: ", Style::default().fg(palette.accent)),
            Span::styled(
                truncate(
                    "[j/k] Scroll  [PgUp/Dn] Page  [x] Export local  [o] Reopen  [Esc] Close  [q] Quit",
                    width.saturating_sub(9),
                ),
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else {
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
        let candidates = normal_footer_candidates(state.host_count(), narrow);
        let hint = candidates
            .iter()
            .copied()
            .find(|h| h.len() + filter_w + err_w <= width)
            .or_else(|| {
                candidates
                    .iter()
                    .copied()
                    .find(|h| h.len() + err_w <= width)
            })
            .unwrap_or(" [q] Quit");
        let mut used_w = hint.len();
        let mut spans = vec![Span::styled(
            hint,
            Style::default().fg(palette.text_secondary),
        )];
        if !filter_suffix.is_empty() && used_w + filter_w + err_w <= width {
            used_w += filter_w;
            spans.push(Span::styled(
                filter_suffix,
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
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn normal_footer_candidates(host_count: usize, narrow: bool) -> &'static [&'static str] {
    const FULL_HINT: &str = " [1] Auto  [2] Agents  [3] ML  [4] Gaming   [/] Filter   [Space] Pause   [[/]] Scrub   [s] Spike   [f] Freeze   [Enter] Inspect   [q] Quit";
    const MEDIUM_HINT: &str = " [1-4] Lens  [/] Filter  [Space] Pause  [[/]] Scrub  [s] Spike  [f] Freeze  [Enter] Inspect  [q] Quit";
    const COMPACT_HINT: &str = " [1-4] Lens  [Space] Pause  [[/]] Scrub  [Enter] Inspect  [q] Quit";
    const NARROW_HINT: &str = " [1-4] Lens  [Enter] Inspect  [q] Quit";
    const MIN_HINT: &str = " [q] Quit";

    const MULTI_FULL_HINT: &str = " [1] Auto  [2] Agents  [3] ML  [4] Gaming   [/] Filter   [h] Hosts   [Space] Pause   [[/]] Scrub   [s] Spike   [f] Freeze   [Enter] Inspect   [q] Quit";
    const MULTI_MEDIUM_HINT: &str = " [1-4] Lens  [/] Filter  [h] Hosts  [Space] Pause  [[/]] Scrub  [s] Spike  [f] Freeze  [Enter] Inspect  [q] Quit";
    const MULTI_COMPACT_HINT: &str =
        " [1-4] Lens  [h] Hosts  [Space] Pause  [[/]] Scrub  [Enter] Inspect  [q] Quit";
    const MULTI_NARROW_HINT: &str = " [1-4] Lens  [h] Hosts  [Enter] Inspect  [q] Quit";

    if host_count > 1 {
        if narrow {
            &[MULTI_COMPACT_HINT, MULTI_NARROW_HINT, MIN_HINT]
        } else {
            &[
                MULTI_FULL_HINT,
                MULTI_MEDIUM_HINT,
                MULTI_COMPACT_HINT,
                MULTI_NARROW_HINT,
                MIN_HINT,
            ]
        }
    } else if narrow {
        &[COMPACT_HINT, NARROW_HINT, MIN_HINT]
    } else {
        &[FULL_HINT, MEDIUM_HINT, COMPACT_HINT, NARROW_HINT, MIN_HINT]
    }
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

    if state.host_count() > 1 {
        let summaries = state.peer_summaries();
        let active_summary = summaries.get(state.active_host_index());
        let label = active_summary.map_or("peer", |s| s.label.as_str());
        let (_, status_str, status_color) = active_summary.map_or(
            ("○", String::from("connecting"), palette.text_secondary),
            |s| peer_status_meta(&s.status, palette),
        );
        let mut lines = vec![Line::from(vec![
            Span::styled(
                " baro  ",
                Style::default()
                    .fg(palette.text_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(label, Style::default().fg(palette.accent)),
            Span::raw("  "),
            Span::styled(format!("● {status_str}"), Style::default().fg(status_color)),
        ])];
        if let Some(err) = &state.last_poll_error {
            lines.push(Line::from(Span::styled(
                truncate(
                    &format!(" {err}"),
                    usize::from(area.width).saturating_sub(1),
                ),
                Style::default().fg(palette.pressure),
            )));
        }
        lines.push(Line::from(Span::styled(
            " [h] Hosts  [Tab] Next  [q] Quit",
            Style::default().fg(palette.text_secondary),
        )));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let mut lines = vec![Line::from(Span::styled(
        "Collecting initial telemetry...",
        Style::default().fg(palette.text_secondary),
    ))];
    if let Some(err) = &state.last_poll_error {
        lines.push(Line::from(Span::styled(
            truncate(err, usize::from(area.width).saturating_sub(1)),
            Style::default().fg(palette.pressure),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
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
    let status_note = state
        .report_status
        .as_deref()
        .unwrap_or("local only · zero upload");
    let status_is_error = status_note.starts_with("Export failed")
        || status_note.starts_with("Reopen failed")
        || status_note.starts_with("Unable to");
    let status_style = if status_is_error {
        Style::default().fg(palette.pressure)
    } else {
        Style::default().fg(palette.text_secondary)
    };

    let Some(report) = &state.report_preview else {
        state.set_report_max_scroll(0);
        let mut empty_lines = vec![Line::from(Span::styled(
            truncate(" No incident report available.", width.saturating_add(1)),
            Style::default().fg(palette.text_secondary),
        ))];
        if visible >= 2 {
            empty_lines.push(Line::from(Span::styled(
                format!(" {}", truncate(status_note, width)),
                status_style,
            )));
        }
        frame.render_widget(Paragraph::new(empty_lines), area);
        return;
    };

    let summary = report.render_text_summary();
    let wrapped: Vec<(String, bool)> = wrap_report_summary_lines(&summary, width);
    let header_rows = usize::from(visible >= 2).saturating_add(1);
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
    if visible >= 2 {
        lines.push(Line::from(Span::styled(
            format!(" {}", truncate(status_note, width)),
            status_style,
        )));
    }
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

fn wrap_report_summary_lines(summary: &str, max_width: usize) -> Vec<(String, bool)> {
    let cap = max_width.max(1);
    let mut out = Vec::new();
    for raw in summary.lines() {
        let is_heading = !raw.starts_with(' ') && raw.ends_with(':');
        if raw.is_empty() {
            out.push((String::new(), false));
            continue;
        }
        let mut current = String::new();
        let mut current_w = 0_usize;
        for ch in raw.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
            if current_w + cw > cap && !current.is_empty() {
                out.push((std::mem::take(&mut current), is_heading));
                current_w = 0;
            }
            current.push(ch);
            current_w = current_w.saturating_add(cw);
        }
        out.push((current, is_heading));
    }
    out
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
    let wide = area.width >= 75;
    let hdr_text = if wide {
        format!(
            "    {:<20}  {:<18}  {:<9}  {:>4}  {:>5}  {:>5}",
            "Host", "Transport", "Health", "CPU", "Power", "Buf"
        )
    } else {
        format!(
            "   {:<14} {:<14} {:<9} {:>4}",
            "Host", "Transport", "Health", "CPU"
        )
    };
    let header = Line::from(Span::styled(
        truncate(&hdr_text, usize::from(area.width)),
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
                host_switcher_row_line(idx, peer, active_idx, state.host_picker_idx, wide, palette),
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
    active_idx: usize,
    picker_idx: usize,
    wide: bool,
    palette: &ThemePalette,
) -> Line<'static> {
    let cursor = if idx == picker_idx { '▸' } else { ' ' };
    let active = if idx == active_idx { '*' } else { ' ' };
    let row_bg = if idx == picker_idx {
        palette.surface_hover
    } else {
        palette.bg
    };
    let (dot, transport_str, status_color) = peer_status_meta(&peer.status, palette);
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
            Span::styled(
                format!("{:>5}  ", fmt_opt_watts(peer.total_power_w)),
                sec_style,
            ),
            Span::styled(format!("{:>4}f", peer.frame_count), sec_style),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                format!("{cursor}{active} "),
                Style::default().fg(palette.accent).bg(row_bg),
            ),
            Span::styled(pad_right(peer.label.as_str(), 14), row_style),
            Span::styled(" ", row_style),
            Span::styled(
                format!("{dot} "),
                Style::default().fg(status_color).bg(row_bg),
            ),
            Span::styled(pad_right(&transport_str, 12), sec_style),
            Span::styled(" ", row_style),
            Span::styled(
                pad_right(health_str, 9),
                Style::default().fg(h_color).bg(row_bg),
            ),
            Span::styled(format!(" {cpu_str:>4}"), row_style),
        ])
    }
}

fn peer_status_meta(status: &PeerStatus, palette: &ThemePalette) -> (&'static str, String, Color) {
    match status {
        PeerStatus::Local => ("●", String::from("local"), palette.healthy),
        PeerStatus::Connecting => ("○", String::from("connecting"), palette.text_secondary),
        PeerStatus::Connected { rtt_ms, transport } => {
            let desc = rtt_ms.map_or_else(|| transport.clone(), |ms| format!("{transport} {ms}ms"));
            ("●", desc, palette.healthy)
        }
        PeerStatus::Reconnecting { .. } => ("●", String::from("reconnecting"), palette.pressure),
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

fn history_net_peak(history: &HistoryStore) -> u64 {
    history
        .iter()
        .map(|s| {
            s.network
                .recv_bytes_per_sec
                .saturating_add(s.network.send_bytes_per_sec)
        })
        .max()
        .unwrap_or(0)
        .max(1_048_576)
}

fn health_color(health: HealthState, palette: &ThemePalette) -> Color {
    match health {
        HealthState::Healthy => palette.healthy,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    }
}

fn spark_char(pct: f32) -> char {
    let norm = (pct / 100.0).clamp(0.0, 0.999);
    let idx = (norm * 8.0).floor() as usize;
    SPARK_GLYPHS.get(idx).copied().unwrap_or('█')
}

fn recent_spark(
    history: &HistoryStore,
    end_idx: usize,
    len: usize,
    extract: impl Fn(&SystemSnapshot) -> f32,
) -> String {
    let end = (end_idx + 1).min(history.len());
    let start = end.saturating_sub(len);
    let mut out = String::with_capacity(len);
    for idx in start..end {
        if let Some(frame) = history.get(idx) {
            out.push(spark_char(extract(frame)));
        }
    }
    while out.chars().count() < len {
        out.insert(0, '▁');
    }
    out
}

fn display_width(input: &str) -> usize {
    input.chars().filter_map(UnicodeWidthChar::width).sum()
}

fn pad_right(input: &str, width: usize) -> String {
    let trunc = truncate(input, width);
    let w = display_width(&trunc);
    if w < width {
        format!("{trunc}{}", " ".repeat(width - w))
    } else {
        trunc
    }
}

fn truncate(input: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(input) <= max_cols {
        return input.to_string();
    }
    let budget = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0_usize;
    for ch in input.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}
