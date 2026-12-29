//! Native GPUI all-hosts Fleet Overview: stable tabular comparison of health verdicts, dominant
//! pressure, sample age, and connection state with sorting, filtering, host drill-down, and
//! diagnostics hook while preserving selection and context on return.

use baro_core::fleet::{
    FleetDiagnosticsTarget, FleetHostRow, FleetOpenOutcome, FleetSnapshot, FleetSort, FleetState,
    FleetViewState, format_age_ms, format_pct,
};
use baro_core::types::HostId;
use gpui::{
    Context, Div, FontWeight, Hsla, MouseButton, Role, ScrollHandle, SharedString, Stateful, div,
    prelude::*, px,
};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{
    BaroGuiView, MONO_FONT, dot_badge, scroll_overflow_indicator, tabular_features, toolbar_btn,
};

/// Result of handling one keyboard or click interaction inside [`FleetOverviewModal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetGuiOutcome {
    Ignored,
    Changed,
    Close,
    OpenHost { origin_key: String, label: HostId },
    OpenDiagnostics { origin_key: String, label: String },
}

/// Interactive state for the desktop GPUI Fleet Overview overlay.
pub struct FleetOverviewModal {
    pub open: bool,
    pub view: FleetViewState,
    pub scroll: ScrollHandle,
    pub status_epoch: u64,
    last_synced_selection: Option<(String, usize)>,
}

impl Default for FleetOverviewModal {
    fn default() -> Self {
        Self {
            open: false,
            view: FleetViewState::default(),
            scroll: ScrollHandle::new(),
            status_epoch: 0,
            last_synced_selection: None,
        }
    }
}

impl std::fmt::Debug for FleetOverviewModal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetOverviewModal")
            .field("open", &self.open)
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

impl FleetOverviewModal {
    /// Opens Fleet Overview, initializing selection to `active_origin_key` only on first open so
    /// returning preserves the user's selected host, sort, filter, and scroll position.
    pub fn open(&mut self, active_origin_key: Option<String>, snapshot: &FleetSnapshot) {
        self.open = true;
        self.view.return_on_escape = false;
        self.view.filter_editing = false;
        self.last_synced_selection = None;
        if self.view.selected_origin.is_none() {
            self.view.selected_origin = active_origin_key;
        }
        let visible = self.view.project(&snapshot.hosts);
        let vp = self.viewport_rows();
        self.view.reconcile(&snapshot.hosts, &visible, vp);
        self.sync_scroll(&visible);
    }

    /// Closes Fleet Overview without discarding selected host, sort, filter, or scroll.
    pub fn close(&mut self) {
        self.open = false;
        self.view.filter_editing = false;
    }

    /// Estimates visible host rows from the live GPUI scroll viewport height (fallback `10`).
    #[must_use]
    pub fn viewport_rows(&self) -> usize {
        let h_px: f32 = self.scroll.bounds().size.height.into();
        if h_px >= 28.0 && h_px.is_finite() {
            let mut rows = 1_usize;
            for n in 2_u16..=128 {
                if f32::from(n) * 30.0 <= h_px {
                    rows = usize::from(n);
                } else {
                    break;
                }
            }
            rows
        } else {
            10
        }
    }

    /// Reconciles stable selection against live peer updates, sorting, removals, and reorders,
    /// scrolling the selected row into view whenever its visible index shifts.
    pub fn reconcile(&mut self, snapshot: &FleetSnapshot) {
        let visible = self.view.project(&snapshot.hosts);
        let vp = self.viewport_rows();
        self.view.reconcile(&snapshot.hosts, &visible, vp);
        self.sync_scroll_if_moved(&visible);
    }

    /// Reconciles selection immediately after an explicit user filter edit.
    pub fn reconcile_after_filter_edit(&mut self, snapshot: &FleetSnapshot) {
        let visible = self.view.project(&snapshot.hosts);
        let vp = self.viewport_rows();
        self.view
            .reconcile_after_filter_edit(&snapshot.hosts, &visible, vp);
        self.sync_scroll(&visible);
    }

    /// Current typed diagnostics hook target ready for `#33`, if triggered.
    #[must_use]
    pub const fn diagnostics_target(&self) -> Option<&FleetDiagnosticsTarget> {
        self.view.diagnostics_target.as_ref()
    }

