//! Local daemon settings editor: pure draft state plus the I/O backends it drives.
//!
//! The editor always targets this machine's daemon, whichever host the workspace views.
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use baro_core::settings::DaemonSettings;

/// Saved file values and the running daemon's values, read together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsReadout {
    pub saved: DaemonSettings,
    pub active: Result<DaemonSettings, String>,
}

/// Why a save did not land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// Another client changed the file since this editor last read it.
    Conflict,
    Failed(String),
}

/// Demo edits stay in memory so practising a restart cannot stop a real service.
#[derive(Debug, Clone)]
pub(crate) enum SettingsBackend {
    Local,
    Demo(SimulatedBackend),
}

#[derive(Debug, Clone, Default)]
pub struct SimulatedBackend {
    inner: Arc<Mutex<(DaemonSettings, DaemonSettings)>>,
}

impl SimulatedBackend {
    #[must_use]
    pub fn snapshot(&self) -> (DaemonSettings, DaemonSettings) {
        *self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Simulates another client saving the file.
    pub fn set_saved(&self, saved: DaemonSettings) {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner).0 = saved;
    }
}

impl SettingsBackend {
    pub(crate) fn load(&self) -> Result<SettingsReadout, String> {
        if let Self::Demo(demo) = self {
            let (saved, active) = demo.snapshot();
            return Ok(SettingsReadout {
                saved,
                active: Ok(active),
            });
        }
        let saved =
            barod::settings::load(&barod::settings::default_path()).map_err(|e| e.to_string())?;
        let active = barod::settings::active().map_err(|e| format!("daemon unavailable: {e}"));
        Ok(SettingsReadout { saved, active })
    }

    pub(crate) fn save(
        &self,
        expected: DaemonSettings,
        updated: DaemonSettings,
    ) -> Result<(), SaveError> {
        if let Self::Demo(demo) = self {
            let mut pair = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if pair.0 != expected {
                return Err(SaveError::Conflict);
            }
            pair.0 = updated;
            return Ok(());
        }
        barod::settings::save(&barod::settings::default_path(), expected, updated).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                SaveError::Conflict
            } else {
                SaveError::Failed(e.to_string())
            }
        })
    }

    pub(crate) fn restart(&self, expected: DaemonSettings) -> Result<DaemonSettings, String> {
        if let Self::Demo(demo) = self {
            let mut pair = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if pair.0 != expected {
                return Err(String::from(
                    "settings changed in another client, reopen Settings",
                ));
            }
            pair.1 = pair.0;
            return Ok(pair.1);
        }
        barod::settings::restart(expected).map_err(|e| e.to_string())
    }
}

/// Which draft field receives typed digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsField {
    Interval,
    History,
}

/// Background operation in flight; edits that would race it are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsBusy {
    Idle,
    Loading,
    Saving,
    Restarting,
}

/// Outcome message shown under the fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsNotice {
    Info(String),
    Error(String),
}

const MAX_DIGITS: usize = 20;

/// Draft and status for the local daemon settings dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsEditor {
    pub open: bool,
    pub focus: SettingsField,
    pub interval_draft: String,
    pub history_draft: String,
    /// Saved file values the draft was based on; the expected value for the next save.
    pub saved: Option<DaemonSettings>,
    pub active: Option<Result<DaemonSettings, String>>,
    pub busy: SettingsBusy,
    pub confirm_restart: bool,
    pub notice: Option<SettingsNotice>,
}

impl Default for SettingsEditor {
    fn default() -> Self {
        Self {
            open: false,
            focus: SettingsField::Interval,
            interval_draft: String::new(),
            history_draft: String::new(),
            saved: None,
            active: None,
            busy: SettingsBusy::Idle,
            confirm_restart: false,
            notice: None,
        }
    }
}

impl SettingsEditor {
    /// Opens the dialog and asks for a fresh readout.
    pub fn open(&mut self) {
        if self.busy != SettingsBusy::Idle {
            // A save or restart is still running; reopening must not start a racing load.
            self.open = true;
            return;
        }
        *self = Self {
            open: true,
            busy: SettingsBusy::Loading,
            ..Self::default()
        };
    }

    /// Closes the dialog and drops the draft; an in-flight operation still reports back.
    pub fn close(&mut self) {
        self.open = false;
        self.confirm_restart = false;
    }

    /// Validated draft, or the first validation message.
    ///
    /// # Errors
    /// Rejects empty, non-numeric or out-of-range values.
    pub fn draft(&self) -> Result<DaemonSettings, String> {
        let tick = self
            .interval_draft
            .parse::<u64>()
            .map_err(|_| String::from("enter a sampling interval in milliseconds"))?;
        let frames = self
            .history_draft
            .parse::<usize>()
            .map_err(|_| String::from("enter a history capacity in frames"))?;
        DaemonSettings::new(tick, frames).map_err(String::from)
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.saved.is_none_or(|saved| self.draft() != Ok(saved))
    }

    /// True when the running daemon differs from the saved file.
    #[must_use]
    pub fn restart_pending(&self) -> bool {
        matches!((&self.saved, &self.active), (Some(saved), Some(Ok(active))) if saved != active)
    }

