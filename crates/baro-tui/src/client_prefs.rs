//! Pure keyboard state machine for shared client presentation preferences (`preferences.json`).
//!
//! Edits shared presentation fields (`appearance`, `light_theme`, `dark_theme`, `motion`,
//! `cursor_trail`, `cursor_effect`, `glass`) and independent TUI `terminal_colors`, while keeping
//! GUI `window_density` independent and preserving unsaved drafts on conflicts or invalid files.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::preferences::{ClientPreferences, TerminalColors};

use crate::settings::SettingsBanner;

/// Focused row in the TUI Client Preferences screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientPrefsField {
    #[default]
    Appearance,
    LightTheme,
    DarkTheme,
    Motion,
    CursorTrail,
    CursorEffect,
    Glass,
    TerminalColors,
}

impl ClientPrefsField {
    pub const ALL: [Self; 8] = [
        Self::Appearance,
        Self::LightTheme,
        Self::DarkTheme,
        Self::Motion,
        Self::CursorTrail,
        Self::CursorEffect,
        Self::Glass,
        Self::TerminalColors,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Appearance => 0,
            Self::LightTheme => 1,
            Self::DarkTheme => 2,
            Self::Motion => 3,
            Self::CursorTrail => 4,
            Self::CursorEffect => 5,
            Self::Glass => 6,
            Self::TerminalColors => 7,
        }
    }

    #[must_use]
    pub const fn label(self, narrow: bool) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::LightTheme => "Light theme",
            Self::DarkTheme => "Dark theme",
            Self::Motion => "Motion",
            Self::CursorTrail => "Cursor trail",
            Self::CursorEffect => "Cursor effect",
            Self::Glass if narrow => "Glass chrome",
            Self::Glass => "Translucent chrome",
            Self::TerminalColors => "Terminal colors",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Appearance => Self::LightTheme,
            Self::LightTheme => Self::DarkTheme,
            Self::DarkTheme => Self::Motion,
            Self::Motion => Self::CursorTrail,
            Self::CursorTrail => Self::CursorEffect,
            Self::CursorEffect => Self::Glass,
            Self::Glass => Self::TerminalColors,
            Self::TerminalColors => Self::Appearance,
        }
    }

    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Appearance => Self::TerminalColors,
            Self::LightTheme => Self::Appearance,
            Self::DarkTheme => Self::LightTheme,
            Self::Motion => Self::DarkTheme,
            Self::CursorTrail => Self::Motion,
            Self::CursorEffect => Self::CursorTrail,
            Self::Glass => Self::CursorEffect,
            Self::TerminalColors => Self::Glass,
        }
    }

    /// Formats the field's value from `prefs` in sentence case.
    #[must_use]
    pub const fn value_label(self, prefs: &ClientPreferences) -> &'static str {
        match self {
            Self::Appearance => prefs.appearance.label(),
            Self::LightTheme => prefs.light_theme.label(),
            Self::DarkTheme => prefs.dark_theme.label(),
            Self::Motion => prefs.motion.label(),
            Self::CursorTrail => {
                if prefs.cursor_trail {
                    "On"
                } else {
                    "Off"
                }
            }
            Self::CursorEffect => prefs.cursor_effect.label(),
            Self::Glass => {
                if prefs.glass {
                    "On"
                } else {
                    "Off"
                }
            }
            Self::TerminalColors => prefs.terminal_colors.label(),
        }
    }

    /// Cycles this field forward or backward without affecting independent settings.
    pub const fn cycle(self, prefs: &mut ClientPreferences, forward: bool) {
        match self {
            Self::Appearance => {
                prefs.appearance = if forward {
                    prefs.appearance.next()
                } else {
                    prefs.appearance.prev()
                };
            }
            Self::LightTheme => prefs.light_theme = prefs.light_theme.toggle(),
            Self::DarkTheme => prefs.dark_theme = prefs.dark_theme.toggle(),
            Self::Motion => {
                prefs.motion = if forward {
                    prefs.motion.next()
                } else {
                    prefs.motion.prev()
                };
            }
            Self::CursorTrail => prefs.cursor_trail = !prefs.cursor_trail,
            Self::CursorEffect => prefs.cursor_effect = prefs.cursor_effect.toggle(),
            Self::Glass => prefs.glass = !prefs.glass,
            Self::TerminalColors => {
                prefs.terminal_colors = if forward {
                    prefs.terminal_colors.next()
                } else {
                    prefs.terminal_colors.prev()
                };
            }
        }
    }
}