    /// Applies an explicit sort order while preserving `selected_origin`.
    pub fn set_sort(&mut self, sort: FleetSort, snapshot: &FleetSnapshot) {
        self.view.set_sort(sort);
        let visible = self.view.project(&snapshot.hosts);
        let vp = self.viewport_rows();
        self.view.reconcile(&snapshot.hosts, &visible, vp);
        self.sync_scroll(&visible);
    }

    /// Selects a host row explicitly by `origin_key`.
    pub fn select_row(&mut self, origin_key: &str, label: &str, snapshot: &FleetSnapshot) {
        let visible = self.view.project(&snapshot.hosts);
        let vp = self.viewport_rows();
        self.view.select_origin(origin_key, label, &visible, vp);
        self.sync_scroll(&visible);
    }

    /// Attempts to drill into the currently selected host.
    pub fn open_selected(&mut self, snapshot: &FleetSnapshot) -> FleetGuiOutcome {
        self.reconcile(snapshot);
        let visible = self.view.project(&snapshot.hosts);
        match self.view.resolve_open_host(&visible) {
            FleetOpenOutcome::Open { origin_key, label } => {
                self.open = false;
                self.view.filter_editing = false;
                FleetGuiOutcome::OpenHost { origin_key, label }
            }
            FleetOpenOutcome::RemovedHost(_)
            | FleetOpenOutcome::FilteredOutHost(_)
            | FleetOpenOutcome::InactiveHost(_)
            | FleetOpenOutcome::NoVisibleHost => {
                self.status_epoch = self.status_epoch.wrapping_add(1);
                FleetGuiOutcome::Changed
            }
        }
    }

    /// Toggles host diagnostics and emits [`FleetGuiOutcome::OpenDiagnostics`] for `#33` wiring.
    pub fn toggle_diagnostics(&mut self, snapshot: &FleetSnapshot) -> FleetGuiOutcome {
        self.reconcile(snapshot);
        let visible = self.view.project(&snapshot.hosts);
        let target = self.view.trigger_diagnostics(&visible);
        self.status_epoch = self.status_epoch.wrapping_add(1);
        target.map_or(FleetGuiOutcome::Changed, |t| {
            FleetGuiOutcome::OpenDiagnostics {
                origin_key: t.origin_key,
                label: t.label.as_str().to_owned(),
            }
        })
    }

    /// Activates inline filter editing.
    pub fn start_filter_edit(&mut self) {
        self.view.begin_filter_edit();
    }

    /// Clears the active filter while preserving the remembered host selection.
    pub fn clear_filter(&mut self, snapshot: &FleetSnapshot) {
        self.view.clear_filter();
        self.reconcile_after_filter_edit(snapshot);
    }

    /// Pastes text into the filter query while editing.
    pub fn paste_filter(&mut self, text: &str, snapshot: &FleetSnapshot) {
        for ch in text.chars() {
            self.view.push_filter_char(ch);
        }
        self.reconcile_after_filter_edit(snapshot);
    }

    /// Handles one keyboard event inside the Fleet Overview modal.
    pub fn handle_key(
        &mut self,
        snapshot: &FleetSnapshot,
        key: &str,
        shift: bool,
        command_mod: bool,
        non_typing_mod: bool,
        typed: Option<&str>,
    ) -> FleetGuiOutcome {
        self.reconcile(snapshot);
        let visible = self.view.project(&snapshot.hosts);

        if command_mod && key.eq_ignore_ascii_case("u") {
            if !self.view.filter.is_empty() {
                self.clear_filter(snapshot);
                return FleetGuiOutcome::Changed;
            }
            return FleetGuiOutcome::Ignored;
        }

        if self.view.filter_editing {
            return self.handle_filter_key(snapshot, key, non_typing_mod, typed);
        }

        if non_typing_mod {
            return FleetGuiOutcome::Ignored;
        }

        match key {
            "escape" => {
                if self.view.diagnostics_open {
                    self.view.close_diagnostics();
                    FleetGuiOutcome::Changed
                } else {
                    self.close();
                    FleetGuiOutcome::Close
                }
            }
            "f" | "F" => {
                self.close();
                FleetGuiOutcome::Close
            }
            "down" | "j" => {
                let vp = self.viewport_rows();
                self.view.move_selection(1, &visible, vp);
                self.sync_scroll(&visible);
                FleetGuiOutcome::Changed
            }
            "up" | "k" => {
                let vp = self.viewport_rows();
                self.view.move_selection(-1, &visible, vp);
                self.sync_scroll(&visible);
                FleetGuiOutcome::Changed
            }
            "s" => {
                if shift {
                    self.view.set_sort(self.view.sort.prev());
                } else {
                    self.view.cycle_sort();
                }
                let next_vis = self.view.project(&snapshot.hosts);
                let vp = self.viewport_rows();
                self.view.reconcile(&snapshot.hosts, &next_vis, vp);
                self.sync_scroll(&next_vis);
                FleetGuiOutcome::Changed
            }
            "/" => {
                self.view.begin_filter_edit();
                FleetGuiOutcome::Changed
            }
            "d" => self.toggle_diagnostics(snapshot),
            "enter" => self.open_selected(snapshot),
            _ => FleetGuiOutcome::Ignored,
        }
    }

