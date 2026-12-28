//! Keyboard-only backup and restore flow for the TUI (`b`): choose sections and hosts, enter a
//! path, review the restore preview and conflicts, then confirm or cancel.

use std::fmt::Write as _;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use baro_core::backup::{
    ALWAYS_EXCLUDED_SHORT, BackupSection, ConflictPolicy, EntryAction, EntryStatus, ExportReport,
    ExportSelection, HostDetail, RestoreSelection, SectionSet, SettingsBackup, host_filter,
};
use barod::backup::{
    BackupExportError, ExportError, RestorePreview, SettingsPaths, default_backup_path,
    expand_user_path, export_to_file, load_current, preview_backup, read_backup_file, restore,
};

use crate::theme::ThemePalette;
use crate::ui::{render_hairline, truncate, truncate_left, windowed_body_lines, wrap_lines};
use crate::ui_manage::{render_modal_footer, render_modal_header, split_modal_chrome};

/// Whether the flow writes a new backup or restores from one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackupMode {
    #[default]
    Export,
    Restore,
}

/// One focusable row of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupRow {
    Mode,
    Path,
    Section(BackupSection),
    Host(usize),
    Policy,
}

/// Status line tone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupBannerKind {
    Info,
    Success,
    Error,
}

/// Which screen of the flow is showing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BackupView {
    #[default]
    Form,
    /// Restore preview with scroll offset.
    Preview { scroll: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Loaded {
    path: String,
    backup: SettingsBackup,
}

/// Result of handling one key in the backup flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupKeyOutcome {
    Ignore,
    Redraw,
    Close,
}

/// Full state of the backup and restore flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupUiState {
    pub mode: BackupMode,
    pub path: String,
    pub sections: SectionSet,
    /// Host label and whether it is selected.
    pub hosts: Vec<(String, bool)>,
    pub policy: ConflictPolicy,
    pub focus: usize,
    pub view: BackupView,
    pub banner: Option<(BackupBannerKind, String)>,
    /// Settings files this flow reads and writes (defaults to the shared client paths).
    pub paths: SettingsPaths,
    confirm_replace: bool,
    loaded: Option<Loaded>,
    pending: Option<RestorePreview>,
}

impl Default for BackupUiState {
    fn default() -> Self {
        Self {
            mode: BackupMode::Export,
            path: default_backup_path().display().to_string(),
            sections: SectionSet::all(),
            hosts: Vec::new(),
            policy: ConflictPolicy::Fail,
            focus: 0,
            view: BackupView::Form,
            banner: None,
            paths: SettingsPaths::from_env(),
            confirm_replace: false,
            loaded: None,
            pending: None,
        }
    }
}

impl BackupUiState {
    /// Opens the flow in export mode with the current saved hosts listed.
    pub fn open(&mut self) {
        self.view = BackupView::Form;
        self.focus = 0;
        self.banner = None;
        self.set_mode(self.mode);
    }

    /// The focusable rows for the current mode and selection.
    #[must_use]
    pub fn rows(&self) -> Vec<BackupRow> {
        let mut rows = vec![BackupRow::Mode, BackupRow::Path];
        if self.mode == BackupMode::Export || self.loaded.is_some() {
            rows.extend(BackupSection::ALL.into_iter().map(BackupRow::Section));
            if self.sections.contains(BackupSection::Hosts) {
                rows.extend((0..self.hosts.len()).map(BackupRow::Host));
            }
        }
        if self.mode == BackupMode::Restore && self.loaded.is_some() {
            rows.push(BackupRow::Policy);
        }
        rows
    }

    fn focused_row(&self) -> BackupRow {
        self.rows()
            .get(self.focus)
            .copied()
            .unwrap_or(BackupRow::Mode)
    }

    fn set_banner(&mut self, kind: BackupBannerKind, text: impl Into<String>) {
        self.banner = Some((kind, text.into()));
    }

