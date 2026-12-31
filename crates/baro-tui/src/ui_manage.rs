use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use baro_core::types::Lens;

use crate::app::AppState;
use crate::host_manager::{
    HostBannerKind, HostDraft, HostField, HostManagerView, HostProbeState, PairRowItem,
    PairSubMode, PairViewState,
};
use crate::lens_manager::{
    ALL_EDIT_FIELDS, ALL_METRICS, CreateLensDraft, CreateLensField, LensBannerKind, LensCatalogRow,
    LensEditDraft, LensEditField, LensManagerView, catalog_rows, grouping_label, metric_label,
    sort_label, trigger_label,
};
use crate::theme::ThemePalette;
use crate::ui::{
    display_width, health_color, pad_right, render_hairline, render_lens_preview_with_rows,
    truncate, truncate_left, windowed_body_lines, wrap_lines,
};

pub(crate) fn render_lens_manager(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    match &state.lens_manager.view {
        LensManagerView::List => render_lens_list(frame, area, state, palette),
        LensManagerView::Create(draft) => render_lens_create(frame, area, state, draft, palette),
        LensManagerView::Edit(draft) if draft.full_preview => {
            render_lens_full_preview(frame, area, state, draft, palette);
        }
        LensManagerView::Edit(draft) => render_lens_edit(frame, area, state, draft, palette),
        LensManagerView::ConfirmDelete {
            name,
            is_active,
            affected_hosts,
        } => render_lens_confirm_delete(frame, area, name, *is_active, *affected_hosts, palette),
    }
}

pub(crate) fn render_host_manager(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    match &state.host_manager.view {
        HostManagerView::List => render_host_list(frame, area, state, palette),
        HostManagerView::Edit(draft) => render_host_edit(frame, area, state, draft, palette),
        HostManagerView::ConfirmRemove { label } => {
            render_host_confirm_remove(frame, area, state, label, palette);
        }
        HostManagerView::Pair(pair) => render_host_pair(frame, area, state, pair, palette),
    }
}

pub(crate) struct ModalChrome {
    pub(crate) hdr: Option<Rect>,
    pub(crate) top_rule: Option<Rect>,
    pub(crate) body: Rect,
    pub(crate) bot_rule: Option<Rect>,
    pub(crate) ftr: Option<Rect>,
}

pub(crate) fn split_modal_chrome(area: Rect) -> ModalChrome {
    if area.height < 6 {
        return ModalChrome {
            hdr: None,
            top_rule: None,
            body: area,
            bot_rule: None,
            ftr: None,
        };
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(2),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    ModalChrome {
        hdr: Some(chunks.first().copied().unwrap_or(area)),
        top_rule: Some(chunks.get(1).copied().unwrap_or(area)),
        body: chunks.get(2).copied().unwrap_or(area),
        bot_rule: Some(chunks.get(3).copied().unwrap_or(area)),
        ftr: Some(chunks.get(4).copied().unwrap_or(area)),
    }
}

pub(crate) fn render_modal_header(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    suffix: Option<&str>,
    palette: &ThemePalette,
) {
    let width = usize::from(area.width);
    let mut spans = vec![
        Span::styled(
            " baro  ",
            Style::default()
                .fg(palette.text_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate(title, width.saturating_sub(7)),
            Style::default().fg(palette.accent),
        ),
    ];
    if let Some(extra) = suffix {
        let used = 7 + display_width(title);
        let remain = width.saturating_sub(used);
        if remain > 2 {
            spans.push(Span::styled(
                truncate(extra, remain),
                Style::default().fg(palette.text_secondary),
            ));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(crate) fn render_modal_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    hint: &str,
    palette: &ThemePalette,
) {
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(hint, usize::from(area.width)),
            Style::default().fg(palette.text_secondary),
        ))),
        area,
    );
}