    fn handle_filter_key(
        &mut self,
        snapshot: &FleetSnapshot,
        key: &str,
        non_typing_mod: bool,
        typed: Option<&str>,
    ) -> FleetGuiOutcome {
        match key {
            "enter" => {
                // Typed characters already reconciled filter changes live; committing on Enter
                // only exits edit mode and must never retarget a selection dropped by a live tick.
                let _ = self.view.commit_filter_edit();
                self.reconcile(snapshot);
                FleetGuiOutcome::Changed
            }
            "escape" => {
                if self.view.cancel_filter_edit() {
                    self.reconcile_after_filter_edit(snapshot);
                } else {
                    self.reconcile(snapshot);
                }
                FleetGuiOutcome::Changed
            }
            "backspace" => {
                self.view.pop_filter_char();
                self.reconcile_after_filter_edit(snapshot);
                FleetGuiOutcome::Changed
            }
            "down" => {
                let visible = self.view.project(&snapshot.hosts);
                let vp = self.viewport_rows();
                self.view.move_selection(1, &visible, vp);
                self.sync_scroll(&visible);
                FleetGuiOutcome::Changed
            }
            "up" => {
                let visible = self.view.project(&snapshot.hosts);
                let vp = self.viewport_rows();
                self.view.move_selection(-1, &visible, vp);
                self.sync_scroll(&visible);
                FleetGuiOutcome::Changed
            }
            _ if !non_typing_mod => {
                let Some(text) = typed else {
                    return FleetGuiOutcome::Ignored;
                };
                let mut added = false;
                for ch in text.chars() {
                    if !ch.is_control() {
                        self.view.push_filter_char(ch);
                        added = true;
                    }
                }
                if added {
                    self.reconcile_after_filter_edit(snapshot);
                    FleetGuiOutcome::Changed
                } else {
                    FleetGuiOutcome::Ignored
                }
            }
            _ => FleetGuiOutcome::Ignored,
        }
    }

    fn sync_scroll(&mut self, visible: &[&FleetHostRow]) {
        if let Some(idx) = self.view.selected_index(visible) {
            self.scroll.scroll_to_item(idx);
            self.last_synced_selection = self.view.selected_origin.clone().map(|k| (k, idx));
        } else {
            self.last_synced_selection = None;
        }
    }

    fn sync_scroll_if_moved(&mut self, visible: &[&FleetHostRow]) {
        let next = self
            .view
            .selected_index(visible)
            .and_then(|idx| self.view.selected_origin.clone().map(|k| (k, idx)));
        if next != self.last_synced_selection {
            if let Some((_, idx)) = &next {
                self.scroll.scroll_to_item(*idx);
            }
            self.last_synced_selection = next;
        }
    }
}

/// Renders the native GPUI Fleet Overview overlay dialog.
pub(crate) fn render_fleet_modal(
    modal: &FleetOverviewModal,
    snapshot: &FleetSnapshot,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let visible = modal.view.project(&snapshot.hosts);
    let selected = modal.view.selected_row(&visible);
    let selected_idx = modal.view.selected_index(&visible);
    let radius = chrome.control_radius_px;

    let mut subtitle = format!(
        "{} · Sort: {} · Read-only",
        snapshot.summary.compact_label(),
        modal.view.sort.label()
    );
    if snapshot.summary.partial {
        subtitle.push_str(" · Partial");
    }

    let can_open = modal.view.removed_selection_label.is_none()
        && modal.view.filtered_out_selection_label.is_none()
        && selected.is_some_and(|row| row.openable);

    div()
        .id("fleet-backdrop")
        .debug_selector(|| String::from("baro-fleet-backdrop"))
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
            cx.listener(|this, _, _, cx| this.close_fleet_overview(cx)),
        )
        .child(
            div()
                .id("fleet-overview-dialog")
                .role(Role::Dialog)
                .aria_label("Fleet overview")
                .aria_description(subtitle.clone())
                .debug_selector(|| String::from("baro-fleet-dialog"))
                .w_full()
                .max_w(px(860.0))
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(render_fleet_header(&subtitle, pal))
                .child(render_fleet_controls(modal, pal, radius, cx))
                .children(render_fleet_notice(modal, pal))
                .child(render_table_header(pal))
                .child(render_host_table(
                    modal,
                    &visible,
                    selected_idx,
                    pal,
                    chrome.row_radius_px,
                    cx,
                ))
                .children(render_detail_strip(modal, selected, pal))
                .child(render_fleet_footer(modal, can_open, pal, radius, cx)),
        )
}

