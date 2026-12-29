//! Native settings backup and restore dialog: choose export or restore, sections, hosts and a
//! file, review the restore preview and conflicts, then confirm or cancel.

use std::fmt::Write as _;
use std::path::Path;

use baro_core::backup::{
    ALWAYS_EXCLUDED_SHORT, BackupSection, ConflictPolicy, EntryAction, EntryStatus, ExportReport,
    ExportSelection, PortableBackupDiff, RestoreSelection, SectionSet, SettingsBackup, host_filter,
};
use barod::backup::{
    BackupExportError, ExportError, RestorePreview, SettingsPaths, default_backup_path,
    expand_user_path, export_to_file, load_current, preview_backup, read_backup_file, restore,
};
use gpui::{
    Context, Div, Hsla, MouseButton, ScrollHandle, SharedString, Stateful, div, point, prelude::*,
    px,
};

use crate::theme::{GuiPalette, PlatformChrome};
use crate::view::{
    BaroGuiView, LiveStatusRegion, MONO_FONT, scroll_overflow_indicator, toolbar_btn,
};

/// Adjusts a modal scroll handle vertically by `delta_px` within its valid bounds.
pub(crate) fn scroll_handle_by(scroll: &ScrollHandle, delta_px: f32) {
    let cur = scroll.offset();
    let max_y = (scroll.max_offset().y / px(1.0)).max(0.0);
    let next_y = (cur.y / px(1.0) - delta_px).clamp(-max_y, 0.0);
    scroll.set_offset(point(cur.x, px(next_y)));
}

/// Whether the dialog writes a new backup file or restores from one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackupMode {
    #[default]
    Export,
    Restore,
}

/// One keyboard focus stop in the dialog, in visual order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupControl {
    Mode,
    Path,
    Section(BackupSection),
    Host(usize),
    Policy,
    Cancel,
    Primary,
}

/// Tone of the announced status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupTone {
    Info,
    Success,
    Error,
}

/// One option of a segmented control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupPick {
    Mode(BackupMode),
    Policy(ConflictPolicy),
}

/// What the view must do after the dialog handled input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupOutcome {
    Ignored,
    Changed,
    Close,
    Restored,
}

struct LoadedBackup {
    path: String,
    backup: SettingsBackup,
}

/// State of the backup and restore dialog.
pub struct BackupModal {
    pub open: bool,
    /// Settings files exported from and restored into. Tests point this at a temporary directory.
    pub paths: SettingsPaths,
    pub mode: BackupMode,
    pub path: String,
    pub sections: SectionSet,
    /// Host label and whether it is selected.
    pub hosts: Vec<(String, bool)>,
    pub policy: ConflictPolicy,
    pub focus: usize,
    pub status: Option<(BackupTone, String)>,
    /// Bumped on every status change so assistive technology re-announces repeated text.
    pub status_epoch: u64,
    confirm_replace: bool,
    loaded: Option<LoadedBackup>,
    preview: Option<RestorePreview>,
    pub(crate) scroll: ScrollHandle,
}