fn render_lens_list(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let host_display = state.preferred_host_display_label();

    if let Some(hdr) = chrome.hdr {
        let suffix = if state.lens_manager.pending {
            String::from("  saving…")
        } else {
            format!("  host: {host_display}")
        };
        render_modal_header(frame, hdr, "Manage lenses", Some(&suffix), palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let rows = catalog_rows(&state.lenses);
    let selected = state
        .lens_manager
        .selected_idx
        .min(rows.len().saturating_sub(1));
    let mut banner_lines = Vec::new();
    push_lens_banner(&mut banner_lines, state, width, palette);
    let detail_lines = selected_lens_detail_lines(state, rows.get(selected), width, palette);
    let body_h = usize::from(chrome.body.height);
    let reserved = banner_lines.len() + detail_lines.len() + usize::from(!detail_lines.is_empty());
    let list_cap = body_h.saturating_sub(reserved).max(2);

    let list_items = build_lens_catalog_items(state, &rows, selected, width, palette);
    let mut out = windowed_body_lines(list_items, Some(selected), list_cap);
    if !detail_lines.is_empty() && out.len() + 1 < body_h {
        out.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().fg(palette.hairline),
        )));
        out.extend(detail_lines);
    }
    out.extend(banner_lines);
    out.truncate(body_h);
    frame.render_widget(Paragraph::new(out), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if width >= 104 {
            " [n] New  [e/Enter] Edit  [[/]] Move  [h] Hide/Show  [p] Prefer  [d] Delete  [r] Restore  [a] Use  [Esc] Close"
        } else if width >= 76 {
            " [n] New  [e] Edit  [[/]] Move  [h] Hide  [p] Pref  [d] Del  [r] Restore  [Esc] Back"
        } else if width >= 54 {
            " [n]New [e]Edit [K/J]Move [h]Hide [p]Pref [d]Del [Esc]"
        } else {
            " [n]New [e]Edit [h]Hide [d]Del [Esc]"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn build_lens_catalog_items(
    state: &AppState,
    rows: &[LensCatalogRow],
    selected: usize,
    width: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    let active_label = state.lenses.label(state.lens);
    let preferred_opt = state.preferred_lens_name_for_manager();
    let has_host_pref = preferred_opt.is_some();
    let preferred_name = preferred_opt.unwrap_or(Lens::General.label());
    let visible_names: Vec<&str> = state.lenses.visible().collect();

    rows.iter()
        .enumerate()
        .map(|(idx, row)| {
            let focused = idx == selected;
            let cursor = if focused { '▸' } else { ' ' };
            let is_active = same_name(row.name(), active_label)
                && !matches!(
                    row,
                    LensCatalogRow::Auto { hidden: true }
                        | LensCatalogRow::Profile { hidden: true, .. }
                        | LensCatalogRow::DeletedPreset(_)
                );
            let active_mark = if is_active { '●' } else { ' ' };
            let pref_tag = if has_host_pref
                && !matches!(row, LensCatalogRow::DeletedPreset(_))
                && same_name(row.name(), preferred_name)
            {
                " [pref]"
            } else {
                ""
            };
            let key_slot = visible_names
                .iter()
                .position(|vis| same_name(vis, row.name()))
                .filter(|pos| *pos < 9)
                .map_or_else(|| String::from("-"), |pos| (pos + 1).to_string());
            let (tag, fg) = match row {
                LensCatalogRow::Default => (String::from(" (built-in)"), palette.text_primary),
                LensCatalogRow::Auto { hidden: true } => {
                    (String::from(" (hidden)"), palette.text_secondary)
                }
                LensCatalogRow::Auto { hidden: false } => {
                    (String::from(" (auto)"), palette.text_primary)
                }
                LensCatalogRow::Profile {
                    position,
                    hidden: true,
                    ..
                } => (format!(" #{position} (hidden)"), palette.text_secondary),
                LensCatalogRow::Profile {
                    position,
                    hidden: false,
                    ..
                } => (format!(" #{position}"), palette.text_primary),
                LensCatalogRow::DeletedPreset(_) => (
                    String::from(" (deleted · [r] restore)"),
                    palette.text_secondary,
                ),
            };
            let bg = if focused {
                palette.surface_hover
            } else {
                palette.bg
            };
            let line_text = format!(
                " {cursor} {active_mark} {key_slot} {}{tag}{pref_tag}",
                row.name()
            );
            (
                Some(idx),
                Line::from(Span::styled(
                    truncate(&line_text, width),
                    Style::default().fg(fg).bg(bg),
                )),
            )
        })
        .collect()
}

fn selected_lens_detail_lines(
    state: &AppState,
    row: Option<&LensCatalogRow>,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let Some(row) = row else {
        return Vec::new();
    };
    let text = match row {
        LensCatalogRow::Default => {
            String::from(" Built-in overview. Press [n] to copy or [p] to clear host preference.")
        }
        LensCatalogRow::Auto { hidden } => {
            if *hidden {
                String::from(" Automatic lens switching (hidden). Press [h] to show.")
            } else {
                String::from(" Automatic lens switching. Press [h] to hide or [p] to prefer.")
            }
        }
        LensCatalogRow::DeletedPreset(name) => {
            format!(" Deleted factory preset '{name}'. Press [r] to restore.")
        }
        LensCatalogRow::Profile { name, .. } => {
            let Some(profile) = state
                .lenses
                .config()
                .profiles
                .iter()
                .find(|p| same_name(&p.name, name))
            else {
                return Vec::new();
            };
            let metrics: Vec<&str> = profile.metrics.iter().copied().map(metric_label).collect();
            let ribbon = if profile.ribbon { "on" } else { "off" };
            let filter = if profile.filter.is_empty() {
                String::from("none")
            } else {
                format!("\"{}\"", profile.filter)
            };
            return vec![
                Line::from(Span::styled(
                    truncate(
                        &format!(
                            " Metrics: {}  Ribbon: {ribbon}  Col: {}",
                            metrics.join(","),
                            profile.column.header()
                        ),
                        width,
                    ),
                    Style::default().fg(palette.text_secondary),
                )),
                Line::from(Span::styled(
                    truncate(
                        &format!(
                            " Group: {}  Sort: {}  Auto: {}  Memory score {}  CPU PSI {}%  Filter: {filter}",
                            grouping_label(profile.grouping),
                            sort_label(profile.sort),
                            trigger_label(profile.when),
                            profile.memory_warning,
                            profile.cpu_psi_warning,
                        ),
                        width,
                    ),
                    Style::default().fg(palette.text_secondary),
                )),
            ];
        }
    };
    vec![Line::from(Span::styled(
        truncate(&text, width),
        Style::default().fg(palette.text_secondary),
    ))]
}

fn render_lens_create(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    draft: &CreateLensDraft,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let narrow = area.width < 70;

    if let Some(hdr) = chrome.hdr {
        let suffix = state.lens_manager.pending.then_some("  saving…");
        render_modal_header(frame, hdr, "New lens", suffix, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let label_w = if narrow { 12 } else { 15 };
    let validation = draft.preview(&state.lenses);
    let name_has_err = !draft.name.is_empty() && validation.is_err();

    let mut lines = vec![
        form_text_line(
            &FormFieldRow {
                focused: draft.focused == CreateLensField::Name,
                label: "Name:",
                label_width: label_w,
                value: &draft.name,
                placeholder: "(enter lens name)",
                is_text: true,
                has_error: name_has_err,
            },
            width,
            palette,
        ),
        form_text_line(
            &FormFieldRow {
                focused: draft.focused == CreateLensField::From,
                label: "Copy from:",
                label_width: label_w,
                value: &format!("< {} >", draft.selected_from()),
                placeholder: "",
                is_text: false,
                has_error: false,
            },
            width,
            palette,
        ),
    ];

    if draft.name.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate(" Enter a unique lens name (1–48 chars).", width),
            Style::default().fg(palette.text_secondary),
        )));
    } else if let Err(err) = validation {
        for wrapped in wrap_lines(" ! ", &err, width) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.stall),
            )));
        }
    } else {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " Copies '{}' (starts visible, Auto rule off).",
                    draft.selected_from()
                ),
                width,
            ),
            Style::default().fg(palette.text_secondary),
        )));
    }

    push_lens_banner(&mut lines, state, width, palette);
    lines.truncate(usize::from(chrome.body.height));
    frame.render_widget(Paragraph::new(lines), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if width >= 72 {
            " [Tab] Field  [Left/Right] Source  [Enter/Ctrl+S] Create  [Esc] Cancel"
        } else {
            " [Tab]Field [←/→]From [Enter]Create [Esc]Cancel"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn render_lens_edit(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    draft: &LensEditDraft,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let narrow = area.width < 70;

    if let Some(hdr) = chrome.hdr {
        let title = format!("Edit lens '{}'", draft.original_name);
        let suffix = if state.lens_manager.pending {
            Some("  saving…")
        } else if draft.name != draft.original_name {
            Some("  (renaming)")
        } else {
            None
        };
        render_modal_header(frame, hdr, &title, suffix, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let body_h = chrome.body.height;
    let show_preview_pane = body_h >= 12 && state.active_snapshot().is_some();
    let (form_area, preview_rule, preview_area) = if show_preview_pane {
        let preview_h = if body_h >= 24 {
            10
        } else if body_h >= 18 {
            6
        } else {
            4
        };
        let split = Layout::vertical([
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(preview_h),
        ])
        .split(chrome.body);
        (
            split.first().copied().unwrap_or(chrome.body),
            split.get(1).copied(),
            split.get(2).copied(),
        )
    } else {
        (chrome.body, None, None)
    };

    render_lens_edit_form(frame, form_area, state, draft, narrow, width, palette);

    if let (Some(rule), Some(prev)) = (preview_rule, preview_area) {
        render_hairline(frame, rule, palette);
        render_lens_inline_preview(frame, prev, state, draft, width, palette);
    }

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if width >= 92 {
            " [Tab/↑/↓] Field  [Space/←/→] Toggle  [Ctrl+P] Full preview  [Enter/Ctrl+S] Save  [Esc] Cancel"
        } else if width >= 56 {
            " [Tab]Fld [Space]Set [^P]Preview [Enter]Save [Esc]"
        } else {
            " [^P]Prev [Enter]Save [Esc]Cancel"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn render_lens_edit_form(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    draft: &LensEditDraft,
    narrow: bool,
    width: usize,
    palette: &ThemePalette,
) {
    let label_w = if narrow { 17 } else { 22 };
    let draft_err = draft.preview_for_display(&state.lenses).err();
    let any_metric = draft.metrics.iter().any(|on| *on);

    let field_items: Vec<(Option<usize>, Line<'_>)> = ALL_EDIT_FIELDS
        .into_iter()
        .enumerate()
        .map(|(row_idx, field)| {
            let line = lens_edit_field_line(
                draft,
                field,
                draft_err.as_deref(),
                any_metric,
                narrow,
                label_w,
                width,
                palette,
            );
            (Some(row_idx), line)
        })
        .collect();

    let mut notice_lines = Vec::new();
    if let Some(err) = draft_err {
        for wrapped in wrap_lines(" ! ", &err, width) {
            notice_lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.stall),
            )));
        }
    }
    push_lens_banner(&mut notice_lines, state, width, palette);

    let area_h = usize::from(area.height);
    let form_cap = area_h.saturating_sub(notice_lines.len()).max(2);
    let mut lines = windowed_body_lines(field_items, Some(draft.focused.index()), form_cap);
    lines.extend(notice_lines);
    lines.truncate(area_h);
    frame.render_widget(Paragraph::new(lines), area);
}

#[allow(clippy::too_many_arguments)] // REASON(2026-12-19): Pure row formatter for one field of the lens editor.
fn lens_edit_field_line(
    draft: &LensEditDraft,
    field: LensEditField,
    draft_err: Option<&str>,
    any_metric: bool,
    narrow: bool,
    label_w: usize,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let (label, value, placeholder, is_text, has_error) =
        lens_edit_field_spec(draft, field, draft_err, any_metric, narrow);
    form_text_line(
        &FormFieldRow {
            focused: draft.focused == field,
            label,
            label_width: label_w,
            value: &value,
            placeholder: &placeholder,
            is_text,
            has_error,
        },
        width,
        palette,
    )
}

fn lens_edit_field_spec(
    draft: &LensEditDraft,
    field: LensEditField,
    draft_err: Option<&str>,
    any_metric: bool,
    narrow: bool,
) -> (&'static str, String, String, bool, bool) {
    match field {
        LensEditField::Name => (
            "Name:",
            draft.name.clone(),
            String::from("(required)"),
            true,
            draft_err.is_some_and(|e| {
                e.contains("name") || e.contains("Duplicate") || e.contains("reserved")
            }),
        ),
        LensEditField::Metric(i) => {
            let metric = ALL_METRICS
                .get(i)
                .copied()
                .unwrap_or(baro_core::profiles::Metric::Cpu);
            let on = draft.metrics.get(i).copied().unwrap_or(false);
            let lbl = metric_field_label(metric);
            let val = if on { "[x] On" } else { "[ ] Off" };
            (lbl, val.to_owned(), String::new(), false, !any_metric)
        }
        LensEditField::Ribbon => (
            "Pressure ribbon:",
            if draft.ribbon { "On" } else { "Off" }.to_owned(),
            String::new(),
            false,
            false,
        ),
        LensEditField::Column => (
            "Extra column:",
            format!("< {} >", draft.column.header()),
            String::new(),
            false,
            false,
        ),
        LensEditField::Grouping => (
            "Grouping:",
            format!("< {} >", grouping_label(draft.grouping)),
            String::new(),
            false,
            false,
        ),
        LensEditField::Sort => (
            "Sort by:",
            format!("< {} >", sort_label(draft.sort)),
            String::new(),
            false,
            false,
        ),
        LensEditField::Filter => (
            "Filter:",
            draft.filter.clone(),
            String::from("(none)"),
            true,
            draft.filter.chars().any(char::is_control),
        ),
        LensEditField::MemoryWarning => (
            if narrow {
                "Mem score (1-81):"
            } else {
                "Memory score (1–81):"
            },
            draft.memory_warning.clone(),
            baro_core::lens::MEMORY_WARNING.to_string(),
            true,
            draft_err.is_some_and(|e| e.contains("Memory pressure warning")),
        ),
        LensEditField::CpuPsiWarning => (
            if narrow {
                "CPU PSI (1-100):"
            } else {
                "CPU PSI warning (1–100):"
            },
            draft.cpu_psi_warning.clone(),
            baro_core::lens::CPU_PSI_WARNING.to_string(),
            true,
            draft_err.is_some_and(|e| e.contains("CPU PSI warning")),
        ),
        LensEditField::Trigger => (
            "Auto rule:",
            format!("< {} >", trigger_label(draft.when)),
            String::new(),
            false,
            false,
        ),
    }
}

const fn metric_field_label(metric: baro_core::profiles::Metric) -> &'static str {
    match metric {
        baro_core::profiles::Metric::Cpu => "Metric: CPU",
        baro_core::profiles::Metric::Memory => "Metric: Memory",
        baro_core::profiles::Metric::Gpu => "Metric: GPU",
        baro_core::profiles::Metric::Storage => "Metric: Storage",
        baro_core::profiles::Metric::Network => "Metric: Network",
        baro_core::profiles::Metric::Frame => "Metric: Frametime",
    }
}

fn render_lens_inline_preview(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    draft: &LensEditDraft,
    width: usize,
    palette: &ThemePalette,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let Some(snap) = state.active_snapshot() else {
        return;
    };
    let Some((eval, workloads)) = state.lens_edit_preview() else {
        let lines = vec![
            Line::from(Span::styled(
                truncate(" Live preview (unsaved)", width),
                Style::default()
                    .fg(palette.text_secondary)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                truncate(" Fix the highlighted field to preview changes.", width),
                Style::default().fg(palette.pressure),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    };

    let h_color = health_color(eval.health, palette);
    let hdr_line = Line::from(vec![
        Span::styled(
            " Live preview ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("● ", Style::default().fg(h_color)),
        Span::styled(
            eval.health.label(),
            Style::default().fg(h_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate(
                &format!("  {} · {} rows  [Ctrl+P] Full", eval.label, workloads.len()),
                width.saturating_sub(24),
            ),
            Style::default().fg(palette.text_secondary),
        ),
    ]);

    if area.height >= 7 {
        let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).split(area);
        let top = chunks.first().copied().unwrap_or(area);
        let body = chunks.get(1).copied().unwrap_or(area);
        frame.render_widget(Paragraph::new(hdr_line), top);
        let refs: Vec<&_> = workloads.iter().collect();
        render_lens_preview_with_rows(frame, body, state, &snap, &eval, &refs, palette);
        return;
    }

    let mut lines = vec![hdr_line];
    lines.push(Line::from(Span::styled(
        truncate(
            &format!(
                " Rows: {}  Ribbon: {}  Col: {}  Sort: {}",
                draft.enabled_metrics_summary(),
                if draft.ribbon { "on" } else { "off" },
                draft.column.header(),
                sort_label(draft.sort)
            ),
            width,
        ),
        Style::default().fg(palette.text_secondary),
    )));
    let max_wl = usize::from(area.height).saturating_sub(lines.len());
    for wl in workloads.iter().take(max_wl) {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    "  ▸ {}  {:>4.0}%  {}",
                    wl.group.display_name(),
                    wl.group.cpu_pct.value(),
                    wl.group.rss.format_compact()
                ),
                width,
            ),
            Style::default().fg(palette.text_primary),
        )));
    }
    if workloads.is_empty() && max_wl > 0 {
        lines.push(Line::from(Span::styled(
            truncate("  (no workloads match current filter)", width),
            Style::default().fg(palette.text_secondary),
        )));
    }
    lines.truncate(usize::from(area.height));
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_lens_full_preview(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    draft: &LensEditDraft,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);

    if let Some(hdr) = chrome.hdr {
        let title = format!("Preview '{}' (unsaved)", draft.name);
        render_modal_header(frame, hdr, &title, None, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    if let (Some(snap), Some((eval, workloads))) =
        (state.active_snapshot(), state.lens_edit_preview())
    {
        let refs: Vec<&_> = workloads.iter().collect();
        render_lens_preview_with_rows(frame, chrome.body, state, &snap, &eval, &refs, palette);
    } else {
        let msg = draft
            .preview_for_display(&state.lenses)
            .err()
            .unwrap_or_else(|| String::from("Waiting for live telemetry snapshot."));
        let lines: Vec<Line<'_>> = wrap_lines(" ", &msg, width)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, Style::default().fg(palette.pressure))))
            .collect();
        frame.render_widget(Paragraph::new(lines), chrome.body);
    }

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if width >= 54 {
            " [Ctrl+P/Esc] Back to editor  [Enter/Ctrl+S] Save"
        } else {
            " [^P/Esc] Back  [Enter] Save"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn render_lens_confirm_delete(
    frame: &mut Frame<'_>,
    area: Rect,
    name: &str,
    is_active: bool,
    affected_hosts: usize,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);

    if let Some(hdr) = chrome.hdr {
        render_modal_header(frame, hdr, "Delete lens", None, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut lines = vec![Line::from(Span::styled(
        truncate(&format!(" Delete lens '{name}'?"), width),
        Style::default()
            .fg(palette.pressure)
            .add_modifier(Modifier::BOLD),
    ))];
    if is_active {
        for wrapped in wrap_lines(
            " ",
            "This lens is active now. Deleting it switches this view to Default.",
            width,
        ) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.text_primary),
            )));
        }
    }
    if affected_hosts > 0 {
        for wrapped in wrap_lines(
            " ",
            &format!("Clears saved host preference for {affected_hosts} host(s)."),
            width,
        ) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.text_secondary),
            )));
        }
    }
    for wrapped in wrap_lines(
        " ",
        "Factory presets (Development, Compute, Gaming, Server) can be restored later.",
        width,
    ) {
        lines.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(palette.text_secondary),
        )));
    }
    lines.truncate(usize::from(chrome.body.height));
    frame.render_widget(Paragraph::new(lines), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        render_modal_footer(
            frame,
            ftr,
            " [y/Enter] Confirm delete  [n/Esc] Cancel",
            palette,
        );
    }
}

