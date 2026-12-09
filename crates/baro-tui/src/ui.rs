use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use baro_core::lens::EvaluatedView;
use baro_core::types::{
    AttentionBucket, Celsius, GpuMetrics, HealthState, SystemSnapshot, Watts, format_rate,
    format_uptime,
};

use crate::app::{AppState, InputMode};
use crate::theme::ThemePalette;

const SPARK_GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Renders the calm, borderless `baro` terminal dashboard across Full, Compact, and Rex Split sizes.
pub fn render(frame: &mut Frame<'_>, state: &AppState) {
    let palette = ThemePalette::from_kind(state.theme);
    let area = frame.area();

    if palette.bg != Color::Reset {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.bg)),
            area,
        );
    }

    let Some(snap) = state.active_snapshot() else {
        let empty = Paragraph::new("Collecting initial telemetry...")
            .style(Style::default().fg(palette.text_secondary));
        frame.render_widget(empty, area);
        return;
    };

    let Some(eval) = state.evaluated() else {
        return;
    };

    let is_full = area.width >= 100 && area.height >= 26;
    let is_compact = !is_full && area.width >= 70 && area.height >= 16;

    if is_full {
        render_full(frame, area, state, snap, &eval, &palette);
    } else if is_compact {
        render_compact(frame, area, state, snap, &eval, &palette);
    } else {
        render_narrow(frame, area, state, snap, &eval, &palette);
    }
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
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(5),
        Constraint::Length(u16::from(has_anomaly)),
        Constraint::Length(1),
        Constraint::Length(5),
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);

    render_header(frame, chunks[0], state, snap, eval, palette, false);
    render_hairline(frame, chunks[1], palette);
    render_pressure_ribbon(frame, chunks[2], state, snap, palette);
    if let Some(anomaly) = &eval.anomaly {
        render_anomaly(
            frame,
            chunks[3],
            anomaly.state,
            &anomaly.title,
            &anomaly.detail,
            palette,
        );
    }
    render_hairline(frame, chunks[4], palette);
    render_subsystems(frame, chunks[5], state, snap, palette, true);
    render_hairline(frame, chunks[6], palette);

    if state.inspector_open && chunks[7].width >= 106 {
        let cols = Layout::horizontal([Constraint::Percentage(64), Constraint::Percentage(36)])
            .split(chunks[7]);
        render_workloads(frame, cols[0], state, eval.health, palette, false);
        render_inspector(frame, cols[1], state, palette);
    } else {
        render_workloads(frame, chunks[7], state, eval.health, palette, false);
    }

    render_hairline(frame, chunks[8], palette);
    render_footer(frame, chunks[9], state, palette, false);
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
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(u16::from(has_anomaly)),
        Constraint::Length(4),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);

    render_header(frame, chunks[0], state, snap, eval, palette, false);
    render_hairline(frame, chunks[1], palette);
    if let Some(anomaly) = &eval.anomaly {
        render_anomaly(
            frame,
            chunks[2],
            anomaly.state,
            &anomaly.title,
            &anomaly.detail,
            palette,
        );
    }
    render_subsystems(frame, chunks[3], state, snap, palette, false);
    render_hairline(frame, chunks[4], palette);
    render_workloads(frame, chunks[5], state, eval.health, palette, false);
    render_hairline(frame, chunks[6], palette);
    render_footer(frame, chunks[7], state, palette, false);
}