fn render_fleet_header(subtitle: &str, pal: &GuiPalette) -> Div {
    div()
        .flex_shrink_0()
        .px_3()
        .py_2p5()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_primary)
                .child("Fleet overview"),
        )
        .child(
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child(subtitle.to_owned()),
        )
}

fn render_fleet_controls(
    modal: &FleetOverviewModal,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let sort_group = render_sort_group(modal.view.sort, pal, radius, cx);
    let filter_box = render_filter_box(modal, pal, radius, cx);
    let clear_btn = (!modal.view.filter.is_empty()).then(|| {
        toolbar_btn(
            "fleet-filter-clear-btn",
            "Clear",
            false,
            pal,
            radius,
            cx.listener(|this, _, _, cx| {
                this.clear_fleet_filter(cx);
            }),
        )
    });

    div()
        .flex_shrink_0()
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
        .child(sort_group)
        .child(
            div()
                .flex_1()
                .min_w(px(200.0))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(filter_box)
                .children(clear_btn),
        )
}

fn render_sort_group(
    current: FleetSort,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let mut sort_group = div()
        .id("fleet-sort-group")
        .role(Role::RadioGroup)
        .aria_label("Sort hosts")
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1();

    for sort in FleetSort::ALL {
        let active = current == sort;
        sort_group = sort_group.child(
            div()
                .id(SharedString::from(format!("fleet-sort-{}", sort.as_str())))
                .role(Role::RadioButton)
                .aria_label(format!("Sort by {}", sort.label()))
                .aria_toggled(active.into())
                .px_2()
                .py_1()
                .rounded(px(radius))
                .border_1()
                .border_color(if active {
                    pal.accent
                } else {
                    pal.border_hairline
                })
                .bg(if active {
                    pal.accent_soft
                } else {
                    pal.bg_canvas
                })
                .text_xs()
                .text_color(if active {
                    pal.text_primary
                } else {
                    pal.text_secondary
                })
                .cursor_pointer()
                .hover(|s| s.bg(pal.bg_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_fleet_sort(sort, cx);
                }))
                .child(sort.label()),
        );
    }
    sort_group
}

fn render_filter_box(
    modal: &FleetOverviewModal,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let filter_display = if modal.view.filter.is_empty() && !modal.view.filter_editing {
        String::from("Filter hosts, state, or pressure…  /")
    } else if modal.view.filter_editing {
        format!("{}│", modal.view.filter)
    } else {
        modal.view.filter.clone()
    };

    div()
        .id("fleet-filter-input")
        .role(Role::TextInput)
        .aria_label("Filter hosts")
        .aria_description(if modal.view.filter.is_empty() {
            String::from("No filter active")
        } else {
            format!("Filter: {}", modal.view.filter)
        })
        .flex_1()
        .min_w(px(180.0))
        .px_2()
        .py_1()
        .rounded(px(radius))
        .border_1()
        .border_color(if modal.view.filter_editing {
            pal.accent
        } else {
            pal.border_hairline
        })
        .bg(pal.bg_canvas)
        .text_xs()
        .text_color(
            if modal.view.filter.is_empty() && !modal.view.filter_editing {
                pal.text_muted
            } else {
                pal.text_primary
            },
        )
        .cursor_text()
        .truncate()
        .on_click(cx.listener(|this, _, _, cx| {
            this.fleet.start_filter_edit();
            cx.notify();
        }))
        .child(filter_display)
}