fn push_lens_banner(
    lines: &mut Vec<Line<'_>>,
    state: &AppState,
    width: usize,
    palette: &ThemePalette,
) {
    if let Some(banner) = &state.lens_manager.banner {
        let color = match banner.kind {
            LensBannerKind::Info => palette.accent,
            LensBannerKind::Warning => palette.pressure,
            LensBannerKind::Error => palette.stall,
        };
        for wrapped in wrap_lines(" ", &banner.text, width) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(color),
            )));
        }
    }
}

fn render_host_list(frame: &mut Frame<'_>, area: Rect, state: &AppState, palette: &ThemePalette) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let hm = &state.host_manager;
    let active_host = state.active_host_label().unwrap_or("local");

    if let Some(hdr) = chrome.hdr {
        let suffix = if hm.pending_io {
            Some("  syncing…")
        } else if hm.has_pending_work() {
            Some("  probing…")
        } else {
            None
        };
        render_modal_header(frame, hdr, "Hosts registry", suffix, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut lines = vec![Line::from(Span::styled(
        truncate(
            &format!(" Active target: {active_host} (changes apply live)"),
            width,
        ),
        Style::default().fg(palette.text_secondary),
    ))];
    let mut banner_lines = Vec::new();
    push_host_banner(&mut banner_lines, hm, width, palette);

    let hosts = hm.registry.list();
    let body_h = usize::from(chrome.body.height);
    if hosts.is_empty() {
        let empty_msg = if hm.pending_io {
            " Loading saved hosts..."
        } else {
            " No saved hosts in hosts.json. Press [a] to add a host."
        };
        lines.push(Line::from(Span::styled(
            truncate(empty_msg, width),
            Style::default().fg(palette.text_primary),
        )));
    } else {
        let selected = hm.selected_idx.min(hosts.len() - 1);
        let detail_lines = selected_host_detail_lines(hm, width, palette);
        let reserved = lines.len()
            + banner_lines.len()
            + detail_lines.len()
            + usize::from(!detail_lines.is_empty());
        let list_cap = body_h.saturating_sub(reserved).max(2);
        let items = build_host_list_items(hm, selected, width, palette);
        lines.extend(windowed_body_lines(items, Some(selected), list_cap));
        if !detail_lines.is_empty() && lines.len() + 1 < body_h {
            lines.push(Line::from(Span::styled(
                "─".repeat(width),
                Style::default().fg(palette.hairline),
            )));
            lines.extend(detail_lines);
        }
    }
    lines.extend(banner_lines);
    lines.truncate(body_h);
    frame.render_widget(Paragraph::new(lines), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let selected_inactive = hm
            .selected_entry()
            .is_some_and(|entry| hm.registry.is_inactive(entry.label.as_str()));
        let hint = if selected_inactive {
            if width >= 96 {
                " [j/k] Select  [c] Connect  [e/Enter] Edit  [t] Probe  [d] Remove  [g] Reload  [Esc] Close"
            } else {
                " [c]Connect [e]Edit [t]Probe [d]Del [Esc]"
            }
        } else if width >= 96 {
            " [j/k] Select  [a] Add  [e/Enter] Edit  [t] Probe  [p] Pair  [d] Remove  [g] Reload  [Esc] Close"
        } else if width >= 56 {
            " [a]Add [e]Edit [t]Probe [p]Pair [d]Del [g]Rel [Esc]"
        } else {
            " [a]Add [e]Edit [p]Pair [d]Del [Esc]"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn build_host_list_items(
    hm: &crate::host_manager::HostManagerState,
    selected: usize,
    width: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    let wide = width >= 76;
    let label_w = if wide { 18 } else { 13 };
    hm.registry
        .list()
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let focused = idx == selected;
            let cursor = if focused { '▸' } else { ' ' };
            let bg = if focused {
                palette.surface_hover
            } else {
                palette.bg
            };
            let display_label = match &entry.icon {
                Some(icon) if !icon.is_empty() => format!("{icon} {}", entry.label.as_str()),
                _ => entry.label.as_str().to_owned(),
            };
            let first_ep = entry
                .endpoints
                .first()
                .map_or_else(|| String::from("(none)"), ToString::to_string);
            let extra = if entry.endpoints.len() > 1 {
                format!(" (+{})", entry.endpoints.len() - 1)
            } else {
                String::new()
            };
            let (probe_text, probe_color) = if hm.registry.is_inactive(entry.label.as_str()) {
                (
                    String::from(if wide { "inactive" } else { "off" }),
                    palette.text_secondary,
                )
            } else {
                host_probe_badge(hm.probes.get(entry.label.as_str()), wide, palette)
            };
            let ep_budget = width
                .saturating_sub(3 + label_w + 2 + display_width(&probe_text) + 2)
                .max(10);
            let ep_col = truncate(&format!("{first_ep}{extra}"), ep_budget);
            (
                Some(idx),
                Line::from(vec![
                    Span::styled(
                        format!(" {cursor} "),
                        Style::default().fg(palette.accent).bg(bg),
                    ),
                    Span::styled(
                        pad_right(&display_label, label_w),
                        Style::default().fg(palette.text_primary).bg(bg),
                    ),
                    Span::styled("  ", Style::default().bg(bg)),
                    Span::styled(
                        pad_right(&ep_col, ep_budget),
                        Style::default().fg(palette.text_secondary).bg(bg),
                    ),
                    Span::styled("  ", Style::default().bg(bg)),
                    Span::styled(probe_text, Style::default().fg(probe_color).bg(bg)),
                ]),
            )
        })
        .collect()
}

fn push_host_banner(
    lines: &mut Vec<Line<'_>>,
    hm: &crate::host_manager::HostManagerState,
    width: usize,
    palette: &ThemePalette,
) {
    if let Some(banner) = &hm.banner {
        let color = match banner.kind {
            HostBannerKind::Info => palette.accent,
            HostBannerKind::Warning => palette.pressure,
            HostBannerKind::Error => palette.stall,
        };
        for wrapped in wrap_lines(" ", &banner.text, width) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(color),
            )));
        }
    }
}

