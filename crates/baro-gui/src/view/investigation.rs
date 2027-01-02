use super::{
    BaroGuiView, GuiAction, GuiPalette, MONO_FONT, dot_badge, format_peer_status_with_transport,
    scroll_overflow_indicator, tabular_features,
};
use crate::state::Panel;
use baro_core::automation::attribute_workload;
use baro_core::types::SystemSnapshot;
use baro_core::workloads::StabilizedWorkload;
use gpui::{
    Context, DevicePixels, Div, FontWeight, KeyDownEvent, MouseButton, RenderImage, SharedString,
    SvgSize, div, img, prelude::*, px, rems, size,
};
use std::sync::{Arc, OnceLock};

static MARK: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();

pub(crate) fn about_mark_image(cx: &gpui::App) -> Option<Arc<RenderImage>> {
    MARK.get_or_init(|| {
        let renderer = cx.svg_renderer();
        let parsed = renderer
            .parse_svg(include_bytes!("../../../../packaging/baro.svg"))
            .ok()?;
        renderer
            .render_parsed(
                &parsed,
                SvgSize::ExactSize(size(DevicePixels(234), DevicePixels(234))),
            )
            .ok()
    })
    .clone()
}

fn comparison_lens_context_label(lens_label: &str) -> String {
    let trimmed = lens_label.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        String::from("Default lens")
    } else {
        format!("Active lens: {trimmed} · Comparison evaluated with Default thresholds")
    }
}

fn time(ms: u64) -> String {
    let seconds = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        ms % 1000
    )
}

/// Inspector session line from the shared attribution summary, so a workload without session
/// metadata reads as standalone rather than falling back to `"Process tree"`.
pub(super) fn inspector_attribution_text(
    selected: &StabilizedWorkload,
    snapshot: Option<&SystemSnapshot>,
) -> String {
    let processes = snapshot.map_or(&[][..], |snap| snap.processes.as_slice());
    format!(
        "Session · {}",
        attribute_workload(&selected.group, processes).summary()
    )
}

impl BaroGuiView {
    pub(super) fn show_information(&mut self, action: GuiAction, cx: &mut Context<Self>) {
        if self.manager.open || self.settings.open {
            return;
        }
        if self.is_offline_report_mode() && !matches!(action, GuiAction::About) {
            return;
        }
        self.close_palette_view();
        self.close_report_modal();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        self.prefs_ui.open = false;
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        self.state.apply_action(action);
        cx.notify();
    }

