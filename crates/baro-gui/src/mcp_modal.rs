//! Native GPUI dialog for opt-in read-only stdio MCP grants (`M` or Command Palette).

use std::path::PathBuf;

use baro_core::diagnostics::{format_utc_timestamp_ms, now_unix_ms};
use baro_core::mcp::{
    MAX_MCP_LABEL_CHARS, McpGrantStatus, McpGrantStore, McpGrantSummary, McpTool,
};
use barod::mcp::{
    create_grant, default_grants_path, load_grants, prune_inactive_grants, revoke_all_grants,
    revoke_grant,
};
use gpui::{
    ClipboardItem, Context, Div, FontWeight, Hsla, MouseButton, Role, ScrollHandle, SharedString,
    Stateful, div, prelude::*, px,
};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{BaroGuiView, MONO_FONT, toolbar_btn};

/// Preset TTL choices cycled in the MCP access dialog.
pub const MCP_TTL_CHOICES: [(Option<u64>, &str); 4] = [
    (None, "No expiry"),
    (Some(3_600), "1h"),
    (Some(86_400), "24h"),
    (Some(7 * 86_400), "7d"),
];

/// Interactive state for the desktop GPUI MCP read-only access dialog.
pub struct McpModalState {
    pub open: bool,
    pub grants: Vec<McpGrantSummary>,
    pub selected: usize,
    pub selected_tools: [bool; 4],
    pub ttl_idx: usize,
    pub label: String,
    pub editing_label: bool,
    pub revealed: Option<(String, String)>,
    pub notice: Option<(String, bool)>,
    pub demo_store: Option<McpGrantStore>,
    pub grants_path_override: Option<PathBuf>,
    pub scroll: ScrollHandle,
    pub grants_scroll: ScrollHandle,
    demo_seq: u32,
}

impl Default for McpModalState {
    fn default() -> Self {
        Self {
            open: false,
            grants: Vec::new(),
            selected: 0,
            selected_tools: [true, true, true, true],
            ttl_idx: 0,
            label: String::from("local-agent"),
            editing_label: false,
            revealed: None,
            notice: None,
            demo_store: None,
            grants_path_override: None,
            scroll: ScrollHandle::new(),
            grants_scroll: ScrollHandle::new(),
            demo_seq: 0,
        }
    }
}

impl std::fmt::Debug for McpModalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpModalState")
            .field("open", &self.open)
            .field("grant_count", &self.grants.len())
            .field("demo", &self.demo_store.is_some())
            .field("has_revealed", &self.revealed.is_some())
            .finish_non_exhaustive()
    }
}

impl McpModalState {
    fn resolved_path(&self) -> PathBuf {
        self.grants_path_override
            .clone()
            .unwrap_or_else(default_grants_path)
    }

    /// Opens the dialog against the real `mcp_grants.json` store.
    pub fn open_live(&mut self) {
        self.open = true;
        self.demo_store = None;
        self.editing_label = false;
        self.revealed = None;
        self.notice = None;
        self.grants_scroll = ScrollHandle::new();
        self.refresh_and_scroll();
    }

    /// Opens the dialog in memory-only demo mode (writes zero files to disk).
    pub fn open_demo(&mut self) {
        self.open = true;
        if self.demo_store.is_none() {
            self.demo_store = Some(McpGrantStore::default());
        }
        self.editing_label = false;
        self.revealed = None;
        self.notice = None;
        self.grants_scroll = ScrollHandle::new();
        self.refresh_and_scroll();
    }

    /// Closes the dialog and wipes any one-time revealed bearer token from memory.
    pub fn close(&mut self) {
        self.open = false;
        self.editing_label = false;
        self.revealed = None;
    }

    /// Reloads grant summaries from memory (demo) or `mcp_grants.json` without moving scroll.
    pub fn refresh(&mut self) {
        let now_ms = now_unix_ms();
        if let Some(store) = &self.demo_store {
            self.grants = store.summaries(now_ms);
            self.clamp_selection();
            return;
        }
        match load_grants(&self.resolved_path()) {
            Ok(store) => {
                self.grants = store.summaries(now_ms);
                self.clamp_selection();
            }
            Err(err) => {
                self.grants.clear();
                self.selected = 0;
                self.notice = Some((err.to_string(), true));
            }
        }
    }