fn host_probe_badge(
    state: Option<&HostProbeState>,
    wide: bool,
    palette: &ThemePalette,
) -> (String, Color) {
    match state {
        None => (String::new(), palette.text_secondary),
        Some(HostProbeState::Probing { .. }) => (String::from("probing…"), palette.accent),
        Some(HostProbeState::Reachable {
            transport,
            rtt_ms,
            history_len,
            history_capacity,
        }) => {
            if wide {
                (
                    format!("● {transport} {rtt_ms}ms {history_len}/{history_capacity}f"),
                    palette.healthy,
                )
            } else {
                (format!("● {transport} {rtt_ms}ms"), palette.healthy)
            }
        }
        Some(HostProbeState::Failed(_)) => (String::from("! failed"), palette.pressure),
    }
}

fn selected_host_detail_lines(
    hm: &crate::host_manager::HostManagerState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let Some(entry) = hm.selected_entry() else {
        return Vec::new();
    };
    let eps: Vec<String> = entry
        .endpoints
        .iter()
        .enumerate()
        .map(|(i, ep)| format!("{}. {ep}", i + 1))
        .collect();
    let mut out = vec![Line::from(Span::styled(
        truncate(&format!(" Endpoints: {}", eps.join("  ")), width),
        Style::default().fg(palette.text_secondary),
    ))];
    if let Some(HostProbeState::Failed(err)) = hm.probes.get(entry.label.as_str()) {
        out.push(Line::from(Span::styled(
            truncate(&format!(" Last probe error: {err}"), width),
            Style::default().fg(palette.pressure),
        )));
    }
    out
}

