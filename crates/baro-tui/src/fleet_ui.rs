//! Borderless, keyboard-driven TUI Fleet Overview (`F`) crisp down to 58 columns.

use std::fmt::Write as _;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use baro_core::fleet::{
    FleetHostRow, FleetOpenOutcome, FleetSnapshot, FleetState, FleetViewState, format_age_ms,
    format_pct,
};
use baro_core::types::HostId;

use crate::app::AppState;
use crate::theme::ThemePalette;
use crate::ui::{health_color, pad_right, render_hairline, truncate, wrap_lines};
use crate::ui_manage::{render_modal_footer, render_modal_header, split_modal_chrome};

/// Result of handling one keyboard event inside the Fleet Overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetKeyOutcome {
    Ignore,
    Redraw,
    Close,
    Quit,
    OpenHost { origin_key: String, label: HostId },
    OpenDiagnostics { origin_key: String, label: String },
}

/// Processes one keyboard event for the Fleet Overview while preserving selection identity, sort,
/// filter, and scroll across updates, reordering, removal, and drill-down.
pub fn handle_fleet_key(
    fleet: &mut FleetViewState,
    snapshot: &FleetSnapshot,
    viewport_rows: usize,
    key: KeyEvent,
) -> FleetKeyOutcome {
    if key.kind == KeyEventKind::Release {
        return FleetKeyOutcome::Ignore;
    }

    let visible = fleet.project(&snapshot.hosts);
    fleet.reconcile(&snapshot.hosts, &visible, viewport_rows.max(1));

    if fleet.filter_editing {
        return handle_filter_key(fleet, snapshot, viewport_rows.max(1), key);
    }

    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('u') {
        if !fleet.filter.is_empty() {
            fleet.clear_filter();
            let next_vis = fleet.project(&snapshot.hosts);
            fleet.reconcile_after_filter_edit(&snapshot.hosts, &next_vis, viewport_rows.max(1));
            return FleetKeyOutcome::Redraw;
        }
        return FleetKeyOutcome::Ignore;
    }

    let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
    if !plain {
        return FleetKeyOutcome::Ignore;
    }
    let is_press = key.kind == KeyEventKind::Press;
    let vp = viewport_rows.max(1);
    let step = vp.saturating_sub(1).max(1).cast_signed();
    handle_normal_fleet_key(fleet, snapshot, &visible, vp, step, key.code, is_press)
}