/// Non-blocking I/O command requested by [`ClientPrefsEditor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientPrefsCommand {
    Reload {
        overwrite_draft: bool,
    },
    Save {
        expected: ClientPreferences,
        updated: ClientPreferences,
    },
}

/// Asynchronous result delivered back to [`ClientPrefsEditor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientPrefsEvent {
    Reloaded {
        result: Result<ClientPreferences, String>,
        overwrite_draft: bool,
    },
    Saved(ClientPreferences),
    SaveConflict {
        message: String,
        latest: Result<ClientPreferences, String>,
    },
    SaveFailed(String),
    ExternalUpdated(Result<ClientPreferences, String>),
}

/// Outcome of flushing pending TUI client preferences saves before exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefsFlushOutcome {
    Clean,
    Conflict(String),
    Failed(String),
    TimedOut,
}

impl PrefsFlushOutcome {
    /// Actionable `stderr` diagnostic printed after terminal restore when exit persistence did
    /// not complete cleanly.
    #[must_use]
    pub fn warning_message(&self) -> Option<String> {
        match self {
            Self::Clean => None,
            Self::Conflict(msg) => Some(format!(
                "baro warning: preferences save conflicted while exiting ({msg}); last valid file was preserved."
            )),
            Self::Failed(msg) => Some(format!(
                "baro warning: could not save preferences while exiting ({msg})."
            )),
            Self::TimedOut => Some(String::from(
                "baro warning: timed out waiting for preferences save while exiting; check preferences.json.",
            )),
        }
    }
}

/// Outcome of handling one key event while the Client Preferences tab is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientPrefsKeyOutcome {
    Ignore,
    Redraw,
    Close,
    SwitchToDaemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingClientPrefsOp {
    Reload,
    Save,
}

/// Keyboard editor for shared presentation preferences and independent TUI terminal colors.
#[derive(Debug, Clone)]
// REASON(2026-12-25): Independent flags separate in-flight I/O, conflict state, external drift, and CLI one-run theme override.
#[allow(clippy::struct_excessive_bools)]
pub struct ClientPrefsEditor {
    pub focused: ClientPrefsField,
    pub draft: ClientPreferences,
    pub saved: Option<ClientPreferences>,
    submitted_draft: Option<ClientPreferences>,
    submitted_baseline: Option<ClientPreferences>,
    unresolved_save: Option<PrefsFlushOutcome>,
    pub latest_external: Option<ClientPreferences>,
    pub load_error: Option<String>,
    pub pending: bool,
    pending_op: Option<PendingClientPrefsOp>,
    pub conflict: bool,
    pub external_changed: bool,
    pub cli_theme_override: bool,
    pub banner: Option<SettingsBanner>,
    queued_command: Option<ClientPrefsCommand>,
}

impl Default for ClientPrefsEditor {
    fn default() -> Self {
        let defaults = ClientPreferences::default();
        Self {
            focused: ClientPrefsField::Appearance,
            draft: defaults,
            saved: Some(defaults),
            submitted_draft: None,
            submitted_baseline: None,
            unresolved_save: None,
            latest_external: None,
            load_error: None,
            pending: false,
            pending_op: None,
            conflict: false,
            external_changed: false,
            cli_theme_override: false,
            banner: None,
            queued_command: None,
        }
    }
}

impl ClientPrefsEditor {
    const fn set_pending(&mut self, op: Option<PendingClientPrefsOp>) {
        self.pending_op = op;
        self.pending = op.is_some();
    }

    /// Seeds initial loaded preferences or startup malformed-file error without creating files.
    pub fn seed_loaded(&mut self, result: Result<ClientPreferences, String>) {
        self.set_pending(None);
        self.submitted_draft = None;
        self.submitted_baseline = None;
        self.unresolved_save = None;
        self.conflict = false;
        self.external_changed = false;
        self.latest_external = None;
        match result {
            Ok(prefs) => {
                self.saved = Some(prefs);
                self.draft = prefs;
                self.load_error = None;
                self.banner = None;
            }
            Err(err) => {
                self.saved = None;
                self.draft = ClientPreferences::default();
                self.load_error = Some(err.clone());
                self.banner = Some(SettingsBanner::error(format!(
                    "Could not read preferences.json: {err}"
                )));
            }
        }
    }