fn render_host_edit(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    draft: &HostDraft,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let narrow = area.width < 70;
    let hm = &state.host_manager;
    let active_host = state.active_host_label().unwrap_or("local");

    if let Some(hdr) = chrome.hdr {
        let title = match &draft.original_label {
            Some(orig) => format!("Edit host '{orig}'"),
            None => String::from("Add host"),
        };
        let suffix = hm.pending_io.then_some("  saving…");
        render_modal_header(frame, hdr, &title, suffix, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let form_rows = build_host_edit_rows(hm, draft, narrow, width, palette);
    let status_lines = build_host_edit_status_lines(hm, width, palette);

    let edits_active = !state.is_demo_mode()
        && draft.original_label.as_deref().is_some_and(|orig| {
            matches!(
                state.active_host_origin(),
                Some(baro_core::hosts::PeerOrigin::Registry { key }) if key.as_str() == orig
            )
        });
    let target_note = if edits_active {
        if draft.original_label.as_deref() == Some(draft.label.trim()) {
            format!(" Active target: {active_host} (endpoint changes reconnect)")
        } else {
            format!(" Active target: {active_host} (renaming switches to local)")
        }
    } else {
        format!(" Active target: {active_host} (saved edits never switch target)")
    };
    let mut out = vec![Line::from(Span::styled(
        truncate(&target_note, width),
        Style::default().fg(palette.text_secondary),
    ))];
    let body_h = usize::from(chrome.body.height);
    let form_cap = body_h.saturating_sub(out.len() + status_lines.len()).max(2);
    out.extend(windowed_body_lines(
        form_rows,
        Some(draft.focused_row_index()),
        form_cap,
    ));
    out.extend(status_lines);
    out.truncate(body_h);
    frame.render_widget(Paragraph::new(out), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if width >= 104 {
            " [Tab] Field  [Ctrl+A] +Endpoint  [Ctrl+D] -Endpoint  [Ctrl+K/J] Reorder  [Ctrl+T] Probe  [Enter] Save  [Esc] Cancel"
        } else if width >= 74 {
            " [Tab] Field  [^A/^D] Ep  [^K/^J] Order  [^T] Probe  [Enter] Save  [Esc] Cancel"
        } else if width >= 60 {
            " [Tab]Fld [^A/^D]Ep [^K/^J]Ord [^T]Probe [Enter]Save [Esc]"
        } else if width >= 54 {
            " [Tab] [^A/^D]Ep [^K/^J]Ord [^T]Test [Enter]Save [Esc]"
        } else {
            " [^A]Ep [^T]Probe [Enter]Save [Esc]"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn build_host_edit_rows(
    hm: &crate::host_manager::HostManagerState,
    draft: &HostDraft,
    narrow: bool,
    width: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    let validation = draft.validate(&hm.registry);
    let label_w = if narrow { 12 } else { 15 };
    let mut form_rows: Vec<(Option<usize>, Line<'static>)> = Vec::new();

    let show_label_err = !draft.label.is_empty() && validation.label_error.is_some();
    form_rows.push((
        Some(0),
        form_text_line(
            &FormFieldRow {
                focused: draft.focused == HostField::Label,
                label: "Label:",
                label_width: label_w,
                value: &draft.label,
                placeholder: "(e.g. lab-gpu)",
                is_text: true,
                has_error: show_label_err,
            },
            width,
            palette,
        ),
    ));
    if show_label_err && let Some(err) = &validation.label_error {
        for wrapped in wrap_lines("   ! ", err, width) {
            form_rows.push((
                None,
                Line::from(Span::styled(wrapped, Style::default().fg(palette.stall))),
            ));
        }
    }

    form_rows.push((
        Some(1),
        form_text_line(
            &FormFieldRow {
                focused: draft.focused == HostField::Icon,
                label: "Icon (opt):",
                label_width: label_w,
                value: &draft.icon,
                placeholder: "(optional)",
                is_text: true,
                has_error: validation.icon_error.is_some(),
            },
            width,
            palette,
        ),
    ));
    if let Some(err) = &validation.icon_error {
        for wrapped in wrap_lines("   ! ", err, width) {
            form_rows.push((
                None,
                Line::from(Span::styled(wrapped, Style::default().fg(palette.stall))),
            ));
        }
    }

    for (idx, ep) in draft.endpoints.iter().enumerate() {
        let ep_err = validation
            .endpoint_errors
            .get(idx)
            .and_then(|e| e.as_deref());
        let show_ep_err = !ep.is_empty() && ep_err.is_some();
        let lbl = format!("Endpoint {}:", idx + 1);
        form_rows.push((
            Some(2 + idx),
            form_text_line(
                &FormFieldRow {
                    focused: draft.focused == HostField::Endpoint(idx),
                    label: &lbl,
                    label_width: label_w,
                    value: ep,
                    placeholder: "unix:// | tcp:// | pair:// | ssh://",
                    is_text: true,
                    has_error: show_ep_err,
                },
                width,
                palette,
            ),
        ));
        if show_ep_err && let Some(err) = ep_err {
            for wrapped in wrap_lines("   ! ", err, width) {
                form_rows.push((
                    None,
                    Line::from(Span::styled(wrapped, Style::default().fg(palette.stall))),
                ));
            }
        }
    }

    form_rows
}

fn build_host_edit_status_lines(
    hm: &crate::host_manager::HostManagerState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let mut status_lines = Vec::new();
    if let Some(probe) = &hm.draft_probe {
        match probe {
            HostProbeState::Probing { .. } => {
                status_lines.push(Line::from(Span::styled(
                    truncate(" Probe: testing draft endpoints...", width),
                    Style::default().fg(palette.accent),
                )));
            }
            HostProbeState::Reachable {
                transport,
                rtt_ms,
                history_len,
                history_capacity,
            } => {
                status_lines.push(Line::from(Span::styled(
                    truncate(
                        &format!(
                            " Probe OK: {transport} {rtt_ms}ms ({history_len}/{history_capacity} frames)"
                        ),
                        width,
                    ),
                    Style::default().fg(palette.healthy),
                )));
            }
            HostProbeState::Failed(err) => {
                for wrapped in wrap_lines(" Probe failed: ", err, width) {
                    status_lines.push(Line::from(Span::styled(
                        wrapped,
                        Style::default().fg(palette.pressure),
                    )));
                }
            }
        }
    }
    push_host_banner(&mut status_lines, hm, width, palette);
    status_lines
}

fn render_host_confirm_remove(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    label: &str,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let active_host = state.active_host_label().unwrap_or("local");

    if let Some(hdr) = chrome.hdr {
        render_modal_header(frame, hdr, "Remove saved host", None, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut lines = vec![Line::from(Span::styled(
        truncate(
            &format!(" Remove saved host '{label}' from hosts.json?"),
            width,
        ),
        Style::default()
            .fg(palette.pressure)
            .add_modifier(Modifier::BOLD),
    ))];
    let removes_active = !state.is_demo_mode()
        && matches!(
            state.active_host_origin(),
            Some(baro_core::hosts::PeerOrigin::Registry { key }) if key.as_str() == label
        );
    let impact = if removes_active {
        if label == active_host {
            format!(
                "Removing active host '{label}' disconnects it and switches to local. Its daemon and access grants stay untouched."
            )
        } else {
            format!(
                "Removing active host '{active_host}' (saved as '{label}') disconnects it and switches to local. Its daemon and access grants stay untouched."
            )
        }
    } else {
        format!(
            "Active telemetry target remains '{active_host}'. Removing leaves its daemon and access grants untouched."
        )
    };
    for wrapped in wrap_lines(" ", &impact, width) {
        lines.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(palette.text_secondary),
        )));
    }
    lines.truncate(usize::from(chrome.body.height));
    frame.render_widget(Paragraph::new(lines), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        render_modal_footer(
            frame,
            ftr,
            " [y/Enter] Confirm remove  [n/Esc] Cancel",
            palette,
        );
    }
}

fn render_host_pair(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    pair: &PairViewState,
    palette: &ThemePalette,
) {
    match &pair.mode {
        PairSubMode::Overview => render_host_pair_overview(frame, area, state, pair, palette),
        PairSubMode::AcceptInvite {
            invite,
            label,
            direct_addr,
            save_host,
            focus,
        } => render_host_pair_accept(
            frame,
            area,
            state,
            PairAcceptFormView {
                invite,
                label,
                direct_addr,
                save_host,
                focus: *focus,
            },
            palette,
        ),
        PairSubMode::ConfirmRevoke {
            peer_id,
            display_name,
        } => {
            render_host_pair_confirm_revoke(frame, area, peer_id.short_id(), display_name, palette);
        }
    }
}

fn render_host_pair_overview(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    pair: &PairViewState,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let hm = &state.host_manager;

    if let Some(hdr) = chrome.hdr {
        let suffix = hm.pending_io.then_some("  syncing…");
        render_modal_header(frame, hdr, "Pair & access grants", suffix, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut out = build_pair_header_lines(pair, width, palette);
    let mut banner_lines = Vec::new();
    push_host_banner(&mut banner_lines, hm, width, palette);

    let items = pair.items();
    let body_h = usize::from(chrome.body.height);
    if !items.is_empty() && out.len() + 1 < body_h {
        out.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().fg(palette.hairline),
        )));
        let selected = pair.selected_idx.min(items.len() - 1);
        let row_lines = build_pair_row_lines(&items, selected, width, palette);
        let cap = body_h.saturating_sub(out.len() + banner_lines.len()).max(2);
        out.extend(windowed_body_lines(row_lines, Some(selected), cap));
    } else if pair.status.is_some() && pair.actions_allowed() && out.len() + 1 < body_h {
        out.push(Line::from(Span::styled(
            truncate(
                " No pending requests or active grants. Press [o] to open or [i] to accept.",
                width,
            ),
            Style::default().fg(palette.text_secondary),
        )));
    }
    out.extend(banner_lines);
    out.truncate(body_h);
    frame.render_widget(Paragraph::new(out), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if !pair.actions_allowed() {
            let has_pending = items.iter().any(|it| matches!(it, PairRowItem::Pending(_)));
            let has_grants = items.iter().any(|it| matches!(it, PairRowItem::Grant(_)));
            let candidates: &[&str] = match (has_pending, has_grants) {
                (false, false) => &[" [g] Refresh  [Esc] Back", " [g]Ref [Esc]"],
                (true, true) => &[
                    " [j/k] Select  [x] Reject  [r] Revoke  [g] Refresh  [Esc] Back",
                    " [x]Reject [r]Revoke [g]Refresh [Esc] Back",
                    " [x]Rej [r]Rev [g]Ref [Esc]",
                ],
                (true, false) => &[
                    " [j/k] Select  [x] Reject  [g] Refresh  [Esc] Back",
                    " [x]Reject [g]Refresh [Esc] Back",
                    " [x]Rej [g]Ref [Esc]",
                ],
                (false, true) => &[
                    " [j/k] Select  [r] Revoke  [g] Refresh  [Esc] Back",
                    " [j/k] [r]Revoke [g]Ref [Esc] Back",
                    " [r]Rev [g]Ref [Esc]",
                ],
            };
            candidates
                .iter()
                .copied()
                .find(|h| h.len() <= width)
                .unwrap_or_else(|| candidates.last().copied().unwrap_or(" [Esc]"))
        } else if width >= 104 {
            " [o] Open  [t] Scope  [i] Accept  [c/Enter] Confirm SAS  [x] Reject  [r] Revoke  [g] Refresh  [Esc] Back"
        } else if width >= 57 {
            " [o]Open [t]Scp [i]Join [c]SAS [x]Rej [r]Rev [g]Ref [Esc]"
        } else {
            " [o]Open [i]Join [c]SAS [r]Rev [g]Ref [Esc]"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn build_pair_header_lines(
    pair: &PairViewState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let mut top_lines: Vec<Line<'static>> = Vec::new();
    match &pair.status {
        None => {
            top_lines.push(Line::from(Span::styled(
                truncate(" Checking baro-net-pair helper and device policy...", width),
                Style::default().fg(palette.text_secondary),
            )));
        }
        Some(st) => {
            let (state_label, state_color) = match &st.availability {
                barod::pairing::PairAvailability::Idle => {
                    (String::from("Idle (zero outbound)"), palette.text_primary)
                }
                barod::pairing::PairAvailability::Online => {
                    (String::from("Online (PQ QUIC)"), palette.healthy)
                }
                barod::pairing::PairAvailability::NotSupported { reason } => {
                    (format!("Not supported: {reason}"), palette.pressure)
                }
                barod::pairing::PairAvailability::PolicyDisabled { reason } => {
                    (format!("Disabled by policy: {reason}"), palette.stall)
                }
            };
            for wrapped in wrap_lines(" Status: ", &state_label, width) {
                top_lines.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(state_color),
                )));
            }
            if let Some(ref eid) = st.endpoint_id {
                for wrapped in wrap_lines(" Device ID: ", eid.as_str(), width) {
                    top_lines.push(Line::from(Span::styled(
                        wrapped,
                        Style::default().fg(palette.text_secondary),
                    )));
                }
            }
            if pair.actions_allowed() {
                let scope_line = format!(" Invite scope: {} ([t] toggle)", pair.open_scope.label());
                top_lines.push(Line::from(Span::styled(
                    truncate(&scope_line, width),
                    Style::default().fg(palette.text_secondary),
                )));
            }
        }
    }

    if let Some(ref opened) = pair.opened
        && let Some(ref invite) = opened.session.invite_token
    {
        top_lines.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().fg(palette.hairline),
        )));
        top_lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " Open invite ({}, {}):",
                    opened.session.invite_id,
                    opened.session.scope.short_label()
                ),
                width,
            ),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        for wrapped in wrap_lines(" ", invite, width) {
            top_lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(palette.text_primary),
            )));
        }
        if !opened.direct_addrs.is_empty() {
            for wrapped in wrap_lines(" Direct: ", &opened.direct_addrs.join(", "), width) {
                top_lines.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(palette.text_secondary),
                )));
            }
        }
    }

    if let Some(ref acc) = pair.accepted {
        let decision = match acc.approved {
            Some(true) => "approved",
            Some(false) => "rejected",
            None => "waiting for host confirmation",
        };
        top_lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " Last join: {}  SAS {}  ({decision})",
                    acc.host_endpoint_id.short_id(),
                    acc.sas_code.formatted()
                ),
                width,
            ),
            Style::default().fg(palette.accent),
        )));
    }
    top_lines
}

