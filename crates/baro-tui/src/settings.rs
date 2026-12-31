use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::pairing::AccessScope;
use baro_core::settings::DaemonSettings;
use baro_core::types::HostId;
use barod::remote_config::RemoteTarget;

const MAX_DRAFT_DIGITS: usize = 20;

/// Target daemon bound to an open [`DaemonSettingsEditor`] session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SettingsTarget {
    #[default]
    Local,
    Remote {
        label: String,
        target: RemoteTarget,
        verified_host_id: Option<HostId>,
        access_scope: Option<AccessScope>,
        instance_id: Option<u64>,
        persistent_daemon: Option<bool>,
        can_edit: bool,
        can_restart: bool,
        read_only_reason: Option<String>,
    },
    UnsupportedRemote {
        label: String,
        transport: String,
        reason: String,
    },
}

impl SettingsTarget {
    /// Creates an initial locked target for a remote `pair://` peer before first inspect completes.
    #[must_use]
    pub fn remote(target: RemoteTarget) -> Self {
        let label = target.label.clone();
        let verified_host_id = target.expected_host_id.clone();
        Self::Remote {
            label,
            target,
            verified_host_id,
            access_scope: None,
            instance_id: None,
            persistent_daemon: None,
            can_edit: false,
            can_restart: false,
            read_only_reason: None,
        }
    }

    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    #[must_use]
    pub const fn is_remote(&self) -> bool {
        !matches!(self, Self::Local)
    }

    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::UnsupportedRemote { .. })
    }

    #[must_use]
    pub const fn can_edit(&self) -> bool {
        match self {
            Self::Local => true,
            Self::Remote { can_edit, .. } => *can_edit,
            Self::UnsupportedRemote { .. } => false,
        }
    }

    #[must_use]
    pub const fn can_restart(&self) -> bool {
        match self {
            Self::Local => true,
            Self::Remote { can_restart, .. } => *can_restart,
            Self::UnsupportedRemote { .. } => false,
        }
    }

    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Remote { label, .. } | Self::UnsupportedRemote { label, .. } => label,
        }
    }

    #[must_use]
    pub const fn scope_label(&self) -> &'static str {
        match self {
            Self::Local => "Local owner",
            Self::Remote {
                access_scope: Some(AccessScope::RemoteConfig),
                ..
            } => "Remote config",
            Self::Remote {
                access_scope: Some(AccessScope::MonitoringReadOnly),
                ..
            } => "Monitoring (read-only)",
            Self::Remote {
                access_scope: None, ..
            } => "Checking access...",
            Self::UnsupportedRemote { .. } => "Unsupported transport",
        }
    }

    #[must_use]
    pub const fn verified_host_id(&self) -> Option<&HostId> {
        match self {
            Self::Remote {
                verified_host_id, ..
            } => verified_host_id.as_ref(),
            Self::Local | Self::UnsupportedRemote { .. } => None,
        }
    }

    #[must_use]
    pub const fn instance_id(&self) -> Option<u64> {
        match self {
            Self::Remote { instance_id, .. } => *instance_id,
            Self::Local | Self::UnsupportedRemote { .. } => None,
        }
    }
}

/// Verified metadata returned by a remote `baro-admin` or read-only telemetry inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSettingsMeta {
    pub host_id: HostId,
    pub access_scope: AccessScope,
    pub instance_id: Option<u64>,
    pub persistent_daemon: bool,
    pub can_edit: bool,
    pub can_restart: bool,
    pub read_only_reason: Option<String>,
}

/// Non-blocking worker envelope stamped with the modal target and session generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsRequest {
    pub generation: u64,
    pub target: SettingsTarget,
    pub command: SettingsCommand,
}

/// Background worker reply stamped with the originating modal generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsResponse {
    pub generation: u64,
    pub event: SettingsEvent,
}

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
    Unavailable(String),
}

/// In-flight background operation for the settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingSettingsOp {
    Loading,
    Saving,
    Starting,
    Stopping,
    Restarting,
    InstallingService,
    UninstallingService,
}

