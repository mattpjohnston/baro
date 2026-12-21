use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::settings::DaemonSettings;

const MAX_DRAFT_DIGITS: usize = 20;

/// Editable field focused inside the local daemon settings view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsField {
    #[default]
    TickMs,
    HistoryFrames,
}

impl SettingsField {
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::TickMs => Self::HistoryFrames,
            Self::HistoryFrames => Self::TickMs,
        }
    }
}

/// Live probe state for the local `barod` daemon.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ActiveDaemonState {
    #[default]
    Unknown,
    Loading,
    Running(DaemonSettings),
    Offline(String),
}

/// In-flight background operation for the settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingSettingsOp {
    Loading,
    Saving,
    Starting,
    Stopping,
    Restarting,
}

/// Pending confirmation for a local daemon lifecycle action that clears history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmDaemonAction {
    Restart,
    Stop,
}

/// Severity of an inline settings status or conflict banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsBannerKind {
    Info,
    Warning,
    Error,
}

/// Inline status message shown inside the settings view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsBanner {
    pub kind: SettingsBannerKind,
    pub text: String,
}

impl SettingsBanner {
    #[must_use]
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            kind: SettingsBannerKind::Info,
            text: text.into(),
        }
    }

    #[must_use]
    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            kind: SettingsBannerKind::Warning,
            text: text.into(),
        }
    }

    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: SettingsBannerKind::Error,
            text: text.into(),
        }
    }
}

/// Pure validation result for the current unsaved text drafts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftValidation {
    pub tick_error: Option<&'static str>,
    pub frames_error: Option<&'static str>,
    pub parsed: Option<DaemonSettings>,
}

/// Non-blocking I/O request produced by [`DaemonSettingsEditor`] for the runtime worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCommand {
    Refresh {
        overwrite_draft: bool,
    },
    Save {
        expected: DaemonSettings,
        updated: DaemonSettings,
    },
    Start {
        expected: DaemonSettings,
    },
    Stop,
    Restart {
        expected: DaemonSettings,
    },
}

/// Result pushed back into [`DaemonSettingsEditor`] from the background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEvent {
    Refreshed {
        saved: Result<DaemonSettings, String>,
        active: ActiveDaemonState,
        overwrite_draft: bool,
    },
    Saved {
        saved: DaemonSettings,
        active: ActiveDaemonState,
    },
    SaveConflict {
        message: String,
        latest_saved: Result<DaemonSettings, String>,
        active: ActiveDaemonState,
    },
    SaveFailed(String),
    Started {
        active: DaemonSettings,
    },
    StartConflict {
        message: String,
        latest_saved: Result<DaemonSettings, String>,
        active: ActiveDaemonState,
    },
    StartFailed {
        message: String,
        active: ActiveDaemonState,
    },
    Stopped,
    StopFailed {
        message: String,
        active: ActiveDaemonState,
    },
    Restarted {
        active: DaemonSettings,
    },
    RestartConflict {
        message: String,
        latest_saved: Result<DaemonSettings, String>,
        active: ActiveDaemonState,
    },
    RestartFailed {
        message: String,
        active: ActiveDaemonState,
    },
}

/// Outcome of handling one key event while Settings is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsKeyOutcome {
    Ignore,
    Redraw,
    Close,
}

/// Pure state machine for inspecting and editing persistent local `barod` settings.
#[derive(Debug, Clone)]
pub struct DaemonSettingsEditor {
    pub demo_mode: bool,
    pub focused: SettingsField,
    pub tick_draft: String,
    pub frames_draft: String,
    pub saved: Option<DaemonSettings>,
    pub load_error: Option<String>,
    pub active: ActiveDaemonState,
    pub pending_op: Option<PendingSettingsOp>,
    pub confirm_action: Option<ConfirmDaemonAction>,
    pub conflict: bool,
    pub banner: Option<SettingsBanner>,
    queued_command: Option<SettingsCommand>,
}

impl Default for DaemonSettingsEditor {
    fn default() -> Self {
        let defaults = DaemonSettings::default();
        Self {
            demo_mode: false,
            focused: SettingsField::TickMs,
            tick_draft: defaults.tick_ms().to_string(),
            frames_draft: defaults.history_frames().to_string(),
            saved: None,
            load_error: None,
            active: ActiveDaemonState::Unknown,
            pending_op: None,
            confirm_action: None,
            conflict: false,
            banner: None,
            queued_command: None,
        }
    }
}

