//! Borderless, keyboard-driven TUI panel for opt-in read-only MCP grants (`M`).

use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use baro_core::diagnostics::{format_utc_timestamp_ms, now_unix_ms};
use baro_core::mcp::{
    MAX_MCP_LABEL_CHARS, McpGrantStatus, McpGrantStore, McpGrantSummary, McpTool,
};
use barod::mcp::{
    create_grant, load_grants, prune_inactive_grants, revoke_all_grants, revoke_grant,
};

use crate::theme::ThemePalette;
use crate::ui::{render_hairline, truncate};
use crate::ui_manage::{ModalChrome, render_modal_footer, render_modal_header, split_modal_chrome};

/// Preset TTL options cycled with `t`.
pub const MCP_TTL_PRESETS: [(Option<u64>, &str); 4] = [
    (None, "No expiry"),
    (Some(3_600), "1h"),
    (Some(86_400), "24h"),
    (Some(7 * 86_400), "7d"),
];

/// Interactive state for the TUI MCP read-only access panel (`M`).
#[derive(Debug, Clone)]
pub struct McpUiState {
    pub grants: Vec<McpGrantSummary>,
    pub selected: usize,
    pub selected_tools: [bool; 4],
    pub ttl_idx: usize,
    pub label: String,
    pub editing_label: bool,
    pub revealed_token: Option<(String, String)>,
    pub notice: Option<(String, bool)>,
    pub demo_store: Option<McpGrantStore>,
    demo_seq: u32,
}

impl Default for McpUiState {
    fn default() -> Self {
        Self {
            grants: Vec::new(),
            selected: 0,
            selected_tools: [true, true, true, true],
            ttl_idx: 0,
            label: String::from("local-agent"),
            editing_label: false,
            revealed_token: None,
            notice: None,
            demo_store: None,
            demo_seq: 0,
        }
    }
}

impl McpUiState {
    /// Opens the panel against the real `mcp_grants.json` store or an isolated in-memory demo store.
    pub fn open(&mut self, grants_path: &Path, demo_mode: bool) {
        self.revealed_token = None;
        self.editing_label = false;
        self.notice = None;
        if demo_mode {
            if self.demo_store.is_none() {
                self.demo_store = Some(McpGrantStore::default());
            }
            self.refresh(grants_path);
        } else {
            self.demo_store = None;
            self.refresh(grants_path);
        }
    }

    /// Clears any one-time revealed bearer token when closing the panel.
    pub fn close(&mut self) {
        self.revealed_token = None;
        self.editing_label = false;
    }