    fn set_mode(&mut self, mode: BackupMode) {
        self.mode = mode;
        self.loaded = None;
        self.pending = None;
        self.confirm_replace = false;
        self.hosts.clear();
        match mode {
            BackupMode::Export => {
                self.sections = SectionSet::all();
                match load_current(&self.paths) {
                    Ok(current) => {
                        self.hosts = current
                            .hosts
                            .list()
                            .iter()
                            .map(|h| (h.label.as_str().to_owned(), true))
                            .collect();
                    }
                    Err(err) => self.set_banner(BackupBannerKind::Error, err.to_string()),
                }
            }
            BackupMode::Restore => self.sections = SectionSet::empty(),
        }
        let max = self.rows().len().saturating_sub(1);
        self.focus = self.focus.min(max);
    }

    fn selected_hosts(&self) -> Option<std::collections::BTreeSet<String>> {
        host_filter(self.hosts.iter().map(|(label, on)| (label.as_str(), *on)))
    }

    fn path_edited(&mut self) {
        self.confirm_replace = false;
        if self.loaded.is_some() {
            self.loaded = None;
            self.pending = None;
            self.sections = SectionSet::empty();
            self.hosts.clear();
            self.focus = self.focus.min(1);
        }
    }

    /// Handles one key press.
    pub fn handle_key(&mut self, key: KeyEvent) -> BackupKeyOutcome {
        if key.kind == KeyEventKind::Release {
            return BackupKeyOutcome::Ignore;
        }
        let is_repeat = key.kind == KeyEventKind::Repeat;
        let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('u')
            && !is_repeat
            && self.view == BackupView::Form
            && self.focused_row() == BackupRow::Path
        {
            self.path.clear();
            self.path_edited();
            return BackupKeyOutcome::Redraw;
        }
        if !plain {
            return BackupKeyOutcome::Ignore;
        }
        match self.view {
            BackupView::Form => self.handle_form_key(key.code, is_repeat),
            BackupView::Preview { scroll } => self.handle_preview_key(key.code, scroll, is_repeat),
        }
    }

