//! Local and paired remote daemon settings editor: pure draft state plus I/O backends.
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use baro_core::pairing::AccessScope;
use baro_core::settings::DaemonSettings;
use baro_core::types::HostId;
use barod::pairing::PairHelperClient;
use barod::remote_config::{
    RemoteConfigError, RemoteConfigInspect, RemoteTarget, inspect_remote, restart_remote,
    save_remote,
};
use barod::service::{ServiceActionReport, ServiceManagerKind, ServiceState, ServiceStatus};

/// Saved file values and the running daemon's values, read together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsReadout {
    pub saved: DaemonSettings,
    pub active: Result<DaemonSettings, String>,
}

/// Verified metadata for a remote paired daemon settings target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTargetInfo {
    pub host_id: HostId,
    pub access_scope: AccessScope,
    pub instance_id: Option<u64>,
    pub can_edit: bool,
    pub can_restart: bool,
    pub read_only_reason: Option<String>,
}

/// Target-aware readout returned by [`SettingsBackend::load_outcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsLoadOutcome {
    pub saved: Option<DaemonSettings>,
    pub active: Result<DaemonSettings, String>,
    pub remote: Option<RemoteTargetInfo>,
    pub service: Option<ServiceStatus>,
    pub notice: Option<SettingsNotice>,
}

/// Verified result of restarting a local or paired remote daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartSuccess {
    pub active: DaemonSettings,
    pub saved: DaemonSettings,
    pub instance_id: Option<u64>,
    pub previous_instance_id: Option<u64>,
    pub samples_resumed: Option<bool>,
}

/// Why a save did not land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// Another client changed the file since this editor last read it.
    Conflict,
    /// Write may have landed before the transport dropped; reload before retrying.
    UnknownOutcome(String),
    Failed(String),
}

/// Demo edits stay in memory so practising a restart cannot stop a real service.
#[derive(Debug, Clone)]
pub(crate) enum SettingsBackend {
    Local,
    Demo(SimulatedBackend),
    Remote(RemoteTarget),
    UnsupportedRemote {
        label: String,
        transport: String,
        reason: String,
    },
}