fn build_pair_row_lines(
    items: &[PairRowItem],
    selected: usize,
    width: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let focused = idx == selected;
            let cursor = if focused { '▸' } else { ' ' };
            let bg = if focused {
                palette.surface_hover
            } else {
                palette.bg
            };
            let (text, color) = match item {
                PairRowItem::Pending(session) => {
                    let peer = session
                        .peer_id
                        .as_ref()
                        .map_or("waiting", |id| id.short_id());
                    let sas = session.sas_code.as_ref().map_or_else(
                        || String::from("pending"),
                        |s| format!("SAS {}", s.formatted()),
                    );
                    let lbl = session.peer_label.as_deref().unwrap_or("-");
                    (
                        format!(
                            " {cursor} Pending  {peer} ({lbl})  {sas}  [{}]",
                            session.scope.short_label()
                        ),
                        if session.sas_code.is_some() {
                            palette.accent
                        } else {
                            palette.text_secondary
                        },
                    )
                }
                PairRowItem::Grant(grant) => {
                    let lbl = grant.label.as_deref().unwrap_or("-");
                    let host = grant.verified_host_id.as_ref().map_or("", |h| h.as_str());
                    let host_part = if host.is_empty() || host == lbl {
                        String::new()
                    } else {
                        format!(" · {host}")
                    };
                    (
                        format!(
                            " {cursor} Grant    {} ({lbl}{host_part})  [{}]",
                            grant.peer_id.short_id(),
                            grant.scope.short_label()
                        ),
                        palette.text_primary,
                    )
                }
            };
            (
                Some(idx),
                Line::from(Span::styled(
                    truncate(&text, width),
                    Style::default().fg(color).bg(bg),
                )),
            )
        })
        .collect()
}