    fn handle_form_key(&mut self, code: KeyCode, is_repeat: bool) -> BackupKeyOutcome {
        let rows = self.rows();
        let row = self.focused_row();
        match code {
            KeyCode::Esc if !is_repeat => return BackupKeyOutcome::Close,
            KeyCode::Up | KeyCode::BackTab => self.focus = self.focus.saturating_sub(1),
            KeyCode::Char('k') if row != BackupRow::Path => {
                self.focus = self.focus.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Tab => {
                self.focus = (self.focus + 1).min(rows.len().saturating_sub(1));
            }
            KeyCode::Char('j') if row != BackupRow::Path => {
                self.focus = (self.focus + 1).min(rows.len().saturating_sub(1));
            }
            KeyCode::Enter if !is_repeat => self.primary_action(),
            KeyCode::Backspace if row == BackupRow::Path => {
                self.path.pop();
                self.path_edited();
            }
            KeyCode::Char(ch) if row == BackupRow::Path && !ch.is_control() => {
                self.path.push(ch);
                self.path_edited();
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if !is_repeat => {
                self.toggle(row, code);
            }
            _ => return BackupKeyOutcome::Ignore,
        }
        BackupKeyOutcome::Redraw
    }

    fn toggle(&mut self, row: BackupRow, code: KeyCode) {
        match row {
            BackupRow::Mode => {
                let next = match self.mode {
                    BackupMode::Export => BackupMode::Restore,
                    BackupMode::Restore => BackupMode::Export,
                };
                self.banner = None;
                self.set_mode(next);
            }
            BackupRow::Section(section) => {
                let available = self
                    .loaded
                    .as_ref()
                    .map_or(SectionSet::all(), |l| l.backup.sections());
                if available.contains(section) {
                    self.sections.toggle(section);
                    self.pending = None;
                    self.confirm_replace = false;
                } else {
                    self.set_banner(
                        BackupBannerKind::Info,
                        "This backup does not contain that section",
                    );
                }
            }
            BackupRow::Host(idx) => {
                if let Some((_, on)) = self.hosts.get_mut(idx) {
                    *on = !*on;
                    self.pending = None;
                }
            }
            BackupRow::Policy => {
                self.policy = if code == KeyCode::Left {
                    self.policy.next().next()
                } else {
                    self.policy.next()
                };
            }
            BackupRow::Path => {}
        }
    }

    fn primary_action(&mut self) {
        match self.mode {
            BackupMode::Export => self.export(),
            BackupMode::Restore if self.loaded.as_ref().is_none_or(|l| l.path != self.path) => {
                self.load();
            }
            BackupMode::Restore => self.preview(),
        }
    }

    fn export(&mut self) {
        if self.path.trim().is_empty() {
            self.set_banner(BackupBannerKind::Error, "Enter a file path first");
            return;
        }
        let path = expand_user_path(&self.path);
        let selection = ExportSelection {
            sections: self.sections,
            hosts: self.selected_hosts(),
        };
        let result = export_to_file(&self.paths, &selection, &path, self.confirm_replace);
        self.finish_export(&path, result);
    }

    fn finish_export(&mut self, path: &Path, result: Result<ExportReport, ExportError>) {
        match result {
            Ok(report) => {
                self.confirm_replace = false;
                let section_count = report.sections.iter().count();
                let mut text = if report.hosts.is_empty() {
                    format!("Exported {section_count} section(s) to {}", path.display())
                } else {
                    format!(
                        "Exported {section_count} section(s) ({} host(s)) to {}",
                        report.hosts.len(),
                        path.display()
                    )
                };
                if !report.omitted_endpoints.is_empty() {
                    let _ = write!(
                        text,
                        ". Left out {} pair:// or unix:// route(s)",
                        report.omitted_endpoints.len()
                    );
                }
                self.set_banner(BackupBannerKind::Success, text);
            }
            Err(ExportError::Exists(_)) => {
                self.confirm_replace = true;
                self.set_banner(
                    BackupBannerKind::Info,
                    "File exists. Press Enter again to replace it",
                );
            }
            Err(ExportError::Write(BackupExportError::ExclusiveUnsupported(_))) => {
                self.confirm_replace = true;
                self.set_banner(
                    BackupBannerKind::Info,
                    "This drive cannot guard against overwriting. Press Enter again to write anyway",
                );
            }
            Err(err) => {
                self.confirm_replace = false;
                self.set_banner(BackupBannerKind::Error, err.to_string());
            }
        }
    }

    fn load(&mut self) {
        if self.path.trim().is_empty() {
            self.set_banner(BackupBannerKind::Error, "Enter the backup file path first");
            return;
        }
        match read_backup_file(&expand_user_path(&self.path)) {
            Ok(backup) => {
                self.sections = backup.sections();
                self.hosts = backup
                    .hosts()
                    .iter()
                    .map(|h| (h.label.as_str().to_owned(), true))
                    .collect();
                self.loaded = Some(Loaded {
                    path: self.path.clone(),
                    backup,
                });
                self.pending = None;
                self.set_banner(
                    BackupBannerKind::Info,
                    "Loaded. Choose what to restore, then press Enter to preview",
                );
            }
            Err(err) => {
                self.loaded = None;
                self.set_banner(BackupBannerKind::Error, err.to_string());
            }
        }
    }

    fn preview(&mut self) {
        let Some(loaded) = &self.loaded else {
            return;
        };
        let selection = RestoreSelection {
            sections: self.sections,
            hosts: self.selected_hosts(),
        };
        let result = preview_backup(&self.paths, &loaded.backup, &selection, self.policy)
            .map_err(|err| err.to_string());
        match result {
            Ok(pending) => {
                self.pending = Some(pending);
                self.view = BackupView::Preview { scroll: 0 };
                self.banner = None;
            }
            Err(err) => self.set_banner(BackupBannerKind::Error, err),
        }
    }

    fn handle_preview_key(
        &mut self,
        code: KeyCode,
        scroll: usize,
        is_repeat: bool,
    ) -> BackupKeyOutcome {
        match code {
            KeyCode::Esc | KeyCode::Backspace if !is_repeat => {
                self.view = BackupView::Form;
                self.pending = None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.view = BackupView::Preview {
                    scroll: scroll.saturating_add(1),
                };
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.view = BackupView::Preview {
                    scroll: scroll.saturating_sub(1),
                };
            }
            KeyCode::PageDown => {
                self.view = BackupView::Preview {
                    scroll: scroll.saturating_add(10),
                };
            }
            KeyCode::PageUp => {
                self.view = BackupView::Preview {
                    scroll: scroll.saturating_sub(10),
                };
            }
            KeyCode::Char('p') if !is_repeat => {
                self.policy = self.policy.next();
                self.preview();
            }
            KeyCode::Char('y') | KeyCode::Enter if !is_repeat => self.confirm_restore(),
            _ => return BackupKeyOutcome::Ignore,
        }
        BackupKeyOutcome::Redraw
    }

    fn confirm_restore(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        if let Some(reason) = pending.plan.diff.blocked_reason() {
            self.set_banner(BackupBannerKind::Error, format!("Not restored: {reason}"));
            return;
        }
        if !pending.plan.has_writes() {
            self.set_banner(
                BackupBannerKind::Info,
                "Nothing to restore; local settings already match",
            );
            return;
        }
        match restore(&self.paths, &pending.current, &pending.plan) {
            Ok(report) => {
                let files: Vec<&str> = report.written.iter().map(|f| f.file_name()).collect();
                self.pending = None;
                self.view = BackupView::Form;
                self.set_banner(
                    BackupBannerKind::Success,
                    format!("Restored {}", files.join(", ")),
                );
            }
            Err(err) => self.set_banner(BackupBannerKind::Error, err.to_string()),
        }
    }
}

fn row_line(
    label: &str,
    value: &str,
    focused: bool,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let marker = if focused { "› " } else { "  " };
    let label_style = if focused {
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.text_secondary)
    };
    let label_text = format!("{marker}{label:<13}");
    let value_budget = width.saturating_sub(label_text.chars().count());
    Line::from(vec![
        Span::styled(label_text, label_style),
        Span::styled(
            truncate(value, value_budget),
            Style::default().fg(palette.text_primary),
        ),
    ])
}

fn checkbox(on: bool) -> &'static str {
    if on { "[x]" } else { "[ ]" }
}