impl std::fmt::Debug for BackupModal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupModal")
            .field("open", &self.open)
            .field("mode", &self.mode)
            .field("focus", &self.focused())
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl BackupModal {
    /// A closed dialog reading and writing the given settings files.
    #[must_use]
    pub fn new(paths: SettingsPaths) -> Self {
        Self {
            open: false,
            paths,
            mode: BackupMode::Export,
            path: default_backup_path().display().to_string(),
            sections: SectionSet::all(),
            hosts: Vec::new(),
            policy: ConflictPolicy::Fail,
            focus: 0,
            status: None,
            status_epoch: 0,
            confirm_replace: false,
            loaded: None,
            preview: None,
            scroll: ScrollHandle::new(),
        }
    }

    /// Opens the dialog in export mode with the saved hosts listed.
    pub fn open(&mut self) {
        self.open = true;
        self.focus = 0;
        self.status = None;
        self.scroll = ScrollHandle::new();
        self.switch_mode(BackupMode::Export);
    }

    /// Closes the dialog and drops any loaded backup or pending preview.
    pub fn close(&mut self) {
        self.open = false;
        self.loaded = None;
        self.preview = None;
        self.confirm_replace = false;
    }

    /// Focus stops for the current mode and selection.
    #[must_use]
    pub fn controls(&self) -> Vec<BackupControl> {
        let mut controls = vec![BackupControl::Mode, BackupControl::Path];
        if self.mode == BackupMode::Export || self.loaded.is_some() {
            controls.extend(BackupSection::ALL.map(BackupControl::Section));
            if self.sections.contains(BackupSection::Hosts) {
                controls.extend((0..self.hosts.len()).map(BackupControl::Host));
            }
        }
        if self.mode == BackupMode::Restore && self.loaded.is_some() {
            controls.push(BackupControl::Policy);
        }
        controls.extend([BackupControl::Cancel, BackupControl::Primary]);
        controls
    }

    /// The control that keyboard input acts on.
    #[must_use]
    pub fn focused(&self) -> BackupControl {
        self.controls()
            .get(self.focus)
            .copied()
            .unwrap_or(BackupControl::Mode)
    }

    /// The restore preview on screen, if any.
    #[must_use]
    pub fn preview_diff(&self) -> Option<&PortableBackupDiff> {
        self.preview.as_ref().map(|p| &p.plan.diff)
    }

    /// Whether a backup file is loaded for restore.
    #[must_use]
    pub const fn is_loaded(&self) -> bool {
        self.loaded.is_some()
    }

    /// Label of the primary button for the current step.
    #[must_use]
    pub const fn primary_label(&self) -> &'static str {
        match (self.mode, self.loaded.is_some(), self.preview.is_some()) {
            (BackupMode::Export, ..) if self.confirm_replace => "Replace file",
            (BackupMode::Export, ..) => "Export",
            (BackupMode::Restore, false, _) => "Load backup",
            (BackupMode::Restore, true, false) => "Preview restore",
            (BackupMode::Restore, true, true) => "Restore",
        }
    }

    const fn cancel_label(&self) -> &'static str {
        if self.preview.is_some() {
            "Back"
        } else {
            "Cancel"
        }
    }

    fn announce(&mut self, tone: BackupTone, text: impl Into<String>) {
        self.status = Some((tone, text.into()));
        self.status_epoch = self.status_epoch.wrapping_add(1);
    }

    fn clamp_focus(&mut self) {
        self.focus = self.focus.min(self.controls().len().saturating_sub(1));
    }

    fn switch_mode(&mut self, mode: BackupMode) {
        self.mode = mode;
        self.loaded = None;
        self.preview = None;
        self.confirm_replace = false;
        self.hosts.clear();
        if mode == BackupMode::Restore {
            self.sections = SectionSet::empty();
        } else {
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
                Err(err) => self.announce(
                    BackupTone::Error,
                    format!("Could not read local settings: {err}"),
                ),
            }
        }
        self.clamp_focus();
    }

    fn move_focus(&mut self, forward: bool) {
        let len = self.controls().len().max(1);
        self.focus = if forward {
            (self.focus + 1) % len
        } else {
            (self.focus + len - 1) % len
        };
        self.scroll_focused_into_view();
    }

    fn form_child_index(&self, control: BackupControl) -> Option<usize> {
        let has_selection = self.mode == BackupMode::Export || self.loaded.is_some();
        let hosts_shown = has_selection && self.sections.contains(BackupSection::Hosts);
        let hosts_rows = if hosts_shown {
            1 + self.hosts.len().max(1)
        } else {
            0
        };
        match control {
            BackupControl::Mode => Some(0),
            BackupControl::Path => Some(1),
            BackupControl::Section(section) if has_selection => {
                let offset = BackupSection::ALL
                    .iter()
                    .position(|s| *s == section)
                    .unwrap_or(0);
                Some(3 + offset)
            }
            BackupControl::Host(idx) if hosts_shown && idx < self.hosts.len() => Some(8 + idx),
            BackupControl::Policy if self.mode == BackupMode::Restore && self.loaded.is_some() => {
                Some(7 + hosts_rows)
            }
            BackupControl::Section(_)
            | BackupControl::Host(_)
            | BackupControl::Policy
            | BackupControl::Cancel
            | BackupControl::Primary => None,
        }
    }

    fn preview_child_index(&self) -> usize {
        let has_selection = self.mode == BackupMode::Export || self.loaded.is_some();
        let mut idx = 2;
        if has_selection {
            idx += 5;
            if self.sections.contains(BackupSection::Hosts) {
                idx += 1 + self.hosts.len().max(1);
            }
        }
        if self.mode == BackupMode::Restore && self.loaded.is_some() {
            idx += 1;
        }
        // Skip the `Never included` line to reach the `Restore preview` region.
        idx + 1
    }

    fn scroll_focused_into_view(&self) {
        if let Some(idx) = self.form_child_index(self.focused()) {
            self.scroll.scroll_to_item(idx);
        }
    }

    fn scroll_by(&self, delta_px: f32) {
        scroll_handle_by(&self.scroll, delta_px);
    }

    /// Handles one key press. `key` uses GPUI key names (`tab`, `enter`, `space`, …).
    pub fn handle_key(
        &mut self,
        key: &str,
        shift: bool,
        command: bool,
        typed: Option<&str>,
    ) -> BackupOutcome {
        let on_path = self.focused() == BackupControl::Path;
        match key {
            "escape" => return self.cancel(),
            "tab" => self.move_focus(!shift),
            "up" => {
                self.focus = self.focus.saturating_sub(1);
                self.scroll_focused_into_view();
            }
            "down" => {
                self.focus = (self.focus + 1).min(self.controls().len().saturating_sub(1));
                self.scroll_focused_into_view();
            }
            "pageup" => self.scroll_by(-180.0),
            "pagedown" => self.scroll_by(180.0),
            "enter" if self.focused() == BackupControl::Cancel => return self.cancel(),
            "enter" => return self.primary(),
            "left" | "right" => self.step(self.focused(), key == "left"),
            "backspace" if on_path => {
                self.path.pop();
                self.path_edited();
            }
            "u" if on_path && command => {
                self.path.clear();
                self.path_edited();
            }
            _ if command => return BackupOutcome::Ignored,
            "space" if on_path => {
                self.path.push(' ');
                self.path_edited();
            }
            "space" => return self.activate(self.focused()),
            _ if on_path => {
                let Some(text) = typed.filter(|t| !t.chars().any(char::is_control)) else {
                    return BackupOutcome::Ignored;
                };
                self.path.push_str(text);
                self.path_edited();
            }
            _ => return BackupOutcome::Ignored,
        }
        BackupOutcome::Changed
    }

    /// Inserts pasted text into the file path.
    pub fn paste(&mut self, text: &str) {
        self.path.push_str(text.lines().next().unwrap_or_default());
        self.path_edited();
    }

    /// Focuses and operates a control, as a click or Space does.
    pub fn activate(&mut self, control: BackupControl) -> BackupOutcome {
        if let Some(idx) = self.controls().iter().position(|c| *c == control) {
            self.focus = idx;
        }
        match control {
            BackupControl::Cancel => return self.cancel(),
            BackupControl::Primary => return self.primary(),
            BackupControl::Path => {}
            other => self.step(other, false),
        }
        BackupOutcome::Changed
    }

    /// Picks one option of the mode or conflict-policy control, as a click does.
    pub fn pick(&mut self, pick: BackupPick) {
        match pick {
            BackupPick::Mode(mode) => {
                self.focus = 0;
                if mode != self.mode {
                    self.status = None;
                    self.switch_mode(mode);
                }
            }
            BackupPick::Policy(policy) => {
                if let Some(idx) = self
                    .controls()
                    .iter()
                    .position(|c| *c == BackupControl::Policy)
                {
                    self.focus = idx;
                }
                self.policy = policy;
                self.selection_changed();
            }
        }
    }

    fn step(&mut self, control: BackupControl, backward: bool) {
        match control {
            BackupControl::Mode => {
                let next = match self.mode {
                    BackupMode::Export => BackupMode::Restore,
                    BackupMode::Restore => BackupMode::Export,
                };
                self.status = None;
                self.switch_mode(next);
            }
            BackupControl::Section(section) => {
                let available = self
                    .loaded
                    .as_ref()
                    .map_or_else(SectionSet::all, |l| l.backup.sections());
                if available.contains(section) {
                    self.sections.toggle(section);
                    self.selection_changed();
                } else {
                    self.announce(
                        BackupTone::Info,
                        format!("This backup has no {}", section.label().to_lowercase()),
                    );
                }
            }
            BackupControl::Host(idx) => {
                if let Some((_, on)) = self.hosts.get_mut(idx) {
                    *on = !*on;
                    self.selection_changed();
                }
            }
            BackupControl::Policy => {
                self.policy = if backward {
                    self.policy.next().next()
                } else {
                    self.policy.next()
                };
                self.selection_changed();
            }
            BackupControl::Path | BackupControl::Cancel | BackupControl::Primary => {}
        }
    }

    fn selection_changed(&mut self) {
        self.confirm_replace = false;
        self.clamp_focus();
        if self.preview.take().is_some() {
            // Keep the control being operated on screen while the preview below it refreshes.
            self.run_preview();
            self.scroll_focused_into_view();
        }
    }

    fn path_edited(&mut self) {
        self.confirm_replace = false;
        self.preview = None;
        if self.loaded.take().is_some() {
            self.sections = SectionSet::empty();
            self.hosts.clear();
            self.focus = self.focus.min(1);
        }
    }

    fn cancel(&mut self) -> BackupOutcome {
        if self.preview.take().is_some() {
            self.announce(BackupTone::Info, "Restore cancelled. Nothing changed");
            self.clamp_focus();
            return BackupOutcome::Changed;
        }
        BackupOutcome::Close
    }

    /// Runs the primary action for the current step (export, load, preview or restore).
    pub fn primary(&mut self) -> BackupOutcome {
        if self.path.trim().is_empty() {
            self.announce(BackupTone::Error, "Enter a file path first");
            return BackupOutcome::Changed;
        }
        match self.mode {
            BackupMode::Export => self.export(),
            BackupMode::Restore => match &self.loaded {
                Some(loaded) if loaded.path == self.path && self.preview.is_some() => {
                    return self.confirm_restore();
                }
                Some(loaded) if loaded.path == self.path => {
                    self.run_preview();
                    if self.preview.is_some() {
                        self.scroll.scroll_to_item(self.preview_child_index());
                    }
                }
                _ => self.load(),
            },
        }
        BackupOutcome::Changed
    }

    fn export(&mut self) {
        let file = expand_user_path(&self.path);
        let selection = ExportSelection {
            sections: self.sections,
            hosts: host_filter(self.hosts.iter().map(|(label, on)| (label.as_str(), *on))),
        };
        let result = export_to_file(&self.paths, &selection, &file, self.confirm_replace);
        self.finish_export(&file, result);
    }

    fn finish_export(&mut self, file: &Path, result: Result<ExportReport, ExportError>) {
        match result {
            Ok(report) => {
                self.confirm_replace = false;
                let mut text = format!(
                    "Exported {} host(s) to {}",
                    report.hosts.len(),
                    file.display()
                );
                if !report.omitted_endpoints.is_empty() {
                    let _ = write!(
                        text,
                        ". Left out {} pairing or local socket route(s)",
                        report.omitted_endpoints.len()
                    );
                }
                self.announce(BackupTone::Success, text);
            }
            Err(ExportError::Exists(_)) => {
                self.confirm_replace = true;
                self.announce(
                    BackupTone::Info,
                    "That file exists. Press Enter or Replace file again to overwrite it",
                );
            }
            Err(ExportError::Write(BackupExportError::ExclusiveUnsupported(_))) => {
                self.confirm_replace = true;
                self.announce(
                    BackupTone::Info,
                    "This drive cannot guard against overwriting. Press Enter or Replace file again to write anyway",
                );
            }
            Err(err) => {
                self.confirm_replace = false;
                self.announce(BackupTone::Error, format!("Export failed: {err}"));
            }
        }
    }

    fn load(&mut self) {
        match read_backup_file(&expand_user_path(&self.path)) {
            Ok(backup) => {
                self.sections = backup.sections();
                self.hosts = backup
                    .hosts()
                    .iter()
                    .map(|h| (h.label.as_str().to_owned(), true))
                    .collect();
                self.preview = None;
                self.loaded = Some(LoadedBackup {
                    path: self.path.clone(),
                    backup,
                });
                self.announce(
                    BackupTone::Info,
                    "Backup loaded. Choose what to restore, then preview",
                );
            }
            Err(err) => {
                self.loaded = None;
                self.announce(BackupTone::Error, format!("Could not open backup: {err}"));
            }
        }
    }

    fn run_preview(&mut self) {
        let Some(loaded) = &self.loaded else { return };
        let selection = RestoreSelection {
            sections: self.sections,
            hosts: host_filter(self.hosts.iter().map(|(label, on)| (label.as_str(), *on))),
        };
        match preview_backup(&self.paths, &loaded.backup, &selection, self.policy) {
            Ok(preview) => {
                let diff = &preview.plan.diff;
                let text = diff.blocked_reason().map_or_else(
                    || format!("Preview: {}. Press Restore to apply", diff.counts.summary()),
                    |reason| format!("Restore blocked: {reason}"),
                );
                let tone = if diff.is_blocked() {
                    BackupTone::Error
                } else {
                    BackupTone::Info
                };
                self.preview = Some(preview);
                self.announce(tone, text);
            }
            Err(err) => self.announce(BackupTone::Error, format!("Preview failed: {err}")),
        }
    }

    fn confirm_restore(&mut self) -> BackupOutcome {
        let Some(preview) = &self.preview else {
            return BackupOutcome::Changed;
        };
        if let Some(reason) = preview.plan.diff.blocked_reason() {
            self.announce(BackupTone::Error, format!("Not restored: {reason}"));
            return BackupOutcome::Changed;
        }
        if !preview.plan.has_writes() {
            self.announce(
                BackupTone::Info,
                "Nothing to restore. Local settings already match",
            );
            return BackupOutcome::Changed;
        }
        match restore(&self.paths, &preview.current, &preview.plan) {
            Ok(report) => {
                let files: Vec<&str> = report.written.iter().map(|f| f.file_name()).collect();
                self.preview = None;
                self.announce(
                    BackupTone::Success,
                    format!("Restored {}", files.join(", ")),
                );
                BackupOutcome::Restored
            }
            Err(err) => {
                self.preview = None;
                self.announce(BackupTone::Error, err.to_string());
                BackupOutcome::Changed
            }
        }
    }
}