fn handle_normal_fleet_key(
    fleet: &mut FleetViewState,
    snapshot: &FleetSnapshot,
    visible: &[&FleetHostRow],
    viewport_rows: usize,
    step: isize,
    code: KeyCode,
    is_press: bool,
) -> FleetKeyOutcome {
    match code {
        KeyCode::Esc if is_press => {
            if fleet.diagnostics_open {
                fleet.close_diagnostics();
                FleetKeyOutcome::Redraw
            } else {
                FleetKeyOutcome::Close
            }
        }
        KeyCode::Char('F') if is_press => FleetKeyOutcome::Close,
        KeyCode::Char('q') if is_press => FleetKeyOutcome::Quit,
        KeyCode::Down | KeyCode::Char('j') => {
            fleet.move_selection(1, visible, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Up | KeyCode::Char('k') => {
            fleet.move_selection(-1, visible, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::PageDown => {
            fleet.move_selection(step, visible, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::PageUp => {
            fleet.move_selection(-step, visible, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Home | KeyCode::Char('g') if is_press => {
            select_edge(fleet, visible, visible.first().copied(), viewport_rows)
        }
        KeyCode::End | KeyCode::Char('G') if is_press => {
            select_edge(fleet, visible, visible.last().copied(), viewport_rows)
        }
        KeyCode::Char('s') if is_press => {
            fleet.cycle_sort();
            reconcile_after_change(fleet, snapshot, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Char('S') if is_press => {
            fleet.set_sort(fleet.sort.prev());
            reconcile_after_change(fleet, snapshot, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Char('/') if is_press => {
            fleet.begin_filter_edit();
            FleetKeyOutcome::Redraw
        }
        KeyCode::Char('d') if is_press => {
            if let Some(target) = fleet.trigger_diagnostics(visible) {
                fleet.close_diagnostics();
                FleetKeyOutcome::OpenDiagnostics {
                    origin_key: target.origin_key,
                    label: target.label.as_str().to_owned(),
                }
            } else {
                FleetKeyOutcome::Redraw
            }
        }
        KeyCode::Enter if is_press => match fleet.resolve_open_host(visible) {
            FleetOpenOutcome::Open { origin_key, label } => {
                FleetKeyOutcome::OpenHost { origin_key, label }
            }
            FleetOpenOutcome::RemovedHost(_)
            | FleetOpenOutcome::FilteredOutHost(_)
            | FleetOpenOutcome::InactiveHost(_)
            | FleetOpenOutcome::NoVisibleHost => FleetKeyOutcome::Redraw,
        },
        _ => FleetKeyOutcome::Ignore,
    }
}

fn select_edge(
    fleet: &mut FleetViewState,
    visible: &[&FleetHostRow],
    target: Option<&FleetHostRow>,
    viewport_rows: usize,
) -> FleetKeyOutcome {
    if let Some(row) = target {
        fleet.select_origin(&row.origin_key, row.label.as_str(), visible, viewport_rows);
        FleetKeyOutcome::Redraw
    } else {
        FleetKeyOutcome::Ignore
    }
}

fn reconcile_after_change(
    fleet: &mut FleetViewState,
    snapshot: &FleetSnapshot,
    viewport_rows: usize,
) {
    let next_vis = fleet.project(&snapshot.hosts);
    fleet.reconcile(&snapshot.hosts, &next_vis, viewport_rows);
}

fn handle_filter_key(
    fleet: &mut FleetViewState,
    snapshot: &FleetSnapshot,
    viewport_rows: usize,
    key: KeyEvent,
) -> FleetKeyOutcome {
    let is_press = key.kind == KeyEventKind::Press;
    let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
    match key.code {
        KeyCode::Enter if is_press => {
            // Typed characters already reconciled filter changes live; committing on Enter only
            // exits edit mode and must never retarget a selection dropped by a live tick.
            let _ = fleet.commit_filter_edit();
            let vis = fleet.project(&snapshot.hosts);
            fleet.reconcile(&snapshot.hosts, &vis, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Esc if is_press => {
            let changed = fleet.cancel_filter_edit();
            let vis = fleet.project(&snapshot.hosts);
            if changed {
                fleet.reconcile_after_filter_edit(&snapshot.hosts, &vis, viewport_rows);
            } else {
                fleet.reconcile(&snapshot.hosts, &vis, viewport_rows);
            }
            FleetKeyOutcome::Redraw
        }
        KeyCode::Backspace => {
            fleet.pop_filter_char();
            let vis = fleet.project(&snapshot.hosts);
            fleet.reconcile_after_filter_edit(&snapshot.hosts, &vis, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            fleet.clear_filter();
            let vis = fleet.project(&snapshot.hosts);
            fleet.reconcile_after_filter_edit(&snapshot.hosts, &vis, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        KeyCode::Char(ch) if plain && is_press => {
            fleet.push_filter_char(ch);
            let vis = fleet.project(&snapshot.hosts);
            fleet.reconcile_after_filter_edit(&snapshot.hosts, &vis, viewport_rows);
            FleetKeyOutcome::Redraw
        }
        _ => FleetKeyOutcome::Ignore,
    }
}

/// Renders the borderless Fleet Overview across wide (`110x32`) and narrow (`58x24`) terminals.
pub fn render_fleet_overview(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let chrome = split_modal_chrome(area);
    let snapshot = state.fleet_snapshot();
    let visible = state.fleet.project(&snapshot.hosts);

    if let Some(hdr) = chrome.hdr {
        let suffix = format!("  {}", snapshot.summary.compact_label());
        render_modal_header(frame, hdr, "Fleet overview", Some(&suffix), palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    render_fleet_body(frame, chrome.body, state, &snapshot, &visible, palette);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = fleet_footer_hint(&state.fleet, width);
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn render_fleet_body(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snapshot: &FleetSnapshot,
    visible: &[&FleetHostRow],
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let selected = state.fleet.selected_row(visible);
    let detail_lines = build_detail_lines(state, selected, width, palette);
    let detail_h = if area.height >= 8 && !detail_lines.is_empty() {
        u16::try_from(detail_lines.len())
            .unwrap_or(0)
            .min(area.height.saturating_sub(5))
    } else {
        0
    };
    let detail_rule_h = u16::from(detail_h > 0);

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(detail_rule_h),
        Constraint::Length(detail_h),
    ])
    .split(area);
    let status_area = chunks.first().copied().unwrap_or(area);
    let col_hdr_area = chunks.get(1).copied().unwrap_or(area);
    let list_area = chunks.get(2).copied().unwrap_or(area);
    let detail_rule_area = chunks.get(3).copied().unwrap_or(area);
    let detail_area = chunks.get(4).copied().unwrap_or(area);

    render_status_bar(
        frame,
        status_area,
        state,
        snapshot,
        visible.len(),
        width,
        palette,
    );
    render_column_header(frame, col_hdr_area, width, palette);

    let viewport_rows = usize::from(list_area.height).max(1);
    state.set_fleet_viewport_rows(viewport_rows);

    if visible.is_empty() {
        let msg = if state.fleet.filter.is_empty() {
            " No monitored hosts available."
        } else {
            " No hosts match the current filter. Press Ctrl+U to clear."
        };
        frame.render_widget(
            Paragraph::new(Line::styled(
                truncate(msg, width),
                Style::default().fg(palette.text_secondary),
            )),
            list_area,
        );
    } else {
        let scroll = state.fleet.effective_scroll(visible, viewport_rows);
        let selected_idx = state.fleet.selected_index(visible);
        let mut lines = Vec::with_capacity(viewport_rows);
        for (offset, row) in visible.iter().skip(scroll).take(viewport_rows).enumerate() {
            let idx = scroll + offset;
            let is_selected = selected_idx == Some(idx);
            lines.push(format_fleet_row_line(row, is_selected, width, palette));
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    }

    if detail_h > 0 {
        render_hairline(frame, detail_rule_area, palette);
        frame.render_widget(
            Paragraph::new(
                detail_lines
                    .into_iter()
                    .take(usize::from(detail_h))
                    .collect::<Vec<_>>(),
            ),
            detail_area,
        );
    }
}

fn render_status_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    snapshot: &FleetSnapshot,
    visible_count: usize,
    width: usize,
    palette: &ThemePalette,
) {
    let line = if state.fleet.filter_editing {
        Line::from(vec![
            Span::styled(" Filter: ", Style::default().fg(palette.accent)),
            Span::styled(
                truncate(&format!("{}█", state.fleet.filter), width.saturating_sub(9)),
                Style::default().fg(palette.text_primary),
            ),
        ])
    } else if let Some(notice) = &state.fleet.notice {
        Line::styled(
            truncate(&format!(" {notice}"), width),
            Style::default().fg(palette.pressure),
        )
    } else if !state.fleet.filter.is_empty() {
        let text = if width >= 72 {
            format!(
                " Sort: {} · Filter: \"{}\" ({visible_count}/{} hosts · Ctrl+U clear)",
                state.fleet.sort.label(),
                state.fleet.filter,
                snapshot.summary.total_hosts
            )
        } else {
            format!(
                " Sort: {} · Filter: \"{}\" ({visible_count}/{})",
                state.fleet.sort.label(),
                state.fleet.filter,
                snapshot.summary.total_hosts
            )
        };
        Line::styled(truncate(&text, width), Style::default().fg(palette.accent))
    } else {
        let mut text = format!(" Sort: {}", state.fleet.sort.label());
        if snapshot.summary.partial {
            text.push_str(" · Partial");
        }
        if width >= 72 {
            text.push_str(" · / filter · s cycle sort");
        }
        Line::styled(
            truncate(&text, width),
            Style::default().fg(palette.text_secondary),
        )
    };
    frame.render_widget(Paragraph::new(line), area);
}

#[derive(Clone, Copy)]
struct FleetCols {
    host_w: usize,
    state_w: usize,
    show_mem: bool,
    show_conn: bool,
    press_w: usize,
    conn_w: usize,
    age_w: usize,
}

fn fleet_columns(width: usize) -> FleetCols {
    if width >= 92 {
        let host_w = 15;
        let state_w = 12;
        let conn_w = 14;
        let age_w = 6;
        // 2 (selector) + host + 1 + state + 1 + 4 (cpu) + 1 + 4 (mem) + 1 + press + 1 + conn + 1 + age
        let fixed = 2 + host_w + 1 + state_w + 1 + 4 + 1 + 4 + 1 + 1 + conn_w + 1 + age_w;
        let press_w = width.saturating_sub(fixed).max(16);
        FleetCols {
            host_w,
            state_w,
            show_mem: true,
            show_conn: true,
            press_w,
            conn_w,
            age_w,
        }
    } else if width >= 72 {
        let host_w = 13;
        let state_w = 10;
        let conn_w = 11;
        let age_w = 5;
        let fixed = 2 + host_w + 1 + state_w + 1 + 4 + 1 + 4 + 1 + 1 + conn_w + 1 + age_w;
        let press_w = width.saturating_sub(fixed).max(12);
        FleetCols {
            host_w,
            state_w,
            show_mem: true,
            show_conn: true,
            press_w,
            conn_w,
            age_w,
        }
    } else {
        // Crisp 58-column fit: selector(2) + host(13) + sp(1) + state(9) + sp(1) + cpu(4) + sp(1) + press(21) + sp(1) + age(5) = 58.
        let host_w = if width >= 56 { 13 } else { 10 };
        let state_w = 9;
        let age_w = 5;
        let fixed = 2 + host_w + 1 + state_w + 1 + 4 + 1 + 1 + age_w;
        let press_w = width.saturating_sub(fixed).max(8);
        FleetCols {
            host_w,
            state_w,
            show_mem: false,
            show_conn: false,
            press_w,
            conn_w: 0,
            age_w,
        }
    }
}

fn render_column_header(frame: &mut Frame<'_>, area: Rect, width: usize, palette: &ThemePalette) {
    let cols = fleet_columns(width);
    let mut text = format!(
        "  {} {} {:>4}",
        pad_right("Host", cols.host_w),
        pad_right("State", cols.state_w),
        "CPU",
    );
    if cols.show_mem {
        text.push_str("  Mem");
    }
    text.push(' ');
    text.push_str(&pad_right("Pressure", cols.press_w));
    if cols.show_conn {
        text.push(' ');
        text.push_str(&pad_right("Connection", cols.conn_w));
    }
    text.push(' ');
    let _ = write!(text, "{:>w$}", "Age", w = cols.age_w);

    frame.render_widget(
        Paragraph::new(Line::styled(
            truncate(&text, width),
            Style::default()
                .fg(palette.text_secondary)
                .add_modifier(Modifier::BOLD),
        )),
        area,
    );
}

fn fleet_state_color(state: FleetState, palette: &ThemePalette) -> Color {
    if state.is_muted() {
        palette.text_secondary
    } else {
        health_color(state.semantic_health(), palette)
    }
}

fn format_fleet_row_line(
    row: &FleetHostRow,
    is_selected: bool,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let cols = fleet_columns(width);
    let row_bg = if is_selected {
        palette.surface_hover
    } else {
        Color::Reset
    };
    let base_style = Style::default().bg(row_bg);
    let marker = if is_selected { "▸ " } else { "  " };
    let marker_style = if is_selected {
        base_style.fg(palette.accent).add_modifier(Modifier::BOLD)
    } else {
        base_style.fg(palette.text_secondary)
    };
    let host_style = if is_selected {
        base_style
            .fg(palette.text_primary)
            .add_modifier(Modifier::BOLD)
    } else if row.state.is_muted() {
        base_style.fg(palette.text_secondary)
    } else {
        base_style.fg(palette.text_primary)
    };
    let state_label = if cols.state_w <= 10 {
        row.state.narrow_label()
    } else {
        row.state.label()
    };
    let state_style = base_style
        .fg(fleet_state_color(row.state, palette))
        .add_modifier(if row.state.needs_attention() {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    let num_style = base_style.fg(if row.state.is_muted() {
        palette.text_secondary
    } else {
        palette.text_primary
    });
    let sec_style = base_style.fg(palette.text_secondary);

    let mut spans = vec![
        Span::styled(marker, marker_style),
        Span::styled(
            pad_right(&truncate(row.label.as_str(), cols.host_w), cols.host_w),
            host_style,
        ),
        Span::styled(" ", base_style),
        Span::styled(
            pad_right(&truncate(state_label, cols.state_w), cols.state_w),
            state_style,
        ),
        Span::styled(" ", base_style),
        Span::styled(format!("{:>4}", format_pct(row.cpu_pct)), num_style),
    ];
    if cols.show_mem {
        spans.push(Span::styled(" ", base_style));
        spans.push(Span::styled(
            format!("{:>4}", format_pct(row.memory_used_pct)),
            num_style,
        ));
    }
    spans.push(Span::styled(" ", base_style));
    let pressure_style = if row.state.needs_attention() {
        base_style.fg(palette.text_primary)
    } else {
        sec_style
    };
    spans.push(Span::styled(
        pad_right(&truncate(&row.pressure.compact, cols.press_w), cols.press_w),
        pressure_style,
    ));
    if cols.show_conn {
        spans.push(Span::styled(" ", base_style));
        spans.push(Span::styled(
            pad_right(
                &truncate(&row.connection.display_label(), cols.conn_w),
                cols.conn_w,
            ),
            sec_style,
        ));
    }
    spans.push(Span::styled(" ", base_style));
    spans.push(Span::styled(
        format!(
            "{:>w$}",
            truncate(&format_age_ms(row.sample_age_ms), cols.age_w),
            w = cols.age_w
        ),
        sec_style,
    ));

    Line::from(spans)
}

fn build_detail_lines(
    state: &AppState,
    selected: Option<&FleetHostRow>,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    if state.fleet.diagnostics_open {
        let Some(row) = selected else {
            return Vec::new();
        };
        let target = row.diagnostics_target();
        let mut lines = vec![Line::styled(
            truncate(&format!(" {}", target.headline()), width),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )];
        for raw in target.detail_lines() {
            for wrapped in wrap_lines(" ", &raw, width) {
                lines.push(Line::styled(
                    wrapped,
                    Style::default().fg(palette.text_secondary),
                ));
            }
        }
        return lines;
    }

    let Some(row) = selected else {
        return Vec::new();
    };
    let summary = format!(
        " Selected: {} · {} · Mem {} · {}",
        row.label.as_str(),
        row.connection.display_label(),
        format_pct(row.memory_used_pct),
        row.pressure.detail,
    );
    wrap_lines(" ", summary.trim_start(), width)
        .into_iter()
        .take(2)
        .map(|line| Line::styled(line, Style::default().fg(palette.text_secondary)))
        .collect()
}

fn fleet_footer_hint(fleet: &FleetViewState, width: usize) -> &'static str {
    if fleet.filter_editing {
        if width >= 54 {
            " Filter: [Enter] Apply  [Ctrl+U] Clear  [Esc] Cancel"
        } else {
            " Filter: [Enter]Ok [Esc]Cancel"
        }
    } else if fleet.diagnostics_open {
        if width >= 68 {
            " Diagnostics: [d/Esc] Close diagnostics  [Enter] Open host  [F] Close fleet"
        } else {
            " Diag: [d/Esc]Back [Enter]Open [F]Close"
        }
    } else if width >= 92 {
        " Fleet: [j/k] Select  [Enter] Open  [s] Sort  [/] Filter  [d] Diagnostics  [Esc/F] Close"
    } else if width >= 62 {
        " Fleet: [j/k]Sel [Enter]Open [s]Sort [/]Filter [d]Diag [Esc/F]"
    } else {
        " [j/k]Sel [Enter]Open [s]Sort [/]Flt [d]Diag [Esc]"
    }
}