impl SettingsBackend {
    #[must_use]
    pub(crate) const fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_) | Self::UnsupportedRemote { .. })
    }

    #[must_use]
    pub(crate) const fn is_unsupported(&self) -> bool {
        matches!(self, Self::UnsupportedRemote { .. })
    }

    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Local => String::from("local"),
            Self::Demo(_) => String::from("local (demo)"),
            Self::Remote(t) => t.label.clone(),
            Self::UnsupportedRemote { label, .. } => label.clone(),
        }
    }

    #[must_use]
    pub(crate) fn transport(&self) -> Option<String> {
        match self {
            Self::Local | Self::Demo(_) => None,
            Self::Remote(t) => Some(t.transport_label()),
            Self::UnsupportedRemote { transport, .. } => Some(transport.clone()),
        }
    }

    #[must_use]
    pub(crate) fn unsupported_reason(&self) -> Option<String> {
        match self {
            Self::UnsupportedRemote { reason, .. } => Some(reason.clone()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct SimulatedState {
    saved: DaemonSettings,
    active: Option<DaemonSettings>,
    service_installed: bool,
}

impl Default for SimulatedState {
    fn default() -> Self {
        let defaults = DaemonSettings::default();
        Self {
            saved: defaults,
            active: Some(defaults),
            service_installed: false,
        }
    }
}

fn demo_service_status(installed: bool, running: bool) -> ServiceStatus {
    let state = if installed && running {
        ServiceState::InstalledRunning
    } else if installed {
        ServiceState::InstalledStopped
    } else {
        ServiceState::NotInstalled
    };
    ServiceStatus {
        manager: if cfg!(target_os = "macos") {
            ServiceManagerKind::LaunchdAgent
        } else if cfg!(windows) {
            ServiceManagerKind::WindowsTask
        } else {
            ServiceManagerKind::SystemdUser
        },
        state,
        unit_name: String::from("barod.service"),
        definition_path: None,
        enabled: installed,
        daemon_running: running,
        linger_enabled: None,
        detail: if installed {
            String::from("Simulated background service enabled.")
        } else {
            String::from("Simulated background service is not enabled.")
        },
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

    pub(crate) fn load_outcome(&self) -> Result<SettingsLoadOutcome, String> {
        match self {
            Self::Local | Self::Demo(_) => self.load().map(|r| {
                let service = match self {
                    Self::Demo(demo) => {
                        let st = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
                        Some(demo_service_status(
                            st.service_installed,
                            st.active.is_some(),
                        ))
                    }
                    Self::Local => Some(barod::service::status()),
                    _ => None,
                };
                SettingsLoadOutcome {
                    saved: Some(r.saved),
                    active: r.active,
                    remote: None,
                    service,
                    notice: None,
                }
            }),
            Self::UnsupportedRemote { reason, .. } => Err(reason.clone()),
            Self::Remote(target) => {
                let client = PairHelperClient::from_env();
                match inspect_remote(&client, target).map_err(|e| e.to_string())? {
                    RemoteConfigInspect::Authorized(state) => Ok(SettingsLoadOutcome {
                        saved: Some(state.saved),
                        active: Ok(state.active),
                        remote: Some(RemoteTargetInfo {
                            host_id: state.host_id,
                            access_scope: state.access_scope,
                            instance_id: Some(state.instance_id),
                            can_edit: state.persistent_daemon
                                && state.supported_operations.iter().any(|op| op == "save"),
                            can_restart: state.persistent_daemon
                                && state.supported_operations.iter().any(|op| op == "restart"),
                            read_only_reason: None,
                        }),
                        service: None,
                        notice: None,
                    }),
                    RemoteConfigInspect::ReadOnly {
                        host_id,
                        active,
                        access_scope,
                        reason,
                    } => Ok(SettingsLoadOutcome {
                        saved: None,
                        active: Ok(active),
                        remote: Some(RemoteTargetInfo {
                            host_id,
                            access_scope,
                            instance_id: None,
                            can_edit: false,
                            can_restart: false,
                            read_only_reason: Some(reason.clone()),
                        }),
                        service: None,
                        notice: Some(SettingsNotice::Error(format!("read-only: {reason}"))),
                    }),
                }
            }
        }
    }

    pub(crate) fn save(
        &self,
        expected_host_id: Option<&HostId>,
        expected: DaemonSettings,
        updated: DaemonSettings,
    ) -> Result<(), SaveError> {
        match self {
            Self::Demo(demo) => {
                let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if state.saved != expected {
                    return Err(SaveError::Conflict);
                }
                state.saved = updated;
                Ok(())
            }
            Self::Local => {
                barod::settings::save(&barod::settings::default_path(), expected, updated).map_err(
                    |e| {
                        if e.kind() == io::ErrorKind::WouldBlock {
                            SaveError::Conflict
                        } else {
                            SaveError::Failed(e.to_string())
                        }
                    },
                )
            }
            Self::Remote(target) => {
                let Some(host_id) = expected_host_id else {
                    return Err(SaveError::Failed(String::from(
                        "reload remote host identity before saving",
                    )));
                };
                let client = PairHelperClient::from_env();
                match save_remote(&client, target, host_id, expected, updated) {
                    Ok(_) => Ok(()),
                    Err(RemoteConfigError::Conflict { .. }) => Err(SaveError::Conflict),
                    Err(RemoteConfigError::UnknownOutcome { message, .. }) => {
                        Err(SaveError::UnknownOutcome(message))
                    }
                    Err(err) => Err(SaveError::Failed(err.to_string())),
                }
            }
            Self::UnsupportedRemote { reason, .. } => Err(SaveError::Failed(reason.clone())),
        }
    }

    pub(crate) fn start(&self, expected: DaemonSettings) -> Result<DaemonSettings, String> {
        match self {
            Self::Demo(demo) => {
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
                Ok(state.saved)
            }
            Self::Local => barod::settings::start(expected).map_err(|e| e.to_string()),
            Self::Remote(_) | Self::UnsupportedRemote { .. } => {
                Err(String::from("start is local-only"))
            }
        }
    }

    pub(crate) fn stop(&self) -> Result<(), String> {
        match self {
            Self::Demo(demo) => {
                let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if state.active.is_none() {
                    return Err(String::from("local daemon is unavailable"));
                }
                state.active = None;
                Ok(())
            }
            Self::Local => barod::settings::stop().map_err(|e| e.to_string()),
            Self::Remote(_) | Self::UnsupportedRemote { .. } => {
                Err(String::from("stop is local-only"))
            }
        }
    }

    pub(crate) fn install_service(&self) -> Result<ServiceActionReport, String> {
        match self {
            Self::Demo(demo) => {
                let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
                state.service_installed = true;
                state.active = Some(state.saved);
                Ok(ServiceActionReport {
                    action: "install",
                    changed: true,
                    status: demo_service_status(true, true),
                    note: None,
                })
            }
            Self::Local => barod::service::install().map_err(|e| e.to_string()),
            Self::Remote(_) | Self::UnsupportedRemote { .. } => {
                Err(String::from("background service install is local-only"))
            }
        }
    }

    pub(crate) fn uninstall_service(&self) -> Result<ServiceActionReport, String> {
        match self {
            Self::Demo(demo) => {
                let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
                let changed = state.service_installed || state.active.is_some();
                state.service_installed = false;
                state.active = None;
                Ok(ServiceActionReport {
                    action: "uninstall",
                    changed,
                    status: demo_service_status(false, false),
                    note: None,
                })
            }
            Self::Local => barod::service::uninstall().map_err(|e| e.to_string()),
            Self::Remote(_) | Self::UnsupportedRemote { .. } => {
                Err(String::from("background service removal is local-only"))
            }
        }
    }

    pub(crate) fn restart(
        &self,
        expected_host_id: Option<&HostId>,
        expected: DaemonSettings,
    ) -> Result<RestartSuccess, SaveError> {
        match self {
            Self::Demo(demo) => {
                let mut state = demo.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if state.saved != expected {
                    return Err(SaveError::Conflict);
                }
                if state.active.is_none() {
                    return Err(SaveError::Failed(String::from(
                        "local daemon is unavailable, try Start",
                    )));
                }
                state.active = Some(state.saved);
                Ok(RestartSuccess {
                    active: state.saved,
                    saved: state.saved,
                    instance_id: None,
                    previous_instance_id: None,
                    samples_resumed: None,
                })
            }
            Self::Local => barod::settings::restart(expected)
                .map(|active| RestartSuccess {
                    active,
                    saved: expected,
                    instance_id: None,
                    previous_instance_id: None,
                    samples_resumed: None,
                })
                .map_err(|e| {
                    if e.kind() == io::ErrorKind::WouldBlock {
                        SaveError::Conflict
                    } else {
                        SaveError::Failed(e.to_string())
                    }
                }),
            Self::Remote(target) => {
                let Some(host_id) = expected_host_id else {
                    return Err(SaveError::Failed(String::from(
                        "reload remote host identity before restarting",
                    )));
                };
                let client = PairHelperClient::from_env();
                match restart_remote(&client, target, host_id, expected) {
                    Ok(outcome) => Ok(RestartSuccess {
                        active: outcome.state.active,
                        saved: outcome.state.saved,
                        instance_id: Some(outcome.state.instance_id),
                        previous_instance_id: Some(outcome.previous_instance_id),
                        samples_resumed: Some(outcome.samples_resumed),
                    }),
                    Err(RemoteConfigError::Conflict { .. }) => Err(SaveError::Conflict),
                    Err(RemoteConfigError::UnknownOutcome { message, .. }) => {
                        Err(SaveError::UnknownOutcome(message))
                    }
                    Err(err) => Err(SaveError::Failed(err.to_string())),
                }
            }
            Self::UnsupportedRemote { reason, .. } => Err(SaveError::Failed(reason.clone())),
        }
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
    InstallingService,
    UninstallingService,
}

/// Destructive local daemon action waiting for explicit confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsConfirm {
    Stop,
    Restart,
    InstallService,
    UninstallService,
}

/// Outcome message shown under the fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsNotice {
    Info(String),
    Error(String),
}

const MAX_DIGITS: usize = 20;

/// Draft and status for the local or paired remote daemon settings dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
// REASON(2026-12-24): Independent modal capability/state flags mirror the verified remote target contract without nested enum boilerplate.
#[allow(clippy::struct_excessive_bools)]
pub struct SettingsEditor {
    pub open: bool,
    pub generation: u64,
    pub is_remote: bool,
    pub is_unsupported: bool,
    pub target_label: String,
    pub transport: Option<String>,
    pub verified_host_id: Option<HostId>,
    pub access_scope: Option<AccessScope>,
    pub instance_id: Option<u64>,
    pub can_edit: bool,
    pub can_restart: bool,
    pub unknown_outcome: bool,
    pub focus: SettingsField,
    pub interval_draft: String,
    pub history_draft: String,
    /// Saved file values the draft was based on; the expected value for the next save.
    pub saved: Option<DaemonSettings>,
    pub active: Option<Result<DaemonSettings, String>>,
    pub service: Option<ServiceStatus>,
    pub busy: SettingsBusy,
    pub confirm: Option<SettingsConfirm>,
    pub notice: Option<SettingsNotice>,
}

impl Default for SettingsEditor {
    fn default() -> Self {
        Self {
            open: false,
            generation: 0,
            is_remote: false,
            is_unsupported: false,
            target_label: String::from("local"),
            transport: None,
            verified_host_id: None,
            access_scope: None,
            instance_id: None,
            can_edit: true,
            can_restart: true,
            unknown_outcome: false,
            focus: SettingsField::Interval,
            interval_draft: String::new(),
            history_draft: String::new(),
            saved: None,
            active: None,
            service: None,
            busy: SettingsBusy::Idle,
            confirm: None,
            notice: None,
        }
    }
}

impl SettingsEditor {
    /// Returns true when the dialog needs a fresh readout for the local daemon.
    #[must_use]
    pub fn open(&mut self) -> bool {
        self.open_for_target(false, false, String::from("local"), None, None)
    }

    /// Opens the dialog locked to one target, returning `true` when an async load is needed.
    #[must_use]
    pub fn open_for_target(
        &mut self,
        is_remote: bool,
        is_unsupported: bool,
        target_label: String,
        transport: Option<String>,
        unsupported_reason: Option<String>,
    ) -> bool {
        let next_gen = self.generation.wrapping_add(1);
        *self = Self {
            open: true,
            generation: next_gen,
            is_remote,
            is_unsupported,
            target_label,
            transport,
            can_edit: !is_remote && !is_unsupported,
            can_restart: !is_remote && !is_unsupported,
            busy: if is_unsupported {
                SettingsBusy::Idle
            } else {
                SettingsBusy::Loading
            },
            notice: unsupported_reason.map(SettingsNotice::Error),
            ..Self::default()
        };
        !is_unsupported
    }

    /// Closes the dialog and drops the draft; an in-flight operation still reports back.
    pub fn close(&mut self) {
        self.open = false;
        self.confirm = None;
    }

    /// Validated draft against canonical write bounds, or the first validation message.
    ///
    /// # Errors
    /// Rejects empty, non-numeric, or out-of-range values (`< 50 ms`, `> 60_000 ms`, `< 1`, or `> 7_200` frames).
    pub fn draft(&self) -> Result<DaemonSettings, String> {
        let tick = self
            .interval_draft
            .parse::<u64>()
            .map_err(|_| String::from("enter a sampling interval in milliseconds"))?;
        let frames = self
            .history_draft
            .parse::<usize>()
            .map_err(|_| String::from("enter a history capacity in frames"))?;
        DaemonSettings::new_validated(tick, frames).map_err(String::from)
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        let raw_parsed = self
            .interval_draft
            .parse::<u64>()
            .ok()
            .zip(self.history_draft.parse::<usize>().ok())
            .and_then(|(tick, frames)| DaemonSettings::new(tick, frames).ok());
        self.saved.is_none_or(|saved| raw_parsed != Some(saved))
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

    /// Human-readable access scope label for the bound target.
    #[must_use]
    pub const fn scope_label(&self) -> &'static str {
        if !self.is_remote {
            return "Local owner";
        }
        if self.is_unsupported {
            return "Unsupported transport";
        }
        match self.access_scope {
            Some(AccessScope::RemoteConfig) => "Remote config",
            Some(AccessScope::MonitoringReadOnly) => "Monitoring (read-only)",
            None => "Checking access...",
        }
    }

    /// Applies a readout; a dirty draft survives so a conflict never discards typing.
    pub fn apply_loaded(&mut self, readout: Result<SettingsReadout, String>) {
        let mapped = readout.map(|r| SettingsLoadOutcome {
            saved: Some(r.saved),
            active: r.active,
            remote: None,
            service: None,
            notice: None,
        });
        self.apply_loaded_outcome(mapped);
    }

    /// Applies a generation-guarded target-aware readout, ignoring stale replies.
    pub fn apply_loaded_gen(
        &mut self,
        generation: u64,
        outcome: Result<SettingsLoadOutcome, String>,
    ) {
        if generation != self.generation {
            return;
        }
        self.apply_loaded_outcome(outcome);
    }

    fn apply_loaded_outcome(&mut self, outcome: Result<SettingsLoadOutcome, String>) {
        if self.busy == SettingsBusy::Loading {
            self.busy = SettingsBusy::Idle;
        }
        match outcome {
            Ok(outcome) => {
                let keep_draft = self.saved.is_some() && self.is_dirty();
                if let Some(info) = outcome.remote {
                    self.verified_host_id = Some(info.host_id);
                    self.access_scope = Some(info.access_scope);
                    self.instance_id = info.instance_id;
                    self.can_edit = info.can_edit;
                    self.can_restart = info.can_restart;
                }
                self.unknown_outcome = false;
                self.saved = outcome.saved;
                self.active = Some(outcome.active);
                if outcome.service.is_some() {
                    self.service = outcome.service;
                }
                if let Some(saved) = outcome.saved {
                    if !keep_draft {
                        self.fill_from(saved);
                    }
                } else if let Some(Ok(active)) = self.active {
                    self.fill_from(active);
                }
                if let Some(notice) = outcome.notice {
                    self.notice = Some(notice);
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
            && !self.is_unsupported
            && self.can_edit
            && !self.unknown_outcome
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

    /// Records a save result, ignoring stale replies from an earlier modal target.
    pub fn finish_save_gen(
        &mut self,
        generation: u64,
        updated: DaemonSettings,
        result: Result<(), SaveError>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.finish_save(updated, result)
    }

    /// Records a save result. A conflict keeps the draft and asks the caller to reload.
    pub fn finish_save(&mut self, updated: DaemonSettings, result: Result<(), SaveError>) -> bool {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(()) => {
                self.saved = Some(updated);
                self.unknown_outcome = false;
                self.notice = Some(SettingsNotice::Info(if self.restart_pending() {
                    if self.is_remote {
                        String::from("saved remotely, restart the remote daemon to apply")
                    } else {
                        String::from("saved, restart the daemon to apply")
                    }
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
            Err(SaveError::UnknownOutcome(msg)) => {
                self.unknown_outcome = true;
                self.notice = Some(SettingsNotice::Error(format!(
                    "unknown outcome: {msg}. Reload before retrying"
                )));
                false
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
        let reason = if self.is_unsupported {
            "this host lacks an authenticated pair:// route"
        } else if self.unknown_outcome {
            "reload first to reconcile the previous unknown outcome"
        } else if self.is_remote && !self.can_restart && action == "restart" {
            "remote restart requires a remote-config pairing grant"
        } else if self.saved.is_none() {
            "repair or reload daemon settings first"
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
        if self.is_remote {
            self.notice = Some(SettingsNotice::Info(String::from("start is local-only")));
            return None;
        }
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

    fn sync_service_running(&mut self, running: bool) {
        if let Some(svc) = self.service.as_mut() {
            svc.daemon_running = running;
            if svc.enabled {
                svc.state = if running {
                    ServiceState::InstalledRunning
                } else {
                    ServiceState::InstalledStopped
                };
            }
        }
    }

    pub fn finish_start(&mut self, result: Result<DaemonSettings, String>) {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(active) => {
                self.active = Some(Ok(active));
                self.sync_service_running(true);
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
        if self.is_remote {
            self.notice = Some(SettingsNotice::Info(String::from("stop is local-only")));
            return false;
        }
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
        if self.is_remote
            || !self.open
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
                self.sync_service_running(false);
                self.notice = Some(SettingsNotice::Info(String::from("local daemon stopped")));
            }
            Err(e) => {
                self.active = None;
                self.notice = Some(SettingsNotice::Error(format!("stop failed: {e}")));
            }
        }
    }

    /// Requests service enable: asks for confirmation if a local daemon is currently running.
    /// Returns `true` when installation can start immediately (daemon is offline).
    pub fn request_install_service(&mut self) -> bool {
        if self.is_remote {
            self.notice = Some(SettingsNotice::Info(String::from(
                "background service install is local-only",
            )));
            return false;
        }
        if !self.open || self.busy != SettingsBusy::Idle || self.confirm.is_some() {
            return false;
        }
        if matches!(self.active, Some(Ok(_))) {
            self.confirm = Some(SettingsConfirm::InstallService);
            self.notice = None;
            return false;
        }
        self.begin_install_service()
    }

    pub fn confirm_install_service(&mut self) -> bool {
        if self.is_remote
            || !self.open
            || self.confirm != Some(SettingsConfirm::InstallService)
            || self.busy != SettingsBusy::Idle
        {
            return false;
        }
        self.confirm = None;
        self.busy = SettingsBusy::InstallingService;
        self.notice = None;
        true
    }

    pub fn begin_install_service(&mut self) -> bool {
        if self.is_remote {
            self.notice = Some(SettingsNotice::Info(String::from(
                "background service install is local-only",
            )));
            return false;
        }
        if !self.open || self.busy != SettingsBusy::Idle || self.confirm.is_some() {
            return false;
        }
        self.busy = SettingsBusy::InstallingService;
        self.notice = None;
        true
    }

    pub fn finish_install_service(&mut self, result: Result<ServiceActionReport, String>) {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(report) => {
                let msg = report.note.unwrap_or_else(|| {
                    format!("background service {}", report.status.short_label())
                });
                if report.status.daemon_running
                    && let Some(saved) = self.saved
                {
                    self.active = Some(Ok(saved));
                }
                self.service = Some(report.status);
                self.notice = Some(SettingsNotice::Info(msg));
            }
            Err(e) => {
                self.notice = Some(SettingsNotice::Error(format!(
                    "service install failed: {e}"
                )));
            }
        }
    }

    pub fn request_uninstall_service(&mut self) -> bool {
        if self.is_remote {
            self.notice = Some(SettingsNotice::Info(String::from(
                "background service removal is local-only",
            )));
            return false;
        }
        if !self.open || self.busy != SettingsBusy::Idle || self.confirm.is_some() {
            return false;
        }
        self.confirm = Some(SettingsConfirm::UninstallService);
        self.notice = None;
        true
    }

    pub fn confirm_uninstall_service(&mut self) -> bool {
        if self.is_remote
            || !self.open
            || self.confirm != Some(SettingsConfirm::UninstallService)
            || self.busy != SettingsBusy::Idle
        {
            return false;
        }
        self.confirm = None;
        self.busy = SettingsBusy::UninstallingService;
        self.notice = None;
        true
    }

    pub fn finish_uninstall_service(&mut self, result: Result<ServiceActionReport, String>) {
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(report) => {
                if !report.status.daemon_running {
                    self.active = Some(Err(String::from("local daemon is stopped")));
                }
                self.service = Some(report.status);
                self.notice = Some(SettingsNotice::Info(String::from(
                    "background service removed and local daemon stopped",
                )));
            }
            Err(e) => {
                self.notice = Some(SettingsNotice::Error(format!(
                    "service removal failed: {e}"
                )));
            }
        }
    }

    /// Restart requires a clean draft and a running daemon.
    pub fn request_restart(&mut self) -> bool {
        if !self.ready_to_apply("restart") {
            return false;
        }
        if matches!(self.active, Some(Err(_))) {
            self.notice = Some(SettingsNotice::Error(if self.is_remote {
                String::from("remote daemon is unavailable")
            } else {
                String::from("local daemon is unavailable, try Start")
            }));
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
                self.unknown_outcome = false;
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

    /// Starts a manual reload only when the dialog is idle with no pending confirmation.
    pub fn begin_reload(&mut self) -> bool {
        if !self.open
            || self.is_unsupported
            || self.busy != SettingsBusy::Idle
            || self.confirm.is_some()
        {
            return false;
        }
        self.busy = SettingsBusy::Loading;
        self.notice = None;
        true
    }

    pub fn finish_restart_gen(
        &mut self,
        generation: u64,
        result: Result<RestartSuccess, SaveError>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.busy = SettingsBusy::Idle;
        match result {
            Ok(res) => {
                self.unknown_outcome = false;
                self.saved = Some(res.saved);
                self.active = Some(Ok(res.active));
                if !self.is_remote {
                    self.sync_service_running(true);
                }
                if let Some(id) = res.instance_id {
                    self.instance_id = Some(id);
                }
                let message = match (
                    res.previous_instance_id,
                    res.instance_id,
                    res.samples_resumed,
                ) {
                    (Some(prev), Some(next), Some(resumed)) => {
                        let sample_note = if resumed {
                            "samples resumed"
                        } else {
                            "waiting for first sample"
                        };
                        format!(
                            "restarted {} (instance {prev} -> {next}, {sample_note})",
                            self.target_label
                        )
                    }
                    _ => String::from("daemon restarted with the saved settings"),
                };
                self.notice = Some(SettingsNotice::Info(message));
                false
            }
            Err(SaveError::Conflict) => {
                self.busy = SettingsBusy::Loading;
                self.notice = Some(SettingsNotice::Error(String::from(
                    "settings changed in another client, reload before restarting",
                )));
                true
            }
            Err(SaveError::UnknownOutcome(msg)) => {
                self.unknown_outcome = true;
                self.notice = Some(SettingsNotice::Error(format!(
                    "unknown restart outcome: {msg}. Reload before retrying"
                )));
                false
            }
            Err(SaveError::Failed(e)) => {
                self.active = None;
                self.busy = SettingsBusy::Loading;
                self.notice = Some(SettingsNotice::Error(format!("restart failed: {e}")));
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_enforces_write_ceilings_while_legacy_saved_loads_and_resets()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut editor = SettingsEditor::default();
        assert!(editor.open_for_target(false, false, String::from("local"), None, None));
        let initial = DaemonSettings::default();
        editor.apply_loaded(Ok(SettingsReadout {
            saved: initial,
            active: Ok(initial),
        }));

        // Reject values above write ceilings before submission.
        editor.interval_draft = String::from("60001");
        editor.history_draft = String::from("900");
        assert!(editor.draft().is_err());
        assert!(editor.begin_save().is_none());
        assert!(matches!(editor.notice, Some(SettingsNotice::Error(_))));

        editor.interval_draft = String::from("1000");
        editor.history_draft = String::from("7201");
        assert!(editor.draft().is_err());
        assert!(editor.begin_save().is_none());
        assert!(matches!(editor.notice, Some(SettingsNotice::Error(_))));

        // Boundary ceiling values are accepted.
        editor.interval_draft = String::from("60000");
        editor.history_draft = String::from("7200");
        assert_eq!(
            editor.draft(),
            Ok(DaemonSettings::new_validated(60_000, 7_200)?)
        );

        // Previously valid legacy daemon.json values still load cleanly, reject re-saving as-is,
        // and recover cleanly through Reset -> Save.
        let legacy = DaemonSettings::new(120_000, 100_000)?;
        let mut legacy_editor = SettingsEditor::default();
        assert!(legacy_editor.open_for_target(false, false, String::from("local"), None, None));
        legacy_editor.apply_loaded(Ok(SettingsReadout {
            saved: legacy,
            active: Ok(legacy),
        }));
        assert_eq!(legacy_editor.saved, Some(legacy));
        assert!(!legacy_editor.is_dirty());
        assert!(legacy_editor.draft().is_err());
        assert!(legacy_editor.begin_save().is_none());
        assert!(matches!(
            legacy_editor.notice,
            Some(SettingsNotice::Error(_))
        ));

        legacy_editor.reset_to_defaults();
        assert!(legacy_editor.is_dirty());
        assert_eq!(legacy_editor.draft(), Ok(DaemonSettings::default()));
        assert_eq!(
            legacy_editor.begin_save(),
            Some((legacy, DaemonSettings::default()))
        );
        Ok(())
    }

    #[test]
    fn simulated_service_install_and_uninstall_lifecycle() {
        let backend = SettingsBackend::Demo(SimulatedBackend::default());
        let mut editor = SettingsEditor::default();
        assert!(editor.open());
        editor.apply_loaded_gen(editor.generation, backend.load_outcome());
        assert_eq!(
            editor.service.as_ref().map(|s| s.state),
            Some(ServiceState::NotInstalled)
        );

        assert!(!editor.request_install_service());
        assert_eq!(editor.confirm, Some(SettingsConfirm::InstallService));
        editor.cancel_confirm();
        assert_eq!(editor.confirm, None);
        assert!(!editor.request_install_service());
        assert!(editor.confirm_install_service());
        let install_res = backend.install_service();
        editor.finish_install_service(install_res);
        assert_eq!(
            editor.service.as_ref().map(|s| s.state),
            Some(ServiceState::InstalledRunning)
        );
        assert!(matches!(editor.active, Some(Ok(_))));

        assert!(editor.request_uninstall_service());
        assert_eq!(editor.confirm, Some(SettingsConfirm::UninstallService));
        assert!(editor.confirm_uninstall_service());
        let uninstall_res = backend.uninstall_service();
        editor.finish_uninstall_service(uninstall_res);
        assert_eq!(
            editor.service.as_ref().map(|s| s.state),
            Some(ServiceState::NotInstalled)
        );
        assert!(matches!(editor.active, Some(Err(_))));

        // Offline daemon skips confirmation and starts install immediately.
        assert!(editor.request_install_service());
        assert_eq!(editor.confirm, None);
        editor.finish_install_service(backend.install_service());
        assert_eq!(
            editor.service.as_ref().map(|s| s.state),
            Some(ServiceState::InstalledRunning)
        );

        let remote_backend = SettingsBackend::UnsupportedRemote {
            label: String::from("lab"),
            transport: String::from("tcp"),
            reason: String::from("read-only"),
        };
        assert!(remote_backend.install_service().is_err());
        assert!(remote_backend.uninstall_service().is_err());
    }
}