    fn fill_from(&mut self, settings: DaemonSettings) {
        self.interval_draft = settings.tick_ms().to_string();
        self.history_draft = settings.history_frames().to_string();
    }

    /// Applies a readout; a dirty draft survives so a conflict never discards typing.
    pub fn apply_loaded(&mut self, readout: Result<SettingsReadout, String>) {
        if self.busy == SettingsBusy::Loading {
            self.busy = SettingsBusy::Idle;
        }
        match readout {
            Ok(readout) => {
                let keep_draft = self.saved.is_some() && self.is_dirty();
                self.saved = Some(readout.saved);
                self.active = Some(readout.active);
                if !keep_draft {
                    self.fill_from(readout.saved);
                }
            }
            Err(e) => self.notice = Some(SettingsNotice::Error(e)),
        }
    }

    fn editable(&self) -> bool {
        self.open
            && self.busy == SettingsBusy::Idle
            && self.saved.is_some()
            && !self.confirm_restart
    }

    pub fn focus_field(&mut self, field: SettingsField) {
        self.focus = field;
    }

    pub fn focus_next(&mut self) {
        self.focus = match self.focus {
            SettingsField::Interval => SettingsField::History,
            SettingsField::History => SettingsField::Interval,
        };
    }

    fn focused_draft(&mut self) -> &mut String {
        match self.focus {
            SettingsField::Interval => &mut self.interval_draft,
            SettingsField::History => &mut self.history_draft,
        }
    }

    /// Appends ASCII digits to the focused field; other text is ignored.
    pub fn type_text(&mut self, text: &str) -> bool {
        if !self.editable() || text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let draft = self.focused_draft();
        if draft.len() + text.len() > MAX_DIGITS {
            return false;
        }
        draft.push_str(text);
        self.notice = None;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if !self.editable() {
            return false;
        }
        let changed = self.focused_draft().pop().is_some();
        if changed {
            self.notice = None;
        }
        changed
    }

    /// Fills the draft with built-in defaults; nothing is written until Save.
    pub fn reset_to_defaults(&mut self) {
        if self.editable() {
            self.fill_from(DaemonSettings::default());
            self.notice = Some(SettingsNotice::Info(String::from(
                "defaults filled in, save to keep them",
            )));
        }
    }

    /// Starts a save, returning (expected, updated) for the backend.
    pub fn begin_save(&mut self) -> Option<(DaemonSettings, DaemonSettings)> {
        if !self.editable() {
            return None;
        }
        let saved = self.saved?;
        match self.draft() {
            Ok(updated) if updated == saved => {
                self.notice = Some(SettingsNotice::Info(String::from("no changes to save")));
                None
            }
            Ok(updated) => {
                self.busy = SettingsBusy::Saving;
                self.notice = None;
                Some((saved, updated))
            }
            Err(e) => {
                self.notice = Some(SettingsNotice::Error(e));
                None
            }
        }
    }

    /// Records a save result. A conflict keeps the draft and asks the caller to reload.
    pub fn finish_save(&mut self, updated: DaemonSettings, result: Result<(), SaveError>) -> bool {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(()) => {
                self.saved = Some(updated);
                self.notice = Some(SettingsNotice::Info(if self.restart_pending() {
                    String::from("saved, restart the daemon to apply")
                } else {
                    String::from("saved")
                }));
                false
            }
            Err(SaveError::Conflict) => {
                self.busy = SettingsBusy::Loading;
                self.notice = Some(SettingsNotice::Error(String::from(
                    "another client changed settings. Review your draft and save again",
                )));
                true
            }
            Err(SaveError::Failed(e)) => {
                self.notice = Some(SettingsNotice::Error(format!("save failed: {e}")));
                false
            }
        }
    }

    /// Asks for restart confirmation; unsaved drafts must be saved or reverted first.
    pub fn request_restart(&mut self) -> bool {
        if !self.editable() {
            return false;
        }
        if self.is_dirty() {
            self.notice = Some(SettingsNotice::Error(String::from(
                "save or cancel the draft before restarting",
            )));
            return false;
        }
        self.confirm_restart = true;
        true
    }

    pub fn cancel_restart(&mut self) {
        self.confirm_restart = false;
    }

    /// Confirms the restart, returning the saved values the daemon must come back with.
    pub fn confirm_restart(&mut self) -> Option<DaemonSettings> {
        if !self.open || !self.confirm_restart || self.busy != SettingsBusy::Idle {
            return None;
        }
        self.confirm_restart = false;
        self.busy = SettingsBusy::Restarting;
        self.notice = None;
        self.saved
    }

    pub fn finish_restart(&mut self, result: Result<DaemonSettings, String>) {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(active) => {
                self.active = Some(Ok(active));
                self.notice = Some(SettingsNotice::Info(String::from(
                    "daemon restarted with the saved settings",
                )));
            }
            Err(e) => {
                self.active = None;
                self.notice = Some(SettingsNotice::Error(format!("restart failed: {e}")));
            }
        }
    }
}