impl DaemonSettingsEditor {
    /// Opens the settings view and queues an async refresh unless in demo mode.
    pub fn open(&mut self) {
        self.focused = SettingsField::TickMs;
        self.confirm_action = None;
        self.conflict = false;
        self.banner = None;

        if self.demo_mode {
            let defaults = DaemonSettings::default();
            self.saved = Some(defaults);
            self.load_error = None;
            self.tick_draft = defaults.tick_ms().to_string();
            self.frames_draft = defaults.history_frames().to_string();
            self.active = ActiveDaemonState::Offline(String::from("simulated session"));
            self.pending_op = None;
            self.queued_command = None;
            self.banner = Some(SettingsBanner::info(
                "Demo mode is read-only. Local daemon edits and controls are disabled.",
            ));
            return;
        }

        let seed = self.saved.unwrap_or_default();
        self.tick_draft = seed.tick_ms().to_string();
        self.frames_draft = seed.history_frames().to_string();
        self.active = ActiveDaemonState::Loading;
        self.pending_op = Some(PendingSettingsOp::Loading);
        self.queued_command = Some(SettingsCommand::Refresh {
            overwrite_draft: true,
        });
    }

    /// Discards unsaved draft changes and closes confirmation state.
    pub fn cancel(&mut self) {
        self.confirm_action = None;
        self.conflict = false;
        self.banner = None;
        let base = self.saved.unwrap_or_default();
        self.tick_draft = base.tick_ms().to_string();
        self.frames_draft = base.history_frames().to_string();
    }

    /// Takes the next queued background command, if any.
    pub fn take_command(&mut self) -> Option<SettingsCommand> {
        if self.demo_mode {
            self.queued_command = None;
            return None;
        }
        self.queued_command.take()
    }

    /// Validates both text drafts against [`DaemonSettings::new`].
    #[must_use]
    pub fn validate(&self) -> DraftValidation {
        validate_draft(&self.tick_draft, &self.frames_draft)
    }