/// Renders the occluding backup and restore dialog.
pub(crate) fn render_backup_modal(
    modal: &BackupModal,
    pal: &GuiPalette,
    chrome: PlatformChrome,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let title = match modal.mode {
        BackupMode::Export => "Back up settings",
        BackupMode::Restore => "Restore settings",
    };
    let subtitle = "Local files only · Never runs remote operations or imports device trust";
    let (status_text, is_error) = modal.status.as_ref().map_or_else(
        || {
            (
                String::from("Choose what to include, then press Enter"),
                false,
            )
        },
        |(tone, text)| (text.clone(), *tone == BackupTone::Error),
    );
    let radius = chrome.control_radius_px;
    let controls = modal.controls();
    let focused = modal.focused();
    let ctl = |control: BackupControl| {
        (
            control,
            focused == control,
            controls.iter().position(|c| *c == control).unwrap_or(0),
        )
    };

    div()
        .id("backup-backdrop")
        .debug_selector(|| String::from("baro-backup-backdrop"))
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
            cx.listener(|this, _, _, cx| this.close_settings_backup(cx)),
        )
        .child(
            div()
                .id("backup-dialog")
                .role(gpui::Role::Dialog)
                .aria_label(title)
                .aria_description(subtitle)
                .debug_selector(|| String::from("baro-backup-dialog"))
                .w_full()
                .max_w(px(640.0))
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
                .child(render_header(title, subtitle, pal))
                .child(LiveStatusRegion::backup_status(
                    status_text,
                    is_error,
                    modal.status_epoch,
                    pal,
                ))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(render_form(modal, &ctl, pal, radius, cx))
                        .child(scroll_overflow_indicator(
                            modal.scroll.clone(),
                            pal.bg_rail,
                            pal,
                            "baro-backup-scroll-cue",
                        )),
                )
                .child(render_footer(modal, &ctl, pal, radius, cx)),
        )
}