#[derive(Clone, Copy)]
struct PairAcceptFormView<'a> {
    invite: &'a str,
    label: &'a str,
    direct_addr: &'a str,
    save_host: &'a str,
    focus: crate::host_manager::PairAcceptField,
}

fn render_host_pair_accept(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    form: PairAcceptFormView<'_>,
    palette: &ThemePalette,
) {
    use crate::host_manager::PairAcceptField;
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let label_w = if width < 70 { 11 } else { 14 };

    if let Some(hdr) = chrome.hdr {
        let suffix = state.host_manager.pending_io.then_some("  joining…");
        render_modal_header(frame, hdr, "Accept pairing invite", suffix, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut lines = vec![
        form_text_line(
            &FormFieldRow {
                focused: form.focus == PairAcceptField::Invite,
                label: "Invite:",
                label_width: label_w,
                value: form.invite,
                placeholder: "pair-invite/1:...",
                is_text: true,
                has_error: false,
            },
            width,
            palette,
        ),
        form_text_line(
            &FormFieldRow {
                focused: form.focus == PairAcceptField::Label,
                label: "Device name:",
                label_width: label_w,
                value: form.label,
                placeholder: "(optional label)",
                is_text: true,
                has_error: false,
            },
            width,
            palette,
        ),
        form_text_line(
            &FormFieldRow {
                focused: form.focus == PairAcceptField::DirectAddr,
                label: "Direct addr:",
                label_width: label_w,
                value: form.direct_addr,
                placeholder: "(optional ip:port)",
                is_text: true,
                has_error: false,
            },
            width,
            palette,
        ),
        form_text_line(
            &FormFieldRow {
                focused: form.focus == PairAcceptField::SaveHost,
                label: "Save host:",
                label_width: label_w,
                value: form.save_host,
                placeholder: "(optional host label)",
                is_text: true,
                has_error: false,
            },
            width,
            palette,
        ),
    ];
    push_host_banner(&mut lines, &state.host_manager, width, palette);
    lines.truncate(usize::from(chrome.body.height));
    frame.render_widget(Paragraph::new(lines), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        let hint = if width >= 66 {
            " [Tab] Field  [Ctrl+U] Clear  [Enter] Join host  [Esc] Cancel"
        } else {
            " [Tab]Fld [^U]Clr [Enter]Join [Esc]"
        };
        render_modal_footer(frame, ftr, hint, palette);
    }
}

fn render_host_pair_confirm_revoke(
    frame: &mut Frame<'_>,
    area: Rect,
    short_id: &str,
    display_name: &str,
    palette: &ThemePalette,
) {
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);

    if let Some(hdr) = chrome.hdr {
        render_modal_header(frame, hdr, "Revoke access grant", None, palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }

    let mut lines = vec![Line::from(Span::styled(
        truncate(
            &format!(" Revoke access for '{display_name}' ({short_id})?"),
            width,
        ),
        Style::default()
            .fg(palette.pressure)
            .add_modifier(Modifier::BOLD),
    ))];
    for wrapped in wrap_lines(
        " ",
        "Active paired connections from this device are dropped immediately.",
        width,
    ) {
        lines.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(palette.text_secondary),
        )));
    }
    lines.truncate(usize::from(chrome.body.height));
    frame.render_widget(Paragraph::new(lines), chrome.body);

    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        render_modal_footer(
            frame,
            ftr,
            " [y/Enter] Confirm revoke  [n/Esc] Cancel",
            palette,
        );
    }
}