fn render_fleet_notice(modal: &FleetOverviewModal, pal: &GuiPalette) -> Option<Stateful<Div>> {
    let notice = modal.view.notice.as_ref()?;
    Some(
        div()
            .id("fleet-notice-banner")
            .role(Role::Status)
            .aria_label(notice.clone())
            .flex_shrink_0()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(pal.border_hairline)
            .bg(pal.bg_canvas)
            .text_xs()
            .text_color(pal.status_color(baro_core::types::HealthState::Pressured))
            .child(notice.clone()),
    )
}

fn render_table_header(pal: &GuiPalette) -> Div {
    div()
        .flex_shrink_0()
        .px(px(17.0))
        .py_1p5()
        .border_b_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(pal.text_muted)
        .child(div().w(px(148.0)).flex_shrink_0().child("Host"))
        .child(div().w(px(94.0)).flex_shrink_0().child("State"))
        .child(
            div()
                .w(px(46.0))
                .flex_shrink_0()
                .flex()
                .justify_end()
                .child("CPU"),
        )
        .child(
            div()
                .w(px(46.0))
                .flex_shrink_0()
                .flex()
                .justify_end()
                .child("Mem"),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(120.0))
                .pl_2()
                .child("Dominant pressure"),
        )
        .child(div().w(px(116.0)).flex_shrink_0().child("Connection"))
        .child(
            div()
                .w(px(54.0))
                .flex_shrink_0()
                .flex()
                .justify_end()
                .child("Age"),
        )
}

fn render_host_table(
    modal: &FleetOverviewModal,
    visible: &[&FleetHostRow],
    selected_idx: Option<usize>,
    pal: &GuiPalette,
    row_radius_px: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let mut rows_col = div()
        .id("fleet-host-list")
        .role(Role::ListBox)
        .aria_label("Fleet hosts")
        .track_scroll(&modal.scroll)
        .flex_1()
        .min_h(px(120.0))
        .max_h(px(340.0))
        .overflow_y_scroll()
        .p_2()
        .flex()
        .flex_col()
        .gap_1();

    if visible.is_empty() {
        let empty = if modal.view.filter.is_empty() {
            "No monitored hosts available."
        } else {
            "No hosts match the current filter."
        };
        rows_col = rows_col.child(
            div()
                .px_2()
                .py_3()
                .text_xs()
                .text_color(pal.text_muted)
                .child(empty),
        );
    } else {
        for (idx, row) in visible.iter().enumerate() {
            let is_selected = selected_idx == Some(idx);
            rows_col = rows_col.child(render_host_row(
                row,
                idx,
                is_selected,
                pal,
                row_radius_px,
                cx,
            ));
        }
    }

    div()
        .relative()
        .flex_1()
        .min_h(px(120.0))
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(rows_col)
        .child(scroll_overflow_indicator(
            modal.scroll.clone(),
            pal.bg_rail,
            pal,
            "baro-fleet-scroll-cue",
        ))
}

fn state_dot_color(state: FleetState, pal: &GuiPalette) -> Hsla {
    if state.is_muted() {
        pal.text_muted
    } else {
        pal.status_color(state.semantic_health())
    }
}

fn state_text_color(state: FleetState, pal: &GuiPalette) -> Hsla {
    if state.needs_attention() {
        pal.status_color(state.semantic_health())
    } else if state.is_muted() {
        pal.text_muted
    } else {
        pal.text_secondary
    }
}