fn render_header(title: &'static str, subtitle: &'static str, pal: &GuiPalette) -> Div {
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
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(pal.text_primary)
                .child(title),
        )
        .child(div().text_xs().text_color(pal.text_muted).child(subtitle))
}

fn render_footer(
    modal: &BackupModal,
    ctl: &impl Fn(BackupControl) -> Ctl,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Div {
    div()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_row()
        .justify_end()
        .gap_1p5()
        .child(action_button(
            ctl(BackupControl::Cancel),
            "backup-cancel-btn",
            modal.cancel_label(),
            ActionTone::Secondary,
            pal,
            radius,
            cx,
        ))
        .child(action_button(
            ctl(BackupControl::Primary),
            "backup-primary-btn",
            modal.primary_label(),
            if modal
                .preview_diff()
                .is_some_and(PortableBackupDiff::is_blocked)
            {
                ActionTone::Blocked
            } else {
                ActionTone::Primary
            },
            pal,
            radius,
            cx,
        ))
}

type Ctl = (BackupControl, bool, usize);

fn render_form(
    modal: &BackupModal,
    ctl: &impl Fn(BackupControl) -> Ctl,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let modes = [
        (
            "backup-mode-export",
            "Export",
            modal.mode == BackupMode::Export,
            BackupPick::Mode(BackupMode::Export),
        ),
        (
            "backup-mode-restore",
            "Restore",
            modal.mode == BackupMode::Restore,
            BackupPick::Mode(BackupMode::Restore),
        ),
    ];
    let mut form = div()
        .id("backup-form")
        .role(gpui::Role::Group)
        .aria_label("Backup options")
        .debug_selector(|| String::from("baro-backup-form"))
        .track_scroll(&modal.scroll)
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .child(field_row(
            "Mode",
            segmented(ctl(BackupControl::Mode), "Mode", &modes, pal, radius, cx),
            pal,
        ))
        .child(field_row(
            "File",
            path_input(modal, ctl(BackupControl::Path), pal, radius, cx),
            pal,
        ));

    if modal.mode == BackupMode::Export || modal.loaded.is_some() {
        form = append_selection_rows(form, modal, ctl, pal, cx);
    }
    if modal.mode == BackupMode::Restore && modal.loaded.is_some() {
        let policies = [
            ("backup-policy-fail", ConflictPolicy::Fail),
            ("backup-policy-skip", ConflictPolicy::Skip),
            ("backup-policy-overwrite", ConflictPolicy::Overwrite),
        ]
        .map(|(id, policy)| {
            (
                id,
                policy.label(),
                modal.policy == policy,
                BackupPick::Policy(policy),
            )
        });
        form = form.child(field_row(
            "On conflict",
            segmented(
                ctl(BackupControl::Policy),
                "On conflict",
                &policies,
                pal,
                radius,
                cx,
            ),
            pal,
        ));
    }
    form = form.child(muted_line(
        "backup-excluded",
        &format!("Never included: {ALWAYS_EXCLUDED_SHORT}"),
        pal,
    ));
    if let Some(preview) = &modal.preview {
        form = form.child(render_preview(preview, pal));
    }
    form
}

fn append_selection_rows(
    mut form: Stateful<Div>,
    modal: &BackupModal,
    ctl: &impl Fn(BackupControl) -> Ctl,
    pal: &GuiPalette,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let available = modal
        .loaded
        .as_ref()
        .map_or_else(SectionSet::all, |l| l.backup.sections());
    form = form.child(group_heading("Include", pal));
    for section in BackupSection::ALL {
        let present = available.contains(section);
        let label = if present {
            section.label().to_owned()
        } else {
            format!("{} (not in this backup)", section.label())
        };
        form = form.child(checkbox(
            ctl(BackupControl::Section(section)),
            SharedString::from(format!("backup-section-{}", section.as_str())),
            (
                label,
                Some(section.description()),
                modal.sections.contains(section),
                present,
            ),
            pal,
            cx,
        ));
    }
    if modal.sections.contains(BackupSection::Hosts) {
        form = form.child(group_heading("Hosts", pal));
        if modal.hosts.is_empty() {
            form = form.child(muted_line("backup-no-hosts", "No saved hosts", pal));
        }
        for (idx, (label, on)) in modal.hosts.iter().enumerate() {
            form = form.child(checkbox(
                ctl(BackupControl::Host(idx)),
                SharedString::from(format!("backup-host-{idx}")),
                (label.clone(), None, *on, true),
                pal,
                cx,
            ));
        }
    }
    form
}

fn focus_ring(el: Stateful<Div>, focused: bool, pal: &GuiPalette) -> Stateful<Div> {
    el.border_1()
        .border_color(if focused {
            pal.accent
        } else {
            gpui::transparent_black()
        })
        .when(
            focused,
            gpui::StatefulInteractiveElement::aria_active_descendant,
        )
}

fn field_row(label: &'static str, control: impl IntoElement, pal: &GuiPalette) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(92.0))
                .flex_shrink_0()
                .text_xs()
                .text_color(pal.text_secondary)
                .child(label),
        )
        .child(div().flex_1().min_w(px(0.0)).flex().child(control))
}