/// Renders the backup flow full-screen with hairline dividers and no boxed borders.
pub(crate) fn render_backup(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &BackupUiState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let chrome = split_modal_chrome(area);
    let width = usize::from(area.width);
    let (title, suffix, hint) = match (&state.view, state.mode) {
        (BackupView::Preview { .. }, _) => (
            "Restore preview",
            Some(format!("  on conflict: {}", state.policy.as_str())),
            " [y] Restore  [p] Policy  [j/k] Scroll  [Esc] Back",
        ),
        (BackupView::Form, BackupMode::Export) => (
            "Back up settings",
            None,
            " [Enter] Export  [Space] Toggle  [Tab] Next  [Esc] Close",
        ),
        (BackupView::Form, BackupMode::Restore) if state.loaded.is_some() => (
            "Restore settings",
            None,
            " [Enter] Preview  [Space] Toggle  [Tab] Next  [Esc] Close",
        ),
        (BackupView::Form, BackupMode::Restore) => (
            "Restore settings",
            None,
            " [Enter] Load file  [Tab] Next  [Esc] Close",
        ),
    };
    if let Some(hdr) = chrome.hdr {
        render_modal_header(frame, hdr, title, suffix.as_deref(), palette);
    }
    if let Some(rule) = chrome.top_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(rule) = chrome.bot_rule {
        render_hairline(frame, rule, palette);
    }
    if let Some(ftr) = chrome.ftr {
        render_modal_footer(frame, ftr, hint, palette);
    }
    let body = chrome.body;
    let banner_lines = banner_lines(state, width, palette);
    let cap = usize::from(body.height).saturating_sub(banner_lines.len());
    let mut lines = match &state.view {
        BackupView::Form => {
            windowed_body_lines(form_items(state, width, palette), Some(state.focus), cap)
        }
        BackupView::Preview { scroll } => preview_lines(state, width, palette)
            .into_iter()
            .skip(*scroll)
            .take(cap)
            .collect(),
    };
    lines.truncate(cap);
    lines.extend(banner_lines);
    frame.render_widget(Paragraph::new(lines), body);
}