    /// Reloads grant summaries and scrolls the selected row into view (used on open and explicit refresh).
    pub fn refresh_and_scroll(&mut self) {
        self.refresh();
        self.scroll_selected_into_view();
    }

    fn clamp_selection(&mut self) {
        let max_idx = self.grants.len().saturating_sub(1);
        self.selected = self.selected.min(max_idx);
    }

    fn scroll_selected_into_view(&self) {
        if !self.grants.is_empty() {
            self.grants_scroll.scroll_to_item(self.selected);
        }
    }

    /// Moves grant row selection down by one row (clamped).
    pub fn select_next(&mut self) {
        if !self.grants.is_empty() {
            self.selected = (self.selected + 1).min(self.grants.len().saturating_sub(1));
            self.scroll_selected_into_view();
        }
    }

    /// Moves grant row selection up by one row (clamped).
    pub fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
        self.scroll_selected_into_view();
    }

    /// Revokes the currently selected grant, if any.
    pub fn revoke_selected(&mut self) {
        let Some(id) = self.grants.get(self.selected).map(|g| g.id.clone()) else {
            return;
        };
        self.revoke_grant(&id);
    }

    /// Toggles one of the four read-only MCP tool scope checkboxes.
    pub fn toggle_tool(&mut self, idx: usize) {
        if let Some(slot) = self.selected_tools.get_mut(idx) {
            *slot = !*slot;
        }
    }

    /// Cycles expiration TTL preset (`No expiry`, `1h`, `24h`, `7d`).
    pub fn cycle_ttl(&mut self) {
        self.ttl_idx = (self.ttl_idx + 1) % MCP_TTL_CHOICES.len();
    }

    /// Selected read-only tools from the checkboxes.
    #[must_use]
    pub fn chosen_tools(&self) -> Vec<McpTool> {
        baro_core::mcp::selected_tools_from_flags(self.selected_tools)
    }

    /// Current TTL preset `(seconds, display_label)`.
    #[must_use]
    pub fn current_ttl(&self) -> (Option<u64>, &'static str) {
        MCP_TTL_CHOICES
            .get(self.ttl_idx)
            .copied()
            .unwrap_or((None, "No expiry"))
    }

    /// Number of currently active grants.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.grants
            .iter()
            .filter(|g| g.status == McpGrantStatus::Active)
            .count()
    }

    /// Appends typed text when editing the grant label.
    pub fn push_label_char(&mut self, ch: char) {
        if !ch.is_control() && self.label.chars().count() < MAX_MCP_LABEL_CHARS {
            self.label.push(ch);
        }
    }

    /// Deletes one character from the grant label draft.
    pub fn pop_label_char(&mut self) {
        let _ = self.label.pop();
    }

    /// Creates a new scoped grant and reveals its bearer token once.
    pub fn create_grant(&mut self) {
        let tools = self.chosen_tools();
        if tools.is_empty() {
            self.notice = Some((String::from("Select at least one read-only tool."), true));
            return;
        }
        let (ttl_secs, _) = self.current_ttl();
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            self.demo_seq = self.demo_seq.saturating_add(1);
            let id = format!("demo-{:04}", self.demo_seq);
            let salt = [self.demo_seq as u8; 16];
            let secret = [self.demo_seq.wrapping_add(11) as u8; 32];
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
                    self.revealed = Some((summary.id.clone(), token));
                    self.notice = Some((
                        format!("Created demo grant {} (in memory only).", summary.id),
                        false,
                    ));
                    self.grants = store.summaries(now_ms);
                    self.selected = self.grants.len().saturating_sub(1);
                    self.scroll_selected_into_view();
                }
                Err(err) => {
                    self.notice = Some((err, true));
                }
            }
            return;
        }
        match create_grant(&self.resolved_path(), &self.label, tools, ttl_secs, now_ms) {
            Ok(created) => {
                self.revealed = Some((created.summary.id.clone(), created.bearer_token));
                self.notice = Some((
                    format!(
                        "Created grant {} — copy the token now (shown once).",
                        created.summary.id
                    ),
                    false,
                ));
                self.refresh();
                self.selected = self.grants.len().saturating_sub(1);
                self.scroll_selected_into_view();
            }
            Err(err) => {
                self.notice = Some((err.to_string(), true));
            }
        }
    }

    /// Revokes one grant immediately.
    pub fn revoke_grant(&mut self, id: &str) {
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            match store.revoke(id, now_ms) {
                Ok(_) => {
                    if self.revealed.as_ref().is_some_and(|(rid, _)| rid == id) {
                        self.revealed = None;
                    }
                    self.notice = Some((format!("Revoked demo grant {id}."), false));
                    self.grants = store.summaries(now_ms);
                }
                Err(err) => self.notice = Some((err, true)),
            }
            return;
        }
        match revoke_grant(&self.resolved_path(), id, now_ms) {
            Ok(_) => {
                if self.revealed.as_ref().is_some_and(|(rid, _)| rid == id) {
                    self.revealed = None;
                }
                self.notice = Some((format!("Revoked grant {id}."), false));
                self.refresh();
            }
            Err(err) => self.notice = Some((err.to_string(), true)),
        }
    }

    /// Revokes all active grants immediately.
    pub fn revoke_all(&mut self) {
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            let count = store.revoke_all(now_ms);
            self.revealed = None;
            self.notice = Some((format!("Revoked {count} demo grant(s)."), false));
            self.grants = store.summaries(now_ms);
            return;
        }
        match revoke_all_grants(&self.resolved_path(), now_ms) {
            Ok(count) => {
                self.revealed = None;
                self.notice = Some((format!("Revoked {count} active grant(s)."), false));
                self.refresh();
            }
            Err(err) => self.notice = Some((err.to_string(), true)),
        }
    }

    /// Prunes revoked and expired grant records.
    pub fn prune_inactive(&mut self) {
        let now_ms = now_unix_ms();
        if let Some(store) = self.demo_store.as_mut() {
            let count = store.prune_inactive(now_ms);
            self.notice = Some((format!("Pruned {count} inactive demo grant(s)."), false));
            self.grants = store.summaries(now_ms);
            self.clamp_selection();
            self.scroll_selected_into_view();
            return;
        }
        match prune_inactive_grants(&self.resolved_path(), now_ms) {
            Ok(count) => {
                self.notice = Some((format!("Pruned {count} inactive grant(s)."), false));
                self.refresh();
                self.scroll_selected_into_view();
            }
            Err(err) => self.notice = Some((err.to_string(), true)),
        }
    }
}