    /// Reloads grant summaries from memory (demo) or `grants_path`.
    pub fn refresh(&mut self, grants_path: &Path) {
        let now_ms = now_unix_ms();
        if let Some(store) = &self.demo_store {
            self.grants = store.summaries(now_ms);
        } else {
            match load_grants(grants_path) {
                Ok(store) => {
                    self.grants = store.summaries(now_ms);
                }
                Err(err) => {
                    self.grants.clear();
                    self.notice = Some((err.to_string(), true));
                }
            }
        }
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        if self.grants.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.grants.len().saturating_sub(1));
        }
    }

    /// Selected read-only tools derived from checkboxes `1..=4`.
    #[must_use]
    pub fn chosen_tools(&self) -> Vec<McpTool> {
        baro_core::mcp::selected_tools_from_flags(self.selected_tools)
    }

    /// Current TTL preset tuple `(secs, label)`.
    #[must_use]
    pub fn current_ttl(&self) -> (Option<u64>, &'static str) {
        MCP_TTL_PRESETS
            .get(self.ttl_idx)
            .copied()
            .unwrap_or((None, "No expiry"))
    }

    /// Creates a grant in demo memory or `grants_path` and stores the one-time token for display.
    pub fn create(&mut self, grants_path: &Path) {
        let tools = self.chosen_tools();
        if tools.is_empty() {
            self.notice = Some((String::from("Select at least one tool (keys 1-4)."), true));
            return;
        }
        let (ttl_secs, _) = self.current_ttl();
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            self.demo_seq = self.demo_seq.saturating_add(1);
            let id = format!("demo-{:04}", self.demo_seq);
            let salt = [self.demo_seq as u8; 16];
            let secret = [self.demo_seq.wrapping_add(7) as u8; 32];
            match store.add_grant_from_entropy(
                id,
                &self.label,
                tools,
                salt,
                secret,
                now_ms,
                ttl_secs,
            ) {
                Ok((summary, token)) => {
                    self.revealed_token = Some((summary.id.clone(), token));
                    self.notice = Some((
                        format!("Created demo grant {} (in memory only).", summary.id),
                        false,
                    ));
                    self.grants = store.summaries(now_ms);
                    self.selected = self.grants.len().saturating_sub(1);
                }
                Err(err) => {
                    self.notice = Some((err, true));
                }
            }
            return;
        }
        match create_grant(grants_path, &self.label, tools, ttl_secs, now_ms) {
            Ok(created) => {
                self.revealed_token = Some((created.summary.id.clone(), created.bearer_token));
                self.notice = Some((
                    format!(
                        "Created grant {} — copy token now (shown once).",
                        created.summary.id
                    ),
                    false,
                ));
                self.refresh(grants_path);
                self.selected = self.grants.len().saturating_sub(1);
            }
            Err(err) => {
                self.notice = Some((err.to_string(), true));
            }
        }
    }

    /// Revokes the highlighted grant if active.
    pub fn revoke_selected(&mut self, grants_path: &Path) {
        let Some(id) = self.grants.get(self.selected).map(|g| g.id.clone()) else {
            return;
        };
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            match store.revoke(&id, now_ms) {
                Ok(_) => {
                    if self
                        .revealed_token
                        .as_ref()
                        .is_some_and(|(rid, _)| rid == &id)
                    {
                        self.revealed_token = None;
                    }
                    self.notice = Some((format!("Revoked demo grant {id}."), false));
                    self.grants = store.summaries(now_ms);
                }
                Err(err) => self.notice = Some((err, true)),
            }
            return;
        }
        match revoke_grant(grants_path, &id, now_ms) {
            Ok(_) => {
                if self
                    .revealed_token
                    .as_ref()
                    .is_some_and(|(rid, _)| rid == &id)
                {
                    self.revealed_token = None;
                }
                self.notice = Some((format!("Revoked grant {id}."), false));
                self.refresh(grants_path);
            }
            Err(err) => self.notice = Some((err.to_string(), true)),
        }
    }

    /// Revokes every active grant.
    pub fn revoke_all(&mut self, grants_path: &Path) {
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            let count = store.revoke_all(now_ms);
            self.revealed_token = None;
            self.notice = Some((format!("Revoked {count} demo grant(s)."), false));
            self.grants = store.summaries(now_ms);
            return;
        }
        match revoke_all_grants(grants_path, now_ms) {
            Ok(count) => {
                self.revealed_token = None;
                self.notice = Some((format!("Revoked {count} active grant(s)."), false));
                self.refresh(grants_path);
            }
            Err(err) => self.notice = Some((err.to_string(), true)),
        }
    }

    /// Removes revoked and expired grant records.
    pub fn prune(&mut self, grants_path: &Path) {
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            let count = store.prune_inactive(now_ms);
            self.notice = Some((format!("Pruned {count} inactive demo grant(s)."), false));
            self.grants = store.summaries(now_ms);
            self.clamp_selection();
            return;
        }
        match prune_inactive_grants(grants_path, now_ms) {
            Ok(count) => {
                self.notice = Some((format!("Pruned {count} inactive grant(s)."), false));
                self.refresh(grants_path);
            }
            Err(err) => self.notice = Some((err.to_string(), true)),
        }
    }
}

/// Outcome of handling one key event inside `InputMode::Mcp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpKeyOutcome {
    Ignore,
    Redraw,
    Close,
    Quit,
}