fn banner_lines(state: &BackupUiState, width: usize, palette: &ThemePalette) -> Vec<Line<'static>> {
    let Some((kind, text)) = &state.banner else {
        return Vec::new();
    };
    let color = match kind {
        BackupBannerKind::Info => palette.text_secondary,
        BackupBannerKind::Success => palette.healthy,
        BackupBannerKind::Error => palette.stall,
    };
    wrap_lines(" ", text, width)
        .into_iter()
        .take(3)
        .map(|line| Line::styled(line, Style::default().fg(color)))
        .collect()
}

fn form_items(
    state: &BackupUiState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<(Option<usize>, Line<'static>)> {
    let mut items = Vec::new();
    let available = state
        .loaded
        .as_ref()
        .map_or(SectionSet::all(), |l| l.backup.sections());
    for (idx, row) in state.rows().into_iter().enumerate() {
        let focused = idx == state.focus;
        let line = match row {
            BackupRow::Mode => {
                let value = match state.mode {
                    BackupMode::Export => "‹ Export ›  Restore",
                    BackupMode::Restore => "Export  ‹ Restore ›",
                };
                row_line("Mode", value, focused, width, palette)
            }
            BackupRow::Path => {
                let cursor = if focused { "▏" } else { "" };
                row_line(
                    "File",
                    &truncate_left(&format!("{}{cursor}", state.path), width.saturating_sub(15)),
                    focused,
                    width,
                    palette,
                )
            }
            BackupRow::Section(section) => {
                if section == BackupSection::Preferences {
                    items.push((
                        None,
                        Line::styled("  Include", Style::default().fg(palette.text_secondary)),
                    ));
                }
                let value = if available.contains(section) {
                    format!(
                        "{} {}",
                        checkbox(state.sections.contains(section)),
                        section.label()
                    )
                } else {
                    format!("    {} (not in backup)", section.label())
                };
                row_line("", &value, focused, width, palette)
            }
            BackupRow::Host(host_idx) => {
                if host_idx == 0 {
                    items.push((
                        None,
                        Line::styled("  Hosts", Style::default().fg(palette.text_secondary)),
                    ));
                }
                let (label, on) = state
                    .hosts
                    .get(host_idx)
                    .map_or(("", false), |(l, on)| (l.as_str(), *on));
                row_line(
                    "",
                    &format!("{} {label}", checkbox(on)),
                    focused,
                    width,
                    palette,
                )
            }
            BackupRow::Policy => {
                row_line("On conflict", state.policy.label(), focused, width, palette)
            }
        };
        items.push((Some(idx), line));
    }
    if state.sections.contains(BackupSection::Hosts)
        && state.hosts.is_empty()
        && (state.mode == BackupMode::Export || state.loaded.is_some())
    {
        items.push((
            None,
            Line::styled(
                "  No saved hosts",
                Style::default().fg(palette.text_secondary),
            ),
        ));
    }
    items.push((None, Line::raw("")));
    for line in wrap_lines("  Never included: ", ALWAYS_EXCLUDED_SHORT, width) {
        items.push((
            None,
            Line::styled(line, Style::default().fg(palette.text_secondary)),
        ));
    }
    items
}

fn preview_lines(
    state: &BackupUiState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let Some(pending) = &state.pending else {
        return Vec::new();
    };
    let diff = &pending.plan.diff;
    let muted = Style::default().fg(palette.text_secondary);
    let primary = Style::default().fg(palette.text_primary);
    let mut lines = Vec::new();
    for section in diff.sections.iter() {
        let c = diff.counts_for(section);
        lines.push(Line::styled(
            truncate(&format!(" {}  {}", section.label(), c.summary()), width),
            primary.add_modifier(Modifier::BOLD),
        ));
        for entry in diff
            .entries
            .iter()
            .filter(|e| e.section == section && e.status != EntryStatus::Unchanged)
        {
            let style = if entry.action == EntryAction::BlocksRestore {
                Style::default().fg(palette.pressure)
            } else {
                muted
            };
            let change = entry.local.as_deref().map_or_else(
                || entry.incoming.clone(),
                |local| format!("{local} → {}", entry.incoming),
            );
            let text = format!(
                "{} {}: {change} ({})",
                entry.status.label(),
                entry.key,
                entry.action.label()
            );
            for line in wrap_lines("   ", &text, width) {
                lines.push(Line::styled(line, style));
            }
        }
    }
    for missing in &diff.missing_lens_references {
        lines.push(Line::styled(
            truncate(
                &format!(" Missing lens {} → {}", missing.key, missing.lens),
                width,
            ),
            Style::default().fg(palette.pressure),
        ));
    }
    push_host_details(&mut lines, &diff.included_hosts, width, palette);
    let verdict = match diff.blocked_reason() {
        Some(reason) => (
            format!("Blocked: {reason}"),
            Style::default().fg(palette.pressure),
        ),
        None if pending.plan.has_writes() => (
            format!(
                "Ready. [y] writes {}",
                pending.plan.target_files().join(", ")
            ),
            primary,
        ),
        None => (
            String::from("Nothing to restore; settings already match."),
            muted,
        ),
    };
    for line in wrap_lines(" ", &verdict.0, width) {
        lines.push(Line::styled(line, verdict.1));
    }
    lines
}

fn push_host_details(
    lines: &mut Vec<Line<'static>>,
    hosts: &[HostDetail],
    width: usize,
    palette: &ThemePalette,
) {
    if hosts.is_empty() {
        return;
    }
    let primary = Style::default().fg(palette.text_primary);
    let muted = Style::default().fg(palette.text_secondary);
    lines.push(Line::styled(
        " Host details included",
        primary.add_modifier(Modifier::BOLD),
    ));
    for host in hosts {
        for line in wrap_lines("   ", &host.one_line(), width) {
            lines.push(Line::styled(line, primary));
        }
        for note in &host.notes {
            for line in wrap_lines("     ", note, width) {
                lines.push(Line::styled(line, muted));
            }
        }
    }
    for line in wrap_lines(
        " ",
        "Import writes local files only; it never runs remote operations or imports device trust.",
        width,
    ) {
        lines.push(Line::styled(line, muted));
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::*;

    #[test]
    fn only_exclusive_unsupported_arms_overwrite_confirmation() {
        let unsupported = || Error::from(ErrorKind::Unsupported);
        let file = Path::new("backup.json");
        let mut state = BackupUiState::default();

        for err in [
            ExportError::Io(unsupported()),
            ExportError::Write(BackupExportError::Io(unsupported())),
        ] {
            state.confirm_replace = false;
            state.finish_export(file, Err(err));
            assert!(!state.confirm_replace, "other failures must not arm");
        }

        let exclusive = BackupExportError::ExclusiveUnsupported(unsupported());
        state.finish_export(file, Err(ExportError::Write(exclusive)));
        assert!(state.confirm_replace);

        let failed = BackupExportError::Io(Error::other("disk full"));
        state.finish_export(file, Err(ExportError::Write(failed)));
        assert!(!state.confirm_replace, "a failed replacement disarms");
    }
}