fn render_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    eval: &EvaluatedView,
    palette: &ThemePalette,
) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(4),
        Constraint::Length(1),
        Constraint::Min(2),
        Constraint::Length(1),
    ])
    .split(area);

    render_header(frame, chunks[0], state, snap, eval, palette, true);
    render_hairline(frame, chunks[1], palette);
    render_subsystems_narrow(frame, chunks[2], snap, palette);
    render_hairline(frame, chunks[3], palette);
    render_workloads(frame, chunks[4], state, eval.health, palette, true);
    render_footer(frame, chunks[5], state, palette, true);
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
    let offset_str = match (state.paused, state.active_index()) {
        (true, Some(idx)) => {
            let secs = state.history.offset_secs(idx).unwrap_or(0);
            format!("Paused -{secs}s")
        }
        _ => String::from("Live"),
    };
    let power_str = eval
        .total_power_w
        .map_or_else(String::new, |w| format!("{:.0}W", w.value()));

    let mut spans = vec![
        Span::styled(
            " baro  ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(snap.host.id.as_str(), Style::default().fg(palette.accent)),
        Span::raw("   "),
    ];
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
        Style::default().fg(if state.paused {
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

fn gpu_power_temp_str(gpu: &GpuMetrics) -> String {
    let watts = gpu.power_w.map_or(0.0, Watts::value);
    let temp = gpu
        .junction_temp_c
        .or(gpu.temp_c)
        .map_or(0.0, Celsius::value);
    format!("{watts:.0}W  {temp:.0}C")
}

fn collect_ribbon_series(history: &baro_core::history::HistoryStore) -> [Vec<f32>; 4] {
    let mut cpu = Vec::with_capacity(history.len());
    let mut mem = Vec::with_capacity(history.len());
    let mut gpu = Vec::with_capacity(history.len());
    let mut io = Vec::with_capacity(history.len());
    for snap in history.iter() {
        cpu.push(snap.cpu.total_pct.value());
        mem.push(snap.memory.pressure_pct.value());
        gpu.push(snap.gpus.first().map_or(0.0, |g| g.busy_pct.value()));
        let psi = snap.storage.psi.map_or(0.0, |p| p.some_avg10.value());
        io.push(snap.storage.busy_pct.value().max(psi));
    }
    [cpu, mem, gpu, io]
}

fn render_pressure_ribbon(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    palette: &ThemePalette,
) {
    let active_idx = state.active_index().unwrap_or(0);
    let track_width = usize::from(area.width.saturating_sub(36)).clamp(12, 64);
    let [cpu_vals, mem_vals, gpu_vals, io_vals] = collect_ribbon_series(&state.history);

    let cpu_note = snap.cpu.psi.map_or_else(
        || String::from("no psi"),
        |p| format!("{:.1}% psi", p.some_avg10.value()),
    );
    let mem_note = snap.memory.psi.map_or_else(
        || format!("{:.0}% press", snap.memory.pressure_pct.value()),
        |p| {
            format!(
                "{:.1}% some  {:.1}% full",
                p.some_avg10.value(),
                p.full_avg10.value()
            )
        },
    );
    let gpu_note = snap
        .gpus
        .first()
        .map_or_else(|| String::from("none"), gpu_power_temp_str);
    let io_note = snap.storage.psi.map_or_else(
        || format!("{:.1}ms wait", snap.storage.await_ms.value()),
        |p| {
            format!(
                "{:.1}% psi  {:.1}ms",
                p.some_avg10.value(),
                snap.storage.await_ms.value()
            )
        },
    );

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

    let gpu_pct = snap.gpus.first().map_or(0.0, |g| g.busy_pct.value());
    let rows = [
        title_line,
        ribbon_line(
            "CPU ",
            &cpu_vals,
            active_idx,
            track_width,
            format!("{:3.0}%", snap.cpu.total_pct.value()),
            cpu_note,
            palette,
        ),
        ribbon_line(
            "Mem ",
            &mem_vals,
            active_idx,
            track_width,
            format!("{:3.0}%", snap.memory.pressure_pct.value()),
            mem_note,
            palette,
        ),
        ribbon_line(
            "GPU ",
            &gpu_vals,
            active_idx,
            track_width,
            format!("{gpu_pct:3.0}%"),
            gpu_note,
            palette,
        ),
        ribbon_line(
            "I/O ",
            &io_vals,
            active_idx,
            track_width,
            format!("{:3.0}%", snap.storage.busy_pct.value()),
            io_note,
            palette,
        ),
    ];

    frame.render_widget(Paragraph::new(rows.to_vec()), area);
}

fn ribbon_line<'a>(
    label: &'a str,
    values: &[f32],
    active_idx: usize,
    width: usize,
    val_text: String,
    note: String,
    palette: &ThemePalette,
) -> Line<'a> {
    let start = values.len().saturating_sub(width);
    let visible = &values[start..];
    let mut spans = vec![Span::styled(
        format!(" {label}"),
        Style::default().fg(palette.text_secondary),
    )];

    for (pos, &val) in visible.iter().enumerate() {
        let abs_idx = start + pos;
        let glyph = spark_char(val);
        let color = if abs_idx == active_idx && active_idx + 1 < values.len() {
            palette.text_primary
        } else if val >= 80.0 {
            palette.stall
        } else if val >= 60.0 {
            palette.pressure
        } else {
            palette.accent
        };
        let style = if abs_idx == active_idx && active_idx + 1 < values.len() {
            Style::default().fg(color).bg(palette.surface_hover)
        } else {
            Style::default().fg(color)
        };
        spans.push(Span::styled(glyph.to_string(), style));
    }

    if visible.len() < width {
        spans.push(Span::styled(
            " ".repeat(width - visible.len()),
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

fn subsystem_states(snap: &SystemSnapshot) -> (HealthState, HealthState, HealthState) {
    let cpu_state = if snap.cpu.psi.is_some_and(|p| p.some_avg10.value() >= 35.0) {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };
    let mem_state = if snap.memory.psi.is_some_and(|p| p.full_avg10.value() >= 5.0)
        || snap.memory.pressure_pct.value() >= 82.0
    {
        HealthState::Stalled
    } else if snap.memory.pressure_pct.value() >= 65.0 {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };
    let io_state = if snap
        .storage
        .psi
        .is_some_and(|p| p.full_avg10.value() >= 5.0)
    {
        HealthState::Stalled
    } else if snap
        .storage
        .psi
        .is_some_and(|p| p.some_avg10.value() >= 25.0)
    {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };
    (cpu_state, mem_state, io_state)
}

fn render_subsystems(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snap: &SystemSnapshot,
    palette: &ThemePalette,
    show_network: bool,
) {
    let (cpu_state, mem_state, io_state) = subsystem_states(snap);
    let cpu_ctx = format!(
        "{}C  runq {}  {}",
        snap.cpu.temp_c.map_or(0, |t| t.value().round() as i32),
        snap.cpu.run_queue_len,
        snap.cpu
            .psi
            .map_or_else(String::new, |p| format!("{:.1}% psi", p.some_avg10.value()))
    );
    let mem_ctx = format!(
        "Anon {}  Cache {}  Swap {}",
        snap.memory.active_anon.format_compact(),
        snap.memory.cache.format_compact(),
        snap.memory.swap_used.format_compact()
    );
    let (gpu_pct, gpu_state, gpu_ctx) = snap.gpus.first().map_or_else(
        || (0.0, HealthState::Healthy, String::from("No discrete GPU")),
        |g| {
            let st = if g.throttled {
                HealthState::Pressured
            } else {
                HealthState::Healthy
            };
            let ctx = format!(
                "{}  {}/{}  {}",
                g.name,
                g.vram_used.format_compact(),
                g.vram_total.format_compact(),
                gpu_power_temp_str(g)
            );
            (g.busy_pct.value(), st, ctx)
        },
    );
    let io_ctx = format!(
        "R {}  W {}  {:.1}ms wait",
        format_rate(snap.storage.read_bytes_per_sec),
        format_rate(snap.storage.write_bytes_per_sec),
        snap.storage.await_ms.value()
    );

    let cpu_spark = recent_spark(&state.history, 10, |s| s.cpu.total_pct.value());
    let mem_spark = recent_spark(&state.history, 10, |s| s.memory.pressure_pct.value());
    let gpu_spark = recent_spark(&state.history, 10, |s| {
        s.gpus.first().map_or(0.0, |g| g.busy_pct.value())
    });
    let io_spark = recent_spark(&state.history, 10, |s| s.storage.busy_pct.value());

    let mut lines = vec![
        subsystem_line(
            "CPU",
            snap.cpu.total_pct.value(),
            cpu_state,
            &cpu_spark,
            &cpu_ctx,
            palette,
        ),
        subsystem_line(
            "Memory",
            snap.memory.pressure_pct.value(),
            mem_state,
            &mem_spark,
            &mem_ctx,
            palette,
        ),
        subsystem_line("GPU", gpu_pct, gpu_state, &gpu_spark, &gpu_ctx, palette),
        subsystem_line(
            "Storage",
            snap.storage.busy_pct.value(),
            io_state,
            &io_spark,
            &io_ctx,
            palette,
        ),
    ];

    if show_network {
        let net_ctx = format!(
            "Rx {}  Tx {}  {} drops",
            format_rate(snap.network.recv_bytes_per_sec),
            format_rate(snap.network.send_bytes_per_sec),
            snap.network.drop_count
        );
        lines.push(subsystem_line(
            "Network",
            0.0,
            if snap.network.drop_count > 0 {
                HealthState::Pressured
            } else {
                HealthState::Healthy
            },
            "▁▁▁▁▁▁▁▁▁▁",
            &net_ctx,
            palette,
        ));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn subsystem_line<'a>(
    name: &'a str,
    pct: f32,
    state: HealthState,
    spark: &str,
    context: &str,
    palette: &ThemePalette,
) -> Line<'a> {
    let filled = ((pct / 100.0) * 14.0).round().clamp(0.0, 14.0) as usize;
    let bar_fill = "█".repeat(filled);
    let bar_empty = "░".repeat(14 - filled);
    let color = match state {
        HealthState::Healthy => palette.accent,
        HealthState::Pressured => palette.pressure,
        HealthState::Stalled => palette.stall,
    };

    Line::from(vec![
        Span::styled(
            format!(" {name:<9}"),
            Style::default().fg(palette.text_primary),
        ),
        Span::styled(
            format!("{pct:4.0}%  "),
            Style::default().fg(palette.text_primary),
        ),
        Span::styled("[", Style::default().fg(palette.hairline)),
        Span::styled(bar_fill, Style::default().fg(color)),
        Span::styled(bar_empty, Style::default().fg(palette.track_empty)),
        Span::styled("]  ", Style::default().fg(palette.hairline)),
        Span::styled(
            format!("{spark}  "),
            Style::default().fg(palette.text_secondary),
        ),
        Span::styled(
            context.to_string(),
            Style::default().fg(if state == HealthState::Healthy {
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
    palette: &ThemePalette,
) {
    let bar = |pct: f32| {
        let filled = ((pct / 100.0) * 10.0).round().clamp(0.0, 10.0) as usize;
        format!("[{}{}]", "█".repeat(filled), "░".repeat(10 - filled))
    };
    let gpu_pct = snap.gpus.first().map_or(0.0, |g| g.busy_pct.value());
    let lines = vec![
        Line::from(format!(
            " CPU     {:3.0}%  {}  {}C",
            snap.cpu.total_pct.value(),
            bar(snap.cpu.total_pct.value()),
            snap.cpu.temp_c.map_or(0, |t| t.value().round() as i32)
        )),
        Line::from(format!(
            " Memory  {:3.0}%  {}  Avail {}",
            snap.memory.pressure_pct.value(),
            bar(snap.memory.pressure_pct.value()),
            snap.memory.available.format_compact()
        )),
        Line::from(format!(
            " GPU     {:3.0}%  {}  {}",
            gpu_pct,
            bar(gpu_pct),
            snap.gpus
                .first()
                .map_or_else(String::new, |g| g.vram_used.format_compact())
        )),
        Line::from(format!(
            " I/O     {:3.0}%  {}  {:.1}ms",
            snap.storage.busy_pct.value(),
            bar(snap.storage.busy_pct.value()),
            snap.storage.await_ms.value()
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().fg(palette.text_primary)),
        area,
    );
}

fn render_workloads(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    health: HealthState,
    palette: &ThemePalette,
    narrow: bool,
) {
    let rows = state.filtered_workloads();
    let mut lines: Vec<Line<'_>> = Vec::new();

    if narrow {
        lines.push(Line::from(Span::styled(
            format!(
                " {:<18} {:>5} {:>6} {:>7}",
                "Workload", "Procs", "CPU", "Mem"
            ),
            Style::default().fg(palette.text_secondary),
        )));
    } else {
        let frozen_note = if state.stabilizer.is_hover_frozen() {
            "  (order frozen)"
        } else {
            ""
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    " {:<20} {:<24} {:>5} {:>7} {:>8} {:>7}",
                    "Workload", "Directory", "Procs", "CPU", "Memory", "VRAM"
                ),
                Style::default().fg(palette.text_secondary),
            ),
            Span::styled(frozen_note, Style::default().fg(palette.accent)),
        ]));
    }

    let mut row_idx = 0_usize;
    for bucket in [
        AttentionBucket::Pressured,
        AttentionBucket::Active,
        AttentionBucket::Idle,
    ] {
        let bucket_rows: Vec<_> = rows
            .iter()
            .filter(|r| r.bucket == bucket)
            .copied()
            .collect();
        if bucket_rows.is_empty() {
            continue;
        }
        if !narrow {
            let bucket_color = match bucket {
                AttentionBucket::Pressured => health_color(health, palette),
                AttentionBucket::Active | AttentionBucket::Idle => palette.text_secondary,
            };
            lines.push(Line::from(Span::styled(
                format!(" {}", bucket.label()),
                Style::default().fg(bucket_color),
            )));
        }

        for wl in bucket_rows {
            let is_sel = row_idx == state.selected_row;
            let row_bg = if is_sel {
                palette.surface_hover
            } else {
                palette.bg
            };
            let name_color = if bucket == AttentionBucket::Pressured {
                health_color(health, palette)
            } else {
                palette.text_primary
            };
            let label_trunc = truncate(&wl.group.label, if narrow { 16 } else { 18 });
            let dir_trunc = truncate(&wl.group.directory, 22);

            let line_text = if narrow {
                format!(
                    " ▸ {:<16} {:>5} {:>5.0}% {:>7}",
                    label_trunc,
                    wl.group.proc_count,
                    wl.group.cpu_pct,
                    wl.group.rss.format_compact()
                )
            } else {
                format!(
                    "  ▸ {:<18} {:<24} {:>5} {:>6.0}% {:>8} {:>7}",
                    label_trunc,
                    dir_trunc,
                    wl.group.proc_count,
                    wl.group.cpu_pct,
                    wl.group.rss.format_compact(),
                    wl.group.vram.format_compact()
                )
            };

            lines.push(Line::from(Span::styled(
                line_text,
                Style::default().fg(name_color).bg(row_bg),
            )));
            row_idx += 1;
        }
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_inspector(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    let Some(wl) = state.selected_workload() else {
        return;
    };

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" Inspector: {}", wl.group.label),
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            format!(" Directory: {}", wl.group.directory),
            Style::default().fg(palette.text_secondary),
        )),
        Line::from(Span::styled(
            format!(
                " State: {}  Procs: {}  CPU: {:.0}%  RSS: {}",
                wl.bucket.label(),
                wl.group.proc_count,
                wl.group.cpu_pct,
                wl.group.rss.format_compact()
            ),
            Style::default().fg(palette.text_secondary),
        )),
        Line::from(Span::styled(
            " Process tree",
            Style::default().fg(palette.accent),
        )),
    ];

    for member in wl.group.members.iter().take(6) {
        lines.push(Line::from(Span::styled(
            format!(
                "  {:<16} {:>5.0}%  {:>6}",
                truncate(&member.name, 16),
                member.cpu_pct,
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
    let line = if state.input_mode == InputMode::Filtering {
        Line::from(vec![
            Span::styled(" Filter: ", Style::default().fg(palette.accent)),
            Span::styled(
                &state.filter_text,
                Style::default().fg(palette.text_primary),
            ),
            Span::styled(
                "  (Enter/Esc to confirm)",
                Style::default().fg(palette.text_secondary),
            ),
        ])
    } else if narrow {
        Line::from(Span::styled(
            " [1-4] Lens  [Space] Pause  [[ / ]] Scrub  [Enter] Inspect  [q] Quit",
            Style::default().fg(palette.text_secondary),
        ))
    } else {
        let filter_suffix = if state.filter_text.is_empty() {
            String::new()
        } else {
            format!("  Filter: \"{}\"", state.filter_text)
        };
        Line::from(vec![
            Span::styled(
                " [1] Auto  [2] Agents  [3] ML  [4] Gaming   [/] Filter   [Space] Pause   [[ / ]] Scrub   [s] Peak spike   [f] Freeze order   [Enter] Inspect   [q] Quit",
                Style::default().fg(palette.text_secondary),
            ),
            Span::styled(filter_suffix, Style::default().fg(palette.accent)),
        ])
    };
    frame.render_widget(Paragraph::new(line), area);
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
    SPARK_GLYPHS[idx.min(7)]
}

fn recent_spark(
    history: &baro_core::history::HistoryStore,
    len: usize,
    extract: impl Fn(&SystemSnapshot) -> f32,
) -> String {
    let total = history.len();
    let start = total.saturating_sub(len);
    let mut out = String::with_capacity(len);
    for idx in start..total {
        if let Some(frame) = history.get(idx) {
            out.push(spark_char(extract(frame)));
        }
    }
    while out.chars().count() < len {
        out.insert(0, '▁');
    }
    out
}

fn truncate(input: &str, max_chars: usize) -> String {
    let count = input.chars().count();
    if count <= max_chars {
        return input.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut s: String = input.chars().take(keep).collect();
    s.push('…');
    s
}