/// Renders the native GPUI MCP read-only access modal dialog.
pub(crate) fn render_mcp_modal(
    modal: &McpModalState,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let radius = chrome.control_radius_px;
    let active = modal.active_count();
    let status_word = if modal.demo_store.is_some() {
        "Demo (in memory)"
    } else if active > 0 {
        "Enabled"
    } else {
        "Disabled"
    };
    let subtitle = format!(
        "{status_word} · {active} active grant(s) · Local stdio only · Read-only · Redacted · No network listener"
    );

    div()
        .id("mcp-backdrop")
        .debug_selector(|| String::from("baro-mcp-backdrop"))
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
            cx.listener(|this, _, _, cx| this.close_mcp_modal(cx)),
        )
        .child(
            div()
                .id("mcp-dialog")
                .role(Role::Dialog)
                .aria_label("MCP read-only access")
                .aria_description(subtitle.clone())
                .debug_selector(|| String::from("baro-mcp-dialog"))
                .w_full()
                .max_w(px(720.0))
                .max_h_full()
                .rounded(px(chrome.modal_radius_px))
                .border_1()
                .border_color(pal.border_strong)
                .bg(pal.bg_rail)
                .shadow_lg()
                .flex()
                .flex_col()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(render_header(&subtitle, pal, radius, cx))
                .child(render_body(modal, pal, radius, cx))
                .child(render_footer(modal, pal, radius, cx)),
        )
}