fn render_host_row(
    row: &FleetHostRow,
    idx: usize,
    is_selected: bool,
    pal: &GuiPalette,
    row_radius_px: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let cpu_str = format_pct(row.cpu_pct);
    let mem_str = format_pct(row.memory_used_pct);
    let conn_str = row.connection.display_label();
    let age_str = format_age_ms(row.sample_age_ms);

    let aria_label = format!(
        "{} · {} · {}",
        row.label.as_str(),
        row.state.label(),
        row.pressure.compact
    );
    let aria_desc = format!("CPU {cpu_str} · Mem {mem_str} · {conn_str} · Age {age_str}");
    let origin_key = row.origin_key.clone();
    let label = row.label.as_str().to_owned();

    div()
        .id(SharedString::from(format!("fleet-row-{}", row.origin_key)))
        .debug_selector(move || format!("baro-fleet-row-{idx}"))
        .role(Role::ListBoxOption)
        .aria_label(aria_label)
        .aria_description(aria_desc)
        .px_2()
        .py_1p5()
        .rounded(px(row_radius_px))
        .border_1()
        .border_color(if is_selected {
            pal.accent
        } else {
            gpui::transparent_black()
        })
        .bg(if is_selected {
            pal.bg_hover
        } else {
            gpui::transparent_black()
        })
        .hover(|s| s.bg(pal.bg_hover))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
            this.click_fleet_row(&origin_key, &label, ev.click_count() >= 2, cx);
        }))
        .child(render_host_name_cell(row, pal))
        .child(
            div()
                .w(px(94.0))
                .flex_shrink_0()
                .truncate()
                .text_xs()
                .font_weight(if row.state.needs_attention() {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(state_text_color(row.state, pal))
                .child(row.state.label()),
        )
        .child(mono_right(cpu_str, 46.0, pal.text_primary))
        .child(mono_right(mem_str, 46.0, pal.text_primary))
        .child(
            div()
                .flex_1()
                .min_w(px(120.0))
                .pl_2()
                .truncate()
                .text_xs()
                .text_color(if row.state.needs_attention() {
                    pal.text_primary
                } else {
                    pal.text_secondary
                })
                .child(row.pressure.compact.clone()),
        )
        .child(
            div()
                .w(px(116.0))
                .flex_shrink_0()
                .truncate()
                .text_xs()
                .text_color(pal.text_secondary)
                .child(conn_str),
        )
        .child(mono_right(age_str, 54.0, pal.text_secondary))
}

fn render_host_name_cell(row: &FleetHostRow, pal: &GuiPalette) -> Div {
    div()
        .w(px(148.0))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .min_w(px(0.0))
        .child(dot_badge(state_dot_color(row.state, pal)))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if row.state.is_muted() {
                    pal.text_secondary
                } else {
                    pal.text_primary
                })
                .child(row.label.as_str().to_owned()),
        )
}

fn mono_right(text: String, width_px: f32, color: Hsla) -> Div {
    div()
        .w(px(width_px))
        .flex_shrink_0()
        .flex()
        .justify_end()
        .whitespace_nowrap()
        .font_family(MONO_FONT)
        .font_features(tabular_features())
        .text_xs()
        .text_color(color)
        .child(text)
}

fn render_detail_strip(
    modal: &FleetOverviewModal,
    selected: Option<&FleetHostRow>,
    pal: &GuiPalette,
) -> Option<Stateful<Div>> {
    if modal.view.diagnostics_open {
        let row = selected?;
        let target = row.diagnostics_target();
        let mut block = div()
            .id("fleet-diagnostics-region")
            .role(Role::Region)
            .aria_label("Host diagnostics summary")
            .flex_shrink_0()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(pal.border_hairline)
            .bg(pal.bg_canvas)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.accent_text)
                    .child(target.headline()),
            );
        for line in target.detail_lines() {
            block = block.child(div().text_xs().text_color(pal.text_secondary).child(line));
        }
        return Some(block);
    }

    let row = selected?;
    Some(
        div()
            .id("fleet-selected-summary")
            .flex_shrink_0()
            .px_3()
            .py_1p5()
            .border_t_1()
            .border_color(pal.border_hairline)
            .bg(pal.bg_canvas)
            .text_xs()
            .text_color(pal.text_secondary)
            .truncate()
            .child(format!(
                "{} · {} · {}",
                row.label.as_str(),
                row.connection.display_label(),
                row.pressure.detail
            )),
    )
}

fn render_fleet_footer(
    modal: &FleetOverviewModal,
    can_open: bool,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    let diag_btn = toolbar_btn(
        "fleet-diagnostics-btn",
        "Diagnostics  d",
        modal.view.diagnostics_open,
        pal,
        radius,
        cx.listener(|this, _, _, cx| {
            this.toggle_fleet_diagnostics(cx);
        }),
    );

    let open_btn = toolbar_btn(
        "fleet-open-host-btn",
        "Open host  Enter",
        false,
        pal,
        radius,
        cx.listener(|this, _, _, cx| {
            this.open_selected_fleet_host(cx);
        }),
    )
    .when(!can_open, |el| el.opacity(0.45));

    let close_btn = toolbar_btn(
        "fleet-close-btn",
        "Close  Esc",
        false,
        pal,
        radius,
        cx.listener(|this, _, _, cx| {
            this.close_fleet_overview(cx);
        }),
    );

    div()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(pal.text_muted)
                .child("↑/↓ Select · s Sort · / Filter · Enter Open · d Diagnostics"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(diag_btn)
                .child(open_btn)
                .child(close_btn),
        )
}