/// Pending confirmation for a local daemon lifecycle action that clears history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmDaemonAction {
    Restart,
    Stop,
    InstallService,
    UninstallService,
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
    InstallService,
    UninstallService,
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
    ServiceStatusUpdated(barod::service::ServiceStatus),
    ServiceInstalled {
        report: barod::service::ServiceActionReport,
        active: ActiveDaemonState,
    },
    ServiceInstallFailed {
        message: String,
        service: barod::service::ServiceStatus,
    },
    ServiceUninstalled {
        report: barod::service::ServiceActionReport,
        active: ActiveDaemonState,
    },
    ServiceUninstallFailed {
        message: String,
        service: barod::service::ServiceStatus,
    },
    RemoteRefreshed {
        meta: RemoteSettingsMeta,
        saved: Option<DaemonSettings>,
        active: ActiveDaemonState,
        overwrite_draft: bool,
    },
    RemoteSaved {
        meta: RemoteSettingsMeta,
        saved: DaemonSettings,
        active: ActiveDaemonState,
    },
    RemoteConflict {
        message: String,
        meta: RemoteSettingsMeta,
        latest_saved: DaemonSettings,
        active: ActiveDaemonState,
    },
    RemoteRestarted {
        meta: RemoteSettingsMeta,
        saved: DaemonSettings,
        active: ActiveDaemonState,
        previous_instance_id: u64,
        samples_resumed: bool,
    },
    RemoteUnknownOutcome {
        message: String,
        reconciled: Option<(RemoteSettingsMeta, DaemonSettings, ActiveDaemonState)>,
    },
    RemoteFailed {
        message: String,
        active: Option<ActiveDaemonState>,
    },
}

/// Outcome of handling one key event while Settings is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsKeyOutcome {
    Ignore,
    Redraw,
    Close,
}

/// Pure state machine for inspecting and editing local or paired remote `barod` settings.
#[derive(Debug, Clone)]
pub struct DaemonSettingsEditor {
    pub demo_mode: bool,
    pub target: SettingsTarget,
    generation: u64,
    pub focused: SettingsField,
    pub tick_draft: String,
    pub frames_draft: String,
    pub saved: Option<DaemonSettings>,
    pub load_error: Option<String>,
    pub active: ActiveDaemonState,
    pub service: Option<barod::service::ServiceStatus>,
    pub pending_op: Option<PendingSettingsOp>,
    pub confirm_action: Option<ConfirmDaemonAction>,
    pub conflict: bool,
    pub unknown_outcome: bool,
    pub banner: Option<SettingsBanner>,
    queued_command: Option<SettingsCommand>,
}

impl Default for DaemonSettingsEditor {
    fn default() -> Self {
        let defaults = DaemonSettings::default();
        Self {
            demo_mode: false,
            target: SettingsTarget::Local,
            generation: 0,
            focused: SettingsField::TickMs,
            tick_draft: defaults.tick_ms().to_string(),
            frames_draft: defaults.history_frames().to_string(),
            saved: None,
            load_error: None,
            active: ActiveDaemonState::Unknown,
            service: None,
            pending_op: None,
            confirm_action: None,
            conflict: false,
            unknown_outcome: false,
            banner: None,
            queued_command: None,
        }
    }
}

impl DaemonSettingsEditor {
    /// Opens the settings view for the local daemon and queues an async refresh unless in demo mode.
    pub fn open(&mut self) {
        self.open_for_target(SettingsTarget::Local);
    }