fn render_header(
    subtitle: &str,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    div()
        .px_4()
        .py_3()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text_primary)
                        .child("MCP read-only access"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.text_muted)
                        .child(SharedString::from(subtitle.to_owned())),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(toolbar_btn(
                    "mcp-refresh-btn",
                    "Refresh",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.mcp.refresh_and_scroll();
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "mcp-close-btn",
                    "Close",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| this.close_mcp_modal(cx)),
                )),
        )
}

const TOOL_IDS: [&str; 4] = ["mcp-tool-0", "mcp-tool-1", "mcp-tool-2", "mcp-tool-3"];

fn render_revealed_token(
    grant_id: &str,
    token: &str,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let token_copy = token.to_owned();
    let cmd_copy = format!("BARO_MCP_TOKEN=\"{token}\" baro mcp serve");
    div()
        .py_2()
        .border_t_1()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.accent)
                .child(SharedString::from(format!(
                    "One-time token for {grant_id} (cleared when dialog closes)"
                ))),
        )
        .child(
            div()
                .font_family(MONO_FONT)
                .text_xs()
                .text_color(pal.text_primary)
                .child(SharedString::from(format!("BARO_MCP_TOKEN={token}"))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(toolbar_btn(
                    "mcp-copy-token-btn",
                    "Copy token",
                    false,
                    pal,
                    radius,
                    cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(token_copy.clone()));
                        this.mcp.notice = Some((String::from("Copied bearer token."), false));
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "mcp-copy-cmd-btn",
                    "Copy client command",
                    false,
                    pal,
                    radius,
                    cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(cmd_copy.clone()));
                        this.mcp.notice = Some((String::from("Copied client command."), false));
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "mcp-dismiss-token-btn",
                    "Dismiss",
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.mcp.revealed = None;
                        cx.notify();
                    }),
                )),
        )
}

fn render_create_grant_section(
    modal: &McpModalState,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let (_, ttl_label) = modal.current_ttl();
    let label_text = if modal.editing_label {
        format!("{}_", modal.label)
    } else {
        modal.label.clone()
    };

    let mut tools_row = div().flex().flex_wrap().gap_1p5();
    for (idx, tool) in McpTool::ALL.iter().enumerate() {
        let active = modal.selected_tools.get(idx).copied().unwrap_or(false);
        let btn_id = TOOL_IDS.get(idx).copied().unwrap_or("mcp-tool-x");
        tools_row = tools_row.child(toolbar_btn(
            btn_id,
            tool.name(),
            active,
            pal,
            radius,
            cx.listener(move |this, _, _, cx| {
                this.mcp.toggle_tool(idx);
                cx.notify();
            }),
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text_secondary)
                .child("Create scoped grant (salted SHA-256 hash stored; no raw token on disk)"),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(toolbar_btn(
                    "mcp-label-btn",
                    &format!("Label: {label_text}"),
                    modal.editing_label,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.mcp.editing_label = !this.mcp.editing_label;
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "mcp-ttl-btn",
                    &format!("TTL: {ttl_label}"),
                    false,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.mcp.cycle_ttl();
                        cx.notify();
                    }),
                ))
                .child(toolbar_btn(
                    "mcp-create-btn",
                    "Create grant",
                    true,
                    pal,
                    radius,
                    cx.listener(|this, _, _, cx| {
                        this.mcp.editing_label = false;
                        this.mcp.create_grant();
                        cx.notify();
                    }),
                )),
        )
        .child(tools_row)
}

fn render_body(
    modal: &McpModalState,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let mut content = div()
        .id("mcp-scroll-body")
        .flex_1()
        .overflow_y_scroll()
        .track_scroll(&modal.scroll)
        .px_4()
        .py_3()
        .flex()
        .flex_col()
        .gap_3()
        .child(render_create_grant_section(modal, pal, radius, cx));

    if let Some((grant_id, token)) = &modal.revealed {
        content = content.child(render_revealed_token(grant_id, token, pal, radius, cx));
    }

    if let Some((msg, is_err)) = &modal.notice {
        content = content.child(
            div()
                .text_xs()
                .text_color(if *is_err {
                    pal.stall
                } else {
                    pal.text_secondary
                })
                .child(SharedString::from(msg.clone())),
        );
    }

    content = content.child(render_grants_list(modal, pal, radius, cx));
    content
}

