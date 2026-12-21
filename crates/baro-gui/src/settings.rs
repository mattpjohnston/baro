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

#[derive(Debug, Clone)]
struct SimulatedState {
    saved: DaemonSettings,
    active: Option<DaemonSettings>,
}

impl Default for SimulatedState {
    fn default() -> Self {
        let defaults = DaemonSettings::default();
        Self {
            saved: defaults,
            active: Some(defaults),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SimulatedBackend {
    inner: Arc<Mutex<SimulatedState>>,
}

impl SimulatedBackend {
    #[must_use]
    pub fn snapshot(&self) -> (DaemonSettings, Option<DaemonSettings>) {
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        (state.saved, state.active)
    }

    /// Simulates another client saving the file.
    pub fn set_saved(&self, saved: DaemonSettings) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .saved = saved;
    }

    /// Simulates the local daemon running with specific settings or being stopped.
    pub fn set_active(&self, active: Option<DaemonSettings>) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active = active;
    }
}

impl SettingsBackend {
    pub(crate) fn load(&self) -> Result<SettingsReadout, String> {
        if let Self::Demo(demo) = self {
            let (saved, active) = demo.snapshot();
            return Ok(SettingsReadout {
                saved,
                active: active.ok_or_else(|| String::from("local daemon is stopped")),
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
            let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if state.saved != expected {
                return Err(SaveError::Conflict);
            }
            state.saved = updated;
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

    pub(crate) fn start(&self, expected: DaemonSettings) -> Result<DaemonSettings, String> {
        if let Self::Demo(demo) = self {
            let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if state.saved != expected {
                return Err(String::from(
                    "settings changed in another client, reopen Settings",
                ));
            }
            if state.active.is_some() {
                return Err(String::from("local daemon is already running"));
            }
            state.active = Some(state.saved);
            return Ok(state.saved);
        }
        barod::settings::start(expected).map_err(|e| e.to_string())
    }

    pub(crate) fn stop(&self) -> Result<(), String> {
        if let Self::Demo(demo) = self {
            let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if state.active.is_none() {
                return Err(String::from("local daemon is unavailable"));
            }
            state.active = None;
            return Ok(());
        }
        barod::settings::stop().map_err(|e| e.to_string())
    }

    pub(crate) fn restart(&self, expected: DaemonSettings) -> Result<DaemonSettings, String> {
        if let Self::Demo(demo) = self {
            let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if state.saved != expected {
                return Err(String::from(
                    "settings changed in another client, reopen Settings",
                ));
            }
            if state.active.is_none() {
                return Err(String::from("local daemon is unavailable, try Start"));
            }
            state.active = Some(state.saved);
            return Ok(state.saved);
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
    Starting,
    Stopping,
    Restarting,
}

/// Destructive local daemon action waiting for explicit confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsConfirm {
    Stop,
    Restart,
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
    pub confirm: Option<SettingsConfirm>,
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
            confirm: None,
            notice: None,
        }
    }
}

impl SettingsEditor {
    /// Returns true when the dialog needs a fresh readout.
    #[must_use]
    pub fn open(&mut self) -> bool {
        if self.busy != SettingsBusy::Idle {
            self.open = true;
            return false;
        }
        *self = Self {
            open: true,
            busy: SettingsBusy::Loading,
            ..Self::default()
        };
        true
    }

    /// Closes the dialog and drops the draft; an in-flight operation still reports back.
    pub fn close(&mut self) {
        self.open = false;
        self.confirm = None;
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
            Err(e) => {
                let message = match self.notice.take() {
                    Some(SettingsNotice::Error(previous)) => {
                        format!("{previous}. Reload failed: {e}")
                    }
                    _ => e,
                };
                self.notice = Some(SettingsNotice::Error(message));
            }
        }
    }

    fn editable(&self) -> bool {
        self.open
            && self.busy == SettingsBusy::Idle
            && self.saved.is_some()
            && self.confirm.is_none()
    }

    pub fn focus_field(&mut self, field: SettingsField) {
        if self.confirm.is_none() {
            self.focus = field;
        }
    }

    pub fn focus_next(&mut self) {
        if self.confirm.is_some() {
            return;
        }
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
                } else if matches!(self.active, Some(Err(_))) {
                    String::from("saved, start the local daemon to apply")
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

    fn ready_to_apply(&mut self, action: &str) -> bool {
        if !self.open || self.busy != SettingsBusy::Idle || self.confirm.is_some() {
            return false;
        }
        let reason = if self.saved.is_none() {
            "repair the daemon settings file and reopen Settings"
        } else if self.is_dirty() {
            "save or cancel the draft first"
        } else {
            return true;
        };
        self.notice = Some(SettingsNotice::Error(format!("cannot {action}: {reason}")));
        false
    }

    /// Returns the saved settings for startup when the draft is clean and the daemon is offline.
    pub fn begin_start(&mut self) -> Option<DaemonSettings> {
        if !self.ready_to_apply("start") {
            return None;
        }
        if matches!(self.active, Some(Ok(_))) {
            self.notice = Some(SettingsNotice::Info(String::from(
                "local daemon is already running",
            )));
            return None;
        }
        let saved = self.saved?;
        self.busy = SettingsBusy::Starting;
        self.notice = None;
        Some(saved)
    }

    pub fn finish_start(&mut self, result: Result<DaemonSettings, String>) {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(active) => {
                self.active = Some(Ok(active));
                self.notice = Some(SettingsNotice::Info(String::from(
                    "local daemon is running",
                )));
            }
            Err(e) => {
                self.active = None;
                self.notice = Some(SettingsNotice::Error(format!("start failed: {e}")));
            }
        }
    }

    /// An unavailable daemon cannot confirm shutdown.
    pub fn request_stop(&mut self) -> bool {
        if !self.open || self.busy != SettingsBusy::Idle || self.confirm.is_some() {
            return false;
        }
        if matches!(self.active, Some(Err(_))) {
            self.notice = Some(SettingsNotice::Info(String::from(
                "local daemon is unavailable",
            )));
            return false;
        }
        self.confirm = Some(SettingsConfirm::Stop);
        self.notice = None;
        true
    }

    pub fn confirm_stop(&mut self) -> bool {
        if !self.open
            || self.confirm != Some(SettingsConfirm::Stop)
            || self.busy != SettingsBusy::Idle
        {
            return false;
        }
        self.confirm = None;
        self.busy = SettingsBusy::Stopping;
        self.notice = None;
        true
    }

    pub fn finish_stop(&mut self, result: Result<(), String>) {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(()) => {
                self.active = Some(Err(String::from("local daemon is stopped")));
                self.notice = Some(SettingsNotice::Info(String::from("local daemon stopped")));
            }
            Err(e) => {
                self.active = None;
                self.notice = Some(SettingsNotice::Error(format!("stop failed: {e}")));
            }
        }
    }

    /// Restart requires a clean draft and a running daemon.
    pub fn request_restart(&mut self) -> bool {
        if !self.ready_to_apply("restart") {
            return false;
        }
        if matches!(self.active, Some(Err(_))) {
            self.notice = Some(SettingsNotice::Error(String::from(
                "local daemon is unavailable, try Start",
            )));
            return false;
        }
        self.confirm = Some(SettingsConfirm::Restart);
        self.notice = None;
        true
    }

    pub fn cancel_confirm(&mut self) {
        self.confirm = None;
    }

    /// Confirms the restart, returning the saved values the daemon must come back with.
    pub fn confirm_restart(&mut self) -> Option<DaemonSettings> {
        if !self.open
            || self.confirm != Some(SettingsConfirm::Restart)
            || self.busy != SettingsBusy::Idle
        {
            return None;
        }
        self.confirm = None;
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