/// Handles keyboard input for the TUI MCP read-only access panel.
#[must_use]
pub fn handle_mcp_key(ui: &mut McpUiState, key: KeyEvent, grants_path: &Path) -> McpKeyOutcome {
    if key.kind == KeyEventKind::Release {
        return McpKeyOutcome::Ignore;
    }
    if ui.editing_label {
        return match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                ui.editing_label = false;
                McpKeyOutcome::Redraw
            }
            KeyCode::Backspace => {
                let _ = ui.label.pop();
                McpKeyOutcome::Redraw
            }
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && ui.label.chars().count() < MAX_MCP_LABEL_CHARS =>
            {
                ui.label.push(ch);
                McpKeyOutcome::Redraw
            }
            _ => McpKeyOutcome::Ignore,
        };
    }

    let plain = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
    if !plain {
        return McpKeyOutcome::Ignore;
    }
    let is_press = key.kind == KeyEventKind::Press;
    match key.code {
        KeyCode::Esc | KeyCode::Char('M') if is_press => {
            ui.close();
            McpKeyOutcome::Close
        }
        KeyCode::Char('q') if is_press => {
            ui.close();
            McpKeyOutcome::Quit
        }
        KeyCode::Char(d @ '1'..='4') if is_press => {
            let idx = (d as usize).saturating_sub(b'1' as usize);
            if let Some(slot) = ui.selected_tools.get_mut(idx) {
                *slot = !*slot;
            }
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('t') if is_press => {
            ui.ttl_idx = (ui.ttl_idx + 1) % MCP_TTL_PRESETS.len();
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('e') if is_press => {
            ui.editing_label = true;
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('n') if is_press => {
            ui.create(grants_path);
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('c') if is_press => {
            ui.revealed_token = None;
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('x') if is_press => {
            ui.revoke_selected(grants_path);
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('X') if is_press => {
            ui.revoke_all(grants_path);
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('p') if is_press => {
            ui.prune(grants_path);
            McpKeyOutcome::Redraw
        }
        KeyCode::Char('r') if is_press => {
            ui.refresh(grants_path);
            McpKeyOutcome::Redraw
        }
        KeyCode::Down | KeyCode::Char('j') if !ui.grants.is_empty() => {
            ui.selected = (ui.selected + 1).min(ui.grants.len().saturating_sub(1));
            McpKeyOutcome::Redraw
        }
        KeyCode::Up | KeyCode::Char('k') => {
            ui.selected = ui.selected.saturating_sub(1);
            McpKeyOutcome::Redraw
        }
        _ => McpKeyOutcome::Ignore,
    }
}

/// Renders the borderless hairline TUI panel for opt-in read-only MCP access.
pub fn render_mcp_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    ui: &McpUiState,
    palette: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let active = ui
        .grants
        .iter()
        .filter(|g| g.status == McpGrantStatus::Active)
        .count();
    let mode_tag = if ui.demo_store.is_some() {
        "  Demo"
    } else if active > 0 {
        "  Enabled"
    } else {
        "  Disabled"
    };
    let ModalChrome {
        hdr,
        top_rule,
        body,
        bot_rule,
        ftr,
    } = split_modal_chrome(area);
    let title = if width < 70 {
        "MCP access"
    } else {
        "MCP read-only access"
    };
    if let Some(h) = hdr {
        render_modal_header(frame, h, title, Some(mode_tag), palette);
    }
    if let Some(r) = top_rule {
        render_hairline(frame, r, palette);
    }

    let mut lines: Vec<Line<'_>> = Vec::new();
    let summary = if width < 70 {
        format!(" Stdio only · Read-only · Redacted ({active} active)")
    } else {
        format!(" Stdio NDJSON only · Read-only · Redacted · No network listener ({active} active)")
    };
    lines.push(Line::from(Span::styled(
        truncate(&summary, width),
        Style::default().fg(palette.text_secondary),
    )));

    let (_, ttl_label) = ui.current_ttl();
    let cursor = if ui.editing_label { "_" } else { "" };
    let label_line = format!(" Label [e]: {}{cursor}   TTL [t]: {ttl_label}", ui.label);
    lines.push(Line::from(Span::styled(
        truncate(&label_line, width),
        Style::default().fg(if ui.editing_label {
            palette.accent
        } else {
            palette.text_primary
        }),
    )));

    push_mcp_tool_line(&mut lines, ui, width, palette);

    if let Some((id, token)) = &ui.revealed_token {
        push_revealed_token_lines(&mut lines, id, token, width, palette);
    }

    if let Some((msg, is_err)) = &ui.notice {
        lines.push(Line::from(Span::styled(
            truncate(&format!(" {msg}"), width),
            Style::default().fg(if *is_err {
                palette.stall
            } else {
                palette.text_secondary
            }),
        )));
    }

    push_mcp_grant_lines(&mut lines, ui, width, usize::from(body.height), palette);

    lines.truncate(usize::from(body.height));
    frame.render_widget(Paragraph::new(lines), body);

    if let Some(r) = bot_rule {
        render_hairline(frame, r, palette);
    }
    if let Some(f) = ftr {
        let hint = if ui.editing_label {
            " Enter save label · Esc done"
        } else if width < 70 {
            " 1-4 tools · n new · x rev · X all · Esc"
        } else {
            " 1-4 tools · e label · t TTL · n create · x revoke · X all · p prune · Esc close"
        };
        render_modal_footer(frame, f, hint, palette);
    }
}

fn push_revealed_token_lines(
    lines: &mut Vec<Line<'_>>,
    id: &str,
    token: &str,
    width: usize,
    palette: &ThemePalette,
) {
    lines.push(Line::from(Span::styled(
        truncate(&format!(" New token ({id}, shown once; [c] clear):"), width),
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    )));
    let token_line = format!(" BARO_MCP_TOKEN={token}");
    if token_line.chars().count() <= width || width < 4 {
        lines.push(Line::from(Span::styled(
            truncate(&token_line, width),
            Style::default().fg(palette.text_primary),
        )));
        return;
    }
    // Wrap long one-time token so narrow panes never hide trailing characters.
    let chunk_w = width.saturating_sub(1);
    let mut rest = token_line.trim_start();
    while !rest.is_empty() {
        let take = rest.len().min(chunk_w);
        let (head, tail) = rest.split_at(take);
        lines.push(Line::from(Span::styled(
            format!(" {head}"),
            Style::default().fg(palette.text_primary),
        )));
        rest = tail;
    }
}

fn push_mcp_tool_line(
    lines: &mut Vec<Line<'_>>,
    ui: &McpUiState,
    width: usize,
    palette: &ThemePalette,
) {
    let mut tool_spans = vec![Span::styled(
        " Tools: ",
        Style::default().fg(palette.text_secondary),
    )];
    for (idx, tool) in McpTool::ALL.iter().enumerate() {
        let on = ui.selected_tools.get(idx).copied().unwrap_or(false);
        let mark = if on { "x" } else { " " };
        let piece = if width < 84 {
            let short = match tool {
                McpTool::Diagnose => "diag",
                McpTool::HistorySummary => "hist",
                McpTool::HardwareSizing => "size",
                McpTool::CgroupTop => "cg",
            };
            format!("{}[{mark}] {short} ", idx + 1)
        } else {
            format!("{}[{mark}] {}  ", idx + 1, tool.short_key())
        };
        tool_spans.push(Span::styled(
            piece,
            Style::default().fg(if on {
                palette.text_primary
            } else {
                palette.text_secondary
            }),
        ));
    }
    lines.push(Line::from(tool_spans));
}

fn push_mcp_grant_lines(
    lines: &mut Vec<Line<'_>>,
    ui: &McpUiState,
    width: usize,
    body_height: usize,
    palette: &ThemePalette,
) {
    let total = ui.grants.len();
    let avail_rows = body_height.saturating_sub(lines.len().saturating_add(1));
    let (start, end) = if total > avail_rows && avail_rows > 0 {
        let max_start = total.saturating_sub(avail_rows);
        let first = ui
            .selected
            .saturating_add(1)
            .saturating_sub(avail_rows)
            .min(max_start);
        (first, (first + avail_rows).min(total))
    } else {
        (0, total)
    };
    let heading = if total > avail_rows && avail_rows > 0 {
        format!(
            " Grants ({}-{} of {total}; hashes stored only):",
            start.saturating_add(1),
            end
        )
    } else {
        String::from(" Grants (hashes stored only; revoking applies immediately):")
    };
    lines.push(Line::from(Span::styled(
        truncate(&heading, width),
        Style::default().fg(palette.text_secondary),
    )));

    if ui.grants.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate(
                "   No grants configured. Press n to create a scoped grant.",
                width,
            ),
            Style::default().fg(palette.text_secondary),
        )));
        return;
    }
    for (idx, g) in ui
        .grants
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
    {
        let marker = if idx == ui.selected { "▸ " } else { "  " };
        let exp = g
            .expires_at_ms
            .map_or_else(|| String::from("no expiry"), format_utc_timestamp_ms);
        let tools = g
            .tools
            .iter()
            .copied()
            .map(McpTool::short_key)
            .collect::<Vec<_>>()
            .join(",");
        let text = if width < 70 {
            format!("{marker}{} {} {}", g.id, g.status.label(), g.label)
        } else {
            format!(
                "{marker}{}  {}  {}  [{tools}]  {exp}",
                g.id,
                g.status.label(),
                g.label
            )
        };
        let fg = if idx == ui.selected {
            palette.text_primary
        } else {
            palette.text_secondary
        };
        lines.push(Line::from(Span::styled(
            truncate(&text, width),
            Style::default().fg(fg).add_modifier(if idx == ui.selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        )));
    }
}