    /// Opens or focuses the Client Preferences tab, queuing a non-blocking refresh when clean.
    pub fn open(&mut self) {
        if !self.is_dirty() && !self.conflict && !self.pending && self.queued_command.is_none() {
            self.queued_command = Some(ClientPrefsCommand::Reload {
                overwrite_draft: false,
            });
        }
    }

    /// Discards unsaved changes and adopts the latest valid external preferences when available.
    /// When a Save is currently in flight, `submitted_draft` and `submitted_baseline` stay
    /// preserved so a subsequent `SaveConflict` or `SaveFailed` event restores the submitted
    /// draft and detects whether `cancel()` promoted a newer external baseline.
    pub fn cancel(&mut self) {
        if self.pending_op != Some(PendingClientPrefsOp::Save) {
            self.submitted_draft = None;
            self.submitted_baseline = None;
        }
        self.conflict = false;
        self.external_changed = false;
        if self.load_error.is_none()
            && let Some(latest) = self.latest_external.take()
        {
            self.saved = Some(latest);
            self.draft = latest;
            self.banner = None;
            return;
        }
        self.latest_external = None;
        if let Some(err) = &self.load_error {
            self.draft = self.saved.unwrap_or_default();
            self.banner = Some(SettingsBanner::error(format!(
                "Could not read preferences.json: {err}"
            )));
        } else if let Some(saved) = self.saved {
            self.draft = saved;
            self.banner = None;
        } else {
            self.draft = ClientPreferences::default();
            self.banner = None;
        }
    }