    pub(super) fn investigation_key(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = &self.state.panel else {
            return false;
        };
        let modifiers = &event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return true;
        }
        let key = event.keystroke.key.as_str();
        if matches!(panel, Panel::Example(_)) && matches!(key, "escape" | "enter") {
            self.state.apply_action(GuiAction::Guide);
        } else if matches!(panel, Panel::Guide) && key == "a" && !event.is_held {
            self.state.apply_action(GuiAction::About);
        } else if matches!(panel, Panel::Guide) && key == "e" && !event.is_held {
            self.state.show_example();
        } else if matches!(panel, Panel::Guide) && matches!(key, "x" | "p" | "c" | "v") {
            if let super::WorkspaceKeyOutcome::Action(action) =
                super::map_workspace_key(key, false, event.is_held)
            {
                self.state.dismiss_panel();
                let _ = self.apply_pending_lenses_if_ready();
                self.state.apply_action(action);
            }
        } else if key == "escape" {
            self.state.dismiss_panel();
            let _ = self.apply_pending_lenses_if_ready();
        } else if matches!(panel, Panel::Lenses { .. }) {
            let index = self.state.lens;
            let last = self.state.lenses.visible().count().saturating_sub(1);
            match key {
                "down" | "j" => self.state.set_lens(index.saturating_add(1).min(last)),
                "up" | "k" => self.state.set_lens(index.saturating_sub(1)),
                "enter" => {
                    self.state.keep_preview();
                    let _ = self.apply_pending_lenses_if_ready();
                }
                _ => {}
            }
        } else if matches!(panel, Panel::Hosts { .. }) {
            match key {
                "down" | "j" => {
                    self.state.step_host_picker(1);
                    if let Some(Panel::Hosts { selected, .. }) = self.state.panel {
                        self.host_picker_scroll.scroll_to_item(selected);
                    }
                }
                "up" | "k" => {
                    self.state.step_host_picker(-1);
                    if let Some(Panel::Hosts { selected, .. }) = self.state.panel {
                        self.host_picker_scroll.scroll_to_item(selected);
                    }
                }
                "enter" => {
                    self.state.keep_host_picker();
                    let _ = self.apply_pending_lenses_if_ready();
                }
                "d" if !event.is_held => {
                    if let Some(Panel::Hosts { selected, .. }) = self.state.panel {
                        self.open_diagnostics(selected, None, cx);
                        cx.stop_propagation();
                        return true;
                    }
                }
                _ => {}
            }
        } else if key == "enter" {
            self.state.dismiss_panel();
            let _ = self.apply_pending_lenses_if_ready();
        }
        cx.stop_propagation();
        cx.notify();
        true
    }

    pub(super) fn investigation_controls(
        &self,
        snapshot: Option<&baro_core::types::SystemSnapshot>,
        short_viewport: bool,
        pal: &GuiPalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .overflow_hidden()
            .when(short_viewport, |el| el.gap_1p5().h(rems(1.75)).py_0p5())
            .when(!short_viewport, |el| el.gap_2().py_1())
            .items_center()
            .px_3()
            .text_xs()
            .text_color(pal.text_secondary);
        let pinned = self.state.pinned_time();
        for (id, label, action) in [
            (
                "pin",
                if pinned.is_some() { "Unpin" } else { "Pin" },
                GuiAction::PinSample,
            ),
            ("compare", "Compare", GuiAction::CompareSample),
            ("investigate", "Investigate peak", GuiAction::ComparePeak),
            ("preview", "Lenses", GuiAction::PreviewLenses),
            ("start", "Getting started", GuiAction::Guide),
        ] {
            row = row.child(self.investigation_action_button(
                id,
                label,
                action,
                short_viewport,
                pal,
                cx,
            ));
        }
        let pin_label = pinned.map_or_else(
            || "No pinned sample".to_string(),
            |when| {
                if self.state.history().exact_index(when).is_some() {
                    format!("Pinned {} UTC", time(when))
                } else {
                    String::from("Pinned sample expired")
                }
            },
        );
        let (status_line, status_color) = self.investigation_status_line(snapshot, pal);
        if short_viewport {
            return row.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .overflow_hidden()
                    .text_color(pal.text_muted)
                    .child(
                        div()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(MONO_FONT)
                            .child(pin_label),
                    )
                    .child(
                        div()
                            .debug_selector(|| String::from("baro-auto-reason"))
                            .min_w(px(0.0))
                            .truncate()
                            .text_color(status_color)
                            .child(status_line),
                    ),
            );
        }
        div().flex_shrink_0().flex().flex_col().child(row).child(
            div()
                .h(rems(1.125))
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .text_xs()
                .text_color(pal.text_muted)
                .child(
                    div()
                        .w(rems(11.0))
                        .flex_shrink_0()
                        .truncate()
                        .font_family(MONO_FONT)
                        .child(pin_label),
                )
                .child(
                    div()
                        .debug_selector(|| String::from("baro-auto-reason"))
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(status_color)
                        .child(status_line),
                ),
        )
    }

    fn investigation_status_line(
        &self,
        snapshot: Option<&baro_core::types::SystemSnapshot>,
        pal: &GuiPalette,
    ) -> (String, gpui::Hsla) {
        if let Some(notice) = self.state.active_notice() {
            return (
                notice.into_owned(),
                pal.status_color(baro_core::types::HealthState::Pressured),
            );
        }
        (self.rendered_auto_reason(snapshot), pal.text_muted)
    }

    /// Returns the exact Auto explanation string rendered in the workspace status strip.
    #[must_use]
    pub fn rendered_auto_reason(
        &self,
        snapshot: Option<&baro_core::types::SystemSnapshot>,
    ) -> String {
        if self.state.lenses.label(self.state.lens) == "Auto" {
            if self.state.is_scrubbed() {
                snapshot.map_or_else(String::new, |snap| self.state.lenses.auto_reason(snap))
            } else {
                self.state
                    .lenses
                    .auto_reason_live_with_hold(self.state.history(), self.state.active_auto_hold())
            }
        } else {
            String::new()
        }
    }

    /// Returns the exact preview subtitle rendered for lens `idx` in the lens preview picker.
    #[must_use]
    pub fn rendered_lens_choice_preview(&self, idx: usize) -> Option<String> {
        let snap = self.state.active_view().snapshot;
        self.lens_choice_preview_for(idx, snap.as_deref())
    }

    fn lens_choice_preview_for(
        &self,
        idx: usize,
        snapshot: Option<&baro_core::types::SystemSnapshot>,
    ) -> Option<String> {
        let label = self.state.lenses.label(idx);
        let snap = snapshot?;
        let hold = (label == "Auto")
            .then(|| self.state.committed_auto_hold())
            .flatten();
        let ev = if self.state.is_scrubbed() {
            self.state.lenses.evaluate(idx, snap)
        } else {
            self.state
                .lenses
                .evaluate_live_with_hold(idx, self.state.history(), hold)
                .unwrap_or_else(|| self.state.lenses.evaluate(idx, snap))
        };
        let tracks = super::build_subsystem_rows(snap, &ev)
            .iter()
            .map(|t| format!("{} {}", t.label, t.primary))
            .collect::<Vec<_>>()
            .join("   ");
        Some(if label == "Auto" {
            if self.state.is_scrubbed() {
                self.state.lenses.auto_reason(snap)
            } else {
                self.state
                    .lenses
                    .auto_reason_live_with_hold(self.state.history(), hold)
            }
        } else if tracks.is_empty() {
            String::from("No matching readings")
        } else {
            format!("{} · {tracks}", ev.health.label())
        })
    }

    fn investigation_action_button(
        &self,
        id: &'static str,
        label: &'static str,
        action: GuiAction,
        short_viewport: bool,
        pal: &GuiPalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let hover = pal.bg_hover;
        div()
            .id(id)
            .debug_selector(move || format!("baro-action-{id}"))
            .role(gpui::Role::Button)
            .aria_label(label)
            .tab_index(0)
            .tab_stop(!self.modal_open())
            .focus_visible(|s| s.bg(pal.accent).text_color(pal.bg_canvas))
            .cursor_pointer()
            .px_2()
            .when(short_viewport, gpui::Styled::py_0p5)
            .when(!short_viewport, gpui::Styled::py_1)
            .when(id == "pin", |el| el.w(rems(3.25)).text_center())
            .flex_shrink_0()
            .whitespace_nowrap()
            .rounded_md()
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.apply_action(action);
                cx.notify();
            }))
            .child(label)
    }

    fn panel_header_copy(&self, panel: &Panel) -> (&'static str, String) {
        let active_lens = comparison_lens_context_label(&self.state.lens_label());
        match panel {
            Panel::Guide => (
                "Getting started",
                String::from("Right-click a trace to compare a moment, or choose a task below."),
            ),
            Panel::Example(_) => (
                "Example stall",
                String::from("Simulated training run · No changes to your history or pins"),
            ),
            Panel::About => ("About Baro", String::from("System and workload monitor")),
            Panel::Lenses { .. } => (
                "Preview lenses",
                String::from("Use ↑ and ↓ to preview. Enter keeps this view. Escape cancels."),
            ),
            Panel::Hosts { .. } => (
                "Switch host",
                String::from(
                    "Use ↑ and ↓ to choose a host. Enter keeps it. Press D to diagnose. Escape cancels.",
                ),
            ),
            Panel::Changes(report)
                if self.state.history().exact_index(report.before_ms).is_none() =>
            {
                (
                    "What changed?",
                    format!(
                        "Comparison in memory · {active_lens} · Pinned sample expired · Times in UTC"
                    ),
                )
            }
            Panel::Changes(_) if self.state.waiting_for_reading() => (
                "What changed?",
                format!(
                    "Stale readings · {active_lens} · Waiting for a fresh sample · Times in UTC"
                ),
            ),
            Panel::Changes(_) if self.source.is_demo() => (
                "What changed?",
                format!("Sample data · {active_lens} · Times in UTC"),
            ),
            Panel::Changes(_) => (
                "What changed?",
                format!("{active_lens} · Percentage point changes · Times in UTC"),
            ),
            Panel::Notice(_) => (
                "Compare samples",
                String::from("Press Escape to return to history."),
            ),
        }
    }

    pub(super) fn investigation_panel(
        &self,
        panel: &Panel,
        pal: &GuiPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title, hint) = self.panel_header_copy(panel);
        let body: gpui::AnyElement = if matches!(panel, Panel::Hosts { .. }) {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(self.host_choices(pal, cx))
                .child(scroll_overflow_indicator(
                    self.host_picker_scroll.clone(),
                    pal.bg_elevated,
                    pal,
                    "baro-host-picker-scroll-cue",
                ))
                .into_any_element()
        } else {
            div()
                .id("investigation-content")
                .overflow_y_scroll()
                .min_h_0()
                .child(match panel {
                    Panel::Guide => Self::guide(pal, cx),
                    Panel::Lenses { .. } => self.lens_choices(pal, cx),
                    Panel::Hosts { .. } => div(),
                    Panel::Changes(report) => Self::report(report, pal),
                    Panel::Example(report) => Self::report(report, pal).child(
                        div().text_color(pal.text_secondary).text_xs()
                            .child("Storage activity and wait time rose while GPU use fell. Check the busiest workload below the resource changes. Press Escape to return.")),
                    Panel::About => about(cx),
                    Panel::Notice(message) => div().text_sm().py_2().child(*message),
                })
                .into_any_element()
        };
        let footer = Self::investigation_footer(panel, pal, cx);
        div()
            .id("investigation")
            .absolute()
            .inset_0()
            .occlude()
            .bg(pal.backdrop_scrim)
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.state.dismiss_panel();
                    let _ = this.apply_pending_lenses_if_ready();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("investigation-sheet")
                    .role(gpui::Role::Dialog)
                    .aria_label(title)
                    .when(!matches!(panel, Panel::About), |el| {
                        el.aria_description(match panel {
                            Panel::Notice(message) => (*message).to_owned(),
                            _ => hint.clone(),
                        })
                    })
                    .when(
                        !matches!(panel, Panel::Lenses { .. } | Panel::Hosts { .. }),
                        gpui::StatefulInteractiveElement::aria_active_descendant,
                    )
                    .w_full()
                    .max_w(rems(32.375))
                    .max_h_full()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .bg(pal.bg_elevated)
                    .border_1()
                    .border_color(pal.border_strong)
                    .shadow_lg()
                    .text_color(pal.text_primary)
                    .p_5()
                    .rounded_xl()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(div().text_xs().text_color(pal.text_secondary).child(hint))
                    .child(body)
                    .child(footer),
            )
    }

    fn investigation_footer(panel: &Panel, pal: &GuiPalette, cx: &mut Context<Self>) -> Div {
        let close_label = match panel {
            Panel::Lenses { .. } | Panel::Hosts { .. } => "Cancel",
            Panel::Example(_) => "Back to guide",
            _ => "Done",
        };
        let mut footer = div().flex().items_center().justify_end().gap_3().text_sm();
        footer = footer.child(
            div()
                .id("close-investigation")
                .cursor_pointer()
                .text_color(pal.text_secondary)
                .role(gpui::Role::Button)
                .aria_label(close_label)
                .child(close_label)
                .on_click(cx.listener(|this, _, _, cx| {
                    if matches!(this.state.panel, Some(Panel::Example(_))) {
                        this.state.apply_action(GuiAction::Guide);
                    } else {
                        this.state.dismiss_panel();
                        let _ = this.apply_pending_lenses_if_ready();
                    }
                    cx.notify();
                })),
        );
        if matches!(panel, Panel::Lenses { .. }) {
            footer = footer.child(
                div()
                    .id("apply-preview")
                    .role(gpui::Role::Button)
                    .aria_label("Use lens")
                    .cursor_pointer()
                    .text_color(pal.accent_text)
                    .child("Use lens")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.keep_preview();
                        let _ = this.apply_pending_lenses_if_ready();
                        cx.notify();
                    })),
            );
        } else if matches!(panel, Panel::Hosts { .. }) {
            footer = footer
                .child(
                    div()
                        .id("diagnose-host-choice")
                        .debug_selector(|| String::from("baro-host-picker-diagnose"))
                        .role(gpui::Role::Button)
                        .aria_label("Diagnose selected host")
                        .cursor_pointer()
                        .text_color(pal.text_secondary)
                        .child("Diagnose")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(Panel::Hosts { selected, .. }) = this.state.panel {
                                this.open_diagnostics(selected, None, cx);
                            }
                        })),
                )
                .child(
                    div()
                        .id("apply-host-choice")
                        .role(gpui::Role::Button)
                        .aria_label("Use host")
                        .cursor_pointer()
                        .text_color(pal.accent_text)
                        .child("Use host")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.keep_host_picker();
                            let _ = this.apply_pending_lenses_if_ready();
                            cx.notify();
                        })),
                );
        }
        footer
    }
    fn guide(pal: &GuiPalette, cx: &mut Context<Self>) -> Div {
        let mut body = div().flex().flex_col().gap_2().text_sm();
        body = body.child(
            div()
                .id("show-example")
                .role(gpui::Role::Button)
                .aria_label("Show an example stall")
                .aria_keyshortcuts("E")
                .rounded_md()
                .bg(pal.accent_soft)
                .text_color(pal.accent_text)
                .px_2()
                .py_2()
                .cursor_pointer()
                .child("E    Show an example stall")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.show_example();
                    cx.notify();
                })),
        );
        for (key, caption, action) in [
            (
                "X",
                "Investigate peak pressure against a representative earlier reading",
                GuiAction::ComparePeak,
            ),
            (
                "P",
                "Pin a baseline, then drag to a later point or use →",
                GuiAction::PinSample,
            ),
            (
                "C",
                "Compare with the pin or a representative earlier reading",
                GuiAction::CompareSample,
            ),
            (
                "V",
                "Preview lenses and use U to undo a selection",
                GuiAction::PreviewLenses,
            ),
            ("A", "About Baro", GuiAction::About),
        ] {
            let hover = pal.bg_hover;
            body = body.child(
                div()
                    .id(caption)
                    .role(gpui::Role::Button)
                    .aria_label(caption)
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_2()
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(div().w(rems(1.375)).text_color(pal.accent_text).child(key))
                    .child(caption)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.dismiss_panel();
                        let _ = this.apply_pending_lenses_if_ready();
                        this.state.apply_action(action);
                        cx.notify();
                    })),
            );
        }
        body=body.child(div().text_xs().text_color(pal.text_secondary).child("Space pauses or resumes. Enter inspects a workload. Use Cmd/Ctrl+K to search commands or Cmd/Ctrl+, for local daemon settings. A dash means no reading. Check sensor access or reconnect the host in Manage."));
        body
    }
    fn lens_choices(&self, pal: &GuiPalette, cx: &mut Context<Self>) -> Div {
        let mut body = div().flex().flex_col().gap_2().text_sm();
        let snap = self.state.active_view().snapshot;
        for (idx, label) in self.state.lenses.visible().enumerate() {
            let selected = self.state.lens == idx;
            let hover = pal.bg_hover;
            let preview = self.lens_choice_preview_for(idx, snap.as_deref());
            body = body.child(
                div()
                    .id(("try-lens", idx))
                    .debug_selector(move || format!("baro-lens-choice-{idx}"))
                    .role(gpui::Role::RadioButton)
                    .aria_label(label.to_owned())
                    .aria_toggled(selected.into())
                    .when_some(
                        preview.clone(),
                        gpui::StatefulInteractiveElement::aria_description,
                    )
                    .when(
                        selected,
                        gpui::StatefulInteractiveElement::aria_active_descendant,
                    )
                    .flex()
                    .flex_col()
                    .py_2()
                    .px_3()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |s| {
                        s.bg(pal.accent_soft).text_color(pal.accent_text)
                    })
                    .hover(move |s| s.bg(hover))
                    .child(SharedString::from(label.to_owned()))
                    .when_some(preview, |row, info| {
                        row.child(div().text_xs().text_color(pal.text_secondary).child(info))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.set_lens(idx);
                        cx.notify();
                    })),
            );
        }
        body
    }
    fn host_choices(&self, pal: &GuiPalette, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let mut body = div()
            .id("host-picker-scroll")
            .debug_selector(|| String::from("baro-host-picker-scroll"))
            .track_scroll(&self.host_picker_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .pr_2()
            .flex()
            .flex_col()
            .gap_2()
            .text_sm();
        let selected_idx = match self.state.panel {
            Some(Panel::Hosts { selected, .. }) => selected,
            _ => self.state.active_host_index(),
        };
        for peer in self.state.peer_summaries() {
            let idx = peer.host_idx;
            let selected = idx == selected_idx;
            let hover = pal.bg_hover;
            let status_text =
                format_peer_status_with_transport(&peer.status, peer.primary_transport);
            let watts_text = if peer.power_label.is_empty() {
                String::from("--")
            } else {
                peer.power_label.clone()
            };
            let desc = format!("{} · {status_text} · {watts_text}", peer.health.label());
            body = body.child(
                div()
                    .id(("try-host", idx))
                    .debug_selector(move || format!("baro-host-choice-{idx}"))
                    .role(gpui::Role::RadioButton)
                    .aria_label(peer.label.as_str().to_owned())
                    .aria_toggled(selected.into())
                    .aria_description(desc)
                    .when(
                        selected,
                        gpui::StatefulInteractiveElement::aria_active_descendant,
                    )
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .py_2()
                    .px_3()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |s| {
                        s.bg(pal.accent_soft).text_color(pal.accent_text)
                    })
                    .hover(move |s| s.bg(hover))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w(px(0.0))
                            .child(dot_badge(pal.status_color(peer.health)))
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(SharedString::from(peer.label.as_str().to_owned())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(pal.text_secondary)
                                    .truncate()
                                    .child(status_text),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(MONO_FONT)
                            .font_features(tabular_features())
                            .text_xs()
                            .text_color(pal.text_secondary)
                            .child(watts_text),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.commit_host_picker(idx);
                        let _ = this.apply_pending_lenses_if_ready();
                        cx.notify();
                    })),
            );
        }
        body
    }

    fn report(report: &baro_core::comparison::Comparison, pal: &GuiPalette) -> Div {
        let changes = report.workloads.len().min(12);
        let lines = report.lines(changes);
        let mut body = div().flex().flex_col().gap_2().text_sm().child(
            div()
                .id("changes-summary")
                .role(gpui::Role::Group)
                .aria_label(lines.join(". "))
                .flex()
                .justify_between()
                .font_weight(FontWeight::SEMIBOLD)
                .child(report.host.as_str().to_owned())
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .font_weight(FontWeight::NORMAL)
                        .child(format!(
                            "{} → {}  ·  {:.3} s",
                            time(report.before_ms),
                            time(report.after_ms),
                            (report.after_ms - report.before_ms) as f64 / 1000.0
                        )),
                ),
        );

        if let Some(period) = report.baseline_period {
            body = body.child(
                div()
                    .text_color(pal.text_secondary)
                    .text_xs()
                    .font_family(MONO_FONT)
                    .child(format!(
                        "Baseline period {} → {} UTC",
                        time(period.first_ms),
                        time(period.last_ms)
                    )),
            );
        }
        let first_workload = lines.len().saturating_sub(changes);
        for (index, line) in lines.into_iter().enumerate().skip(1) {
            if index == first_workload {
                body = body.child(
                    div()
                        .border_t_1()
                        .border_color(pal.border_hairline)
                        .pt_2()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!(
                            "Workload changes · {changes} of {}",
                            report.workloads.len()
                        )),
                );
            }
            body = body.child(
                div()
                    .text_sm()
                    .font_features(tabular_features())
                    .when(index == 1, |row| {
                        row.font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.status_color(report.after_health))
                    })
                    .when(index > 1, |row| row.font_family(MONO_FONT))
                    .child(line),
            );
        }
        body
    }
}

fn about(cx: &gpui::App) -> Div {
    let version = format!(
        "Version {} · {} · {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    div()
        .flex()
        .flex_col()
        .gap_2()
        .text_sm()
        .items_center()
        .py_4()
        .when_some(about_mark_image(cx), |el, mark| {
            el.child(
                img(mark)
                    .debug_selector(|| String::from("baro-about-mark"))
                    .size(px(78.0)),
            )
        })
        .child(
            div()
                .id("about-version")
                .role(gpui::Role::Label)
                .aria_value(version.clone())
                .child(version),
        )
        .child(env!("CARGO_PKG_REPOSITORY"))
        .child(
            div()
                .text_xs()
                .child("Geist Sans & Paper Mono · SIL Open Font License 1.1"),
        )
}