struct FormFieldRow<'a> {
    focused: bool,
    label: &'a str,
    label_width: usize,
    value: &'a str,
    placeholder: &'a str,
    is_text: bool,
    has_error: bool,
}

fn form_text_line(row: &FormFieldRow<'_>, width: usize, palette: &ThemePalette) -> Line<'static> {
    let cursor = if row.focused { '▸' } else { ' ' };
    let bg = if row.focused {
        palette.surface_hover
    } else {
        palette.bg
    };
    let prefix = format!(" {cursor} {}", pad_right(row.label, row.label_width));
    let avail = width.saturating_sub(display_width(&prefix) + 1);
    let (display_val, val_color) = if row.value.is_empty() && !row.focused {
        (row.placeholder.to_owned(), palette.text_secondary)
    } else {
        let caret = if row.focused && row.is_text { "_" } else { "" };
        let color = if row.has_error {
            palette.stall
        } else if row.focused {
            palette.accent
        } else {
            palette.text_primary
        };
        (format!("{}{caret}", row.value), color)
    };
    let rendered_val = if row.focused && row.is_text && display_width(&display_val) > avail {
        truncate_left(&display_val, avail)
    } else {
        truncate(&display_val, avail)
    };
    Line::from(vec![
        Span::styled(prefix, Style::default().fg(palette.text_primary).bg(bg)),
        Span::styled(" ", Style::default().bg(bg)),
        Span::styled(
            rendered_val,
            Style::default()
                .fg(val_color)
                .bg(bg)
                .add_modifier(if row.focused {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
    ])
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}