    /// Whether the current draft differs from the last cleanly loaded preferences.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        match self.saved {
            Some(saved) => self.draft != saved,
            None => self.draft != ClientPreferences::default(),
        }
    }

    /// Takes the next queued background I/O command, if any.
    pub const fn take_command(&mut self) -> Option<ClientPrefsCommand> {
        self.queued_command.take()
    }

    /// Whether an explicit preferences save is currently queued or in flight.
    #[must_use]
    pub const fn has_pending_save(&self) -> bool {
        matches!(self.pending_op, Some(PendingClientPrefsOp::Save))
            || matches!(self.queued_command, Some(ClientPrefsCommand::Save { .. }))
    }

    /// Unresolved save conflict or failure retained for quit diagnostics until cleared by a
    /// subsequent successful save or explicit clean reload.
    #[must_use]
    pub fn unresolved_save_outcome(&self) -> Option<PrefsFlushOutcome> {
        self.unresolved_save.clone()
    }

    /// Short header status label while an explicit preferences I/O operation is pending.
    #[must_use]
    pub const fn pending_label(&self) -> Option<&'static str> {
        match self.pending_op {
            Some(PendingClientPrefsOp::Save) => Some("saving…"),
            Some(PendingClientPrefsOp::Reload) => Some("reloading…"),
            None => None,
        }
    }

    /// Terminal colors currently active for live rendering or preview while editing.
    #[must_use]
    pub fn effective_terminal_colors(&self, editing: bool) -> TerminalColors {
        if editing {
            self.draft.terminal_colors
        } else {
            self.saved
                .map_or(TerminalColors::Inherit, |s| s.terminal_colors)
        }
    }

    /// Applies one background worker event, preserving unsaved drafts on conflict or error.
    pub fn apply_event(&mut self, event: ClientPrefsEvent) {
        match event {
            ClientPrefsEvent::Reloaded {
                result,
                overwrite_draft,
            } => {
                if overwrite_draft {
                    if self.pending_op == Some(PendingClientPrefsOp::Reload) {
                        self.set_pending(None);
                    }
                } else if self.pending_op.is_some() {
                    // A passive open-refresh completed behind an explicit Save or Reload in the
                    // FIFO worker queue; keep `pending` locked until that explicit op completes,
                    // while syncing `latest_external` so Escape cancel stays accurate on SaveFailed.
                    if self.pending_op == Some(PendingClientPrefsOp::Save)
                        && let Ok(latest) = result
                    {
                        self.sync_pending_save_external(latest);
                    }
                    return;
                }
                match result {
                    Ok(prefs) => {
                        if !overwrite_draft && (self.is_dirty() || self.conflict) {
                            self.record_deferred_external(prefs);
                            return;
                        }
                        if overwrite_draft {
                            self.submitted_draft = None;
                            self.submitted_baseline = None;
                            self.unresolved_save = None;
                        }
                        self.adopt_clean(prefs);
                    }
                    Err(err) => {
                        self.latest_external = None;
                        self.load_error = Some(err.clone());
                        self.banner = Some(SettingsBanner::error(format!(
                            "Could not read preferences.json: {err}"
                        )));
                    }
                }
            }
            ClientPrefsEvent::Saved(saved) => {
                self.set_pending(None);
                self.submitted_draft = None;
                self.submitted_baseline = None;
                self.unresolved_save = None;
                self.adopt_clean(saved);
                self.banner = Some(SettingsBanner::info(
                    "Saved preferences.json (applies live across clients).",
                ));
            }
            ClientPrefsEvent::SaveConflict { message, latest } => {
                self.apply_save_conflict(&message, latest);
            }
            ClientPrefsEvent::SaveFailed(err) => {
                self.apply_save_failed(&err);
            }
            ClientPrefsEvent::ExternalUpdated(Ok(latest)) => {
                if self.saved == Some(latest)
                    && self.load_error.is_none()
                    && self.latest_external.is_none()
                {
                    return;
                }
                if self.pending_op == Some(PendingClientPrefsOp::Save) {
                    self.sync_pending_save_external(latest);
                    return;
                }
                if self.is_dirty() || self.conflict {
                    self.record_deferred_external(latest);
                } else {
                    self.adopt_clean(latest);
                }
            }
            ClientPrefsEvent::ExternalUpdated(Err(err)) => {
                self.latest_external = None;
                self.load_error = Some(err.clone());
                self.banner = Some(SettingsBanner::error(format!(
                    "preferences.json became unreadable: {err}"
                )));
            }
        }
    }

    fn apply_save_conflict(&mut self, message: &str, latest: Result<ClientPreferences, String>) {
        self.set_pending(None);
        let preserved = self.submitted_draft.take().unwrap_or(self.draft);
        self.submitted_baseline = None;
        self.conflict = true;
        self.external_changed = false;
        self.latest_external = None;
        self.unresolved_save = Some(PrefsFlushOutcome::Conflict(message.to_string()));
        match latest {
            Ok(latest_prefs) => {
                // Keep the user's submitted shared + TUI fields while adopting the latest independent GUI density.
                self.draft = latest_prefs.with_tui_fields_from(preserved);
                self.saved = Some(latest_prefs);
                self.load_error = None;
                self.banner = Some(SettingsBanner::warning(
                    "Conflict: another client updated preferences.json. Draft kept; [Enter] save over latest or [g] reload.",
                ));
            }
            Err(err) => {
                self.draft = preserved;
                self.load_error = Some(err.clone());
                self.banner = Some(SettingsBanner::error(format!(
                    "Conflict ({message}); reload failed: {err}"
                )));
            }
        }
    }

    fn apply_save_failed(&mut self, err: &str) {
        self.set_pending(None);
        let submitted_draft = self.submitted_draft.take();
        let submitted_baseline = self.submitted_baseline.take();
        if let Some(submitted) = submitted_draft {
            if let (Some(baseline), Some(current_saved)) = (submitted_baseline, self.saved)
                && current_saved != baseline
            {
                // Esc promoted deferred external B to `self.saved` while this Save (against A) was
                // in flight, and the Save failed. Preserve the submitted shared + TUI edits over
                // B's independent GUI density and surface an explicit conflict warning instead of
                // letting a blind retry overwrite B's shared edits.
                self.draft = current_saved.with_tui_fields_from(submitted);
                self.conflict = true;
                self.external_changed = false;
                self.latest_external = None;
                self.unresolved_save = Some(PrefsFlushOutcome::Failed(err.to_string()));
                self.banner = Some(SettingsBanner::warning(format!(
                    "Conflict after save failure ({err}): another client updated preferences.json. Draft kept; [Enter] save over latest or [g] reload."
                )));
                return;
            }
            self.draft = submitted;
        }
        self.unresolved_save = Some(PrefsFlushOutcome::Failed(err.to_string()));
        self.banner = Some(SettingsBanner::error(format!("Save failed: {err}")));
    }

    fn sync_pending_save_external(&mut self, latest: ClientPreferences) {
        if self.saved == Some(latest) {
            self.latest_external = None;
            self.external_changed = false;
        } else {
            self.latest_external = Some(latest);
            self.external_changed = true;
        }
    }

    fn adopt_clean(&mut self, prefs: ClientPreferences) {
        self.conflict = false;
        self.external_changed = false;
        self.latest_external = None;
        self.saved = Some(prefs);
        self.draft = prefs;
        self.load_error = None;
        self.banner = None;
    }

    fn record_deferred_external(&mut self, latest: ClientPreferences) {
        self.load_error = None;
        if self.saved.is_none() {
            // File recovered from a startup read error while the user already holds session edits.
            self.draft = latest.with_tui_fields_from(self.draft);
            self.saved = Some(latest);
            self.latest_external = Some(latest);
            self.conflict = true;
            self.external_changed = false;
            self.banner = Some(SettingsBanner::warning(
                "Conflict: preferences.json became readable. Draft kept; [Enter] save over latest or [g] reload.",
            ));
            return;
        }
        if self.saved == Some(latest) {
            self.latest_external = None;
            self.external_changed = false;
            self.banner = if self.conflict {
                Some(SettingsBanner::warning(
                    "Conflict: another client updated preferences.json. Draft kept; [Enter] save over latest or [g] reload.",
                ))
            } else {
                None
            };
            return;
        }
        self.latest_external = Some(latest);
        self.external_changed = true;
        self.banner = Some(SettingsBanner::warning(
            "Preferences changed in another client. Draft kept; [g] reload or [Enter] review conflict.",
        ));
    }

    /// Handles a keyboard event while the Client Preferences tab is open.
    pub fn handle_key(&mut self, key: KeyEvent) -> ClientPrefsKeyOutcome {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain_mod {
            return ClientPrefsKeyOutcome::Ignore;
        }
        let is_press = key.kind == KeyEventKind::Press;

        if key.code == KeyCode::Esc && is_press {
            self.cancel();
            return ClientPrefsKeyOutcome::Close;
        }
        if self.pending {
            return ClientPrefsKeyOutcome::Ignore;
        }

        match key.code {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.focused = self.focused.next();
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.focused = self.focused.prev();
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Right | KeyCode::Char('l' | ' ') => {
                self.focused.cycle(&mut self.draft, true);
                if !self.conflict && !self.external_changed && self.load_error.is_none() {
                    self.banner = None;
                }
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.focused.cycle(&mut self.draft, false);
                if !self.conflict && !self.external_changed && self.load_error.is_none() {
                    self.banner = None;
                }
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Char('d' | 'D') if is_press => {
                let base = self.saved.unwrap_or(self.draft);
                self.draft = base.reset_tui_defaults();
                if self.load_error.is_none() && !self.conflict && !self.external_changed {
                    self.banner = Some(SettingsBanner::info(
                        "Defaults loaded (GUI density kept). Press [Enter] to save.",
                    ));
                }
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Char('g' | 'G') if is_press => {
                self.set_pending(Some(PendingClientPrefsOp::Reload));
                self.banner = Some(SettingsBanner::info("Reloading preferences.json…"));
                self.queued_command = Some(ClientPrefsCommand::Reload {
                    overwrite_draft: true,
                });
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Enter if is_press => {
                self.request_save();
                ClientPrefsKeyOutcome::Redraw
            }
            KeyCode::Char('p' | 'P') if is_press => ClientPrefsKeyOutcome::SwitchToDaemon,
            _ => ClientPrefsKeyOutcome::Ignore,
        }
    }

    fn request_save(&mut self) {
        if self.load_error.is_some() {
            self.banner = Some(SettingsBanner::error(
                "Cannot save until preferences.json loads cleanly. Repair or move it aside, then press [g].",
            ));
            return;
        }
        let Some(expected) = self.saved else {
            self.banner = Some(SettingsBanner::error(
                "Cannot save until preferences.json loads cleanly. Repair or move it aside, then press [g].",
            ));
            return;
        };
        // Keep GUI window density independent from TUI edits.
        let updated = expected.with_tui_fields_from(self.draft);
        if updated == expected && !self.conflict && !self.external_changed {
            self.banner = Some(SettingsBanner::info(
                "Saved preferences already match the current draft.",
            ));
            return;
        }
        self.set_pending(Some(PendingClientPrefsOp::Save));
        self.submitted_draft = Some(updated);
        self.submitted_baseline = Some(expected);
        self.banner = Some(SettingsBanner::info("Saving preferences.json…"));
        self.queued_command = Some(ClientPrefsCommand::Save { expected, updated });
    }
}
