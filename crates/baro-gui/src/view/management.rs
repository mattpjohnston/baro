use std::time::{Duration, Instant};

use gpui::{
    Context, Div, FontWeight, KeyDownEvent, MouseButton, Role, Stateful, div, prelude::*, px,
};

use super::{BaroGuiView, GuiPalette};
use crate::manage::{self, AcceptInviteField, HostField, LensField, ManageJob, ManageTab};

#[derive(Debug, Clone, Copy)]
enum Command {
    Tab,
    Select(usize),
    Move(bool),
    Reorder(bool),
    New,
    Edit,
    Hide,
    Remove,
    Restore,
    Target,
    Prefer,
    Lens(LensField),
    Host(HostField),
    Metric(baro_core::profiles::Metric),
    Probe,
    HostSettings,
    Preview,
    Save,
    Cancel,
    PairOpenPanel,
    PairRefresh,
    PairMove(bool),
    PairToggleScope,
    PairOpenWindow,
    PairStartAccept,
    PairAcceptField(AcceptInviteField),
    PairSubmitAccept,
    PairConfirmSas(usize),
    PairConfirmSelected,
    PairReject(usize),
    PairRejectSelected,
    PairRevokeGrant(usize),
    PairRevokeSelected,
}

impl BaroGuiView {
    pub(super) fn open_manager(&mut self, cx: &mut Context<Self>) {
        if self.settings.open || self.manager.open {
            return;
        }
        self.close_palette_view();
        self.close_report_modal();
        self.state.dismiss_panel();
        self.prefs_ui.open = false;
        self.manager.open();
        self.manager.prefer_host = Some("local".to_owned());
        self.load_manager(cx);
    }