fn group_heading(label: &'static str, pal: &GuiPalette) -> Div {
    div()
        .pt_1()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(pal.text_secondary)
        .child(label)
}

fn muted_line(id: &'static str, text: &str, pal: &GuiPalette) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Label)
        .aria_label(text.to_owned())
        .aria_value(text.to_owned())
        .pt_0p5()
        .text_xs()
        .text_color(pal.text_muted)
        .child(text.to_owned())
}

fn segmented(
    (_, focused, index): Ctl,
    group_label: &'static str,
    segments: &[(&'static str, &'static str, bool, BackupPick)],
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let mut row = focus_ring(
        div()
            .id(SharedString::from(format!("backup-control-{index}")))
            .role(gpui::Role::RadioGroup)
            .aria_label(group_label)
            .rounded(px(radius))
            .p(px(1.0))
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1(),
        focused,
        pal,
    );
    for &(id, label, on, pick) in segments {
        row = row.child(
            toolbar_btn(
                id,
                label,
                on,
                pal,
                radius,
                cx.listener(move |this, _, _, cx| {
                    this.backup.pick(pick);
                    cx.notify();
                }),
            )
            .role(gpui::Role::RadioButton)
            .aria_toggled(on.into()),
        );
    }
    row
}

fn visible_path(path: &str, max_chars: usize) -> String {
    let total = path.chars().count();
    if total <= max_chars {
        return path.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let tail: String = path.chars().skip(total.saturating_sub(keep)).collect();
    format!("…{tail}")
}

fn path_input(
    modal: &BackupModal,
    (_, focused, _): Ctl,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let caret = if focused { "▏" } else { "" };
    let label = match modal.mode {
        BackupMode::Export => "Backup file to write",
        BackupMode::Restore => "Backup file to restore from",
    };
    let shown = visible_path(&modal.path, 58);
    focus_ring(
        div()
            .id("backup-path-input")
            .debug_selector(|| String::from("baro-backup-path"))
            .role(gpui::Role::TextInput)
            .aria_label(label)
            .aria_value(modal.path.clone())
            .w_full()
            .px_2()
            .py(px(3.0))
            .rounded(px(radius))
            .bg(pal.bg_window)
            .font_family(MONO_FONT)
            .text_xs()
            .text_color(pal.text_primary)
            .overflow_hidden()
            .whitespace_nowrap()
            .cursor_text()
            .on_click(cx.listener(|this, _, _, cx| {
                this.activate_backup_control(BackupControl::Path, cx);
            }))
            .child(format!("{shown}{caret}")),
        focused,
        pal,
    )
    .border_color(if focused {
        pal.accent
    } else {
        pal.border_hairline
    })
}

fn checkbox(
    (control, focused, _): Ctl,
    id: SharedString,
    (label, description, on, enabled): (String, Option<&'static str>, bool, bool),
    pal: &GuiPalette,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let checked = on && enabled;
    let selector = id.to_string();
    focus_ring(
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .role(gpui::Role::CheckBox)
            .aria_label(label.clone())
            .aria_toggled(checked.into())
            .when_some(
                description,
                gpui::StatefulInteractiveElement::aria_description,
            )
            .px_1p5()
            .py(px(2.0))
            .rounded(px(4.0))
            .min_w(px(0.0))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_xs()
            .cursor_pointer()
            .hover(|s| s.bg(pal.bg_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.activate_backup_control(control, cx)))
            .child(
                div()
                    .w(px(14.0))
                    .h(px(14.0))
                    .flex_shrink_0()
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(if checked {
                        pal.accent
                    } else if enabled {
                        pal.border_strong
                    } else {
                        pal.border_hairline
                    })
                    .bg(if checked { pal.accent } else { pal.bg_window })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(checked, |el| {
                        el.child(div().w(px(6.0)).h(px(6.0)).rounded(px(1.5)).bg(pal.bg_rail))
                    }),
            )
            .child(
                div()
                    .text_color(if enabled {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    })
                    .child(label),
            )
            .when_some(description.filter(|_| enabled), |el, d| {
                el.child(div().text_color(pal.text_muted).child(d))
            }),
        focused,
        pal,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionTone {
    Secondary,
    Primary,
    Blocked,
}

fn action_button(
    (control, focused, _): Ctl,
    id: &'static str,
    label: &'static str,
    tone: ActionTone,
    pal: &GuiPalette,
    radius: f32,
    cx: &mut Context<BaroGuiView>,
) -> Stateful<Div> {
    let blocked = tone == ActionTone::Blocked;
    let el = toolbar_btn(
        id,
        label,
        tone == ActionTone::Primary,
        pal,
        radius,
        cx.listener(move |this, _, _, cx| this.activate_backup_control(control, cx)),
    );
    let el = if blocked {
        el.bg(pal.bg_window)
            .border_color(pal.border_hairline)
            .text_color(pal.text_muted)
            .aria_description("Blocked until conflicts or missing lenses are resolved")
    } else {
        el
    };
    if focused {
        el.border_color(pal.accent)
            .text_color(if blocked {
                pal.text_secondary
            } else {
                pal.text_primary
            })
            .aria_active_descendant()
    } else {
        el
    }
}

fn preview_line(id: String, text: String, color: Hsla) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .role(gpui::Role::Label)
        .aria_label(text.clone())
        .aria_value(text.clone())
        .font_family(MONO_FONT)
        .text_xs()
        .text_color(color)
        .child(text)
}

fn render_preview(preview: &RestorePreview, pal: &GuiPalette) -> Stateful<Div> {
    let diff = &preview.plan.diff;
    let mut body = div()
        .id("backup-preview")
        .role(gpui::Role::Region)
        .aria_label("Restore preview")
        .debug_selector(|| String::from("baro-backup-preview"))
        .mt_2()
        .pt_2()
        .border_t_1()
        .border_color(pal.border_hairline)
        .flex()
        .flex_col()
        .gap_0p5()
        .child(group_heading("Restore preview", pal));
    let mut n = 0usize;
    let mut next_id = || {
        n += 1;
        format!("backup-preview-{n}")
    };
    for section in diff.sections.iter() {
        body = body.child(
            preview_line(
                next_id(),
                format!(
                    "{}  {}",
                    section.label(),
                    diff.counts_for(section).summary()
                ),
                pal.text_primary,
            )
            .pt_1()
            .font_weight(gpui::FontWeight::SEMIBOLD),
        );
        for entry in diff
            .entries
            .iter()
            .filter(|e| e.section == section && e.status != EntryStatus::Unchanged)
        {
            let change = entry.local.as_deref().map_or_else(
                || entry.incoming.clone(),
                |local| format!("{local} → {}", entry.incoming),
            );
            let color = if entry.action == EntryAction::BlocksRestore {
                pal.pressure
            } else {
                pal.text_secondary
            };
            body = body.child(preview_line(
                next_id(),
                format!(
                    "  {} {}: {change} ({})",
                    entry.status.label(),
                    entry.key,
                    entry.action.label()
                ),
                color,
            ));
        }
    }
    for missing in &diff.missing_lens_references {
        body = body.child(preview_line(
            next_id(),
            format!("Missing lens {} → {}", missing.key, missing.lens),
            pal.pressure,
        ));
    }
    body = append_preview_hosts(body, &diff.included_hosts, &mut next_id, pal);
    let (verdict, color) = preview_verdict(preview, pal);
    body.child(preview_line(next_id(), verdict, color).pt_1())
}

fn append_preview_hosts(
    mut body: Stateful<Div>,
    hosts: &[baro_core::backup::HostDetail],
    next_id: &mut impl FnMut() -> String,
    pal: &GuiPalette,
) -> Stateful<Div> {
    if hosts.is_empty() {
        return body;
    }
    body = body.child(
        preview_line(
            next_id(),
            String::from("Host details included"),
            pal.text_secondary,
        )
        .pt_1()
        .font_weight(gpui::FontWeight::SEMIBOLD),
    );
    for host in hosts {
        body = body.child(preview_line(next_id(), host.one_line(), pal.text_primary));
        for note in &host.notes {
            body = body.child(preview_line(
                next_id(),
                format!("    {note}"),
                pal.text_muted,
            ));
        }
    }
    body.child(preview_line(
        next_id(),
        String::from(
            "Import writes local files only; it never runs remote operations or imports device trust.",
        ),
        pal.text_secondary,
    ))
}

fn preview_verdict(preview: &RestorePreview, pal: &GuiPalette) -> (String, Hsla) {
    preview.plan.diff.blocked_reason().map_or_else(
        || {
            let files = preview.plan.target_files();
            if files.is_empty() {
                (
                    String::from("Nothing to restore. Local settings already match"),
                    pal.text_secondary,
                )
            } else {
                (
                    format!("Ready. Restore writes {}", files.join(", ")),
                    pal.text_primary,
                )
            }
        },
        |reason| (format!("Blocked: {reason}"), pal.pressure),
    )
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::*;

    #[test]
    fn only_exclusive_unsupported_arms_overwrite_confirmation() {
        let unsupported = || Error::from(ErrorKind::Unsupported);
        let file = Path::new("backup.json");
        let mut state = BackupModal::new(SettingsPaths::from_env());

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