fn status_color(status: McpGrantStatus, pal: &GuiPalette) -> Hsla {
    match status {
        McpGrantStatus::Active => pal.text_primary,
        McpGrantStatus::Expired => pal.pressure,
        McpGrantStatus::Revoked => pal.text_muted,
    }
}

fn render_grants_list(
    modal: &McpModalState,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let section = div()
        .pt_2()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text_secondary)
                .child("Grants (revocation applies on the next MCP request)"),
        );

    if modal.grants.is_empty() {
        return section.child(
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child("No MCP grants configured. Opt-in access is currently disabled."),
        );
    }

    let mut rows = div()
        .id("mcp-grants-scroll")
        .max_h(px(280.0))
        .overflow_y_scroll()
        .track_scroll(&modal.grants_scroll)
        .flex()
        .flex_col();
    for (idx, grant) in modal.grants.iter().enumerate() {
        rows = rows.child(render_grant_row(
            idx,
            idx == modal.selected,
            grant,
            pal,
            radius,
            cx,
        ));
    }
    section.child(rows)
}

fn render_grant_row(
    idx: usize,
    selected: bool,
    grant: &McpGrantSummary,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let tools_text = grant
        .tools
        .iter()
        .copied()
        .map(McpTool::short_key)
        .collect::<Vec<_>>()
        .join(", ");
    let expiry = grant
        .expires_at_ms
        .map_or_else(|| String::from("No expiry"), format_utc_timestamp_ms);
    let id_for_revoke = grant.id.clone();
    let prefix = if selected { "▸ " } else { "" };
    let mut row = div()
        .px_1()
        .py_1p5()
        .rounded(px(radius))
        .when(selected, |el| el.bg(pal.accent_soft))
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .font_family(MONO_FONT)
                                .text_xs()
                                .text_color(pal.text_primary)
                                .child(SharedString::from(format!("{prefix}{}", grant.id))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(status_color(grant.status, pal))
                                .child(grant.status.label()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(pal.text_secondary)
                                .child(SharedString::from(grant.label.clone())),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.text_muted)
                        .child(SharedString::from(format!(
                            "Tools: {tools_text} · Expires: {expiry}"
                        ))),
                ),
        );
    if grant.status == McpGrantStatus::Active {
        let revoke_id = SharedString::from(format!("mcp-revoke-{idx}"));
        let revoke_aria = format!("Revoke grant {}", grant.id);
        row = row.child(
            div()
                .id(revoke_id)
                .role(Role::Button)
                .aria_label(revoke_aria)
                .flex_shrink_0()
                .whitespace_nowrap()
                .px_2()
                .py(px(3.0))
                .rounded(px(radius))
                .border_1()
                .border_color(pal.border_hairline)
                .hover(|s| s.bg(pal.bg_hover).border_color(pal.border_strong))
                .cursor_pointer()
                .text_xs()
                .text_color(pal.text_secondary)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mcp.revoke_grant(&id_for_revoke);
                    cx.notify();
                }))
                .child("Revoke"),
        );
    }
    row
}

fn render_footer(
    modal: &McpModalState,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let has_active = modal.active_count() > 0;
    let has_inactive = modal
        .grants
        .iter()
        .any(|g| g.status != McpGrantStatus::Active);
    let mut actions = div().flex().items_center().gap_1p5();
    if has_active {
        actions = actions.child(toolbar_btn(
            "mcp-revoke-all-btn",
            "Revoke all",
            false,
            pal,
            radius,
            cx.listener(|this, _, _, cx| {
                this.mcp.revoke_all();
                cx.notify();
            }),
        ));
    }
    if has_inactive {
        actions = actions.child(toolbar_btn(
            "mcp-prune-btn",
            "Prune inactive",
            false,
            pal,
            radius,
            cx.listener(|this, _, _, cx| {
                this.mcp.prune_inactive();
                cx.notify();
            }),
        ));
    }
    div()
        .px_4()
        .py_2p5()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(actions)
        .child(
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child("1-4 tools · e label · t TTL · n create · c copy · j/k select · x revoke · X all · p prune · Esc/M"),
        )
}