    /// Whether the current text drafts differ from the last loaded saved settings.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        let Some(saved) = self.saved else {
            return true;
        };
        self.validate().parsed != Some(saved)
    }

    /// Whether the running local daemon has different values than the saved settings.
    #[must_use]
    pub fn restart_required(&self) -> bool {
        matches!(
            (self.saved, &self.active),
            (Some(saved), ActiveDaemonState::Running(active)) if saved != *active
        )
    }

    /// Applies one background worker event back into the editor state.
    pub fn apply_event(&mut self, event: SettingsEvent) {
        if self.demo_mode {
            return;
        }
        match event {
            SettingsEvent::Refreshed {
                saved,
                active,
                overwrite_draft,
            } => self.apply_refreshed(saved, active, overwrite_draft),
            SettingsEvent::Saved { saved, active } => self.apply_saved(saved, active),
            SettingsEvent::SaveConflict {
                message,
                latest_saved,
                active,
            } => self.apply_conflict(
                "Conflict",
                "Draft kept; [Enter] save over latest or [g] reload.",
                &message,
                latest_saved,
                active,
            ),
            SettingsEvent::SaveFailed(err) => {
                self.pending_op = None;
                self.banner = Some(SettingsBanner::error(format!("Save failed: {err}")));
            }
            SettingsEvent::Started { active } => self.apply_daemon_running(
                active,
                format!(
                    "Started local barod ({} ms, {} frames).",
                    active.tick_ms(),
                    active.history_frames()
                ),
            ),
            SettingsEvent::StartConflict {
                message,
                latest_saved,
                active,
            } => self.apply_conflict(
                "Start aborted",
                "Press [g] to reload before starting.",
                &message,
                latest_saved,
                active,
            ),
            SettingsEvent::StartFailed { message, active } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.active = active;
                self.banner = Some(SettingsBanner::error(format!("Start failed: {message}")));
            }
            SettingsEvent::Stopped => {
                self.pending_op = None;
                self.confirm_action = None;
                self.active = ActiveDaemonState::Offline(String::from("stopped"));
                self.banner = Some(SettingsBanner::info(
                    "Stopped local barod. Buffered history was cleared.",
                ));
            }
            SettingsEvent::StopFailed { message, active } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.active = active;
                self.banner = Some(SettingsBanner::error(format!("Stop failed: {message}")));
            }
            SettingsEvent::Restarted { active } => self.apply_daemon_running(
                active,
                format!(
                    "Restarted local barod ({} ms, {} frames). Buffered history was cleared.",
                    active.tick_ms(),
                    active.history_frames()
                ),
            ),
            SettingsEvent::RestartConflict {
                message,
                latest_saved,
                active,
            } => self.apply_conflict(
                "Restart aborted",
                "Press [g] to reload before restarting.",
                &message,
                latest_saved,
                active,
            ),
            SettingsEvent::RestartFailed { message, active } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.active = active;
                self.banner = Some(SettingsBanner::error(format!("Restart failed: {message}")));
            }
        }
    }

    fn apply_daemon_running(&mut self, active: DaemonSettings, msg: String) {
        self.pending_op = None;
        self.confirm_action = None;
        self.conflict = false;
        self.saved = Some(active);
        self.load_error = None;
        self.active = ActiveDaemonState::Running(active);
        self.tick_draft = active.tick_ms().to_string();
        self.frames_draft = active.history_frames().to_string();
        self.banner = Some(SettingsBanner::info(msg));
    }

    fn apply_refreshed(
        &mut self,
        saved: Result<DaemonSettings, String>,
        active: ActiveDaemonState,
        overwrite_draft: bool,
    ) {
        self.pending_op = None;
        self.active = active;
        match saved {
            Ok(settings) => {
                self.saved = Some(settings);
                self.load_error = None;
                self.conflict = false;
                if overwrite_draft {
                    self.tick_draft = settings.tick_ms().to_string();
                    self.frames_draft = settings.history_frames().to_string();
                }
                self.banner = None;
            }
            Err(err) => {
                self.saved = None;
                self.load_error = Some(err.clone());
                self.banner = Some(SettingsBanner::error(format!(
                    "Could not read daemon.json: {err}"
                )));
            }
        }
    }

    fn apply_saved(&mut self, saved: DaemonSettings, active: ActiveDaemonState) {
        self.pending_op = None;
        self.saved = Some(saved);
        self.load_error = None;
        self.conflict = false;
        self.active = active;
        self.tick_draft = saved.tick_ms().to_string();
        self.frames_draft = saved.history_frames().to_string();
        let msg = if self.restart_required() {
            "Saved. Press [r] to restart local barod and apply changes."
        } else if matches!(self.active, ActiveDaemonState::Offline(_)) {
            "Saved. Local daemon is offline; press [s] to start and apply."
        } else {
            "Saved. Running local daemon already matches these settings."
        };
        self.banner = Some(SettingsBanner::info(msg));
    }

    fn apply_conflict(
        &mut self,
        heading: &str,
        hint: &str,
        message: &str,
        latest_saved: Result<DaemonSettings, String>,
        active: ActiveDaemonState,
    ) {
        self.pending_op = None;
        self.confirm_action = None;
        self.active = active;
        self.conflict = true;
        match latest_saved {
            Ok(latest) => {
                self.saved = Some(latest);
                self.load_error = None;
                self.banner = Some(SettingsBanner::warning(format!(
                    "{heading}: another client saved {} ms / {} frames. {hint}",
                    latest.tick_ms(),
                    latest.history_frames()
                )));
            }
            Err(err) => {
                self.saved = None;
                self.load_error = Some(err.clone());
                self.banner = Some(SettingsBanner::error(format!(
                    "{heading} ({message}); reload failed: {err}"
                )));
            }
        }
    }

    /// Handles a keyboard event while the Settings view is open.
    pub fn handle_key(&mut self, key: KeyEvent) -> SettingsKeyOutcome {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let is_press = key.kind == KeyEventKind::Press;

        if let Some(action) = self.confirm_action {
            return self.handle_confirm_key(action, key.code, plain_mod, is_press);
        }
        if key.code == KeyCode::Esc && plain_mod && is_press {
            self.cancel();
            return SettingsKeyOutcome::Close;
        }
        if self.demo_mode {
            return self.handle_demo_key(key.code, plain_mod, is_press);
        }
        if self.pending_op.is_some() {
            return SettingsKeyOutcome::Ignore;
        }

        match key.code {
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('j' | 'k')
                if plain_mod =>
            {
                self.focused = self.focused.toggle();
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char(d @ '0'..='9') if plain_mod => {
                let target = self.focused_draft_mut();
                if target.len() < MAX_DRAFT_DIGITS {
                    target.push(d);
                    if !self.conflict {
                        self.banner = None;
                    }
                }
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Backspace => {
                let _ = self.focused_draft_mut().pop();
                if !self.conflict {
                    self.banner = None;
                }
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.focused_draft_mut().clear();
                if !self.conflict {
                    self.banner = None;
                }
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('d' | 'D') if plain_mod && is_press => {
                let defaults = DaemonSettings::default();
                self.tick_draft = defaults.tick_ms().to_string();
                self.frames_draft = defaults.history_frames().to_string();
                self.banner = Some(SettingsBanner::info(
                    "Defaults loaded (1000 ms, 900 frames). Press [Enter] to save.",
                ));
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('g' | 'G') if plain_mod && is_press => {
                self.conflict = false;
                self.active = ActiveDaemonState::Loading;
                self.pending_op = Some(PendingSettingsOp::Loading);
                self.banner = Some(SettingsBanner::info("Reloading local daemon settings..."));
                self.queued_command = Some(SettingsCommand::Refresh {
                    overwrite_draft: true,
                });
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Enter if plain_mod && is_press => {
                self.request_save();
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('s' | 'S') if plain_mod && is_press => {
                self.request_start();
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('x' | 'X') if plain_mod && is_press => {
                self.request_stop();
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('r' | 'R') if plain_mod && is_press => {
                self.request_restart();
                SettingsKeyOutcome::Redraw
            }
            _ => SettingsKeyOutcome::Ignore,
        }
    }

    fn handle_confirm_key(
        &mut self,
        action: ConfirmDaemonAction,
        code: KeyCode,
        plain_mod: bool,
        is_press: bool,
    ) -> SettingsKeyOutcome {
        if !is_press || !plain_mod {
            return SettingsKeyOutcome::Ignore;
        }
        match code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                self.confirm_action = None;
                let msg = match action {
                    ConfirmDaemonAction::Restart => "Local daemon restart cancelled.",
                    ConfirmDaemonAction::Stop => "Local daemon stop cancelled.",
                };
                self.banner = Some(SettingsBanner::info(msg));
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                self.confirm_action = None;
                if self.demo_mode {
                    return SettingsKeyOutcome::Redraw;
                }
                match action {
                    ConfirmDaemonAction::Restart => {
                        if let Some(expected) = self.saved {
                            self.pending_op = Some(PendingSettingsOp::Restarting);
                            self.banner = Some(SettingsBanner::info("Restarting local barod..."));
                            self.queued_command = Some(SettingsCommand::Restart { expected });
                        } else {
                            self.banner = Some(SettingsBanner::error(
                                "Cannot restart until saved settings load cleanly.",
                            ));
                        }
                    }
                    ConfirmDaemonAction::Stop => {
                        if self.conflict {
                            self.banner = Some(SettingsBanner::warning(
                                "Resolve the conflict ([g] reload or [Enter] save) before stopping.",
                            ));
                        } else {
                            self.pending_op = Some(PendingSettingsOp::Stopping);
                            self.banner = Some(SettingsBanner::info("Stopping local barod..."));
                            self.queued_command = Some(SettingsCommand::Stop);
                        }
                    }
                }
                SettingsKeyOutcome::Redraw
            }
            _ => SettingsKeyOutcome::Ignore,
        }
    }

    fn handle_demo_key(
        &mut self,
        code: KeyCode,
        plain_mod: bool,
        is_press: bool,
    ) -> SettingsKeyOutcome {
        if !is_press || !plain_mod {
            return SettingsKeyOutcome::Ignore;
        }
        match code {
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('j' | 'k') => {
                self.focused = self.focused.toggle();
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Enter
            | KeyCode::Backspace
            | KeyCode::Char(
                '0'..='9' | 'd' | 'D' | 's' | 'S' | 'x' | 'X' | 'r' | 'R' | 'g' | 'G',
            ) => {
                self.banner = Some(SettingsBanner::warning(
                    "Demo mode is read-only. Local daemon edits and controls are disabled.",
                ));
                SettingsKeyOutcome::Redraw
            }
            _ => SettingsKeyOutcome::Ignore,
        }
    }

    fn focused_draft_mut(&mut self) -> &mut String {
        match self.focused {
            SettingsField::TickMs => &mut self.tick_draft,
            SettingsField::HistoryFrames => &mut self.frames_draft,
        }
    }

    fn request_save(&mut self) {
        let validation = self.validate();
        let Some(updated) = validation.parsed else {
            self.banner = Some(SettingsBanner::warning(
                "Invalid draft. Fix the highlighted field before saving.",
            ));
            return;
        };
        let Some(expected) = self.saved else {
            self.banner = Some(SettingsBanner::error(
                "Cannot save while daemon.json is unreadable. Fix the file and press [g] to reload.",
            ));
            return;
        };
        if updated == expected && !self.conflict {
            self.banner = Some(SettingsBanner::info(
                "Saved settings already match the current draft.",
            ));
            return;
        }
        self.pending_op = Some(PendingSettingsOp::Saving);
        self.banner = Some(SettingsBanner::info("Saving local daemon settings..."));
        self.queued_command = Some(SettingsCommand::Save { expected, updated });
    }

    fn request_start(&mut self) {
        let Some(expected) = self.saved else {
            self.banner = Some(SettingsBanner::error(
                "Cannot start until saved settings load cleanly.",
            ));
            return;
        };
        if self.conflict {
            self.banner = Some(SettingsBanner::warning(
                "Resolve the conflict ([g] reload or [Enter] save) before starting.",
            ));
            return;
        }
        if self.is_dirty() {
            self.banner = Some(SettingsBanner::warning(
                "Save ([Enter]) or reload ([g]) your draft before starting.",
            ));
            return;
        }
        if matches!(self.active, ActiveDaemonState::Running(_)) {
            self.banner = Some(SettingsBanner::info(
                "Local daemon is already running. Press [r] to restart or [x] to stop.",
            ));
            return;
        }
        self.pending_op = Some(PendingSettingsOp::Starting);
        self.banner = Some(SettingsBanner::info("Starting local barod..."));
        self.queued_command = Some(SettingsCommand::Start { expected });
    }

    fn request_stop(&mut self) {
        if self.conflict {
            self.banner = Some(SettingsBanner::warning(
                "Resolve the conflict ([g] reload or [Enter] save) before stopping.",
            ));
            return;
        }
        if matches!(self.active, ActiveDaemonState::Offline(_)) {
            self.banner = Some(SettingsBanner::warning(
                "Local daemon is already offline. Press [s] to start or [g] to recheck.",
            ));
            return;
        }
        self.confirm_action = Some(ConfirmDaemonAction::Stop);
        self.banner = None;
    }

    fn request_restart(&mut self) {
        if self.saved.is_none() {
            self.banner = Some(SettingsBanner::error(
                "Cannot restart until saved settings load cleanly.",
            ));
            return;
        }
        if self.conflict {
            self.banner = Some(SettingsBanner::warning(
                "Resolve the conflict ([g] reload or [Enter] save) before restarting.",
            ));
            return;
        }
        if self.is_dirty() {
            self.banner = Some(SettingsBanner::warning(
                "Save ([Enter]) or reload ([g]) your draft before restarting.",
            ));
            return;
        }
        if matches!(self.active, ActiveDaemonState::Offline(_)) {
            self.banner = Some(SettingsBanner::warning(
                "Local daemon is offline. Press [s] to start or [g] to recheck.",
            ));
            return;
        }
        self.confirm_action = Some(ConfirmDaemonAction::Restart);
        self.banner = None;
    }
}

/// Validates draft strings using the canonical [`DaemonSettings::new`] rules.
#[must_use]
pub fn validate_draft(tick_raw: &str, frames_raw: &str) -> DraftValidation {
    let tick_trimmed = tick_raw.trim();
    let frames_trimmed = frames_raw.trim();

    let mut tick_error = None;
    let tick_val = if tick_trimmed.is_empty() {
        tick_error = Some("Enter a sampling interval (at least 50 ms)");
        None
    } else if let Ok(v) = tick_trimmed.parse::<u64>() {
        if v < DaemonSettings::MIN_TICK_MS {
            tick_error = Some("sampling interval must be at least 50 ms");
            None
        } else {
            Some(v)
        }
    } else {
        tick_error = Some("Sampling interval must be a whole number in ms");
        None
    };

    let mut frames_error = None;
    let frames_val = if frames_trimmed.is_empty() {
        frames_error = Some("Enter a history capacity (at least 1 frame)");
        None
    } else if let Ok(v) = frames_trimmed.parse::<usize>() {
        if v == 0 {
            frames_error = Some("history capacity must be at least one frame");
            None
        } else {
            Some(v)
        }
    } else {
        frames_error = Some("History capacity must be a whole number of frames");
        None
    };

    let parsed = match (tick_val, frames_val) {
        (Some(t), Some(f)) => match DaemonSettings::new(t, f) {
            Ok(settings) => Some(settings),
            Err(err) => {
                frames_error = Some(err);
                None
            }
        },
        _ => None,
    };

    DraftValidation {
        tick_error,
        frames_error,
        parsed,
    }
}