    fn load_manager(&mut self, cx: &mut Context<Self>) {
        self.manager.busy = true;
        let load = cx.background_spawn(async { manage::load_all() });
        cx.spawn(async move |this, cx| {
            let (lenses, hosts) = load.await;
            let _ = this.update(cx, |view, cx| {
                view.manager.busy = false;
                view.manager.apply_loaded(lenses, hosts);
                view.sync_lens_book();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn sync_lens_book(&mut self) {
        if self.manager.error.is_none() && self.manager.lenses != self.state.lenses {
            self.state.replace_lenses(self.manager.lenses.clone());
        }
    }

    pub(super) fn refresh_lenses(&mut self, cx: &mut Context<Self>) {
        if self.refreshing_lenses
            || self.manager.open
            || self.state.panel.is_some()
            || self.last_preferences_check.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        self.last_preferences_check = Instant::now();
        self.refreshing_lenses = true;
        let task = cx.background_spawn(async { barod::client::load_lenses() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.refreshing_lenses = false;
                if !view.manager.open
                    && view.state.panel.is_none()
                    && let Ok(book) = result
                    && book != view.state.lenses
                {
                    view.state.replace_lenses(book);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn run_management(job: ManageJob, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move { manage::run_job(job) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.manager.finish(result);
                view.sync_lens_book();
                if view.manager.take_reload() {
                    view.load_manager(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn manage(&mut self, action: Command, cx: &mut Context<Self>) {
        let m = &mut self.manager;
        if m.busy {
            return;
        }
        match action {
            Command::Cancel => m.cancel(),
            Command::Save => {
                if let Some(job) = m.confirm() {
                    Self::run_management(job, cx);
                }
            }
            Command::Probe => {
                if let Some(job) = m.probe() {
                    Self::run_management(job, cx);
                }
            }
            Command::HostSettings => {
                if let Some(host) = m.hosts.list().get(m.selected).cloned() {
                    let label = host.label.as_str().to_owned();
                    let endpoints = host.endpoints;
                    m.close();
                    self.open_settings_for_endpoints(&label, &endpoints, cx);
                }
            }
            Command::Tab => m.switch_tab(),
            Command::Select(i) => m.select(i),
            Command::Move(down) => m.move_selection(down),
            Command::Reorder(down) => m.reorder(down),
            Command::New => match m.tab {
                ManageTab::Lenses => m.new_lens(),
                ManageTab::Hosts => m.add_host(),
            },
            Command::Edit => m.edit_selected(),
            Command::Hide => m.toggle_hidden(),
            Command::Remove => match m.tab {
                ManageTab::Lenses => m.delete_or_restore(false),
                ManageTab::Hosts => m.remove_host(),
            },
            Command::Restore => m.delete_or_restore(true),
            Command::Target => {
                let mut hosts = vec![String::from("local")];
                hosts.extend(
                    self.state
                        .peer_summaries()
                        .iter()
                        .map(|p| p.label.as_str().to_owned())
                        .filter(|s| s != "local"),
                );
                m.cycle_prefer_host(&hosts);
            }
            Command::Prefer => m.prefer_for_host(),
            Command::Lens(field) => {
                m.focus_lens_field(field);
                if !field.is_text() && field != LensField::Metrics {
                    m.cycle_field(true);
                }
            }
            Command::Metric(metric) => {
                m.focus_lens_field(LensField::Metrics);
                m.toggle_metric(Some(metric));
            }
            Command::Host(field) => m.focus_host_field(field),
            Command::Preview => m.submit_draft(),
            other => self.manage_pair(other, cx),
        }
        cx.notify();
    }

    fn manage_pair(&mut self, action: Command, cx: &mut Context<Self>) {
        let m = &mut self.manager;
        let maybe_job = match action {
            Command::PairOpenPanel => m.open_pair_panel(),
            Command::PairRefresh => m.refresh_pair(),
            Command::PairMove(down) => {
                m.move_pair_selection(down);
                None
            }
            Command::PairToggleScope => {
                m.toggle_pair_open_scope();
                None
            }
            Command::PairOpenWindow => m.open_pairing_window(),
            Command::PairStartAccept => {
                m.start_accept_invite();
                None
            }
            Command::PairAcceptField(field) => {
                m.focus_accept_field(field);
                None
            }
            Command::PairSubmitAccept => m.submit_accept_invite(),
            Command::PairConfirmSas(idx) => m.confirm_pending_sas(idx),
            Command::PairConfirmSelected => m.confirm_selected_pending_sas(),
            Command::PairReject(idx) => m.reject_pending(idx),
            Command::PairRejectSelected => m.reject_selected_pending(),
            Command::PairRevokeGrant(idx) => {
                m.stage_revoke_grant(idx);
                None
            }
            Command::PairRevokeSelected => {
                m.stage_revoke_selected_grant();
                None
            }
            _ => None,
        };
        if let Some(job) = maybe_job {
            Self::run_management(job, cx);
        }
    }

    pub(super) fn manage_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        let m = &mut self.manager;
        if m.busy || (ev.is_held && matches!(key, "enter" | "escape")) {
            return;
        }
        let modified = ks.modifiers.control || ks.modifiers.platform;
        if key == "escape" {
            self.manage(Command::Cancel, cx);
            return;
        }
        if m.staged.is_some() {
            if key == "enter" {
                self.manage(Command::Save, cx);
            }
            return;
        }
        if m.editing() {
            self.manage_editing_key(ks, modified, cx);
            return;
        }
        if modified {
            return;
        }
        if m.pair.open {
            let action = match key {
                "up" | "k" => Command::PairMove(false),
                "down" | "j" => Command::PairMove(true),
                "t" => Command::PairToggleScope,
                "o" => Command::PairOpenWindow,
                "i" => Command::PairStartAccept,
                "c" | "enter" => Command::PairConfirmSelected,
                "x" => Command::PairRejectSelected,
                "d" | "delete" | "backspace" => Command::PairRevokeSelected,
                "r" => Command::PairRefresh,
                _ => return,
            };
            self.manage(action, cx);
            return;
        }
        let lens = m.tab == ManageTab::Lenses;
        let action = match key {
            "tab" => Command::Tab,
            "up" | "down" if ks.modifiers.alt && lens => Command::Reorder(key == "down"),
            "up" | "down" => Command::Move(key == "down"),
            "n" if lens => Command::New,
            "a" if !lens => Command::New,
            "e" | "enter" => Command::Edit,
            "h" if lens => Command::Hide,
            "d" => Command::Remove,
            "r" if lens => Command::Restore,
            "p" if !lens => Command::Probe,
            "c" if !lens => Command::HostSettings,
            "g" if !lens => Command::PairOpenPanel,
            "p" if ks.modifiers.shift => Command::Target,
            "p" => Command::Prefer,
            _ => return,
        };
        self.manage(action, cx);
    }

    fn manage_editing_key(&mut self, ks: &gpui::Keystroke, modified: bool, cx: &mut Context<Self>) {
        let key = ks.key.as_str();
        let m = &mut self.manager;
        match key {
            "tab" => m.focus_next(!ks.modifiers.shift),
            "enter" => {
                if m.pair.accept_draft.is_some() {
                    self.manage(Command::PairSubmitAccept, cx);
                    return;
                }
                m.submit_draft();
            }
            "backspace" => {
                m.backspace();
            }
            "left" | "right" => m.cycle_field(key == "right"),
            "u" if modified => {
                m.clear_field();
            }
            "v" if modified => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    m.type_text(&text);
                }
            }
            "p" if modified => {
                self.manage(Command::Probe, cx);
                return;
            }
            "space"
                if m.lens_draft
                    .as_ref()
                    .is_some_and(|d| d.field == LensField::Metrics) =>
            {
                m.toggle_metric(None);
            }
            _ if !modified && !ks.modifiers.alt => {
                if key == "space" {
                    m.type_text(" ");
                } else if let Some(text) = ks
                    .key_char
                    .as_deref()
                    .or_else(|| (key.chars().count() == 1).then_some(key))
                {
                    m.type_text(text);
                }
            }
            _ => {}
        }
        cx.notify();
    }
}

impl BaroGuiView {
    fn lens_fields(
        &self,
        mut content: Stateful<Div>,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> Stateful<Div> {
        let m = &self.manager;
        if let Some(d) = &m.lens_draft {
            for field in LensField::ALL {
                let focused = field == d.field;
                let mut row = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .gap_2()
                    .child(div().text_color(pal.text_secondary).child(field.label()));
                if field == LensField::Metrics {
                    let mut choices = div().flex().flex_wrap().gap_1();
                    for (i, metric) in manage::METRICS.into_iter().enumerate() {
                        let text = manage::metric_label(metric);
                        let selected = d.profile.metrics.contains(&metric);
                        let cursor = if focused && i == d.metric_cursor {
                            "› "
                        } else {
                            ""
                        };
                        choices = choices.child(control(
                            format!("{cursor}{text}"),
                            selected,
                            Command::Metric(metric),
                        ));
                    }
                    row = row.child(choices);
                } else {
                    let suffix = if !field.is_text() {
                        "  ›"
                    } else if focused {
                        "│"
                    } else {
                        ""
                    };
                    let value = d.value(field);
                    let value = if value.is_empty() { "None" } else { &value };
                    row = row.child(
                        control(format!("{value}{suffix}"), focused, Command::Lens(field))
                            .aria_label(field.label())
                            .aria_value(value.to_owned())
                            .aria_description(value.to_owned())
                            .when(
                                focused,
                                gpui::StatefulInteractiveElement::aria_active_descendant,
                            )
                            .when(field.is_text(), |el| el.role(Role::TextInput)),
                    );
                }
                content = content.child(row);
            }
            if let Some(Ok(book)) = m.lens_preview()
                && let Some(sample) = self.state.active_view().snapshot
                && let Some(idx) = book.visible().position(|name| name == d.profile.name)
            {
                let preview = book.evaluate(idx, sample);
                let readings = super::build_subsystem_rows(sample, &preview)
                    .iter()
                    .map(|r| format!("{} {}", r.label, r.primary))
                    .collect::<Vec<_>>()
                    .join("   ");
                content = content.child(
                    div()
                        .py_2()
                        .text_color(pal.text_secondary)
                        .child(format!("Preview   {readings}")),
                );
            }
        }
        content
    }
    fn management_list(
        &self,
        mut content: Stateful<Div>,
        mut footer: Div,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> (Stateful<Div>, Div) {
        let m = &self.manager;
        let lenses = m.tab == ManageTab::Lenses;
        let mut actions = Vec::new();
        if lenses {
            let rows = m.lens_rows();
            for (i, r) in rows.iter().enumerate() {
                let detail = if r.restorable {
                    "Removed preset".into()
                } else if r.hidden {
                    "Hidden".into()
                } else {
                    r.preferred_by.join(", ")
                };
                content = content.child(control(
                    format!("{}    {detail}", r.name),
                    m.selected == i,
                    Command::Select(i),
                ));
            }
            actions.push(("New", Command::New));
            if let Some(row) = rows.get(m.selected) {
                if row.restorable {
                    actions.push(("Restore", Command::Restore));
                } else {
                    if row.name != "Default" && row.name != "Auto" {
                        actions.extend([
                            ("Edit", Command::Edit),
                            ("Move up", Command::Reorder(false)),
                            ("Move down", Command::Reorder(true)),
                            ("Delete", Command::Remove),
                        ]);
                    }
                    if row.name != "Default" {
                        actions.push((if row.hidden { "Show" } else { "Hide" }, Command::Hide));
                    }
                    if !row.hidden {
                        footer = footer
                            .child(control(
                                format!(
                                    "Host   {}  ›",
                                    m.prefer_host.as_deref().unwrap_or("local")
                                ),
                                false,
                                Command::Target,
                            ))
                            .child(control("Set preferred".into(), false, Command::Prefer));
                    }
                }
            }
        } else {
            actions.push(("Add host", Command::New));
            actions.push(("Pair & access grants", Command::PairOpenPanel));
            if m.hosts.list().is_empty() {
                content =
                    content.child("Add a host to save its connection details on this device.");
            } else {
                actions.extend([
                    ("Edit", Command::Edit),
                    ("Daemon settings", Command::HostSettings),
                    ("Test connection", Command::Probe),
                    ("Remove", Command::Remove),
                ]);
            }
            for (i, h) in m.hosts.list().iter().enumerate() {
                let endpoints = h
                    .endpoints
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                content = content.child(control(
                    format!("{}    {endpoints}", h.label.as_str()),
                    m.selected == i,
                    Command::Select(i),
                ));
            }
        }
        for (name, action) in actions {
            footer = footer.child(control(name.to_owned(), false, action));
        }
        (content, footer)
    }
    fn host_fields(
        &self,
        mut content: Stateful<Div>,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> Stateful<Div> {
        let m = &self.manager;
        if let Some(d) = &m.host_draft {
            for (field, text) in [
                (HostField::Label, &d.label),
                (HostField::Endpoints, &d.endpoints),
                (HostField::Icon, &d.icon),
            ] {
                let focused = d.field == field;
                let suffix = if focused { "│" } else { "" };
                content = content.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .py_1()
                        .child(div().text_color(pal.text_secondary).child(field.label()))
                        .child(
                            control(
                                format!(
                                    "{}{suffix}",
                                    if text.is_empty() {
                                        "Click to enter"
                                    } else {
                                        text
                                    }
                                ),
                                focused,
                                Command::Host(field),
                            )
                            .role(Role::TextInput)
                            .aria_label(field.label())
                            .aria_value(text.to_owned())
                            .aria_description(text.to_owned())
                            .when(
                                focused,
                                gpui::StatefulInteractiveElement::aria_active_descendant,
                            ),
                        ),
                );
            }
            content = content.child(
                "Separate endpoints with commas. Saving updates this device’s registry and keeps the current connection.",
            );
        }
        content
    }

    fn pair_accept_fields(
        &self,
        mut content: Stateful<Div>,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> Stateful<Div> {
        if let Some(d) = &self.manager.pair.accept_draft {
            for (field, text) in [
                (AcceptInviteField::Invite, &d.invite),
                (AcceptInviteField::Label, &d.label),
                (AcceptInviteField::DirectAddr, &d.direct_addr),
                (AcceptInviteField::SaveHost, &d.save_host),
            ] {
                let focused = d.field == field;
                let suffix = if focused { "│" } else { "" };
                content = content.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .py_1()
                        .child(div().text_color(pal.text_secondary).child(field.label()))
                        .child(
                            control(
                                format!(
                                    "{}{suffix}",
                                    if text.is_empty() {
                                        field.placeholder()
                                    } else {
                                        text
                                    }
                                ),
                                focused,
                                Command::PairAcceptField(field),
                            )
                            .role(Role::TextInput)
                            .aria_label(field.label())
                            .aria_value(text.to_owned())
                            .aria_description(text.to_owned())
                            .when(
                                focused,
                                gpui::StatefulInteractiveElement::aria_active_descendant,
                            ),
                        ),
                );
            }
        }
        content
    }

    fn pair_panel_content(
        &self,
        mut content: Stateful<Div>,
        mut footer: Div,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> (Stateful<Div>, Div) {
        let pair = &self.manager.pair;
        if let Some(st) = &pair.status {
            content = Self::pair_status_section(content, pair, st, pal);
            content = Self::pair_pending_and_grants(content, pair, st, pal, control);
        } else {
            content = content.child("Checking local pairing helper and policy…");
        }
        if pair.actions_allowed() {
            footer = footer
                .child(control(
                    format!("Scope: {} (T)", pair.open_scope.label()),
                    false,
                    Command::PairToggleScope,
                ))
                .child(control(
                    "Open pairing".into(),
                    true,
                    Command::PairOpenWindow,
                ))
                .child(control(
                    "Accept invite…".into(),
                    false,
                    Command::PairStartAccept,
                ));
        }
        footer = footer
            .child(control("Refresh".into(), false, Command::PairRefresh))
            .child(control("Back to hosts".into(), false, Command::Cancel));
        (content, footer)
    }

    fn pair_status_section(
        mut content: Stateful<Div>,
        pair: &manage::PairPanel,
        st: &barod::pairing::PairingStatus,
        pal: &GuiPalette,
    ) -> Stateful<Div> {
        let (status_text, status_color) = match &st.availability {
            barod::pairing::PairAvailability::Idle => (
                String::from("Helper idle · zero outbound connections"),
                pal.text_primary,
            ),
            barod::pairing::PairAvailability::Online => (
                String::from("Helper online · post-quantum X25519MLKEM768"),
                pal.status_color(baro_core::types::HealthState::Healthy),
            ),
            barod::pairing::PairAvailability::NotSupported { reason } => (
                format!("Not supported · {reason}"),
                pal.status_color(baro_core::types::HealthState::Pressured),
            ),
            barod::pairing::PairAvailability::PolicyDisabled { reason } => (
                format!("Disabled by device policy · {reason}"),
                pal.status_color(baro_core::types::HealthState::Stalled),
            ),
        };
        content = content.child(div().text_color(status_color).child(status_text));
        if let Some(ref eid) = st.endpoint_id {
            content = content.child(
                div()
                    .text_color(pal.text_secondary)
                    .child(format!("Device ID   {}", eid.as_str())),
            );
        }
        if pair.actions_allowed() {
            content = content.child(div().text_color(pal.text_secondary).child(format!(
                "Invite scope   {} (press T to toggle)",
                pair.open_scope.label()
            )));
        }
        if let Some(ref opened) = pair.opened
            && let Some(ref invite) = opened.session.invite_token
        {
            let mut invite_box = div()
                .border_t_1()
                .border_color(pal.border_hairline)
                .pt_2()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_color(pal.accent_text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!(
                            "Open pairing invite ({})",
                            opened.session.scope.label()
                        )),
                )
                .child(div().text_color(pal.text_primary).child(invite.clone()));
            if !opened.direct_addrs.is_empty() {
                invite_box = invite_box.child(
                    div()
                        .text_color(pal.text_secondary)
                        .child(format!("Direct addrs   {}", opened.direct_addrs.join(", "))),
                );
            }
            content = content.child(invite_box);
        }
        if let Some(ref acc) = pair.last_accepted {
            let decision = match acc.approved {
                Some(true) => "Approved",
                Some(false) => "Rejected",
                None => "Awaiting local host confirmation",
            };
            content = content.child(div().text_color(pal.accent_text).child(format!(
                "Joined {} ({}) · SAS {} · {decision}",
                acc.host_endpoint_id.short_id(),
                acc.host_endpoint_id.as_str(),
                acc.sas_code.formatted()
            )));
        }
        content
    }

    fn pair_pending_and_grants(
        mut content: Stateful<Div>,
        pair: &manage::PairPanel,
        st: &barod::pairing::PairingStatus,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> Stateful<Div> {
        if !st.pending_sessions.is_empty() {
            content = content.child(
                div()
                    .border_t_1()
                    .border_color(pal.border_hairline)
                    .pt_2()
                    .text_color(pal.text_secondary)
                    .child("Pending pairing requests"),
            );
            for (idx, pending) in st.pending_sessions.iter().enumerate() {
                let selected = pair.selected_pending_index() == Some(idx);
                let peer = pending.peer_id.as_ref().map_or(
                    "Waiting for peer",
                    baro_core::pairing::EndpointIdHex::short_id,
                );
                let lbl = pending.peer_label.as_deref().unwrap_or("unnamed device");
                let sas = pending.sas_code.as_ref().map_or_else(
                    || String::from("SAS pending"),
                    |code| format!("SAS {}", code.formatted()),
                );
                let mut btns = div().flex().items_center().gap_1();
                if pending.sas_code.is_some() && pending.peer_id.is_some() {
                    btns = btns.child(
                        control("Confirm SAS".into(), true, Command::PairConfirmSas(idx))
                            .tab_index(0),
                    );
                }
                btns = btns
                    .child(control("Reject".into(), false, Command::PairReject(idx)).tab_index(0));
                content = content.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_1()
                        .rounded_sm()
                        .when(selected, |el| el.bg(pal.accent_soft))
                        .child(div().child(format!(
                            "{peer} ({lbl}) · {sas} · {}",
                            pending.scope.short_label()
                        )))
                        .child(btns),
                );
            }
        }
        content = content.child(
            div()
                .border_t_1()
                .border_color(pal.border_hairline)
                .pt_2()
                .text_color(pal.text_secondary)
                .child("Access grants"),
        );
        if st.grants.is_empty() {
            return content.child(
                div()
                    .text_color(pal.text_secondary)
                    .child("No active paired access grants on this machine."),
            );
        }
        for (idx, grant) in st.grants.iter().enumerate() {
            let selected = pair.selected_grant_index() == Some(idx);
            let lbl = grant.label.as_deref().unwrap_or("unnamed peer");
            let verified = grant
                .verified_host_id
                .as_ref()
                .map_or("", baro_core::types::HostId::as_str);
            let id_detail = if verified.is_empty() || verified == lbl {
                format!("{} ({lbl})", grant.peer_id.short_id())
            } else {
                format!("{} ({lbl} · {verified})", grant.peer_id.short_id())
            };
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_1()
                    .rounded_sm()
                    .when(selected, |el| el.bg(pal.accent_soft))
                    .child(div().child(format!("{id_detail} · {}", grant.scope.label())))
                    .child(
                        control("Revoke".into(), false, Command::PairRevokeGrant(idx)).tab_index(0),
                    ),
            );
        }
        content
    }

    fn management_control(
        pal: &GuiPalette,
        cx: &Context<Self>,
        label: String,
        active: bool,
        action: Command,
    ) -> Stateful<Div> {
        let id = gpui::SharedString::from(label);
        div()
            .id(gpui::SharedString::from(format!("management-{action:?}")))
            .debug_selector(move || format!("management-{action:?}"))
            .role(Role::Button)
            .aria_label(id.clone())
            .when(
                active && matches!(action, Command::Select(_)),
                gpui::StatefulInteractiveElement::aria_active_descendant,
            )
            .when(
                matches!(action, Command::Select(_) | Command::Metric(_)),
                |el| el.aria_selected(active),
            )
            .py_1()
            .px_2()
            .rounded_md()
            .cursor_pointer()
            .text_color(if active {
                pal.accent_text
            } else {
                pal.text_primary
            })
            .when(active, |s| s.bg(pal.accent_soft))
            .hover(|s| s.bg(pal.bg_hover))
            .child(id)
            .on_click(cx.listener(move |this, _, _, cx| this.manage(action, cx)))
    }

    fn management_editing_content(
        &self,
        mut content: Stateful<Div>,
        mut footer: Div,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> (Stateful<Div>, Div) {
        let m = &self.manager;
        if m.pair.accept_draft.is_some() {
            content = self.pair_accept_fields(content, pal, control);
            footer = footer
                .child(control("Back".into(), false, Command::Cancel))
                .child(control("Join host".into(), true, Command::PairSubmitAccept));
        } else if m.host_draft.is_some() {
            content = self.host_fields(content, pal, control);
            footer = footer
                .child(control("Test connection".into(), false, Command::Probe))
                .child(control("Discard".into(), false, Command::Cancel))
                .child(control("Review".into(), true, Command::Preview));
        } else {
            content = self.lens_fields(content, pal, control);
            footer = footer
                .child(control("Discard".into(), false, Command::Cancel))
                .child(control("Review".into(), true, Command::Preview));
        }
        (content, footer)
    }

    pub(super) fn management_sheet(
        &self,
        pal: &GuiPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let m = &self.manager;
        let control = |label: String, active: bool, action: Command| {
            Self::management_control(pal, cx, label, active, action)
        };
        let title = m.focus_label();
        let mut content = div()
            .id("editor-rows")
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        let mut footer = div().flex().flex_wrap().items_center().gap_1();
        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title.clone()));
        if m.busy {
            content = content.child("Working…");
        } else if let Some(staged) = &m.staged {
            content = content.child(div().py_3().text_sm().child(staged.summary().to_owned()));
            footer = footer
                .child(control("Cancel".into(), false, Command::Cancel))
                .child(control("Confirm".into(), true, Command::Save));
        } else if m.editing() {
            (content, footer) = self.management_editing_content(content, footer, pal, &control);
        } else if m.pair.open {
            (content, footer) = self.pair_panel_content(content, footer, pal, &control);
        } else {
            let lenses = m.tab == ManageTab::Lenses;
            header = header.child(control(
                if lenses {
                    "Manage hosts".into()
                } else {
                    "Manage lenses".into()
                },
                false,
                Command::Tab,
            ));
            (content, footer) = self.management_list(content, footer, &control);
            footer = footer.child(control("Done".into(), true, Command::Cancel));
        }
        let card = div()
            .id("management-sheet")
            .role(Role::Dialog)
            .aria_label(title)
            .debug_selector(|| "baro-management".into())
            .max_w(px(610.))
            .w_full()
            .max_h_full()
            .bg(pal.bg_elevated)
            .text_color(pal.text_primary)
            .text_xs()
            .p_5()
            .shadow_lg()
            .rounded_xl()
            .flex()
            .flex_col()
            .gap_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(content)
            .when_some(m.error.as_ref().or(m.notice.as_ref()), |el, notice| {
                el.child(
                    div()
                        .text_color(if m.error.is_some() {
                            pal.status_color(baro_core::types::HealthState::Stalled)
                        } else {
                            pal.text_secondary
                        })
                        .child(notice.clone()),
                )
            })
            .child(footer)
            .child(div().text_color(pal.text_secondary).child(m.hints()));
        div()
            .absolute()
            .inset_0()
            .occlude()
            .p_4()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
    }
}