    /// Opens the settings view locked to `target` until the modal closes.
    pub fn open_for_target(&mut self, target: SettingsTarget) {
        self.generation = self.generation.wrapping_add(1);
        self.target = target;
        self.focused = SettingsField::TickMs;
        self.confirm_action = None;
        self.conflict = false;
        self.unknown_outcome = false;
        self.banner = None;
        self.saved = None;
        self.load_error = None;
        self.service = None;

        if self.demo_mode && self.target.is_local() {
            let defaults = DaemonSettings::default();
            self.saved = Some(defaults);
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

        if let SettingsTarget::UnsupportedRemote {
            ref transport,
            ref reason,
            ..
        } = self.target
        {
            self.tick_draft.clear();
            self.frames_draft.clear();
            self.active = ActiveDaemonState::Unavailable(format!("unavailable over {transport}"));
            self.pending_op = None;
            self.queued_command = None;
            self.banner = Some(SettingsBanner::warning(reason.clone()));
            return;
        }

        let seed = DaemonSettings::default();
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
        self.unknown_outcome = false;
        self.banner = None;
        let base = self.saved.unwrap_or_default();
        self.tick_draft = base.tick_ms().to_string();
        self.frames_draft = base.history_frames().to_string();
    }

    /// Takes the next queued background command, if any.
    pub fn take_command(&mut self) -> Option<SettingsCommand> {
        if (self.demo_mode && self.target.is_local()) || self.target.is_unsupported() {
            self.queued_command = None;
            return None;
        }
        self.queued_command.take()
    }

    /// Takes the next generation-stamped background request for the live worker.
    pub fn take_request(&mut self) -> Option<SettingsRequest> {
        self.take_command().map(|command| SettingsRequest {
            generation: self.generation,
            target: self.target.clone(),
            command,
        })
    }

    /// Applies one generation-stamped worker reply, ignoring stale replies from closed modals.
    pub fn apply_response(&mut self, response: SettingsResponse) {
        if response.generation != self.generation {
            return;
        }
        self.apply_event(response.event);
    }

    /// Validates both text drafts: writable targets enforce the write ceilings
    /// ([`DaemonSettings::new_validated`]), while read-only targets only need the values to be
    /// readable ([`DaemonSettings::new`]) because legacy configs and older peers may legitimately
    /// report settings above today's write ceilings.
    #[must_use]
    pub fn validate(&self) -> DraftValidation {
        let bounds = if self.can_edit_target() {
            DraftBounds::Write
        } else {
            DraftBounds::Read
        };
        validate_draft_with(&self.tick_draft, &self.frames_draft, bounds)
    }

    /// Whether the current text drafts differ from the last loaded saved settings.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        let Some(saved) = self.saved else {
            return true;
        };
        let raw_parsed = self
            .tick_draft
            .trim()
            .parse::<u64>()
            .ok()
            .zip(self.frames_draft.trim().parse::<usize>().ok())
            .and_then(|(tick, frames)| DaemonSettings::new(tick, frames).ok());
        raw_parsed != Some(saved)
    }

    /// Whether the running local daemon has different values than the saved settings.
    #[must_use]
    pub fn restart_required(&self) -> bool {
        matches!(
            (self.saved, &self.active),
            (Some(saved), ActiveDaemonState::Running(active)) if saved != *active
        )
    }

    /// Returns whether mutating controls are currently enabled for the bound target.
    #[must_use]
    pub fn can_edit_target(&self) -> bool {
        !(self.demo_mode && self.target.is_local())
            && self.target.can_edit()
            && !self.unknown_outcome
    }

    /// Applies one background worker event back into the editor state.
    pub fn apply_event(&mut self, event: SettingsEvent) {
        if self.demo_mode && self.target.is_local() {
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
            SettingsEvent::Started { .. }
            | SettingsEvent::StartConflict { .. }
            | SettingsEvent::StartFailed { .. }
            | SettingsEvent::Stopped
            | SettingsEvent::StopFailed { .. }
            | SettingsEvent::Restarted { .. }
            | SettingsEvent::RestartConflict { .. }
            | SettingsEvent::RestartFailed { .. } => self.apply_lifecycle_event(event),
            SettingsEvent::ServiceStatusUpdated(_)
            | SettingsEvent::ServiceInstalled { .. }
            | SettingsEvent::ServiceInstallFailed { .. }
            | SettingsEvent::ServiceUninstalled { .. }
            | SettingsEvent::ServiceUninstallFailed { .. } => self.apply_service_event(event),
            SettingsEvent::RemoteRefreshed { .. }
            | SettingsEvent::RemoteSaved { .. }
            | SettingsEvent::RemoteConflict { .. }
            | SettingsEvent::RemoteRestarted { .. }
            | SettingsEvent::RemoteUnknownOutcome { .. }
            | SettingsEvent::RemoteFailed { .. } => self.apply_remote_event(event),
        }
    }

    fn apply_lifecycle_event(&mut self, event: SettingsEvent) {
        match event {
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
            _ => {}
        }
    }

    fn apply_service_event(&mut self, event: SettingsEvent) {
        match event {
            SettingsEvent::ServiceStatusUpdated(service) => {
                self.service = Some(service);
            }
            SettingsEvent::ServiceInstalled { report, active } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.active = active;
                let msg = report.note.unwrap_or_else(|| {
                    format!("Background service {}.", report.status.short_label())
                });
                self.service = Some(report.status);
                self.banner = Some(SettingsBanner::info(msg));
            }
            SettingsEvent::ServiceInstallFailed { message, service } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.service = Some(service);
                self.banner = Some(SettingsBanner::error(format!(
                    "Service install failed: {message}"
                )));
            }
            SettingsEvent::ServiceUninstalled { report, active } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.active = active;
                self.service = Some(report.status);
                self.banner = Some(SettingsBanner::info(
                    "Background service removed and local daemon stopped.",
                ));
            }
            SettingsEvent::ServiceUninstallFailed { message, service } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.service = Some(service);
                self.banner = Some(SettingsBanner::error(format!(
                    "Service removal failed: {message}"
                )));
            }
            _ => {}
        }
    }

    fn apply_remote_event(&mut self, event: SettingsEvent) {
        match event {
            SettingsEvent::RemoteRefreshed {
                meta,
                saved,
                active,
                overwrite_draft,
            } => self.apply_remote_refreshed(meta, saved, active, overwrite_draft),
            SettingsEvent::RemoteSaved {
                meta,
                saved,
                active,
            } => self.apply_remote_saved(meta, saved, active),
            SettingsEvent::RemoteConflict {
                message,
                meta,
                latest_saved,
                active,
            } => {
                self.update_remote_meta(meta);
                self.unknown_outcome = false;
                self.apply_conflict(
                    "Conflict",
                    "Draft kept; [Enter] save over latest or [g] reload.",
                    &message,
                    Ok(latest_saved),
                    active,
                );
            }
            SettingsEvent::RemoteRestarted {
                meta,
                saved,
                active,
                previous_instance_id,
                samples_resumed,
            } => {
                let new_id = meta.instance_id.unwrap_or(0);
                self.update_remote_meta(meta);
                self.pending_op = None;
                self.confirm_action = None;
                self.conflict = false;
                self.unknown_outcome = false;
                self.saved = Some(saved);
                self.load_error = None;
                self.active = active;
                self.tick_draft = saved.tick_ms().to_string();
                self.frames_draft = saved.history_frames().to_string();
                let resumed = if samples_resumed {
                    "samples resumed"
                } else {
                    "waiting for first sample"
                };
                self.banner = Some(SettingsBanner::info(format!(
                    "Restarted {} (instance {previous_instance_id} -> {new_id}, {resumed}). History cleared.",
                    self.target.label()
                )));
            }
            SettingsEvent::RemoteUnknownOutcome {
                message,
                reconciled,
            } => {
                self.pending_op = None;
                self.confirm_action = None;
                self.unknown_outcome = true;
                if let Some((meta, saved, active)) = reconciled {
                    self.update_remote_meta(meta);
                    self.saved = Some(saved);
                    self.active = active;
                }
                self.banner = Some(SettingsBanner::warning(format!(
                    "Unknown outcome: {message}. Press [g] to reconcile before retrying."
                )));
            }
            SettingsEvent::RemoteFailed { message, active } => {
                self.pending_op = None;
                self.confirm_action = None;
                if let Some(a) = active {
                    self.active = a;
                }
                self.banner = Some(SettingsBanner::error(message));
            }
            _ => {}
        }
    }

    fn update_remote_meta(&mut self, meta: RemoteSettingsMeta) {
        if let SettingsTarget::Remote {
            verified_host_id,
            access_scope,
            instance_id,
            persistent_daemon,
            can_edit,
            can_restart,
            read_only_reason,
            ..
        } = &mut self.target
        {
            *verified_host_id = Some(meta.host_id);
            *access_scope = Some(meta.access_scope);
            *instance_id = meta.instance_id;
            *persistent_daemon = Some(meta.persistent_daemon);
            *can_edit = meta.can_edit;
            *can_restart = meta.can_restart;
            *read_only_reason = meta.read_only_reason;
        }
    }

    fn apply_remote_refreshed(
        &mut self,
        meta: RemoteSettingsMeta,
        saved: Option<DaemonSettings>,
        active: ActiveDaemonState,
        overwrite_draft: bool,
    ) {
        let ro_note = meta.read_only_reason.clone();
        self.update_remote_meta(meta);
        self.pending_op = None;
        self.conflict = false;
        self.unknown_outcome = false;
        self.load_error = None;
        self.active = active;
        if let Some(s) = saved {
            self.saved = Some(s);
            if overwrite_draft {
                self.tick_draft = s.tick_ms().to_string();
                self.frames_draft = s.history_frames().to_string();
            }
            self.banner = None;
        } else {
            self.saved = None;
            if let ActiveDaemonState::Running(live) = &self.active {
                self.tick_draft = live.tick_ms().to_string();
                self.frames_draft = live.history_frames().to_string();
            }
            let detail = ro_note.unwrap_or_else(|| {
                String::from("Peer holds read-only monitoring access; edits are disabled.")
            });
            self.banner = Some(SettingsBanner::warning(format!("Read-only: {detail}")));
        }
    }

    fn apply_remote_saved(
        &mut self,
        meta: RemoteSettingsMeta,
        saved: DaemonSettings,
        active: ActiveDaemonState,
    ) {
        self.update_remote_meta(meta);
        self.pending_op = None;
        self.conflict = false;
        self.unknown_outcome = false;
        self.saved = Some(saved);
        self.load_error = None;
        self.active = active;
        self.tick_draft = saved.tick_ms().to_string();
        self.frames_draft = saved.history_frames().to_string();
        let msg = if self.restart_required() {
            "Saved remotely. Press [r] to restart remote barod and apply changes."
        } else {
            "Saved remotely. Running remote daemon already matches these settings."
        };
        self.banner = Some(SettingsBanner::info(msg));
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
        if self.demo_mode && self.target.is_local() {
            return self.handle_demo_key(key.code, plain_mod, is_press);
        }
        if self.pending_op.is_some() {
            return SettingsKeyOutcome::Ignore;
        }
        if self.target.is_unsupported() {
            return self.handle_unsupported_key(key.code, plain_mod, is_press);
        }

        let edit_allowed = self.can_edit_target();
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
            KeyCode::Char(d @ '0'..='9') if plain_mod => self.apply_draft_edit(edit_allowed, |t| {
                if t.len() < MAX_DRAFT_DIGITS {
                    t.push(d);
                }
            }),
            KeyCode::Backspace => self.apply_draft_edit(edit_allowed, |t| {
                let _ = t.pop();
            }),
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.apply_draft_edit(edit_allowed, String::clear)
            }
            KeyCode::Char('d' | 'D') if plain_mod && is_press => self.load_defaults(edit_allowed),
            KeyCode::Char('g' | 'G') if plain_mod && is_press => self.request_reload(),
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
            KeyCode::Char('i' | 'I') if plain_mod && is_press => {
                self.request_install_service();
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Char('u' | 'U') if plain_mod && is_press => {
                self.request_uninstall_service();
                SettingsKeyOutcome::Redraw
            }
            _ => SettingsKeyOutcome::Ignore,
        }
    }

    fn apply_draft_edit(
        &mut self,
        edit_allowed: bool,
        edit: impl FnOnce(&mut String),
    ) -> SettingsKeyOutcome {
        if !edit_allowed {
            self.banner = Some(SettingsBanner::warning(self.edit_blocked_message()));
            return SettingsKeyOutcome::Redraw;
        }
        edit(self.focused_draft_mut());
        if !self.conflict {
            self.banner = None;
        }
        SettingsKeyOutcome::Redraw
    }

    fn load_defaults(&mut self, edit_allowed: bool) -> SettingsKeyOutcome {
        if !edit_allowed {
            self.banner = Some(SettingsBanner::warning(self.edit_blocked_message()));
            return SettingsKeyOutcome::Redraw;
        }
        let defaults = DaemonSettings::default();
        self.tick_draft = defaults.tick_ms().to_string();
        self.frames_draft = defaults.history_frames().to_string();
        self.banner = Some(SettingsBanner::info(
            "Defaults loaded (1000 ms, 900 frames). Press [Enter] to save.",
        ));
        SettingsKeyOutcome::Redraw
    }

    fn request_reload(&mut self) -> SettingsKeyOutcome {
        self.conflict = false;
        self.active = ActiveDaemonState::Loading;
        self.pending_op = Some(PendingSettingsOp::Loading);
        let msg = if self.target.is_remote() {
            format!("Reloading {} settings...", self.target.label())
        } else {
            String::from("Reloading local daemon settings...")
        };
        self.banner = Some(SettingsBanner::info(msg));
        self.queued_command = Some(SettingsCommand::Refresh {
            overwrite_draft: true,
        });
        SettingsKeyOutcome::Redraw
    }

    fn edit_blocked_message(&self) -> &'static str {
        if self.unknown_outcome {
            "Previous action outcome is unknown. Press [g] to reconcile before editing."
        } else if !self.target.can_edit() {
            "Remote edits are disabled (requires remote-config pairing grant)."
        } else {
            "Editing is disabled."
        }
    }

    fn handle_unsupported_key(
        &mut self,
        code: KeyCode,
        plain_mod: bool,
        is_press: bool,
    ) -> SettingsKeyOutcome {
        if !is_press || !plain_mod {
            return SettingsKeyOutcome::Ignore;
        }
        match code {
            KeyCode::Enter
            | KeyCode::Backspace
            | KeyCode::Char(
                '0'..='9' | 'd' | 'D' | 's' | 'S' | 'x' | 'X' | 'r' | 'R' | 'g' | 'G',
            ) => {
                if let SettingsTarget::UnsupportedRemote { ref reason, .. } = self.target {
                    self.banner = Some(SettingsBanner::warning(reason.clone()));
                }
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
                    ConfirmDaemonAction::Restart if self.target.is_remote() => {
                        format!("Restart of {} cancelled.", self.target.label())
                    }
                    ConfirmDaemonAction::Restart => String::from("Local daemon restart cancelled."),
                    ConfirmDaemonAction::Stop => String::from("Local daemon stop cancelled."),
                    ConfirmDaemonAction::InstallService => {
                        String::from("Background service install cancelled.")
                    }
                    ConfirmDaemonAction::UninstallService => {
                        String::from("Background service removal cancelled.")
                    }
                };
                self.banner = Some(SettingsBanner::info(msg));
                SettingsKeyOutcome::Redraw
            }
            KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                self.confirm_action = None;
                if self.demo_mode && self.target.is_local() {
                    return SettingsKeyOutcome::Redraw;
                }
                match action {
                    ConfirmDaemonAction::Restart => {
                        if let Some(expected) = self.saved {
                            self.pending_op = Some(PendingSettingsOp::Restarting);
                            let msg = if self.target.is_remote() {
                                format!("Restarting {}...", self.target.label())
                            } else {
                                String::from("Restarting local barod...")
                            };
                            self.banner = Some(SettingsBanner::info(msg));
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
                    ConfirmDaemonAction::InstallService => {
                        self.pending_op = Some(PendingSettingsOp::InstallingService);
                        self.banner = Some(SettingsBanner::info(
                            "Installing and starting background service...",
                        ));
                        self.queued_command = Some(SettingsCommand::InstallService);
                    }
                    ConfirmDaemonAction::UninstallService => {
                        self.pending_op = Some(PendingSettingsOp::UninstallingService);
                        self.banner = Some(SettingsBanner::info(
                            "Removing background service and stopping local barod...",
                        ));
                        self.queued_command = Some(SettingsCommand::UninstallService);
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
        if !self.can_edit_target() {
            self.banner = Some(SettingsBanner::warning(self.edit_blocked_message()));
            return;
        }
        let validation = self.validate();
        let Some(updated) = validation.parsed else {
            self.banner = Some(SettingsBanner::warning(
                "Invalid draft. Fix the highlighted field before saving.",
            ));
            return;
        };
        let Some(expected) = self.saved else {
            self.banner = Some(SettingsBanner::error(
                "Cannot save until saved settings load cleanly. Press [g] to reload.",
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
        let msg = if self.target.is_remote() {
            format!("Saving {} daemon settings...", self.target.label())
        } else {
            String::from("Saving local daemon settings...")
        };
        self.banner = Some(SettingsBanner::info(msg));
        self.queued_command = Some(SettingsCommand::Save { expected, updated });
    }

    fn request_start(&mut self) {
        if self.target.is_remote() {
            self.banner = Some(SettingsBanner::info(
                "Start is local-only; remote barod must already be running.",
            ));
            return;
        }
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
        if self.target.is_remote() {
            self.banner = Some(SettingsBanner::info(
                "Stop is local-only; use [r] Restart to apply saved remote changes.",
            ));
            return;
        }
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
        if self.unknown_outcome {
            self.banner = Some(SettingsBanner::warning(self.edit_blocked_message()));
            return;
        }
        if !self.target.can_restart() {
            self.banner = Some(SettingsBanner::warning(
                "Remote restart is disabled (requires remote-config pairing grant).",
            ));
            return;
        }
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
            let msg = if self.target.is_remote() {
                "Remote daemon is offline. Press [g] to recheck."
            } else {
                "Local daemon is offline. Press [s] to start or [g] to recheck."
            };
            self.banner = Some(SettingsBanner::warning(msg));
            return;
        }
        self.confirm_action = Some(ConfirmDaemonAction::Restart);
        self.banner = None;
    }

    fn request_install_service(&mut self) {
        if self.target.is_remote() {
            self.banner = Some(SettingsBanner::info(
                "Background service install is local-only.",
            ));
            return;
        }
        if self.saved.is_none() {
            self.banner = Some(SettingsBanner::error(
                "Cannot enable background service until saved settings load cleanly.",
            ));
            return;
        }
        if matches!(self.active, ActiveDaemonState::Running(_)) {
            self.confirm_action = Some(ConfirmDaemonAction::InstallService);
            self.banner = None;
            return;
        }
        self.pending_op = Some(PendingSettingsOp::InstallingService);
        self.banner = Some(SettingsBanner::info(
            "Installing and starting background service...",
        ));
        self.queued_command = Some(SettingsCommand::InstallService);
    }

    fn request_uninstall_service(&mut self) {
        if self.target.is_remote() {
            self.banner = Some(SettingsBanner::info(
                "Background service removal is local-only.",
            ));
            return;
        }
        self.confirm_action = Some(ConfirmDaemonAction::UninstallService);
        self.banner = None;
    }
}

/// Which canonical bounds a draft must satisfy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftBounds {
    /// New configuration writes ([`DaemonSettings::new_validated`]).
    Write,
    /// Displaying settings that cannot be edited ([`DaemonSettings::new`]).
    Read,
}

/// Validates draft strings against canonical write bounds ([`DaemonSettings::new_validated`]).
#[must_use]
pub fn validate_draft(tick_raw: &str, frames_raw: &str) -> DraftValidation {
    validate_draft_with(tick_raw, frames_raw, DraftBounds::Write)
}

fn validate_draft_with(tick_raw: &str, frames_raw: &str, bounds: DraftBounds) -> DraftValidation {
    // Read bounds reuse `DaemonSettings::new` per field: one frame cannot overflow retention for
    // any tick, and the minimum tick isolates the frame-count check.
    let check_tick = |v: u64| match bounds {
        DraftBounds::Write => DaemonSettings::validate_write_tick_ms(v),
        DraftBounds::Read => DaemonSettings::new(v, 1).map(DaemonSettings::tick_ms),
    };
    let check_frames = |v: usize| match bounds {
        DraftBounds::Write => {
            DaemonSettings::validate_write_history_frames(v).map(std::num::NonZeroUsize::get)
        }
        DraftBounds::Read => {
            DaemonSettings::new(DaemonSettings::MIN_TICK_MS, v).map(DaemonSettings::history_frames)
        }
    };
    let combine = |tick: u64, frames: usize| match bounds {
        DraftBounds::Write => DaemonSettings::new_validated(tick, frames),
        DraftBounds::Read => DaemonSettings::new(tick, frames),
    };

    let tick_trimmed = tick_raw.trim();
    let frames_trimmed = frames_raw.trim();

    let mut tick_error = None;
    let tick_val = if tick_trimmed.is_empty() {
        tick_error = Some("Enter a sampling interval (at least 50 ms)");
        None
    } else if let Ok(v) = tick_trimmed.parse::<u64>() {
        match check_tick(v) {
            Ok(valid) => Some(valid),
            Err(err) => {
                tick_error = Some(err);
                None
            }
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
        match check_frames(v) {
            Ok(valid) => Some(valid),
            Err(err) => {
                frames_error = Some(err);
                None
            }
        }
    } else {
        frames_error = Some("History capacity must be a whole number of frames");
        None
    };

    let parsed = match (tick_val, frames_val) {
        (Some(t), Some(f)) => match combine(t, f) {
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

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;

    #[test]
    fn validate_draft_enforces_write_ceilings_and_legacy_modal_resets_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let too_slow = validate_draft("60001", "900");
        assert!(too_slow.tick_error.is_some());
        assert!(too_slow.frames_error.is_none());
        assert!(too_slow.parsed.is_none());

        let too_large = validate_draft("1000", "7201");
        assert!(too_large.tick_error.is_none());
        assert!(too_large.frames_error.is_some());
        assert!(too_large.parsed.is_none());

        let at_max = validate_draft("60000", "7200");
        assert!(at_max.tick_error.is_none());
        assert!(at_max.frames_error.is_none());
        assert_eq!(
            at_max.parsed,
            Some(DaemonSettings::new_validated(60_000, 7_200)?)
        );

        let legacy = DaemonSettings::new(120_000, 100_000)?;
        let mut modal = DaemonSettingsEditor::default();
        modal.open_for_target(SettingsTarget::Local);
        let _ = modal.take_command();
        modal.apply_event(SettingsEvent::Refreshed {
            saved: Ok(legacy),
            active: ActiveDaemonState::Running(legacy),
            overwrite_draft: true,
        });
        assert_eq!(modal.saved, Some(legacy));
        assert!(!modal.is_dirty());
        assert!(modal.validate().parsed.is_none());

        // Attempting to save oversized legacy draft is rejected before queueing a write.
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(modal.take_command().is_none());

        // Loading defaults (`d`) and saving (`Enter`) queues recovery against legacy expected.
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(modal.is_dirty());
        assert_eq!(modal.validate().parsed, Some(DaemonSettings::default()));
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            modal.take_command(),
            Some(SettingsCommand::Save {
                expected: legacy,
                updated: DaemonSettings::default(),
            })
        );
        Ok(())
    }

    fn monitoring_only_peer() -> Result<SettingsTarget, Box<dyn std::error::Error>> {
        Ok(SettingsTarget::remote(RemoteTarget {
            label: String::from("studio"),
            endpoint_id: baro_core::pairing::EndpointIdHex::new("ab".repeat(32))?,
            relay_url: None,
            direct_addrs: Vec::new(),
            expected_host_id: None,
        }))
    }

    #[test]
    fn read_only_peer_above_write_ceilings_shows_no_validation_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let legacy = DaemonSettings::new(90_000, 10_000)?;
        let mut modal = DaemonSettingsEditor::default();
        modal.open_for_target(monitoring_only_peer()?);
        let _ = modal.take_command();
        modal.apply_event(SettingsEvent::RemoteRefreshed {
            meta: RemoteSettingsMeta {
                host_id: HostId::new("studio")?,
                access_scope: AccessScope::MonitoringReadOnly,
                instance_id: None,
                persistent_daemon: false,
                can_edit: false,
                can_restart: false,
                read_only_reason: Some(String::from("monitoring grant")),
            },
            saved: None,
            active: ActiveDaemonState::Running(legacy),
            overwrite_draft: true,
        });
        assert!(!modal.can_edit_target());
        assert_eq!(modal.tick_draft, "90000");
        assert_eq!(modal.frames_draft, "10000");

        let validation = modal.validate();
        assert_eq!(validation.tick_error, None);
        assert_eq!(validation.frames_error, None);
        assert_eq!(validation.parsed, Some(legacy));

        // Read-only targets still never queue a write.
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(modal.take_command().is_none());
        Ok(())
    }

    #[test]
    fn editable_local_target_rejects_drafts_above_write_ceilings() {
        let mut modal = DaemonSettingsEditor::default();
        modal.open_for_target(SettingsTarget::Local);
        let _ = modal.take_command();
        modal.apply_event(SettingsEvent::Refreshed {
            saved: Ok(DaemonSettings::default()),
            active: ActiveDaemonState::Running(DaemonSettings::default()),
            overwrite_draft: true,
        });
        assert!(modal.can_edit_target());

        modal.tick_draft = String::from("60001");
        modal.frames_draft = String::from("7201");
        let validation = modal.validate();
        assert!(validation.tick_error.is_some());
        assert!(validation.frames_error.is_some());
        assert!(validation.parsed.is_none());

        let _ = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(modal.take_command().is_none());
    }

    #[test]
    fn service_keybindings_respect_ctrl_u_and_remote_target_guard() {
        let mut modal = DaemonSettingsEditor::default();
        modal.open_for_target(SettingsTarget::Local);
        let _ = modal.take_command();
        modal.apply_event(SettingsEvent::Refreshed {
            saved: Ok(DaemonSettings::default()),
            active: ActiveDaemonState::Running(DaemonSettings::default()),
            overwrite_draft: true,
        });

        // Ctrl+U must clear the focused draft instead of triggering uninstall confirmation.
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(modal.tick_draft, "");
        assert_eq!(modal.confirm_action, None);

        // Plain `i` while running asks for confirmation; `n` cancels, `y` queues InstallService.
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert_eq!(
            modal.confirm_action,
            Some(ConfirmDaemonAction::InstallService)
        );
        assert!(modal.take_command().is_none());
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(modal.confirm_action, None);
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(modal.take_command(), Some(SettingsCommand::InstallService));
        modal.pending_op = None;

        // Plain `i` while offline queues InstallService immediately without confirmation.
        modal.active = ActiveDaemonState::Offline(String::from("stopped"));
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert_eq!(modal.confirm_action, None);
        assert_eq!(modal.take_command(), Some(SettingsCommand::InstallService));
        modal.pending_op = None;

        // Plain `u` asks for confirmation; `n` cancels, `y` queues UninstallService.
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(
            modal.confirm_action,
            Some(ConfirmDaemonAction::UninstallService)
        );
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(modal.confirm_action, None);
        assert!(modal.take_command().is_none());

        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(
            modal.take_command(),
            Some(SettingsCommand::UninstallService)
        );

        // Remote targets must refuse local service commands.
        let mut remote = DaemonSettingsEditor::default();
        remote.open_for_target(SettingsTarget::UnsupportedRemote {
            label: String::from("lab"),
            transport: String::from("tcp"),
            reason: String::from("read-only"),
        });
        let _ = remote.take_command();
        let _ = remote.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(remote.take_command().is_none());
        let _ = remote.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(remote.confirm_action, None);
    }
}
