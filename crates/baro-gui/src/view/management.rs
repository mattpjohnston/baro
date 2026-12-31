use std::time::{Duration, Instant};

use gpui::{
    Context, Div, FontWeight, KeyDownEvent, MouseButton, Role, ScrollHandle, Stateful, div,
    prelude::*, px,
};

use super::{BaroGuiView, GuiPalette};
use crate::manage::{self, AcceptInviteField, HostField, LensField, ManageJob, ManageTab};

#[derive(Debug, Clone, Copy)]
enum Command {
    Tab,
    Backup,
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
    ActivateHost,
    HostSettings,
    DiagnoseHost,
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
    /// Opens the settings backup and restore dialog. Ignored in the offline report viewer and
    /// while daemon settings or an unfinished Manage edit is open.
    pub fn open_settings_backup(&mut self, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() || self.settings.open {
            return;
        }
        if self.manager.open {
            if self.manager.busy
                || self.manager.editing()
                || self.manager.pair.open
                || self.manager.staged.is_some()
            {
                return;
            }
            self.manager.close();
            self.restore_invalid_file_notices_on_manager_close();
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
        self.backup.open();
        cx.notify();
    }

    pub(crate) fn close_settings_backup(&mut self, cx: &mut Context<Self>) {
        self.backup.close();
        cx.notify();
    }

    pub(crate) fn activate_backup_control(
        &mut self,
        control: crate::backup_modal::BackupControl,
        cx: &mut Context<Self>,
    ) {
        let outcome = self.backup.activate(control);
        self.finish_backup_input(outcome, cx);
    }

    pub(super) fn backup_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        if ev.is_held && matches!(key, "enter" | "escape" | "space") {
            return;
        }
        let command = ks.modifiers.control || ks.modifiers.platform;
        if command
            && key == "v"
            && self.backup.focused() == crate::backup_modal::BackupControl::Path
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.backup.paste(&text);
                cx.notify();
            }
            return;
        }
        let typed = ks
            .key_char
            .as_deref()
            .or_else(|| (key.chars().count() == 1).then_some(key));
        let non_typing_mod = command || (ks.modifiers.alt && !ev.prefer_character_input);
        let outcome = self
            .backup
            .handle_key(key, ks.modifiers.shift, non_typing_mod, typed);
        self.finish_backup_input(outcome, cx);
    }

    fn finish_backup_input(
        &mut self,
        outcome: crate::backup_modal::BackupOutcome,
        cx: &mut Context<Self>,
    ) {
        use crate::backup_modal::BackupOutcome;
        match outcome {
            BackupOutcome::Ignored => return,
            BackupOutcome::Changed => {}
            BackupOutcome::Close => self.backup.close(),
            BackupOutcome::Restored => {
                // Reload restored lenses, hosts, and preferences immediately.
                let _ = self.reload_external_preferences_now(cx);
                if !self.poll_external_client_preferences(cx) {
                    self.prefs_ui.last_poll = Instant::now()
                        .checked_sub(Duration::from_secs(2))
                        .unwrap_or_else(Instant::now);
                    self.refresh_client_preferences(cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn open_manager(&mut self, cx: &mut Context<Self>) {
        self.open_manager_tab(self.manager.tab, cx);
    }

    pub fn open_manager_tab(&mut self, tab: ManageTab, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() || self.settings.open {
            return;
        }
        self.backup.close();
        self.diagnostics.close();
        self.fleet.close();
        self.sizing.close();
        self.mcp.close();
        if self.manager.open {
            if !self.manager.busy && !self.manager.editing() && !self.manager.pair.open {
                self.manager.tab = tab;
                self.manager.selected = 0;
                self.manager.staged = None;
                self.manager.clear_action_error();
                cx.notify();
            }
            return;
        }
        self.close_palette_view();
        self.close_report_modal();
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        self.prefs_ui.open = false;
        self.manager.open_tab(tab);
        self.prefs_watch.manage_scroll = ScrollHandle::new();
        let (default_label, default_origin) = self.active_prefer_host_target();
        self.manager
            .set_prefer_host(Some(default_label), Some(default_origin));
        self.load_manager(cx);
    }

    fn load_manager(&mut self, cx: &mut Context<Self>) {
        self.manager.busy = true;
        self.prefs_watch.busy_job = super::BusyJobKind::Load;
        let coordinator = self.prefs_watch.read_coordinator.clone();
        let load = cx.background_spawn(async move { coordinator.read_all() });
        cx.spawn(async move |this, cx| {
            let (read_gen, lenses, hosts) = load.await;
            let _ = this.update(cx, |view, cx| {
                view.finish_load_manager(read_gen, lenses, hosts);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_load_manager(
        &mut self,
        read_gen: u64,
        lenses: std::io::Result<baro_core::profiles::LensBook>,
        hosts: std::io::Result<baro_core::hosts::HostRegistry>,
    ) {
        self.manager.busy = false;
        self.prefs_watch.busy_job = super::BusyJobKind::Idle;

        let mut deferred_lenses = self.prefs_watch.deferred_manager_lenses.take();
        let mut deferred_hosts = self.prefs_watch.deferred_manager_hosts.take();

        let previous_registry = self.state.host_registry().clone();
        deferred_hosts.stash(read_gen, hosts);
        let live_sync_hosts = self.apply_resolved_hosts(deferred_hosts, true);

        let replaced_lenses = if self.prefs_watch.lens_save_in_flight.is_none() {
            deferred_lenses.stash(read_gen, lenses);
            self.apply_resolved_lenses(deferred_lenses, true, &previous_registry)
        } else {
            self.prefs_watch.deferred_manager_lenses = deferred_lenses;
            false
        };

        if let Some(ref registry) = live_sync_hosts {
            self.finish_hosts_reload_step(&previous_registry, replaced_lenses, registry);
        }
    }

    fn clear_invalid_lenses_notice(&mut self) -> bool {
        if self
            .state
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json"))
        {
            self.state.lens_notice = None;
            return true;
        }
        false
    }

    fn clear_invalid_hosts_notice(&mut self) -> bool {
        if self
            .state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid hosts.json"))
        {
            self.state.host_notice = None;
            return true;
        }
        false
    }

    fn stash_deferred_lenses(
        &mut self,
        read_gen: u64,
        res: std::io::Result<baro_core::profiles::LensBook>,
    ) {
        self.prefs_watch
            .deferred_manager_lenses
            .stash(read_gen, res);
    }

    fn stash_deferred_hosts(
        &mut self,
        read_gen: u64,
        res: std::io::Result<baro_core::hosts::HostRegistry>,
    ) {
        self.prefs_watch.deferred_manager_hosts.stash(read_gen, res);
    }

    fn flush_deferred_manager_reload(&mut self) {
        let deferred_lenses = self.prefs_watch.deferred_manager_lenses.take();
        let deferred_hosts = self.prefs_watch.deferred_manager_hosts.take();
        if self.manager.busy {
            return;
        }
        let previous_registry = self.state.host_registry().clone();
        let live_sync_hosts = self.apply_resolved_hosts(deferred_hosts, false);
        let replaced_lenses =
            self.apply_resolved_lenses(deferred_lenses, false, &previous_registry);
        if let Some(ref registry) = live_sync_hosts {
            self.finish_hosts_reload_step(&previous_registry, replaced_lenses, registry);
        }
    }

    fn deliver_lenses_to_editor(
        &mut self,
        read_gen: u64,
        part: std::io::Result<baro_core::profiles::LensBook>,
    ) {
        match part {
            Ok(book) => {
                if read_gen < self.prefs_watch.lenses_gen.editor_valid {
                    return;
                }
                self.prefs_watch.lenses_gen.editor_valid = read_gen;
                self.manager.apply_loaded_parts(Some(Ok(book)), None);
                let newer_err_gen = self
                    .prefs_watch
                    .lenses_gen
                    .editor_err
                    .max(self.prefs_watch.lenses_gen.applied_err);
                if read_gen < newer_err_gen
                    && let Some(msg) = self.prefs_watch.last_lenses_err.clone()
                {
                    self.prefs_watch.lenses_gen.editor_err = newer_err_gen;
                    self.manager
                        .apply_loaded_parts(Some(Err(std::io::Error::other(msg))), None);
                }
            }
            Err(err) => {
                if read_gen < self.prefs_watch.lenses_gen.editor_err
                    || read_gen < self.prefs_watch.lenses_gen.editor_valid
                {
                    return;
                }
                self.prefs_watch.lenses_gen.editor_err = read_gen;
                self.manager.apply_loaded_parts(Some(Err(err)), None);
            }
        }
    }

    fn deliver_hosts_to_editor(
        &mut self,
        read_gen: u64,
        part: std::io::Result<baro_core::hosts::HostRegistry>,
    ) {
        match part {
            Ok(reg) => {
                if read_gen < self.prefs_watch.hosts_gen.editor_valid {
                    return;
                }
                self.prefs_watch.hosts_gen.editor_valid = read_gen;
                self.manager.apply_loaded_parts(None, Some(Ok(reg)));
                self.sync_manager_prefer_host();
                let newer_err_gen = self
                    .prefs_watch
                    .hosts_gen
                    .editor_err
                    .max(self.prefs_watch.hosts_gen.applied_err);
                if read_gen < newer_err_gen
                    && let Some(msg) = self.prefs_watch.last_hosts_err.clone()
                {
                    self.prefs_watch.hosts_gen.editor_err = newer_err_gen;
                    self.manager
                        .apply_loaded_parts(None, Some(Err(std::io::Error::other(msg))));
                }
            }
            Err(err) => {
                if read_gen < self.prefs_watch.hosts_gen.editor_err
                    || read_gen < self.prefs_watch.hosts_gen.editor_valid
                {
                    return;
                }
                self.prefs_watch.hosts_gen.editor_err = read_gen;
                self.manager.apply_loaded_parts(None, Some(Err(err)));
            }
        }
    }

    fn apply_resolved_lenses(
        &mut self,
        deferred: super::DeferredManagerReload<baro_core::profiles::LensBook>,
        force_editor_sync: bool,
        previous_registry: &baro_core::hosts::HostRegistry,
    ) -> bool {
        let mut changed = false;
        let mut replaced_workspace_lenses = false;
        if let Some((valid_gen, book)) = deferred.valid {
            let part = if valid_gen > self.prefs_watch.lenses_gen.applied_valid {
                let (applied, replaced) = self.apply_external_lenses_for_gen(
                    valid_gen,
                    Ok(book.clone()),
                    previous_registry,
                    &mut changed,
                );
                replaced_workspace_lenses |= replaced;
                if force_editor_sync {
                    Some(Ok(book))
                } else {
                    applied
                }
            } else if valid_gen >= self.prefs_watch.lenses_gen.editor_valid {
                Some(Ok(book))
            } else {
                None
            };
            if let Some(part) = part
                && self.manager.open
            {
                self.deliver_lenses_to_editor(valid_gen, part);
            }
        }
        if let Some((err_gen, msg)) = deferred.error {
            let io_err = Err(std::io::Error::other(msg.clone()));
            let part = if err_gen > self.prefs_watch.lenses_gen.applied_err {
                let (applied, replaced) = self.apply_external_lenses_for_gen(
                    err_gen,
                    io_err,
                    previous_registry,
                    &mut changed,
                );
                replaced_workspace_lenses |= replaced;
                if force_editor_sync && err_gen >= self.prefs_watch.lenses_gen.applied_valid {
                    Some(Err(std::io::Error::other(msg)))
                } else {
                    applied
                }
            } else if err_gen >= self.prefs_watch.lenses_gen.editor_err
                && err_gen >= self.prefs_watch.lenses_gen.editor_valid
            {
                Some(io_err)
            } else {
                None
            };
            if let Some(part) = part
                && self.manager.open
            {
                self.deliver_lenses_to_editor(err_gen, part);
            }
        }
        replaced_workspace_lenses
    }

    fn apply_resolved_hosts(
        &mut self,
        deferred: super::DeferredManagerReload<baro_core::hosts::HostRegistry>,
        force_editor_sync: bool,
    ) -> Option<baro_core::hosts::HostRegistry> {
        let mut changed = false;
        let mut live_sync_hosts = None;
        if let Some((valid_gen, reg)) = deferred.valid {
            let part = if valid_gen > self.prefs_watch.hosts_gen.applied_valid {
                let applied =
                    self.apply_external_hosts_for_gen(valid_gen, Ok(reg.clone()), &mut changed);
                if applied.as_ref().is_some_and(Result::is_ok) {
                    live_sync_hosts = Some(reg.clone());
                }
                if force_editor_sync {
                    Some(Ok(reg))
                } else {
                    applied
                }
            } else if valid_gen >= self.prefs_watch.hosts_gen.editor_valid {
                Some(Ok(reg))
            } else {
                None
            };
            if let Some(part) = part
                && self.manager.open
            {
                self.deliver_hosts_to_editor(valid_gen, part);
            }
        }
        if let Some((err_gen, msg)) = deferred.error {
            let io_err = Err(std::io::Error::other(msg.clone()));
            let part = if err_gen > self.prefs_watch.hosts_gen.applied_err {
                let applied = self.apply_external_hosts_for_gen(err_gen, io_err, &mut changed);
                if force_editor_sync && err_gen >= self.prefs_watch.hosts_gen.applied_valid {
                    Some(Err(std::io::Error::other(msg)))
                } else {
                    applied
                }
            } else if err_gen >= self.prefs_watch.hosts_gen.editor_err
                && err_gen >= self.prefs_watch.hosts_gen.editor_valid
            {
                Some(io_err)
            } else {
                None
            };
            if let Some(part) = part
                && self.manager.open
            {
                self.deliver_hosts_to_editor(err_gen, part);
            }
        }
        live_sync_hosts
    }

    fn replace_workspace_lenses_preserving_error_with_prev_reg(
        &mut self,
        book: baro_core::profiles::LensBook,
        previous_registry: &baro_core::hosts::HostRegistry,
    ) {
        self.state
            .replace_lenses_with_rename_and_prev_registry(book, None, previous_registry);
        if !self.manager.open
            && let Some(msg) = self.prefs_watch.last_lenses_err.as_deref()
        {
            self.state.lens_notice = Some(format!(
                "Invalid lenses.json (keeping last valid lenses): {msg}"
            ));
        }
    }

    fn apply_loaded_lens_book(
        &mut self,
        book: baro_core::profiles::LensBook,
        previous_registry: &baro_core::hosts::HostRegistry,
    ) -> bool {
        if self.state.panel.is_some() {
            // Coalesce deferred reloads while any panel is open; never reconcile preferences or
            // live host slots until the panel is dismissed.
            self.prefs_watch.pending_lenses = (book != self.state.lenses).then_some(book);
            self.prefs_watch
                .pending_lenses_prev_registry
                .get_or_insert_with(|| previous_registry.clone());
            return false;
        }
        self.prefs_watch.pending_lenses = None;
        let prev_reg = self
            .prefs_watch
            .pending_lenses_prev_registry
            .take()
            .unwrap_or_else(|| previous_registry.clone());
        let mut replaced = false;
        if book != self.state.lenses {
            self.replace_workspace_lenses_preserving_error_with_prev_reg(book, &prev_reg);
            replaced = true;
        }
        if let Some(reg) = self.prefs_watch.pending_hosts_sync.take() {
            if !replaced {
                let _ = self
                    .state
                    .reconcile_preferences_after_registry_change(&prev_reg);
            }
            let _ = self.sync_live_hosts(&reg);
        }
        replaced
    }

    pub(super) fn apply_pending_lenses_if_ready(&mut self) -> bool {
        if self.is_offline_report_mode() || self.state.panel.is_some() {
            return false;
        }
        let pending_lenses = self.prefs_watch.pending_lenses.take();
        let prev_reg = self.prefs_watch.pending_lenses_prev_registry.take();
        let pending_hosts_sync = self.prefs_watch.pending_hosts_sync.take();
        let mut changed = false;
        if let Some(pending) = pending_lenses
            && pending != self.state.lenses
        {
            let prev = prev_reg.unwrap_or_else(|| self.state.host_registry().clone());
            self.replace_workspace_lenses_preserving_error_with_prev_reg(pending, &prev);
            changed = true;
        } else if let Some(ref prev) = prev_reg
            && prev != self.state.host_registry()
            && self.state.reconcile_preferences_after_registry_change(prev)
        {
            changed = true;
        }
        if let Some(ref registry) = pending_hosts_sync
            && self.sync_live_hosts(registry)
        {
            changed = true;
        }
        changed
    }

    /// Dismisses any open panel, flushes deferred lens/host reloads, and cycles to the next host.
    pub fn cycle_host_flushing_deferred(&mut self) {
        if self.is_offline_report_mode() {
            return;
        }
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        self.state.cycle_host();
    }

    /// Dismisses any open panel, flushes deferred lens/host reloads, and selects the peer matching
    /// `origin` if it still exists in the reconciled peer list.
    pub fn select_host_by_origin_flushing_deferred(
        &mut self,
        origin: &baro_core::hosts::PeerOrigin,
    ) -> bool {
        if self.is_offline_report_mode() {
            return false;
        }
        self.state.dismiss_panel();
        let _ = self.apply_pending_lenses_if_ready();
        self.state.select_host_by_origin(origin)
    }

    fn finish_hosts_reload_step(
        &mut self,
        previous_registry: &baro_core::hosts::HostRegistry,
        replaced_lenses: bool,
        registry: &baro_core::hosts::HostRegistry,
    ) -> bool {
        if self.state.panel.is_some() {
            // Defer both registry-only preference reconciliation and live host sync while any
            // panel is open, coalescing to the original pre-panel registry and latest registry.
            self.prefs_watch
                .pending_lenses_prev_registry
                .get_or_insert_with(|| previous_registry.clone());
            self.prefs_watch.pending_hosts_sync = Some(registry.clone());
            return false;
        }
        let prev_reg = self
            .prefs_watch
            .pending_lenses_prev_registry
            .take()
            .unwrap_or_else(|| previous_registry.clone());
        let mut changed = false;
        if !replaced_lenses {
            changed |= self
                .state
                .reconcile_preferences_after_registry_change(&prev_reg);
        }
        self.prefs_watch.pending_hosts_sync = None;
        changed |= self.sync_live_hosts(registry);
        changed
    }

    fn sync_lens_book(&mut self) {
        let rename = self.manager.take_last_lens_rename();
        if !self.manager.has_action_error() && self.manager.lenses != self.state.lenses {
            let renamed = rename
                .as_ref()
                .map(|(orig, next)| (orig.as_str(), next.as_str()));
            self.state
                .replace_lenses_with_rename(self.manager.lenses.clone(), renamed);
        }
    }

    fn live_prefer_host_targets(&self) -> Vec<(String, baro_core::hosts::PeerOrigin)> {
        let summaries = self.state.peer_summaries();
        if let [only] = summaries.as_slice()
            && matches!(
                only.status,
                baro_core::hosts::PeerStatus::Local
                    | baro_core::hosts::PeerStatus::LocalFallback { .. }
            )
        {
            return vec![(String::from("local"), baro_core::hosts::PeerOrigin::Local)];
        }
        summaries
            .into_iter()
            .map(|p| (p.label.as_str().to_owned(), p.origin))
            .collect()
    }

    fn active_prefer_host_target(&self) -> (String, baro_core::hosts::PeerOrigin) {
        let targets = self.live_prefer_host_targets();
        let chosen = if targets.len() == 1 {
            targets.first()
        } else {
            targets.get(self.state.active_host_index())
        };
        chosen
            .cloned()
            .unwrap_or_else(|| (String::from("local"), baro_core::hosts::PeerOrigin::Local))
    }

    fn sync_manager_prefer_host(&mut self) {
        let targets = self.live_prefer_host_targets();
        let active = if targets.len() == 1 {
            targets.first()
        } else {
            targets.get(self.state.active_host_index())
        }
        .map(|(label, origin)| (label.as_str(), origin));
        self.manager.sync_prefer_host_targets(&targets, active);
    }

    fn schedule_manage_scroll_refresh(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn has_lens_preview_row(&self) -> bool {
        let Some(draft) = &self.manager.lens_draft else {
            return false;
        };
        let Some(Ok(book)) = self.manager.lens_preview() else {
            return false;
        };
        self.state.active_view().snapshot.is_some()
            && book.visible().any(|name| name == draft.profile.name)
    }

    fn scroll_active_lens_field_into_view(&self) {
        let Some(draft) = &self.manager.lens_draft else {
            return;
        };
        let Some(idx) = LensField::ALL.iter().position(|f| *f == draft.field) else {
            return;
        };
        // When the last field is focused and the trailing live preview row is rendered, scroll to
        // include that preview row as well; otherwise scroll directly to the last field.
        let target_idx = if idx + 1 == LensField::ALL.len() && self.has_lens_preview_row() {
            LensField::ALL.len()
        } else {
            idx
        };
        self.prefs_watch.manage_scroll.scroll_to_item(target_idx);
    }

    fn restore_invalid_file_notices_on_manager_close(&mut self) {
        if let Some(msg) = self.prefs_watch.last_lenses_err.as_deref() {
            self.state.lens_notice = Some(format!(
                "Invalid lenses.json (keeping last valid lenses): {msg}"
            ));
        }
        if let Some(msg) = self.prefs_watch.last_hosts_err.as_deref() {
            self.state.host_notice = Some(format!(
                "Invalid hosts.json (keeping last valid hosts): {msg}"
            ));
        }
    }

    fn sync_live_hosts(&mut self, registry: &baro_core::hosts::HostRegistry) -> bool {
        let Some(session) = self.prefs_watch.live_session.clone() else {
            return false;
        };
        let super::TelemetrySource::LiveMulti(manager) = &mut self.source else {
            return false;
        };
        // Filter imported-inactive hosts out of live auto-connect reconciliation so restoring a
        // backup never initiates remote connections until a host is explicitly enabled.
        // (`barod::client::LiveSessionConfig::rebuild_plan_for_reload` can also enforce this
        // directly once `crates/barod/src/client.rs` is updated.)
        match manager.reconcile_registry(&session, &registry.active_registry()) {
            Ok(Some(plan)) => {
                self.state.reconcile_live_peers(&plan);
                let live_keys: std::collections::HashSet<String> = self
                    .state
                    .peer_summaries()
                    .iter()
                    .map(|peer| peer.origin.preference_key())
                    .collect();
                self.workspace_scrolls
                    .retain(|key, _| live_keys.contains(key));
                self.sync_manager_prefer_host();
                true
            }
            Ok(None) | Err(_) => false,
        }
    }

    fn apply_external_lenses_for_gen(
        &mut self,
        read_gen: u64,
        lenses: std::io::Result<baro_core::profiles::LensBook>,
        previous_registry: &baro_core::hosts::HostRegistry,
        changed: &mut bool,
    ) -> (Option<std::io::Result<baro_core::profiles::LensBook>>, bool) {
        match lenses {
            Ok(book) => {
                if read_gen < self.prefs_watch.lenses_gen.applied_valid {
                    return (None, false);
                }
                self.prefs_watch.lenses_gen.applied_valid = read_gen;
                let clears_error = read_gen >= self.prefs_watch.lenses_gen.applied_err;
                let had_error = clears_error && self.prefs_watch.last_lenses_err.is_some();
                if clears_error {
                    if self.clear_invalid_lenses_notice() {
                        *changed = true;
                    }
                    self.prefs_watch.last_lenses_err = None;
                }
                if self.prefs_watch.last_lenses.as_ref() != Some(&book) || had_error {
                    self.prefs_watch.last_lenses = Some(book.clone());
                    if !self.manager.open {
                        self.manager.lenses = book.clone();
                    }
                    *changed = true;
                    let replaced = self.apply_loaded_lens_book(book.clone(), previous_registry);
                    (Some(Ok(book)), replaced)
                } else {
                    if self.apply_pending_lenses_if_ready() {
                        *changed = true;
                    }
                    (None, false)
                }
            }
            Err(err) => {
                if read_gen < self.prefs_watch.lenses_gen.applied_err
                    || read_gen < self.prefs_watch.lenses_gen.applied_valid
                {
                    return (None, false);
                }
                self.prefs_watch.lenses_gen.applied_err = read_gen;
                let msg = err.to_string();
                if self.prefs_watch.last_lenses_err.as_deref() == Some(msg.as_str()) {
                    if self.manager.open && !self.manager.busy {
                        self.prefs_watch.lenses_gen.editor_err =
                            self.prefs_watch.lenses_gen.editor_err.max(read_gen);
                    }
                    if self.apply_pending_lenses_if_ready() {
                        *changed = true;
                    }
                    (None, false)
                } else {
                    self.prefs_watch.last_lenses_err = Some(msg.clone());
                    *changed = true;
                    if !self.manager.open {
                        self.state.lens_notice = Some(format!(
                            "Invalid lenses.json (keeping last valid lenses): {msg}"
                        ));
                    }
                    (Some(Err(err)), false)
                }
            }
        }
    }

    fn apply_external_hosts_for_gen(
        &mut self,
        read_gen: u64,
        hosts: std::io::Result<baro_core::hosts::HostRegistry>,
        changed: &mut bool,
    ) -> Option<std::io::Result<baro_core::hosts::HostRegistry>> {
        match hosts {
            Ok(registry) => {
                if read_gen < self.prefs_watch.hosts_gen.applied_valid {
                    return None;
                }
                self.prefs_watch.hosts_gen.applied_valid = read_gen;
                let clears_error = read_gen >= self.prefs_watch.hosts_gen.applied_err;
                let had_error = clears_error && self.prefs_watch.last_hosts_err.is_some();
                if clears_error {
                    if self.clear_invalid_hosts_notice() {
                        *changed = true;
                    }
                    self.prefs_watch.last_hosts_err = None;
                }
                if self.prefs_watch.last_hosts.as_ref() != Some(&registry) || had_error {
                    self.prefs_watch.last_hosts = Some(registry.clone());
                    self.state.set_host_registry(registry.clone());
                    if !self.manager.open {
                        self.manager.hosts = registry.clone();
                    }
                    *changed = true;
                    Some(Ok(registry))
                } else {
                    None
                }
            }
            Err(err) => {
                if read_gen < self.prefs_watch.hosts_gen.applied_err
                    || read_gen < self.prefs_watch.hosts_gen.applied_valid
                {
                    return None;
                }
                self.prefs_watch.hosts_gen.applied_err = read_gen;
                let msg = err.to_string();
                if self.prefs_watch.last_hosts_err.as_deref() == Some(msg.as_str()) {
                    if self.manager.open && !self.manager.busy {
                        self.prefs_watch.hosts_gen.editor_err =
                            self.prefs_watch.hosts_gen.editor_err.max(read_gen);
                    }
                    None
                } else {
                    self.prefs_watch.last_hosts_err = Some(msg.clone());
                    *changed = true;
                    if !self.manager.open {
                        self.state.host_notice = Some(format!(
                            "Invalid hosts.json (keeping last valid hosts): {msg}"
                        ));
                    }
                    Some(Err(err))
                }
            }
        }
    }

    /// Allocates a monotonic generation stamp before reading external preferences off the UI thread.
    #[must_use]
    pub fn begin_external_preferences_read(&self) -> u64 {
        self.prefs_watch.allocate_read_gen()
    }

    /// Applies freshly read `lenses.json` and `hosts.json` snapshots for `read_gen` to the running
    /// workspace and open Manage sheet without relaunching. Defers polls while `load_manager` is
    /// in flight so stale polls never disrupt active host/lens history before `load_manager`
    /// resolves, while still allowing a pre-load valid poll to apply if `load_manager` encounters
    /// malformed JSON. Also defers overlapping lens reads while a lens save is in flight.
    pub fn apply_external_preferences_for_generation(
        &mut self,
        read_gen: u64,
        lenses: std::io::Result<baro_core::profiles::LensBook>,
        hosts: std::io::Result<baro_core::hosts::HostRegistry>,
    ) -> bool {
        if self.is_offline_report_mode() {
            return false;
        }
        if self.prefs_watch.busy_job == super::BusyJobKind::Load {
            self.stash_deferred_lenses(read_gen, lenses);
            self.stash_deferred_hosts(read_gen, hosts);
            return false;
        }
        let mut changed = false;
        let previous_registry = self.state.host_registry().clone();

        // 1. Update stored HostRegistry first so legacy ownership checks see the incoming registry.
        let hosts_for_manager = self.apply_external_hosts_for_gen(read_gen, hosts, &mut changed);

        // 2. Reconcile surviving pre-existing peer slots against the incoming LensBook, comparing
        //    prior preferences against `previous_registry`.
        let (lenses_for_manager, replaced_lenses) = if self
            .prefs_watch
            .lens_save_in_flight
            .is_some()
        {
            // Defer overlapping poll lens reads while a local lens save/rename is in flight so
            // `sync_lens_book` applies the rename cleanly without falling back to Default.
            if self.manager.open {
                self.stash_deferred_lenses(read_gen, lenses);
            }
            (None, false)
        } else {
            self.apply_external_lenses_for_gen(read_gen, lenses, &previous_registry, &mut changed)
        };

        // 3. Reconcile registry-only preference shifts and live peer slots last (or defer live
        //    host reconciliation alongside `pending_lenses` while a panel is open).
        if let Some(Ok(ref registry)) = hosts_for_manager
            && self.finish_hosts_reload_step(&previous_registry, replaced_lenses, registry)
        {
            changed = true;
        }

        if self.manager.open && (lenses_for_manager.is_some() || hosts_for_manager.is_some()) {
            if self.manager.busy {
                if let Some(h) = hosts_for_manager {
                    self.stash_deferred_hosts(read_gen, h);
                }
                if let Some(l) = lenses_for_manager {
                    self.stash_deferred_lenses(read_gen, l);
                }
            } else {
                if let Some(h) = hosts_for_manager {
                    self.deliver_hosts_to_editor(read_gen, h);
                }
                if let Some(l) = lenses_for_manager {
                    self.deliver_lenses_to_editor(read_gen, l);
                }
            }
        }
        changed
    }

    /// Applies freshly read `lenses.json` and `hosts.json` snapshots to the running workspace and
    /// open Manage sheet without relaunching. Preserves last valid state on malformed files.
    pub fn apply_external_preferences(
        &mut self,
        lenses: std::io::Result<baro_core::profiles::LensBook>,
        hosts: std::io::Result<baro_core::hosts::HostRegistry>,
    ) -> bool {
        let read_gen = self.prefs_watch.allocate_read_gen();
        self.apply_external_preferences_for_generation(read_gen, lenses, hosts)
    }

    /// Reads `lenses.json` and `hosts.json` from disk immediately and applies any changes.
    pub fn reload_external_preferences_now(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_offline_report_mode() {
            return false;
        }
        let (read_gen, lenses, hosts) = self.prefs_watch.read_coordinator.read_all();
        let changed = self.apply_external_preferences_for_generation(read_gen, lenses, hosts);
        if changed {
            cx.notify();
        }
        changed
    }

    /// Expires only the 500 ms poll throttle and runs the real [`Self::refresh_external_preferences`]
    /// path (preserving `refreshing_lenses` and `manager.busy` guards).
    pub fn trigger_external_preferences_poll(&mut self, cx: &mut Context<Self>) {
        self.last_preferences_check = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        self.refresh_external_preferences(cx);
    }

    /// Whether an asynchronous background preferences poll is currently in flight.
    #[must_use]
    pub const fn is_refreshing_external_preferences(&self) -> bool {
        self.refreshing_lenses
    }

    pub(super) fn refresh_external_preferences(&mut self, cx: &mut Context<Self>) {
        if self.is_offline_report_mode() {
            return;
        }
        if self.apply_pending_lenses_if_ready() {
            cx.notify();
        }
        let blocked_by_manager =
            self.manager.busy && self.prefs_watch.busy_job != super::BusyJobKind::Probe;
        if self.refreshing_lenses
            || blocked_by_manager
            || self.last_preferences_check.elapsed() < Duration::from_millis(500)
        {
            return;
        }
        self.last_preferences_check = Instant::now();
        self.refreshing_lenses = true;
        let coordinator = self.prefs_watch.read_coordinator.clone();
        let task = cx.background_spawn(async move { coordinator.read_all() });
        cx.spawn(async move |this, cx| {
            let (read_gen, lenses, hosts) = task.await;
            let _ = this.update(cx, |view, cx| {
                view.refreshing_lenses = false;
                if view.apply_external_preferences_for_generation(read_gen, lenses, hosts) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Submits the current Manage draft/action through the real async management pipeline.
    pub fn confirm_manager_now(&mut self, cx: &mut Context<Self>) {
        if !self.manager.busy
            && let Some(job) = self.manager.confirm()
        {
            self.run_management(job, cx);
        }
    }

    /// Starts a reachability probe for the selected Manage host or host draft.
    pub fn probe_manager_now(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.manager.busy
            && let Some(job) = self.manager.probe()
        {
            self.run_management(job, cx);
            return true;
        }
        false
    }

    fn run_management(&mut self, job: ManageJob, cx: &mut Context<Self>) {
        let mutates_lenses = matches!(&job, ManageJob::SaveLens { .. });
        let is_probe = matches!(&job, ManageJob::Probe { .. });
        self.prefs_watch.busy_job = if is_probe {
            super::BusyJobKind::Probe
        } else {
            super::BusyJobKind::Mutate
        };
        let coordinator = self.prefs_watch.read_coordinator.clone();
        if mutates_lenses {
            let save_gen = self.prefs_watch.allocate_read_gen();
            self.prefs_watch.lens_save_in_flight = Some(save_gen);
        }
        let task = cx.background_spawn(async move {
            let outcome = manage::run_job(job);
            let post_probe_hosts = is_probe.then(|| coordinator.read_hosts());
            let save_done_gen = matches!(
                &outcome,
                manage::JobOutcome::Lens(Ok(_))
                    | manage::JobOutcome::Host(Ok(_))
                    | manage::JobOutcome::PairAccepted { hosts: Some(_), .. }
            )
            .then(|| coordinator.allocate_barrier_on_bg());
            (outcome, post_probe_hosts, save_done_gen)
        });
        cx.spawn(async move |this, cx| {
            let (result, post_probe_hosts, save_done_gen) = task.await;
            let _ = this.update(cx, |view, cx| {
                view.finish_management(result, post_probe_hosts, save_done_gen, mutates_lenses, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_management(
        &mut self,
        result: manage::JobOutcome,
        post_probe_hosts: Option<(u64, std::io::Result<baro_core::hosts::HostRegistry>)>,
        save_done_gen: Option<u64>,
        mutates_lenses: bool,
        cx: &mut Context<Self>,
    ) {
        self.prefs_watch.busy_job = super::BusyJobKind::Idle;
        if mutates_lenses {
            self.prefs_watch.lens_save_in_flight = None;
        }
        let updated_lenses = matches!(&result, manage::JobOutcome::Lens(Ok(_)));
        let updated_hosts = matches!(
            &result,
            manage::JobOutcome::Host(Ok(_))
                | manage::JobOutcome::PairAccepted { hosts: Some(_), .. }
        );
        self.manager.finish(result);
        if updated_lenses {
            let done_gen = save_done_gen.unwrap_or_else(|| self.prefs_watch.allocate_read_gen());
            self.prefs_watch
                .deferred_manager_lenses
                .purge_older_than(done_gen);
            if done_gen >= self.prefs_watch.lenses_gen.applied_valid {
                self.prefs_watch.lenses_gen.applied_valid = done_gen;
                self.prefs_watch.lenses_gen.editor_valid =
                    self.prefs_watch.lenses_gen.editor_valid.max(done_gen);
                self.prefs_watch.last_lenses = Some(self.manager.lenses.clone());
                if done_gen >= self.prefs_watch.lenses_gen.applied_err {
                    self.prefs_watch.last_lenses_err = None;
                    let _ = self.clear_invalid_lenses_notice();
                }
                self.sync_lens_book();
            }
        }
        if updated_hosts {
            let done_gen = save_done_gen.unwrap_or_else(|| self.prefs_watch.allocate_read_gen());
            self.prefs_watch
                .deferred_manager_hosts
                .purge_older_than(done_gen);
            if done_gen >= self.prefs_watch.hosts_gen.applied_valid {
                self.prefs_watch.hosts_gen.applied_valid = done_gen;
                self.prefs_watch.hosts_gen.editor_valid =
                    self.prefs_watch.hosts_gen.editor_valid.max(done_gen);
                let previous_registry = self.state.host_registry().clone();
                let hosts = self.manager.hosts.clone();
                self.prefs_watch.last_hosts = Some(hosts.clone());
                self.state.set_host_registry(hosts.clone());
                if done_gen >= self.prefs_watch.hosts_gen.applied_err {
                    self.prefs_watch.last_hosts_err = None;
                    let _ = self.clear_invalid_hosts_notice();
                }
                let _ = self.finish_hosts_reload_step(&previous_registry, false, &hosts);
                self.sync_manager_prefer_host();
            }
        }
        if self.manager.take_reload() {
            self.load_manager(cx);
        } else {
            self.flush_deferred_manager_reload();
            if let Some((post_gen, fresh_hosts)) = post_probe_hosts {
                let mut host_changed = false;
                let previous_registry = self.state.host_registry().clone();
                if let Some(hosts_for_manager) =
                    self.apply_external_hosts_for_gen(post_gen, fresh_hosts, &mut host_changed)
                {
                    if let Ok(ref registry) = hosts_for_manager {
                        let _ = self.finish_hosts_reload_step(&previous_registry, false, registry);
                    }
                    if self.manager.open {
                        self.deliver_hosts_to_editor(post_gen, hosts_for_manager);
                    }
                }
            }
        }
    }

    fn open_selected_managed_host_settings(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self
            .manager
            .hosts
            .list()
            .get(self.manager.selected)
            .cloned()
        else {
            return;
        };
        let label = host.label.as_str().to_owned();
        let endpoints = host.endpoints;
        self.manager.close();
        self.restore_invalid_file_notices_on_manager_close();
        self.open_settings_for_endpoints(&label, &endpoints, cx);
    }

    fn open_selected_managed_host_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self
            .manager
            .hosts
            .list()
            .get(self.manager.selected)
            .cloned()
        else {
            return;
        };
        self.manager.close();
        self.restore_invalid_file_notices_on_manager_close();
        self.open_diagnostics_for_saved_host(host.label, cx);
    }

    fn manage(&mut self, action: Command, cx: &mut Context<Self>) {
        if self.manager.busy {
            return;
        }
        match action {
            Command::Cancel => {
                let was_open = self.manager.open;
                self.manager.cancel();
                if was_open && !self.manager.open {
                    self.restore_invalid_file_notices_on_manager_close();
                }
            }
            Command::Save | Command::Probe | Command::ActivateHost => {
                let job = match action {
                    Command::Save => self.manager.confirm(),
                    Command::Probe => self.manager.probe(),
                    Command::ActivateHost => self.manager.activate_host(),
                    _ => None,
                };
                if let Some(job) = job {
                    self.run_management(job, cx);
                }
            }
            Command::HostSettings => self.open_selected_managed_host_settings(cx),
            Command::DiagnoseHost => self.open_selected_managed_host_diagnostics(cx),
            Command::Backup => self.open_settings_backup(cx),
            Command::Tab => {
                self.manager.switch_tab();
                self.prefs_watch.manage_scroll = ScrollHandle::new();
                Self::schedule_manage_scroll_refresh(cx);
            }
            Command::Select(i) => self.manager.select(i),
            Command::Move(down) => {
                self.manager.move_selection(down);
                self.prefs_watch
                    .manage_scroll
                    .scroll_to_item(self.manager.selected);
            }
            Command::Reorder(down) => self.manager.reorder(down),
            Command::New => {
                match self.manager.tab {
                    ManageTab::Lenses => self.manager.new_lens(),
                    ManageTab::Hosts => self.manager.add_host(),
                }
                self.prefs_watch.manage_scroll = ScrollHandle::new();
                Self::schedule_manage_scroll_refresh(cx);
            }
            Command::Edit => {
                self.manager.edit_selected();
                self.prefs_watch.manage_scroll = ScrollHandle::new();
                Self::schedule_manage_scroll_refresh(cx);
            }
            Command::Hide => self.manager.toggle_hidden(),
            Command::Remove => match self.manager.tab {
                ManageTab::Lenses => self.manager.delete_or_restore(false),
                ManageTab::Hosts => self.manager.remove_host(),
            },
            Command::Restore => self.manager.delete_or_restore(true),
            Command::Target => {
                let hosts: Vec<(String, Option<baro_core::hosts::PeerOrigin>)> = self
                    .live_prefer_host_targets()
                    .into_iter()
                    .map(|(label, origin)| (label, Some(origin)))
                    .collect();
                self.manager.cycle_prefer_host_targets(&hosts);
            }
            Command::Prefer => self.manager.prefer_for_host(),
            Command::Lens(field) => {
                self.manager.focus_lens_field(field);
                if !field.is_text() && field != LensField::Metrics {
                    self.manager.cycle_field(true);
                }
                self.scroll_active_lens_field_into_view();
            }
            Command::Metric(metric) => {
                self.manager.focus_lens_field(LensField::Metrics);
                self.manager.toggle_metric(Some(metric));
                self.scroll_active_lens_field_into_view();
            }
            Command::Host(field) => self.manager.focus_host_field(field),
            Command::Preview => self.manager.submit_draft(),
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
            self.run_management(job, cx);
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
            "u" if !lens => Command::ActivateHost,
            "b" => Command::Backup,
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
        match key {
            "tab" => {
                self.manager.focus_next(!ks.modifiers.shift);
                self.scroll_active_lens_field_into_view();
            }
            "enter" => {
                if self.manager.pair.accept_draft.is_some() {
                    self.manage(Command::PairSubmitAccept, cx);
                    return;
                }
                self.manager.submit_draft();
            }
            "backspace" => {
                self.manager.backspace();
            }
            "left" | "right" => self.manager.cycle_field(key == "right"),
            "u" if modified => {
                self.manager.clear_field();
            }
            "v" if modified => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.manager.type_text(&text);
                }
            }
            "p" if modified => {
                self.manage(Command::Probe, cx);
                return;
            }
            "space"
                if self
                    .manager
                    .lens_draft
                    .as_ref()
                    .is_some_and(|d| d.field == LensField::Metrics) =>
            {
                self.manager.toggle_metric(None);
            }
            _ if !modified && !ks.modifiers.alt => {
                if key == "space" {
                    self.manager.type_text(" ");
                } else if let Some(text) = ks
                    .key_char
                    .as_deref()
                    .or_else(|| (key.chars().count() == 1).then_some(key))
                {
                    self.manager.type_text(text);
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
                let preview = book.evaluate(idx, &sample);
                let readings = super::build_subsystem_rows(&sample, &preview)
                    .iter()
                    .map(|r| format!("{} {}", r.label, r.primary))
                    .collect::<Vec<_>>()
                    .join("   ");
                content = content.child(
                    div()
                        .flex_shrink_0()
                        .py_1()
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
                let row_label = if detail.is_empty() {
                    r.name.clone()
                } else {
                    format!("{}    {detail}", r.name)
                };
                content = content.child(control(row_label, m.selected == i, Command::Select(i)));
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
            return self.management_hosts_list(content, footer, control);
        }
        for (name, action) in actions {
            footer = footer.child(control(name.to_owned(), false, action));
        }
        (content, footer)
    }

    fn management_hosts_list(
        &self,
        mut content: Stateful<Div>,
        mut footer: Div,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> (Stateful<Div>, Div) {
        let m = &self.manager;
        let mut actions = vec![
            ("Add host", Command::New),
            ("Pair & access grants", Command::PairOpenPanel),
        ];
        if m.hosts.list().is_empty() {
            content = content.child("Add a host to save its connection details on this device.");
        } else {
            if m.hosts
                .list()
                .get(m.selected)
                .is_some_and(|h| m.hosts.is_inactive(h.label.as_str()))
            {
                actions.push(("Connect", Command::ActivateHost));
            }
            actions.extend([
                ("Edit", Command::Edit),
                ("Daemon settings", Command::HostSettings),
                ("Diagnose", Command::DiagnoseHost),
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
            let suffix = if m.hosts.is_inactive(h.label.as_str()) {
                "  ·  Inactive (imported)"
            } else {
                ""
            };
            content = content.child(control(
                format!("{}    {endpoints}{suffix}", h.label.as_str()),
                m.selected == i,
                Command::Select(i),
            ));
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
                "Separate endpoints with commas. Saving updates this device’s registry and applies live.",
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

    fn management_sheet_parts(
        &self,
        title: String,
        pal: &GuiPalette,
        control: &impl Fn(String, bool, Command) -> Stateful<Div>,
    ) -> (Div, Stateful<Div>, Div) {
        let m = &self.manager;
        let mut content = div()
            .id("editor-rows")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.prefs_watch.manage_scroll)
            .flex()
            .flex_col()
            .gap_1()
            .pr_2();
        let mut footer = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1();
        let mut header = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title));
        if m.busy {
            content = content.child("Working…");
        } else if let Some(staged) = &m.staged {
            content = content.child(div().py_3().text_sm().child(staged.summary().to_owned()));
            footer = footer
                .child(control("Cancel".into(), false, Command::Cancel))
                .child(control("Confirm".into(), true, Command::Save));
        } else if m.editing() {
            (content, footer) = self.management_editing_content(content, footer, pal, control);
        } else if m.pair.open {
            (content, footer) = self.pair_panel_content(content, footer, pal, control);
        } else {
            let lenses = m.tab == ManageTab::Lenses;
            let switch = if lenses {
                "Manage hosts"
            } else {
                "Manage lenses"
            };
            header = header.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(control(switch.into(), false, Command::Tab))
                    .child(control("Back up or restore".into(), false, Command::Backup)),
            );
            (content, footer) = self.management_list(content, footer, control);
            footer = footer.child(control("Done".into(), true, Command::Cancel));
        }
        (header, content, footer)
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
        let (header, content, footer) = self.management_sheet_parts(title.clone(), pal, &control);
        let body = self.management_scrollable_body(content, pal);
        let card = div()
            .id("management-sheet")
            .role(Role::Dialog)
            .aria_label(title)
            .debug_selector(|| "baro-management".into())
            .max_w(px(610.))
            .w_full()
            .max_h_full()
            .min_h_0()
            .overflow_hidden()
            .bg(pal.bg_elevated)
            .border_1()
            .border_color(pal.border_hairline)
            .text_color(pal.text_primary)
            .text_xs()
            .p_4()
            .shadow_lg()
            .rounded_xl()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(body)
            .when_some(m.error.as_ref().or(m.notice.as_ref()), |el, notice| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_color(if m.error.is_some() {
                            pal.status_color(baro_core::types::HealthState::Stalled)
                        } else {
                            pal.text_secondary
                        })
                        .child(notice.clone()),
                )
            })
            .child(footer)
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(pal.text_secondary)
                    .child(m.hints()),
            );
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(pal.backdrop_scrim)
            .overflow_hidden()
            .p_3()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
    }

    fn management_scrollable_body(&self, content: Stateful<Div>, pal: &GuiPalette) -> Div {
        let scroll = &self.prefs_watch.manage_scroll;
        let max_scroll_y = (scroll.max_offset().y / px(1.0)).max(0.0);
        let viewport_h = (scroll.bounds().size.height / px(1.0)).max(0.0);
        let mut wrapper = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(content);
        if let Some((thumb_top, thumb_h)) =
            scrollbar_thumb_metrics(viewport_h, max_scroll_y, scroll.offset().y / px(1.0))
        {
            wrapper = wrapper.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .w(px(3.0))
                    .rounded_full()
                    .bg(pal.border_hairline)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(thumb_top))
                            .h(px(thumb_h))
                            .rounded_full()
                            .bg(pal.text_muted),
                    ),
            );
        }
        wrapper
    }
}

fn scrollbar_thumb_metrics(
    viewport_h: f32,
    max_scroll_y: f32,
    scroll_offset_y: f32,
) -> Option<(f32, f32)> {
    if !viewport_h.is_finite()
        || !max_scroll_y.is_finite()
        || max_scroll_y <= 0.5
        || viewport_h <= 0.5
    {
        return None;
    }
    let total_h = viewport_h + max_scroll_y;
    let min_thumb = 20.0_f32.min(viewport_h);
    let thumb_h = ((viewport_h / total_h) * viewport_h).clamp(min_thumb, viewport_h);
    let scrolled = if scroll_offset_y.is_finite() {
        (-scroll_offset_y).clamp(0.0, max_scroll_y)
    } else {
        0.0
    };
    let track_span = (viewport_h - thumb_h).max(0.0);
    let thumb_top = (scrolled / max_scroll_y) * track_span;
    Some((thumb_top, thumb_h))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    use baro_core::profiles::LensBook;
    use baro_core::types::HostId;
    use gpui::{TestAppContext, VisualTestContext, px, size};

    use super::super::{BaroGuiView, PrefsReadCoordinator, TelemetrySource};
    use crate::manage::{JobOutcome, ManageTab};
    use crate::state::GuiState;
    use crate::theme::{Density, GuiThemeMode};

    fn test_demo_source() -> TelemetrySource {
        TelemetrySource::DemoSingle {
            sim: baro_core::sim::SimCollector::new(1),
            tick_ms: 60_000,
            last_tick: std::time::Instant::now(),
        }
    }

    fn test_view(
        cx: &mut TestAppContext,
    ) -> Result<(gpui::Entity<BaroGuiView>, VisualTestContext), Box<dyn std::error::Error>> {
        let state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            BaroGuiView::new(state, test_demo_source(), window, cx)
        });
        let view = window.root(cx)?;
        let vcx = VisualTestContext::from_window(window.into(), cx);
        Ok((view, vcx))
    }

    fn registry_with(label: &str, uri: &str) -> Result<HostRegistry, Box<dyn std::error::Error>> {
        let mut reg = HostRegistry::default();
        reg.upsert(HostEntry {
            label: HostId::new(label)?,
            endpoints: vec![Endpoint::parse(uri)?],
            icon: None,
        });
        Ok(reg)
    }

    #[test]
    fn read_coordinator_serializes_disk_reads_and_generation_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let coordinator = PrefsReadCoordinator::default();
        let disk = Arc::new(Mutex::new("hosts-A"));
        let (t1_entered_tx, t1_entered_rx) = mpsc::channel::<()>();
        let (release_t1_tx, release_t1_rx) = mpsc::channel::<()>();
        let (t2_ready_tx, t2_ready_rx) = mpsc::channel::<()>();
        let t2_entered_lock = Arc::new(AtomicBool::new(false));

        // Thread 1 (probe read) acquires `io_lock`, reads "hosts-A", and holds `io_lock`.
        let coord_probe = coordinator.clone();
        let disk_probe = Arc::clone(&disk);
        let probe_thread = thread::spawn(move || {
            coord_probe.read_with(|| {
                let snap = *disk_probe
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = t1_entered_tx.send(());
                let _ = release_t1_rx.recv_timeout(Duration::from_secs(3));
                snap
            })
        });

        t1_entered_rx.recv_timeout(Duration::from_secs(3))?;
        assert!(
            matches!(
                coordinator.try_lock_io_for_test(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "io_lock must be held by thread 1 before thread 2 starts"
        );

        // Thread 2 (slower poll) enters production `read_with` directly while Thread 1 holds
        // `io_lock`; production `read_with`'s `try_lock` observes `WouldBlock`, invokes the
        // `#[cfg(test)]` contention hook, and then blocks on `io_lock.lock()` before allocating
        // its generation. Moving `allocate_gen()` before locking deterministically fails below.
        coordinator.set_on_contended_for_test(move || {
            let _ = t2_ready_tx.send(());
        });
        let coord_poll = coordinator.clone();
        let disk_poll = Arc::clone(&disk);
        let t2_flag = Arc::clone(&t2_entered_lock);
        let poll_thread = thread::spawn(move || {
            coord_poll.read_with(|| {
                t2_flag.store(true, Ordering::Release);
                *disk_poll
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
        });

        // Fires strictly after Thread 2 observes `WouldBlock` against Thread 1's held `io_lock`.
        t2_ready_rx.recv_timeout(Duration::from_secs(3))?;
        assert!(
            matches!(
                coordinator.try_lock_io_for_test(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "io_lock must still be contended while thread 1 holds it"
        );
        assert!(
            !t2_entered_lock.load(Ordering::Acquire),
            "thread 2 must block on io_lock until thread 1 releases"
        );

        // Allocate `ui_barrier_gen` ONLY AFTER Thread 2 is demonstrably blocked waiting on
        // `io_lock`: proves `read_with` allocates its generation AFTER acquiring `io_lock`.
        let ui_barrier_gen = coordinator.allocate_gen();

        *disk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = "hosts-B";
        assert!(
            !t2_entered_lock.load(Ordering::Acquire),
            "thread 2 must still be waiting on io_lock before release"
        );
        release_t1_tx.send(())?;

        let (gen_probe, snap_probe) = probe_thread
            .join()
            .map_err(|_| "probe read thread panicked")?;
        let (gen_poll, snap_poll) = poll_thread
            .join()
            .map_err(|_| "poll read thread panicked")?;

        assert!(t2_entered_lock.load(Ordering::Acquire));
        assert_eq!(snap_probe, "hosts-A");
        assert_eq!(snap_poll, "hosts-B");
        assert!(
            gen_probe < ui_barrier_gen && ui_barrier_gen < gen_poll,
            "expected gen_probe ({gen_probe}) < ui_barrier ({ui_barrier_gen}) < gen_poll ({gen_poll})"
        );
        Ok(())
    }

    #[test]
    fn ui_load_and_save_do_not_block_while_background_read_holds_io_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;

        let coord = vcx.update(|_, cx| view.read(cx).prefs_watch.read_coordinator.clone());
        let (locked_tx, locked_rx) = mpsc::channel::<()>();
        let (unlock_tx, unlock_rx) = mpsc::channel::<()>();
        let blocker = thread::spawn(move || -> Result<(), mpsc::RecvTimeoutError> {
            let _guard = coord.lock_io_for_test();
            let _ = locked_tx.send(());
            unlock_rx.recv_timeout(Duration::from_secs(3))
        });
        locked_rx.recv_timeout(Duration::from_secs(3))?;

        // Opening Manage (`load_manager`) and kicking off a Manage lens save (`run_management`)
        // must return immediately on the UI thread without blocking on `io_lock`.
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.open_manager_tab(ManageTab::Lenses, cx);
                assert!(gui.manager.busy);
                // Reset busy to simulate starting a lens save while `io_lock` is still held.
                gui.manager.busy = false;
                gui.manager.new_lens();
                gui.manager.focus_lens_field(crate::manage::LensField::Name);
                gui.manager.clear_field();
                gui.manager.type_text("UiNonBlocking");
                gui.manager.submit_draft();
                gui.confirm_manager_now(cx);
                assert!(gui.manager.busy);
                assert!(gui.prefs_watch.lens_save_in_flight.is_some());
            });
        });

        assert!(
            unlock_tx.send(()).is_ok(),
            "blocker must still be waiting for explicit unlock (not timed out)"
        );
        blocker.join().map_err(|_| "blocker thread panicked")??;
        Ok(())
    }

    #[test]
    fn valid_poll_before_malformed_manage_load_updates_workspace_and_editor_and_keeps_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;
        let reg_old = registry_with("beta", "tcp://10.0.0.1:47621")?;
        let reg_new = registry_with("beta", "tcp://10.0.0.2:47621")?;
        let reg_newer = registry_with("beta", "tcp://10.0.0.3:47621")?;
        let ep_new = Endpoint::parse("tcp://10.0.0.2:47621")?;
        let ep_newer = Endpoint::parse("tcp://10.0.0.3:47621")?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.manager.open_tab(ManageTab::Hosts);
                let init_gen = gui.begin_external_preferences_read();
                gui.finish_load_manager(init_gen, Ok(LensBook::default()), Ok(reg_old));
                assert_eq!(gui.manager.hosts.list().len(), 1);

                // Poll B is allocated BEFORE `load_manager` C starts, and delivers while
                // `load_manager` is in flight (`BusyJobKind::Load`).
                let poll_b_gen = gui.begin_external_preferences_read();
                gui.manager.busy = true;
                gui.prefs_watch.busy_job = super::super::BusyJobKind::Load;

                assert!(!gui.apply_external_preferences_for_generation(
                    poll_b_gen,
                    Ok(LensBook::default()),
                    Ok(reg_new),
                ));

                // `load_manager` C encounters malformed hosts.json: both watcher/workspace AND
                // Manage editor must receive Poll B's valid endpoints AND keep C's error.
                let load_c_gen = gui.prefs_watch.allocate_read_gen();
                gui.finish_load_manager(
                    load_c_gen,
                    Ok(LensBook::default()),
                    Err(std::io::Error::other("corrupt hosts")),
                );

                assert_eq!(
                    gui.prefs_watch
                        .last_hosts
                        .as_ref()
                        .and_then(|r| r.get("beta"))
                        .map(|h| h.endpoints.as_slice()),
                    Some(std::slice::from_ref(&ep_new)),
                    "workspace watcher missed pre-load valid Poll B after malformed load_manager"
                );
                assert_eq!(
                    gui.manager
                        .hosts
                        .get("beta")
                        .map(|h| h.endpoints.as_slice()),
                    Some(std::slice::from_ref(&ep_new)),
                    "Manage editor missed pre-load valid Poll B after malformed load_manager"
                );
                assert!(
                    gui.manager
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("corrupt hosts")),
                    "expected malformed load error: {:?}",
                    gui.manager.error
                );

                // Also verify a valid poll allocated BEFORE a failed `load_manager` that arrives
                // AFTER `load_manager` completes still updates both workspace and editor while
                // keeping the newer malformed-file error.
                let late_valid_gen = gui.begin_external_preferences_read();
                let later_err_gen = gui.prefs_watch.allocate_read_gen();
                gui.manager.busy = true;
                gui.prefs_watch.busy_job = super::super::BusyJobKind::Load;
                gui.finish_load_manager(
                    later_err_gen,
                    Ok(LensBook::default()),
                    Err(std::io::Error::other("corrupt hosts 2")),
                );
                assert!(gui.apply_external_preferences_for_generation(
                    late_valid_gen,
                    Ok(LensBook::default()),
                    Ok(reg_newer),
                ));
                assert_eq!(
                    gui.manager
                        .hosts
                        .get("beta")
                        .map(|h| h.endpoints.as_slice()),
                    Some(std::slice::from_ref(&ep_newer))
                );
                assert!(
                    gui.manager
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("corrupt hosts 2")),
                    "late older valid poll cleared newer load error: {:?}",
                    gui.manager.error
                );
            });
        });
        Ok(())
    }

    #[test]
    fn duplicate_malformed_poll_still_advances_error_gen_over_older_valid_post_probe()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;
        let ep_old = Endpoint::parse("tcp://10.0.0.1:47621")?;
        let ep_new = Endpoint::parse("tcp://10.0.0.2:47621")?;
        let reg_old = registry_with("beta", "tcp://10.0.0.1:47621")?;
        let reg_new = registry_with("beta", "tcp://10.0.0.2:47621")?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.manager.open_tab(ManageTab::Hosts);
                let init_gen = gui.begin_external_preferences_read();
                gui.finish_load_manager(init_gen, Ok(LensBook::default()), Ok(reg_old));
                // Seed an existing load error with identical message `"corrupt hosts"`.
                let first_err_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    first_err_gen,
                    Ok(LensBook::default()),
                    Err(std::io::Error::other("corrupt hosts")),
                ));
                assert!(
                    gui.manager
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("corrupt hosts"))
                );

                // Start probe, then post-probe reads valid `reg_new` at gen 10 while a newer
                // malformed poll with the IDENTICAL error message arrives first at gen 11.
                gui.manager.select(0);
                assert!(gui.manager.probe().is_some());
                assert!(gui.manager.busy);
                let post_gen = gui.prefs_watch.allocate_read_gen();
                let dup_err_gen = gui.prefs_watch.allocate_read_gen();
                assert!(!gui.apply_external_preferences_for_generation(
                    dup_err_gen,
                    Ok(LensBook::default()),
                    Err(std::io::Error::other("corrupt hosts")),
                ));

                // Probe completes with older valid `post_gen < dup_err_gen`: Manage must update
                // valid hosts (and clear obsolete reachability) WITHOUT losing the load error!
                gui.finish_management(
                    JobOutcome::Probe {
                        label: String::from("beta"),
                        endpoints: vec![ep_old],
                        result: Ok(String::from("beta · 1 ms via tcp")),
                    },
                    Some((post_gen, Ok(reg_new))),
                    None,
                    false,
                    cx,
                );

                assert_eq!(
                    gui.manager
                        .hosts
                        .get("beta")
                        .map(|h| h.endpoints.as_slice()),
                    Some(std::slice::from_ref(&ep_new)),
                    "valid post-probe read did not update Manage hosts"
                );
                assert!(
                    !gui.manager
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.contains("reachable")),
                    "obsolete probe reachability leaked: {:?}",
                    gui.manager.notice
                );
                assert!(
                    gui.manager
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("corrupt hosts")),
                    "older valid post-probe read cleared newer deduplicated load error: {:?}",
                    gui.manager.error
                );
            });
        });
        Ok(())
    }

    #[test]
    fn closing_panel_applies_pending_lenses_while_preserving_newer_invalid_lenses_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        use barod::preferences::{LensEdit, preview_lens};

        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;
        let base_book = LensBook::default();
        let updated_book = preview_lens(
            &base_book,
            &LensEdit::Create {
                from: String::from("Default"),
                name: String::from("PendingPanelLens"),
            },
        )?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                // Open panel so valid lens updates are deferred into `pending_lenses`.
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: 0,
                    undo: None,
                });
                let valid_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    valid_gen,
                    Ok(updated_book.clone()),
                    Ok(HostRegistry::default()),
                ));
                assert!(!gui.state.lenses.visible().any(|n| n == "PendingPanelLens"));

                // Receive a newer malformed `lenses.json` while panel is open.
                let err_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    err_gen,
                    Err(std::io::Error::other("unexpected EOF")),
                    Ok(HostRegistry::default()),
                ));
                assert!(
                    gui.state
                        .lens_notice
                        .as_deref()
                        .is_some_and(|n| n.starts_with("Invalid lenses.json"))
                );

                // Close panel -> pending lenses apply AND the newer malformed-file warning stays
                // visible until a newer valid read succeeds.
                gui.state.dismiss_panel();
                assert!(gui.apply_pending_lenses_if_ready());
                assert!(gui.state.lenses.visible().any(|n| n == "PendingPanelLens"));
                assert!(
                    gui.state
                        .lens_notice
                        .as_deref()
                        .is_some_and(|n| n.starts_with("Invalid lenses.json")
                            && n.contains("unexpected EOF")),
                    "closing panel wiped newer malformed lenses.json warning: {:?}",
                    gui.state.lens_notice
                );

                // A newer valid read clears the warning cleanly.
                let recovery_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    recovery_gen,
                    Ok(updated_book),
                    Ok(HostRegistry::default()),
                ));
                assert_eq!(gui.state.lens_notice, None);
            });
        });
        Ok(())
    }

    #[test]
    fn cancelling_lens_preview_preserves_active_invalid_lenses_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                assert_eq!(gui.state.lens, 0);
                // Open Lens preview panel and preview lens 1.
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: 0,
                    undo: None,
                });
                gui.state.set_lens(1);
                assert_eq!(gui.state.lens, 1);

                // Receive malformed `lenses.json` (with NO pending valid book).
                let err_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    err_gen,
                    Err(std::io::Error::other("broken json")),
                    Ok(HostRegistry::default()),
                ));
                assert!(
                    gui.state
                        .lens_notice
                        .as_deref()
                        .is_some_and(|n| n.starts_with("Invalid lenses.json"))
                );

                // Press Escape (`dismiss_panel`) to cancel preview back to lens 0: warning stays!
                gui.state.dismiss_panel();
                assert_eq!(gui.state.lens, 0);
                assert!(
                    gui.state.lens_notice.as_deref().is_some_and(|n| n
                        .starts_with("Invalid lenses.json")
                        && n.contains("broken json")),
                    "cancelling lens preview wiped active Invalid lenses.json warning: {:?}",
                    gui.state.lens_notice
                );

                // Newer valid read clears the warning cleanly.
                let ok_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    ok_gen,
                    Ok(LensBook::default()),
                    Ok(HostRegistry::default()),
                ));
                assert_eq!(gui.state.lens_notice, None);
            });
        });
        Ok(())
    }

    #[test]
    fn closing_manage_restores_active_invalid_lenses_and_hosts_warnings()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.manager.open_tab(ManageTab::Lenses);
                gui.manager.busy = false;

                // Malformed `lenses.json` and `hosts.json` first observed while Manage is open.
                let err_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    err_gen,
                    Err(std::io::Error::other("broken lenses")),
                    Err(std::io::Error::other("broken hosts")),
                ));
                assert_eq!(gui.state.lens_notice, None);
                assert_eq!(gui.state.host_notice, None);

                // Closing Manage via Cancel restores both active invalid-file warnings.
                gui.manage(super::Command::Cancel, cx);
                assert!(!gui.manager.open);
                assert!(
                    gui.state.lens_notice.as_deref().is_some_and(|n| n
                        .starts_with("Invalid lenses.json")
                        && n.contains("broken lenses")),
                    "expected restored lenses warning on Manage close, got {:?}",
                    gui.state.lens_notice
                );
                assert!(
                    gui.state.host_notice.as_deref().is_some_and(|n| n
                        .starts_with("Invalid hosts.json")
                        && n.contains("broken hosts")),
                    "expected restored hosts warning on Manage close, got {:?}",
                    gui.state.host_notice
                );

                // Clean reload clears both restored warnings.
                let ok_gen = gui.begin_external_preferences_read();
                assert!(gui.apply_external_preferences_for_generation(
                    ok_gen,
                    Ok(LensBook::default()),
                    Ok(HostRegistry::default()),
                ));
                assert_eq!(gui.state.lens_notice, None);
                assert_eq!(gui.state.host_notice, None);
            });
        });
        Ok(())
    }

    #[test]
    fn demo_host_mutation_reconciles_deleted_prefer_host_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
                // Demo / single-host view has no `live_session`, so `sync_live_hosts` returns early.
                assert!(gui.prefs_watch.live_session.is_none());
                let reg_alpha = registry_with("alpha", "tcp://127.0.0.1:47621")?;
                gui.manager.open_tab(ManageTab::Lenses);
                gui.manager.busy = false;
                gui.manager
                    .apply_loaded(Ok(LensBook::default()), Ok(reg_alpha));
                gui.manager.set_prefer_host(
                    Some(String::from("alpha")),
                    Some(baro_core::hosts::PeerOrigin::Registry {
                        key: HostId::new("alpha")?,
                    }),
                );
                gui.manager.prefer_for_host();
                assert!(gui.manager.staged.is_some());

                // Complete a host removal saving an empty registry in demo mode:
                // `finish_management` must reconcile `prefer_host` back to active `local` and clear
                // the stale staged Prefer even though `sync_live_hosts` returned false.
                let done_gen = gui.begin_external_preferences_read();
                gui.finish_management(
                    crate::manage::JobOutcome::Host(Ok(HostRegistry::default())),
                    None,
                    Some(done_gen),
                    false,
                    cx,
                );
                assert_eq!(gui.manager.prefer_host.as_deref(), Some("local"));
                assert_eq!(
                    gui.manager.prefer_host_origin(),
                    Some(&baro_core::hosts::PeerOrigin::Local)
                );
                assert!(gui.manager.staged.is_none());
                Ok(())
            })
        })?;
        Ok(())
    }

    #[test]
    fn finish_load_manager_uses_newer_stashed_poll_without_dropping_active_host_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::sim::{SimCollector, SimScenario};
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut cx = TestAppContext::single();
        let reg_beta = registry_with("beta", "tcp://127.0.0.1:1")?;
        let session = LiveSessionConfig::new(Some(String::from("beta")), Vec::new(), false, 1_000);
        let plan = session.build_initial_plan(&reg_beta)?;
        let mut state = GuiState::with_peers(
            plan.initial_slots.clone(),
            plan.active_idx,
            GuiThemeMode::Dark,
            Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan);
        let beta_snap =
            SimCollector::with_scenario(17, SimScenario::AgentsMemory).preseed_history(2);
        for frame in beta_snap {
            state.push_peer_snapshot(plan.active_idx, frame);
        }
        assert_eq!(state.active_view().host_label, "beta");
        assert_eq!(state.history().len(), 2);

        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, reg_beta.clone());
            gui
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.manager.open_tab(ManageTab::Hosts);
                gui.manager.busy = true;
                gui.prefs_watch.busy_job = super::super::BusyJobKind::Load;

                // Reverse delivery: Manage read got older gen 10 (missing `beta`), while a
                // previously scheduled poll got newer gen 11 (retaining `beta`) and arrived first.
                let load_gen_10 = gui.prefs_watch.allocate_read_gen();
                let poll_gen_11 = gui.prefs_watch.allocate_read_gen();
                assert!(!gui.apply_external_preferences_for_generation(
                    poll_gen_11,
                    Ok(LensBook::default()),
                    Ok(reg_beta.clone()),
                ));

                // `finish_load_manager` must pick winning gen 11 BEFORE mutating workspace so
                // older gen 10 never drops `beta`'s history or switches focus to `local`.
                gui.finish_load_manager(
                    load_gen_10,
                    Ok(LensBook::default()),
                    Ok(HostRegistry::default()),
                );

                assert_eq!(gui.state.active_view().host_label, "beta");
                assert_eq!(gui.state.history().len(), 2);
                assert_eq!(gui.state.host_notice, None);
                assert!(gui.manager.hosts.get("beta").is_some());
            });
        });
        Ok(())
    }

    #[test]
    fn newer_malformed_poll_does_not_discard_valid_post_probe_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = test_view(&mut cx)?;
        let ep_old = Endpoint::parse("tcp://10.0.0.1:47621")?;
        let ep_new = Endpoint::parse("tcp://10.0.0.2:47621")?;
        let reg_old = registry_with("beta", "tcp://10.0.0.1:47621")?;
        let reg_new = registry_with("beta", "tcp://10.0.0.2:47621")?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.manager.open_tab(ManageTab::Hosts);
                let init_gen = gui.begin_external_preferences_read();
                gui.finish_load_manager(init_gen, Ok(LensBook::default()), Ok(reg_old));
                gui.manager.select(0);
                let probe_job = gui.manager.probe();
                assert!(probe_job.is_some());
                assert!(gui.manager.busy);

                // Post-probe read observes valid changed endpoints at `post_gen`, then a newer
                // malformed poll at `err_gen > post_gen` arrives on the UI thread FIRST.
                let post_gen = gui.prefs_watch.allocate_read_gen();
                let err_gen = gui.prefs_watch.allocate_read_gen();
                assert!(gui.apply_external_preferences_for_generation(
                    err_gen,
                    Ok(LensBook::default()),
                    Err(std::io::Error::other("later corrupt hosts")),
                ));

                // Now probe completes with old-endpoint reachability + valid `post_probe_hosts`:
                // valid `post_probe_hosts` must apply (updating Manage + invalidating obsolete
                // reachability) while preserving the newer malformed-file error.
                gui.finish_management(
                    JobOutcome::Probe {
                        label: String::from("beta"),
                        endpoints: vec![ep_old],
                        result: Ok(String::from("beta · 1 ms via tcp")),
                    },
                    Some((post_gen, Ok(reg_new))),
                    None,
                    false,
                    cx,
                );

                assert_eq!(
                    gui.manager
                        .hosts
                        .get("beta")
                        .map(|h| h.endpoints.as_slice()),
                    Some(std::slice::from_ref(&ep_new)),
                    "newer malformed poll blocked valid post-probe host endpoints"
                );
                assert!(
                    !gui.manager
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.contains("reachable")),
                    "obsolete probe reachability survived valid post-probe read: {:?}",
                    gui.manager.notice
                );
                assert!(
                    gui.manager
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("later corrupt hosts")),
                    "newer malformed poll error should remain visible: {:?}",
                    gui.manager.error
                );
            });
        });
        Ok(())
    }

    fn tab_to_last_lens_field(
        vcx: &mut VisualTestContext,
        view: &gpui::Entity<BaroGuiView>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                for _ in 0..(crate::manage::LensField::ALL.len() - 1) {
                    gui.manager.focus_next(true);
                    gui.scroll_active_lens_field_into_view();
                }
                cx.notify();
            });
        });
        vcx.refresh()?;
        Ok(())
    }

    #[test]
    fn manage_lenses_defaults_to_active_demo_host_and_scrolls_new_lens_form_at_900x420()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::PeerOrigin;

        let mut cx = TestAppContext::single();
        let (slots, hosts) = super::super::demo_multi_host_collectors();
        let state = GuiState::with_peers(slots, 1, GuiThemeMode::Dark, Density::Comfortable, None);
        assert_eq!(state.active_view().host_label, "linux-ml");
        let window = cx.open_window(size(px(900.0), px(420.0)), |window, cx| {
            BaroGuiView::new(
                state,
                TelemetrySource::DemoMulti {
                    hosts,
                    tick_ms: 60_000,
                    last_tick: std::time::Instant::now(),
                },
                window,
                cx,
            )
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.open_manager_tab(ManageTab::Lenses, cx);
                gui.manager.busy = false;
                assert_eq!(gui.manager.prefer_host.as_deref(), Some("linux-ml"));
                assert_eq!(
                    gui.manager.prefer_host_origin(),
                    Some(&PeerOrigin::Registry {
                        key: HostId::new("linux-ml").unwrap_or_else(|_| HostId::localhost()),
                    })
                );
                assert!(
                    gui.manager.hints().contains("Shift+P"),
                    "Manage lenses hints must mention Shift+P: {}",
                    gui.manager.hints()
                );

                // Open New lens draft and render at 900x420; the scrollable form body must
                // report non-zero vertical scroll capacity and allow Tab to reach the final fields
                // without clipping or panicking.
                gui.manager.new_lens();
                cx.notify();
            });
        });
        vcx.refresh()?;
        tab_to_last_lens_field(&mut vcx, &view)?;

        let (max_scroll_y, scroll_offset_y, focused_field, has_preview_without_sample) = vcx
            .update(|_, cx| {
                let gui = view.read(cx);
                (
                    gui.prefs_watch.manage_scroll.max_offset().y,
                    gui.prefs_watch.manage_scroll.offset().y,
                    gui.manager.lens_draft.as_ref().map(|d| d.field),
                    gui.has_lens_preview_row(),
                )
            });
        assert_eq!(focused_field, Some(crate::manage::LensField::CpuPsiWarning));
        assert!(!has_preview_without_sample);
        assert!(
            max_scroll_y > px(0.0),
            "New lens form at 900x420 should have scrollable overflow rather than clipping, got {max_scroll_y:?}"
        );
        assert!(
            scroll_offset_y < px(0.0),
            "Tabbing to CPU PSI warning % without a preview row must scroll the form down, got offset {scroll_offset_y:?}"
        );

        // Seed a live sample so the trailing preview row renders, reset scroll, and verify
        // tabbing to CPU PSI warning % also scrolls cleanly when the preview row is present.
        let sample = baro_core::sim::SimCollector::with_scenario(
            7,
            baro_core::sim::SimScenario::MlDataloader,
        )
        .preseed_history(1)
        .into_iter()
        .next()
        .ok_or("expected seeded snapshot")?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.push_peer_snapshot(1, sample);
                gui.prefs_watch.manage_scroll.scroll_to_item(0);
                gui.manager.new_lens();
                cx.notify();
            });
        });
        vcx.refresh()?;
        tab_to_last_lens_field(&mut vcx, &view)?;

        let (scroll_offset_with_preview, has_preview_with_sample) = vcx.update(|_, cx| {
            let gui = view.read(cx);
            (
                gui.prefs_watch.manage_scroll.offset().y,
                gui.has_lens_preview_row(),
            )
        });
        assert!(has_preview_with_sample);
        assert!(
            scroll_offset_with_preview < px(0.0),
            "Tabbing to CPU PSI warning % with a preview row must scroll down, got {scroll_offset_with_preview:?}"
        );
        Ok(())
    }

    #[test]
    fn scrollbar_thumb_metrics_handles_short_viewports_without_panicking() {
        assert_eq!(super::scrollbar_thumb_metrics(0.0, 100.0, 0.0), None);
        assert_eq!(super::scrollbar_thumb_metrics(0.5, 100.0, 0.0), None);
        assert_eq!(super::scrollbar_thumb_metrics(100.0, 0.5, 0.0), None);
        assert_eq!(super::scrollbar_thumb_metrics(f32::NAN, 50.0, 0.0), None);
        assert_eq!(
            super::scrollbar_thumb_metrics(f32::INFINITY, 50.0, 0.0),
            None
        );

        for viewport_h in [0.6_f32, 5.0, 19.5, 20.0, 120.0] {
            for scroll_y in [0.0_f32, -25.0, -200.0, f32::NAN] {
                let metrics = super::scrollbar_thumb_metrics(viewport_h, 100.0, scroll_y);
                assert!(
                    metrics.is_some(),
                    "expected thumb metrics for viewport_h={viewport_h}"
                );
                if let Some((top, thumb_h)) = metrics {
                    assert!(
                        thumb_h > 0.0 && thumb_h <= viewport_h + 1e-4,
                        "thumb_h={thumb_h} out of bounds for viewport_h={viewport_h}"
                    );
                    assert!(
                        top >= 0.0 && top + thumb_h <= viewport_h + 1e-4,
                        "thumb [{top}, {}] exceeds viewport_h={viewport_h}",
                        top + thumb_h
                    );
                }
            }
        }
    }

    fn simultaneous_reload_fixture()
    -> Result<(LensBook, LensBook, HostRegistry), Box<dyn std::error::Error>> {
        let mut init_cfg = LensBook::default().config().clone();
        init_cfg
            .peer_hosts
            .insert(String::from("registry:lab"), String::from("Gaming"));
        if let Some(gaming) = init_cfg.profiles.iter_mut().find(|p| p.name == "Gaming") {
            gaming.hidden = true;
        }
        let initial_lenses = LensBook::try_from(init_cfg.clone())?;
        if let Some(gaming) = init_cfg.profiles.iter_mut().find(|p| p.name == "Gaming") {
            gaming.hidden = false;
        }
        init_cfg
            .hosts
            .insert(String::from("alias-x"), String::from("Server"));
        let next_lenses = LensBook::try_from(init_cfg)?;
        let mut next_registry = registry_with("lab", "tcp://10.0.0.1:47621")?;
        next_registry.upsert(HostEntry {
            label: HostId::new("alias-x")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
            icon: None,
        });
        Ok((initial_lenses, next_lenses, next_registry))
    }

    #[test]
    fn simultaneous_external_reload_applies_registry_lenses_then_live_peers()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::{PeerOrigin, PeerStatus};
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut cx = TestAppContext::single();
        let initial_registry = HostRegistry::default();
        let session = LiveSessionConfig::new(
            None,
            vec![String::from("alias-x=tcp://10.0.0.9:47621")],
            false,
            1_000,
        );
        let plan = session.build_initial_plan(&initial_registry)?;
        assert_eq!(
            plan.origins.get(1),
            Some(&PeerOrigin::CliAlias {
                label: HostId::new("alias-x")?,
            })
        );
        let (initial_lenses, next_lenses, next_registry) = simultaneous_reload_fixture()?;

        let slots = vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("alias-x")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(3),
                },
            ),
        ];
        let mut state = crate::state::GuiState::with_peers(
            slots,
            0,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(initial_registry.clone())
        .with_lenses(initial_lenses);
        let dev_idx = state
            .lenses
            .visible()
            .position(|v| v == "Development")
            .ok_or("Development missing")?;
        state.set_lens(dev_idx);

        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let window = cx.open_window(size(px(1000.0), px(700.0)), |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, initial_registry);
            gui
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                assert!(gui.apply_external_preferences(Ok(next_lenses), Ok(next_registry)));
                assert_eq!(gui.state.lens_label(), "Development");
                let labels: Vec<String> = gui
                    .state
                    .peer_summaries()
                    .iter()
                    .map(|p| p.label.as_str().to_owned())
                    .collect();
                let alias_idx = labels.iter().position(|l| l == "alias-x");
                assert!(alias_idx.is_some(), "missing alias-x in {labels:?}");
                if let Some(idx) = alias_idx {
                    gui.state.select_host(idx);
                    assert_eq!(gui.state.lens_label(), "Default");
                }
                let lab_idx = labels.iter().position(|l| l == "lab");
                assert!(lab_idx.is_some(), "missing lab in {labels:?}");
                if let Some(idx) = lab_idx {
                    gui.state.select_host(idx);
                    assert_eq!(gui.state.lens_label(), "Gaming");
                }
            });
        });
        Ok(())
    }

    #[test]
    fn deferred_reload_while_panel_open_initializes_new_host_after_panel_closes()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::PeerStatus;
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut cx = TestAppContext::single();
        let initial_registry = HostRegistry::default();
        let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let plan = session.build_initial_plan(&initial_registry)?;
        let (initial_lenses, next_lenses, next_registry) = simultaneous_reload_fixture()?;

        let state = crate::state::GuiState::with_peers(
            vec![(HostId::new("local")?, PeerStatus::Local)],
            0,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(initial_registry.clone())
        .with_lenses(initial_lenses);

        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let window = cx.open_window(size(px(1000.0), px(700.0)), |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, initial_registry);
            gui
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: 0,
                    undo: None,
                });
                assert!(gui.state.panel.is_some());
                assert!(gui.apply_external_preferences(Ok(next_lenses), Ok(next_registry)));
                assert_eq!(
                    gui.state.peer_summaries().len(),
                    1,
                    "live host sync must defer alongside pending_lenses while panel is open"
                );
                gui.state.dismiss_panel();
                assert!(gui.apply_pending_lenses_if_ready());
                let lab_idx = gui
                    .state
                    .peer_summaries()
                    .iter()
                    .position(|p| p.label.as_str() == "lab");
                assert!(lab_idx.is_some(), "lab must be synced once panel closes");
                if let Some(idx) = lab_idx {
                    gui.state.select_host(idx);
                    assert_eq!(gui.state.lens_label(), "Gaming");
                }
            });
        });
        Ok(())
    }

    #[test]
    fn gui_cli_alias_drops_legacy_preference_when_saved_host_added()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::PeerStatus;
        use barod::client::LiveSessionConfig;

        for combined_lens_change in [false, true] {
            let mut cx = TestAppContext::single();
            let initial_registry = HostRegistry::default();
            let session = LiveSessionConfig::new(
                None,
                vec![String::from("lab=tcp://10.0.0.9:47621")],
                false,
                1_000,
            );
            let plan = session.build_initial_plan(&initial_registry)?;
            let mut cfg = LensBook::default().config().clone();
            cfg.hosts
                .insert(String::from("lab"), String::from("Gaming"));
            let initial_lenses = LensBook::try_from(cfg.clone())?;
            if combined_lens_change
                && let Some(server) = cfg.profiles.iter_mut().find(|p| p.name == "Server")
            {
                server.hidden = true;
            }
            let next_lenses = LensBook::try_from(cfg)?;
            let next_registry = registry_with("lab", "tcp://10.0.0.1:47621")?;

            let slots = vec![
                (HostId::new("local")?, PeerStatus::Local),
                (
                    HostId::new("lab")?,
                    PeerStatus::Connected {
                        transport: String::from("tcp"),
                        rtt_ms: Some(3),
                    },
                ),
            ];
            let state = crate::state::GuiState::with_peers(
                slots,
                1,
                crate::theme::GuiThemeMode::Dark,
                crate::theme::Density::Comfortable,
                None,
            )
            .with_plan_endpoints(&plan)
            .with_host_registry(initial_registry)
            .with_lenses(initial_lenses.clone());
            assert_eq!(state.lens_label(), "Gaming");

            let window = cx.open_window(size(px(1000.0), px(700.0)), |window, cx| {
                BaroGuiView::new(state, test_demo_source(), window, cx)
            });
            let view = window.root(&mut cx)?;
            let mut vcx = VisualTestContext::from_window(window.into(), &cx);

            vcx.update(|_, cx| {
                view.update(cx, |gui, _| {
                    let _ = gui.apply_external_preferences(Ok(next_lenses), Ok(next_registry));
                    assert_eq!(
                        gui.state.lens_label(),
                        "Default",
                        "combined_lens_change={combined_lens_change}: --peer lab=... must drop legacy hosts['lab'] when saved lab is added"
                    );
                });
            });
        }
        Ok(())
    }

    #[test]
    fn panel_open_coalesces_remove_and_restore_without_dropping_active_host_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::sim::{SimCollector, SimScenario};
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut cx = TestAppContext::single();
        let reg_beta = registry_with("beta", "tcp://10.0.0.2:47621")?;
        let session = LiveSessionConfig::new(Some(String::from("beta")), Vec::new(), false, 1_000);
        let plan = session.build_initial_plan(&reg_beta)?;
        let mut state = crate::state::GuiState::with_peers(
            plan.initial_slots.clone(),
            plan.active_idx,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(reg_beta.clone());
        let seeded = SimCollector::with_scenario(17, SimScenario::AgentsMemory).preseed_history(2);
        for snap in seeded {
            state.push_peer_snapshot(1, snap);
        }
        assert_eq!(state.history().len(), 2);

        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, reg_beta.clone());
            gui
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        let orig_lenses = LensBook::default();
        let mut temp_cfg = orig_lenses.config().clone();
        if let Some(server) = temp_cfg.profiles.iter_mut().find(|p| p.name == "Server") {
            server.hidden = true;
        }
        let temp_lenses = LensBook::try_from(temp_cfg)?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: 0,
                    undo: None,
                });
                // Reload 1 removes active host `beta` and changes lenses; reload 2 restores both.
                let _ =
                    gui.apply_external_preferences(Ok(temp_lenses), Ok(HostRegistry::default()));
                let _ = gui.apply_external_preferences(Ok(orig_lenses), Ok(reg_beta));
                gui.state.dismiss_panel();
                let _ = gui.apply_pending_lenses_if_ready();
                assert_eq!(gui.state.active_view().host_label, "beta");
                assert_eq!(gui.state.host_notice, None);
                assert_eq!(gui.state.history().len(), 2);
            });
        });
        Ok(())
    }

    #[test]
    fn panel_preview_escape_does_not_restore_revoked_legacy_preference()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::PeerStatus;
        use barod::client::LiveSessionConfig;

        let mut cx = TestAppContext::single();
        let initial_reg = HostRegistry::default();
        let session = LiveSessionConfig::new(
            None,
            vec![String::from("lab=tcp://10.0.0.9:47621")],
            false,
            1_000,
        );
        let plan = session.build_initial_plan(&initial_reg)?;
        let mut cfg = LensBook::default().config().clone();
        cfg.hosts
            .insert(String::from("lab"), String::from("Gaming"));
        let lenses = LensBook::try_from(cfg)?;
        let slots = vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("lab")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(3),
                },
            ),
        ];
        let state = crate::state::GuiState::with_peers(
            slots,
            1,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(initial_reg)
        .with_lenses(lenses.clone());
        assert_eq!(state.lens_label(), "Gaming");

        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            BaroGuiView::new(state, test_demo_source(), window, cx)
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        let reg_with_lab = registry_with("lab", "tcp://10.0.0.1:47621")?;

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                let gaming_idx = gui.state.lens;
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: gaming_idx,
                    undo: None,
                });
                let compute_idx = gui
                    .state
                    .lenses
                    .visible()
                    .position(|v| v == "Compute")
                    .unwrap_or(0);
                gui.state.set_lens(compute_idx);
                // Registry-only reload adds saved `lab` while preview panel is open.
                let _ = gui.apply_external_preferences(Ok(lenses), Ok(reg_with_lab));
                // Escape restores preview original (`Gaming`), then flushes deferred registry diff.
                gui.state.dismiss_panel();
                let _ = gui.apply_pending_lenses_if_ready();
                assert_eq!(
                    gui.state.lens_label(),
                    "Default",
                    "Escape must not restore revoked legacy Gaming after saved lab was added"
                );
            });
        });
        Ok(())
    }

    #[test]
    fn gui_effective_visible_preference_unhide_and_hidden_legacy_revoke()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::PeerStatus;
        use barod::client::LiveSessionConfig;

        // (a) Unhiding a saved preferred `Gaming` lens moves a surviving peer from Default -> Gaming.
        let mut reg_lab = registry_with("lab", "tcp://10.0.0.1:47621")?;
        let session_a = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let plan_a = session_a.build_initial_plan(&reg_lab)?;
        let mut cfg_a = LensBook::default().config().clone();
        cfg_a
            .peer_hosts
            .insert(String::from("registry:lab"), String::from("Gaming"));
        if let Some(g) = cfg_a.profiles.iter_mut().find(|p| p.name == "Gaming") {
            g.hidden = true;
        }
        let hidden_book = LensBook::try_from(cfg_a.clone())?;
        if let Some(g) = cfg_a.profiles.iter_mut().find(|p| p.name == "Gaming") {
            g.hidden = false;
        }
        let unhidden_book = LensBook::try_from(cfg_a)?;
        let mut state_a = crate::state::GuiState::with_peers(
            plan_a.initial_slots.clone(),
            1,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan_a)
        .with_host_registry(reg_lab.clone())
        .with_lenses(hidden_book);
        assert_eq!(state_a.lens_label(), "Default");
        state_a.replace_lenses(unhidden_book);
        assert_eq!(state_a.lens_label(), "Gaming");

        // (b) Revoking an already-hidden legacy preference preserves a surviving peer's manual `Compute`.
        let session_b = LiveSessionConfig::new(
            None,
            vec![String::from("lab=tcp://10.0.0.9:47621")],
            false,
            1_000,
        );
        let empty_reg = HostRegistry::default();
        let plan_b = session_b.build_initial_plan(&empty_reg)?;
        let mut cfg_b = LensBook::default().config().clone();
        cfg_b
            .hosts
            .insert(String::from("lab"), String::from("Gaming"));
        if let Some(g) = cfg_b.profiles.iter_mut().find(|p| p.name == "Gaming") {
            g.hidden = true;
        }
        let hidden_legacy_book = LensBook::try_from(cfg_b)?;
        let slots_b = vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("lab")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(3),
                },
            ),
        ];
        let mut state_b = crate::state::GuiState::with_peers(
            slots_b,
            1,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan_b)
        .with_host_registry(empty_reg.clone())
        .with_lenses(hidden_legacy_book);
        let compute_idx = state_b
            .lenses
            .visible()
            .position(|v| v == "Compute")
            .ok_or("Compute missing")?;
        state_b.set_lens(compute_idx);
        assert_eq!(state_b.lens_label(), "Compute");
        reg_lab.upsert(HostEntry {
            label: HostId::new("lab")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
            icon: None,
        });
        state_b.set_host_registry(reg_lab);
        let _ = state_b.reconcile_preferences_after_registry_change(&empty_reg);
        assert_eq!(
            state_b.lens_label(),
            "Compute",
            "revoking an already-hidden legacy preference must preserve manual Compute selection"
        );
        Ok(())
    }

    #[test]
    fn open_settings_flushes_deferred_host_endpoint_before_resolving_backend()
    -> Result<(), Box<dyn std::error::Error>> {
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut cx = TestAppContext::single();
        let reg_tcp = registry_with("lab", "tcp://10.0.0.1:47621")?;
        let pair_uri = format!("pair://{}", "a".repeat(64));
        let reg_pair = registry_with("lab", &pair_uri)?;
        let session = LiveSessionConfig::new(Some(String::from("lab")), Vec::new(), false, 1_000);
        let plan = session.build_initial_plan(&reg_tcp)?;

        let state = crate::state::GuiState::with_peers(
            plan.initial_slots.clone(),
            plan.active_idx,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(reg_tcp.clone());

        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, reg_tcp);
            gui
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: 0,
                    undo: None,
                });
                // Replace active saved host `lab`'s endpoint from tcp -> pair while panel is open.
                let _ = gui.apply_external_preferences(Ok(LensBook::default()), Ok(reg_pair));
                // Opening Settings must flush deferred hosts BEFORE resolving the backend endpoint.
                gui.open_settings(cx);
                assert!(gui.settings.open);
                assert_eq!(gui.settings.target_label, "lab");
                assert_eq!(
                    gui.settings.transport.as_deref(),
                    Some("pair://aaaaaaaaaaaa.."),
                    "Settings must bind to the newly replaced pair:// endpoint instead of stale tcp://"
                );
                assert!(!gui.settings.is_unsupported);
            });
        });
        Ok(())
    }

    #[test]
    fn quick_glance_and_tray_host_switch_flush_deferred_host_removal_first()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::PeerOrigin;
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut cx = TestAppContext::single();
        let mut reg_both = registry_with("alpha", "tcp://10.0.0.1:47621")?;
        reg_both.upsert(HostEntry {
            label: HostId::new("beta")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
            icon: None,
        });
        let reg_beta_only = registry_with("beta", "tcp://10.0.0.2:47621")?;
        let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let plan = session.build_initial_plan(&reg_both)?;

        let state = crate::state::GuiState::with_peers(
            plan.initial_slots.clone(),
            0,
            crate::theme::GuiThemeMode::Dark,
            crate::theme::Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(reg_both.clone());

        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, reg_both);
            gui
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);

        let alpha_origin = PeerOrigin::Registry {
            key: HostId::new("alpha")?,
        };
        let beta_origin = PeerOrigin::Registry {
            key: HostId::new("beta")?,
        };

        vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                // With `[local, alpha, beta]` and a panel open, remove `alpha` externally.
                gui.state.panel = Some(crate::state::Panel::Lenses {
                    original: 0,
                    undo: None,
                });
                let _ = gui.apply_external_preferences(Ok(LensBook::default()), Ok(reg_beta_only));
                assert_eq!(gui.state.peer_summaries().len(), 3);

                // Quick Glance `h` (`cycle_host_flushing_deferred`) flushes removal first and
                // lands directly on `beta` instead of stale `alpha` / fallback `local`.
                gui.cycle_host_flushing_deferred();
                assert_eq!(gui.state.active_view().host_label, "beta");
                assert_eq!(gui.state.peer_summaries().len(), 2);

                // Tray / Quick Glance `SelectHost` for removed `alpha` returns false; `beta` stays valid.
                assert!(!gui.select_host_by_origin_flushing_deferred(&alpha_origin));
                assert!(gui.select_host_by_origin_flushing_deferred(&beta_origin));
                assert_eq!(gui.state.active_view().host_label, "beta");
            });
        });
        Ok(())
    }

    #[test]
    fn offline_report_mode_disables_manage_watchers_and_host_flush()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::hosts::{HostRegistry, PeerOrigin};

        let mut cx = TestAppContext::single();
        let (slots, _) = super::super::demo_multi_host_collectors();
        let state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
        let window = cx.open_window(size(px(1000.0), px(640.0)), |window, cx| {
            BaroGuiView::new(state, TelemetrySource::OfflineReport, window, cx)
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        let target_origin = PeerOrigin::Registry {
            key: HostId::new("linux-ml")?,
        };

        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                assert!(gui.is_offline_report_mode());
                let initial_host = gui.state.active_view().host_label.to_owned();

                gui.set_live_session(
                    barod::client::LiveSessionConfig::new(None, Vec::new(), false, 1_000),
                    HostRegistry::default(),
                );
                assert!(gui.prefs_watch.live_session.is_none());

                gui.open_manager_tab(ManageTab::Lenses, cx);
                assert!(!gui.manager.open);
                assert!(!gui.manager.busy);

                gui.open_settings(cx);
                assert!(!gui.settings.open);

                gui.prefs_watch.pending_lenses = Some(LensBook::default());
                assert!(!gui.apply_pending_lenses_if_ready());

                let mut updated_cfg = LensBook::default().config().clone();
                if let Some(compute) = updated_cfg
                    .profiles
                    .iter_mut()
                    .find(|p| p.name == "Compute")
                {
                    compute.hidden = true;
                }
                let updated_lenses = LensBook::try_from(updated_cfg).unwrap_or_default();
                let updated_reg =
                    registry_with("offline-blocked", "tcp://10.0.0.9:47621").unwrap_or_default();
                let read_gen = gui.begin_external_preferences_read();
                assert!(!gui.apply_external_preferences_for_generation(
                    read_gen,
                    Ok(updated_lenses),
                    Ok(updated_reg),
                ));
                assert!(gui.state.lenses.visible().any(|n| n == "Compute"));
                assert_eq!(gui.state.host_registry().hosts.len(), 0);

                assert!(!gui.reload_external_preferences_now(cx));
                assert!(!gui.is_refreshing_external_preferences());

                gui.cycle_host_flushing_deferred();
                assert_eq!(gui.state.active_view().host_label, initial_host);
                assert!(!gui.select_host_by_origin_flushing_deferred(&target_origin));
                assert_eq!(gui.state.active_view().host_label, initial_host);
            });
        });
        Ok(())
    }

    fn open_alpha_beta_live_view(
        cx: &mut TestAppContext,
        active_idx: usize,
        win_size: gpui::Size<gpui::Pixels>,
    ) -> Result<(gpui::Entity<BaroGuiView>, VisualTestContext), Box<dyn std::error::Error>> {
        use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

        let mut reg_both = registry_with("alpha", "tcp://10.0.0.1:47621")?;
        reg_both.upsert(HostEntry {
            label: HostId::new("beta")?,
            endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
            icon: None,
        });
        let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
        let plan = session.build_initial_plan(&reg_both)?;
        let manager = MultiHostManager::start_plan_with_config(
            &plan,
            ManagerConfig {
                handshake_timeout: Duration::from_millis(50),
                stream_read_timeout: Duration::from_millis(50),
                ..ManagerConfig::default()
            },
        );
        let state = GuiState::with_peers(
            plan.initial_slots.clone(),
            active_idx,
            GuiThemeMode::Dark,
            Density::Comfortable,
            None,
        )
        .with_plan_endpoints(&plan)
        .with_host_registry(reg_both.clone());
        let window = cx.open_window(win_size, |window, cx| {
            let mut gui = BaroGuiView::new(state, TelemetrySource::LiveMulti(manager), window, cx);
            gui.set_live_session(session, reg_both);
            gui
        });
        let view = window.root(cx)?;
        let vcx = VisualTestContext::from_window(window.into(), cx);
        Ok((view, vcx))
    }

    #[test]
    fn palette_keyboard_enter_blocks_removed_host_without_retargeting()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        let (view, mut vcx) = open_alpha_beta_live_view(&mut cx, 0, size(px(1000.0), px(640.0)))?;
        let reg_beta_only = registry_with("beta", "tcp://10.0.0.2:47621")?;
        vcx.refresh()?;

        vcx.update(|window, cx| {
            view.update(cx, |gui, cx| {
                gui.focus_handle.focus(window, cx);
                gui.toggle_palette_view();
                let cmds = gui.state.filtered_palette_commands();
                let alpha_idx = cmds
                    .iter()
                    .position(|cmd| cmd.action == crate::actions::GuiAction::SelectHost(1))
                    .ok_or("missing alpha SelectHost(1) palette entry")?;
                gui.state.palette_selected = alpha_idx;
                let _ = gui.apply_external_preferences(Ok(LensBook::default()), Ok(reg_beta_only));
                assert_eq!(gui.state.peer_summaries().len(), 2);
                Ok::<(), Box<dyn std::error::Error>>(())
            })
        })?;
        vcx.refresh()?;
        vcx.simulate_keystrokes("enter");
        vcx.refresh()?;

        vcx.update(|_, cx| {
            let gui = view.read(cx);
            assert!(
                gui.state.palette_open,
                "keyboard Enter on removed host must keep palette open"
            );
            assert_eq!(
                gui.state.active_view().host_label,
                "local",
                "keyboard Enter on removed host must not silently retarget to beta"
            );
            assert_eq!(
                gui.state.host_notice.as_deref(),
                Some("Highlighted host was removed; pick another host")
            );
        });
        Ok(())
    }

    #[test]
    fn live_host_removal_preserves_focus_and_scroll_identity()
    -> Result<(), Box<dyn std::error::Error>> {
        use baro_core::collector::Collector as _;

        let mut cx = TestAppContext::single();
        let (view, mut vcx) = open_alpha_beta_live_view(&mut cx, 2, size(px(1200.0), px(320.0)))?;
        let reg_beta_only = registry_with("beta", "tcp://10.0.0.2:47621")?;
        let mut sim = baro_core::sim::SimCollector::new(7);
        let snap = sim.collect()?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                gui.state.push_peer_snapshot(2, snap);
                cx.notify();
            });
        });
        vcx.refresh()?;

        let beta_key = gpui::SharedString::from("rail-host-registry:beta");
        let beta_offset = gpui::point(px(0.0), px(-42.0));
        let beta_scroll_before = vcx.update(|window, cx| {
            view.update(cx, |gui, cx| {
                assert_eq!(gui.state.active_view().host_label, "beta");
                assert_eq!(gui.state.active_host_index(), 2);
                let handle = gui
                    .workspace_focus
                    .handles
                    .get(&beta_key)
                    .map(|(_, h)| h.clone())
                    .ok_or("missing stable beta host focus handle")?;
                handle.focus(window, cx);
                assert!(handle.is_focused(window));
                let scroll = gui.active_workspace_scroll_handle();
                scroll.set_offset(beta_offset);
                Ok::<gpui::ScrollHandle, Box<dyn std::error::Error>>(scroll)
            })
        })?;
        vcx.refresh()?;

        // Remove preceding host `alpha`: `beta` shifts from index 2 -> 1, yet keeps its focus
        // handle and workspace scroll offset while `alpha`'s handle is retired.
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                let _ = gui.apply_external_preferences(Ok(LensBook::default()), Ok(reg_beta_only));
                cx.notify();
            });
        });
        vcx.refresh()?;
        vcx.update(|window, cx| {
            view.update(cx, |gui, _| {
                assert_eq!(gui.state.active_view().host_label, "beta");
                assert_eq!(gui.state.active_host_index(), 1);
                assert!(
                    !gui.workspace_focus
                        .handles
                        .contains_key(&gpui::SharedString::from("rail-host-registry:alpha"))
                );
                let beta_handle = gui
                    .workspace_focus
                    .handles
                    .get(&beta_key)
                    .map(|(_, h)| h.clone());
                assert!(
                    beta_handle.is_some_and(|h| h.is_focused(window)),
                    "removing preceding host alpha must keep focus on beta"
                );
                let scroll_after = gui.active_workspace_scroll_handle();
                assert_eq!(
                    scroll_after.offset(),
                    beta_offset,
                    "beta must retain its own scroll offset after index shift"
                );
                let probe_offset = gpui::point(px(0.0), px(-64.0));
                beta_scroll_before.set_offset(probe_offset);
                assert_eq!(
                    scroll_after.offset(),
                    probe_offset,
                    "beta must still reference the exact same underlying ScrollHandle"
                );
            });
        });

        // Remove the currently focused host `beta`: handle & scroll state retire cleanly.
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                let _ = gui.apply_external_preferences(
                    Ok(LensBook::default()),
                    Ok(HostRegistry::default()),
                );
                cx.notify();
            });
        });
        vcx.refresh()?;
        vcx.update(|window, cx| {
            let gui = view.read(cx);
            assert!(!gui.workspace_focus.handles.contains_key(&beta_key));
            assert!(!gui.workspace_scrolls.contains_key("registry:beta"));
            assert!(window.focused(cx).is_some());
        });
        Ok(())
    }

    #[test]
    fn live_lens_reorder_and_hide_preserve_and_recover_focus()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cx = TestAppContext::single();
        // Short window so the left rail overflows vertically and needs scroll-into-view.
        let mut init_cfg = LensBook::default().config().clone();
        if let Some(dev) = init_cfg
            .profiles
            .iter_mut()
            .find(|p| p.name == "Development")
        {
            dev.name = String::from("Énergie");
        }
        let state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable)
            .with_lenses(LensBook::try_from(init_cfg.clone())?);
        let window = cx.open_window(size(px(1100.0), px(280.0)), |window, cx| {
            BaroGuiView::new(state, test_demo_source(), window, cx)
        });
        let view = window.root(&mut cx)?;
        let mut vcx = VisualTestContext::from_window(window.into(), &cx);
        vcx.refresh()?;

        // Tab to `"Énergie"` (first custom lens, visible near top of overflowing rail).
        let energie_key = gpui::SharedString::from("rail-lens-énergie");
        let mut focused_energie = false;
        for _ in 0..24 {
            vcx.simulate_keystrokes("tab");
            vcx.refresh()?;
            if vcx.update(|window, cx| {
                view.read(cx)
                    .workspace_focus
                    .handles
                    .get(&energie_key)
                    .is_some_and(|(_, h)| h.is_focused(window))
            }) {
                focused_energie = true;
                break;
            }
        }
        assert!(focused_energie, "Tab should focus Unicode lens Énergie");

        // Reorder `"Énergie"` to the bottom AND case-only rename to `"énergie"`: focus stays on
        // the Unicode lens AND scroll-into-view reveals the moved row inside the rail viewport.
        let mut reordered_cfg = init_cfg;
        if let Some(pos) = reordered_cfg
            .profiles
            .iter()
            .position(|p| p.name == "Énergie")
        {
            let mut profile = reordered_cfg.profiles.remove(pos);
            profile.name = String::from("énergie");
            reordered_cfg.profiles.push(profile);
        }
        let last_idx = reordered_cfg.profiles.len().saturating_add(1);
        let reordered = LensBook::try_from(reordered_cfg)?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                let _ = gui.apply_external_preferences(Ok(reordered), Ok(HostRegistry::default()));
                cx.notify();
            });
        });
        vcx.refresh()?;
        vcx.refresh()?;

        assert_eq!(last_idx, 5);
        let row_bounds = vcx
            .debug_bounds("baro-rail-lens-5")
            .ok_or("missing reordered rail lens bounds")?;
        vcx.update(|window, cx| {
            let gui = view.read(cx);
            let viewport = gui.rail_scroll.bounds();
            assert!(
                gui.workspace_focus
                    .handles
                    .get(&energie_key)
                    .is_some_and(|(_, h)| h.is_focused(window)),
                "Unicode case-only rename + reorder must preserve focus on énergie"
            );
            assert!(
                row_bounds.top() >= viewport.top() && row_bounds.bottom() <= viewport.bottom(),
                "reordered focused lens must scroll back into rail viewport (row={row_bounds:?}, viewport={viewport:?})"
            );
        });

        // Hide the focused `"énergie"` lens externally: handle retires and focus recovers.
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                let mut hidden_cfg = gui.state.lenses.config().clone();
                if let Some(p) = hidden_cfg.profiles.iter_mut().find(|p| p.name == "énergie") {
                    p.hidden = true;
                }
                let hidden = LensBook::try_from(hidden_cfg)?;
                let _ = gui.apply_external_preferences(Ok(hidden), Ok(HostRegistry::default()));
                cx.notify();
                Ok::<(), Box<dyn std::error::Error>>(())
            })
        })?;
        vcx.refresh()?;
        vcx.update(|window, cx| {
            let gui = view.read(cx);
            assert!(!gui.workspace_focus.handles.contains_key(&energie_key));
            assert!(window.focused(cx).is_some());
        });
        Ok(())
    }
}
