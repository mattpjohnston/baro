use std::cell::Cell;
use std::mem;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::comparison::{self, Comparison};
use baro_core::fleet::{
    ClockSkewTracker, FleetSnapshot, FleetViewState, LivePeerFleetInput, build_live_fleet_snapshot,
    endpoint_fingerprint_for, epoch_ms_now,
};
use baro_core::handoff::{DebugHandoffState, ShutdownReport};
use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore};
use baro_core::hosts::{Endpoint, HostRegistry, PeerOrigin, PeerStatus, PeerSummary};
use baro_core::lens::EvaluatedView;
use baro_core::markers::TaskMarkerStore;
use baro_core::pairing::StaleGapMarker;
use baro_core::preferences::ClientPreferences;
use baro_core::profiles::LensBook;
use baro_core::report::{
    HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions, ReportError,
    default_reports_dir, find_latest_report_in_dir, load_incident_report_file,
    save_incident_report_unique_in_dir,
};
use baro_core::types::{HealthState, HostId, Lens, SystemSnapshot};
use baro_core::workloads::{StabilizedWorkload, WorkloadStabilizer, classify_historical_sorted};
use barod::client::{LivePeerPlan, LiveSessionConfig, MultiHostManager, PeerSpec, PeerUpdate};

use baro_core::diagnostics::{
    DEFAULT_DIAGNOSTIC_LOG_ENTRIES, DemoDiagnosticsScenario, TargetKind, demo_report,
};
use baro_core::sim::SimScenario;
use baro_core::sizing::SizingWindow;
use barod::diagnostics::{DiagnoseRequest, DiagnosticsTarget};

use crate::backup_ui::{BackupKeyOutcome, BackupUiState};
use crate::client_prefs::{
    ClientPrefsCommand, ClientPrefsEditor, ClientPrefsEvent, ClientPrefsKeyOutcome,
};
use crate::diagnostics_ui::{
    DiagnosticsFocus, DiagnosticsKeyOutcome, DiagnosticsOrigin, DiagnosticsUiState,
};
use crate::fleet_ui::{FleetKeyOutcome, handle_fleet_key};
use crate::host_manager::{HostCommand, HostEvent, HostKeyOutcome, HostManagerState};
use crate::lens_manager::{
    LensCommand, LensEvent, LensKeyOutcome, LensManagerState, LensSaveIntent,
};
use crate::mcp_ui::{McpKeyOutcome, McpUiState, handle_mcp_key};
use crate::settings::{
    DaemonSettingsEditor, SettingsCommand, SettingsEvent, SettingsKeyOutcome, SettingsRequest,
    SettingsResponse, SettingsTarget,
};
use crate::sizing_ui::{SizingKeyOutcome, SizingUiState, handle_sizing_key};
use crate::theme::{ThemeKind, ThemePalette};

/// Outcome of handling a keyboard event in the TUI loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    Ignore,
    Redraw,
    Quit,
}

/// Active tab inside the Settings view (`Daemon` recording settings vs shared `Preferences`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Daemon,
    Preferences,
}

/// Interactive input mode for the bottom status/filter line and modal panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    Filtering,
    HostSwitcher,
    FleetOverview,
    HostManager,
    LensSwitcher,
    LensManager,
    Settings,
    Help,
    ReportPreview,
    Backup,
    Diagnostics,
    Sizing,
    Mcp,
}

/// Playback cursor state eliminating invalid `paused` + `scrub_timestamp_ms` combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackMode {
    #[default]
    Live,
    Scrubbed {
        timestamp_ms: u64,
    },
}

/// Baseline sample pinned on one host for same-host historical comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedBaseline {
    pub host_id: HostId,
    pub timestamp_ms: u64,
    pub period: Option<comparison::BaselinePeriod>,
}

/// Reason a pinned or requested comparison cannot currently be produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonNotice {
    /// Pinned baseline is the currently selected sample; step forward or wait for newer samples.
    SameSample { baseline_ms: u64 },
    /// Selected sample predates the pinned baseline.
    InvalidOrder { baseline_ms: u64, selected_ms: u64 },
    /// Baseline and selected sample belong to different hosts.
    HostMismatch,
    /// Pinned baseline aged out of the history ring buffer on rollover.
    BaselineEvicted { baseline_ms: u64 },
    /// Selected or peak spike has no healthy sample strictly preceding it.
    NoPrecedingHealthy,
    /// Retained history contains no non-healthy spike to compare.
    NoSpikeInHistory,
}

/// Resolved comparison view for the currently focused host and active sample.
#[derive(Debug, Clone)]
pub enum ComparisonState {
    Inactive,
    Ready {
        baseline_index: usize,
        target_index: usize,
        comparison: Box<Comparison>,
    },
    Notice(ComparisonNotice),
}

#[derive(Debug)]
struct PeerSlot {
    label: HostId,
    origin: PeerOrigin,
    endpoints: Vec<Endpoint>,
    lens: usize,
    status: PeerStatus,
    source_kind: Option<ReplaySourceKind>,
    reported_capacity: Option<usize>,
    reported_tick_ms: Option<u64>,
    clock_skew: ClockSkewTracker,
    history: HistoryStore,
    markers: TaskMarkerStore,
    stabilizer: WorkloadStabilizer,
    playback: PlaybackMode,
    pinned_baseline: Option<PinnedBaseline>,
    comparison_notice: Option<ComparisonNotice>,
    last_poll_error: Option<String>,
    selected_workload_id: Option<String>,
    inspector_open: bool,
    held_auto_lens: Option<usize>,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
    live_lens: usize,
    stale_gaps: Vec<StaleGapMarker>,
}

impl PeerSlot {
    fn new(label: HostId, status: PeerStatus, cap: NonZeroUsize) -> Self {
        let origin = if matches!(status, PeerStatus::Local | PeerStatus::LocalFallback { .. }) {
            PeerOrigin::Local
        } else {
            PeerOrigin::Registry { key: label.clone() }
        };
        Self {
            label,
            origin,
            endpoints: Vec::new(),
            lens: 0,
            status,
            source_kind: None,
            reported_capacity: None,
            reported_tick_ms: None,
            clock_skew: ClockSkewTracker::default(),
            history: HistoryStore::new_empty_lazy(cap),
            markers: TaskMarkerStore::new(),
            stabilizer: WorkloadStabilizer::new(),
            playback: PlaybackMode::Live,
            pinned_baseline: None,
            comparison_notice: None,
            last_poll_error: None,
            selected_workload_id: None,
            inspector_open: false,
            held_auto_lens: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            live_lens: 0,
            stale_gaps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HelpViewport {
    scroll: usize,
    max_scroll: usize,
    page_rows: usize,
}

#[derive(Debug, Clone, Default)]
enum SavedPreviewSelection {
    #[default]
    Inactive,
    Saved(Option<String>),
}

#[derive(Debug, Clone)]
struct SavedFilterEdit {
    filter_text: String,
    selected_workload_id: Option<String>,
}

/// Pure, testable TUI state machine supporting single-host and multi-host peer switching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HostPickerSelection {
    #[default]
    Valid,
    Removed,
}

#[derive(Debug)]
pub struct AppState {
    pub history: HistoryStore,
    pub markers: TaskMarkerStore,
    pub report_preview: Option<IncidentReport>,
    preview_marker_revision: Option<u64>,
    pub report_scroll: usize,
    pub report_status: Option<String>,
    report_max_scroll: Cell<usize>,
    report_source_kind: ReplaySourceKind,
    offline_report: Option<IncidentReport>,
    offline_only: bool,
    report_export_dir: Option<PathBuf>,
    last_exported_report_path: Option<PathBuf>,
    pub stabilizer: WorkloadStabilizer,
    pub lens: usize,
    pub lenses: LensBook,
    pub lens_picker_idx: usize,
    pub playback: PlaybackMode,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    held_auto_lens: Option<usize>,
    pub input_mode: InputMode,
    pub filter_text: String,
    saved_filter_edit: Option<SavedFilterEdit>,
    pub palette: ThemePalette,
    pub last_poll_error: Option<String>,
    pinned_baseline: Option<PinnedBaseline>,
    comparison_notice: Option<ComparisonNotice>,
    pre_preview_workload_id: SavedPreviewSelection,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
    live_lens: usize,
    peers: Vec<PeerSlot>,
    active_host: usize,
    pub host_picker_idx: usize,
    host_picker_selection: HostPickerSelection,
    pub settings_tab: SettingsTab,
    settings_daemon_bound: bool,
    pub settings: DaemonSettingsEditor,
    pub client_prefs: ClientPrefsEditor,
    pub lens_manager: LensManagerState,
    pub host_manager: HostManagerState,
    pub backup_ui: BackupUiState,
    pub diagnostics: DiagnosticsUiState,
    pub sizing: SizingUiState,
    pub mcp: McpUiState,
    pub fleet: FleetViewState,
    fleet_viewport_rows: Cell<usize>,
    pub lens_notice: Option<String>,
    pub host_notice: Option<String>,
    pub debug_state_notice: Option<String>,
    last_lenses_err: Option<String>,
    last_hosts_err: Option<String>,
    reconnecting_notice_origin: Option<PeerOrigin>,
    help_viewport: Cell<HelpViewport>,
    handoff_state: Option<DebugHandoffState>,
    shutdown_report: Option<ShutdownReport>,
}

impl AppState {
    /// Creates an empty single-host TUI state with a built-in [`ThemeKind`].
    #[must_use]
    pub fn new(theme: ThemeKind) -> Self {
        Self::with_palette(ThemePalette::from_kind(theme))
    }

    /// Creates an empty single-host TUI state with an explicit [`ThemePalette`].
    #[must_use]
    pub fn with_palette(palette: ThemePalette) -> Self {
        Self {
            history: HistoryStore::default_five_minutes(),
            markers: TaskMarkerStore::new(),
            report_preview: None,
            preview_marker_revision: None,
            report_scroll: 0,
            report_status: None,
            report_max_scroll: Cell::new(0),
            report_source_kind: ReplaySourceKind::LocalCollector,
            offline_report: None,
            offline_only: false,
            report_export_dir: None,
            last_exported_report_path: None,
            stabilizer: WorkloadStabilizer::new(),
            lens: 0,
            lenses: LensBook::default(),
            lens_picker_idx: 0,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            held_auto_lens: None,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            saved_filter_edit: None,
            palette,
            last_poll_error: None,
            pinned_baseline: None,
            comparison_notice: None,
            pre_preview_workload_id: SavedPreviewSelection::Inactive,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            live_lens: 0,
            peers: vec![PeerSlot::new(
                HostId::new("local").unwrap_or_else(|_| HostId::localhost()),
                PeerStatus::Local,
                NonZeroUsize::MIN,
            )],
            active_host: 0,
            host_picker_idx: 0,
            host_picker_selection: HostPickerSelection::Valid,
            settings_tab: SettingsTab::Daemon,
            settings_daemon_bound: false,
            settings: DaemonSettingsEditor::default(),
            client_prefs: ClientPrefsEditor::default(),
            lens_manager: LensManagerState::default(),
            host_manager: HostManagerState::default(),
            backup_ui: BackupUiState::default(),
            diagnostics: DiagnosticsUiState::default(),
            sizing: SizingUiState::default(),
            mcp: McpUiState::default(),
            fleet: FleetViewState::default(),
            fleet_viewport_rows: Cell::new(12),
            lens_notice: None,
            host_notice: None,
            debug_state_notice: None,
            last_lenses_err: None,
            last_hosts_err: None,
            reconnecting_notice_origin: None,
            help_viewport: Cell::new(HelpViewport::default()),
            handoff_state: None,
            shutdown_report: None,
        }
    }

    /// Creates multi-host TUI state preallocated for instant `< 8ms` host switching.
    #[must_use]
    pub fn with_peers(
        specs: Vec<(HostId, PeerStatus)>,
        active_host: usize,
        palette: ThemePalette,
    ) -> Self {
        if specs.is_empty() {
            return Self::with_palette(palette);
        }
        let cap = NonZeroUsize::MIN.saturating_add(899);
        let clamped = active_host.min(specs.len().saturating_sub(1));
        let multi_peer = specs.len() > 1;
        let mut local_claimed = false;
        let mut peers: Vec<PeerSlot> = specs
            .into_iter()
            .map(|(label, status)| {
                let mut slot = PeerSlot::new(label, status, cap);
                if slot.origin == PeerOrigin::Local {
                    let named_demo_peer =
                        multi_peer && !slot.label.as_str().eq_ignore_ascii_case("local");
                    if local_claimed || named_demo_peer {
                        slot.origin = PeerOrigin::Registry {
                            key: slot.label.clone(),
                        };
                    } else {
                        local_claimed = true;
                    }
                }
                slot
            })
            .collect();
        if let Some(active_slot) = peers.get_mut(clamped) {
            active_slot.history = HistoryStore::new(NonZeroUsize::MIN);
        }
        Self {
            history: HistoryStore::default_fifteen_minutes(),
            markers: TaskMarkerStore::new(),
            report_preview: None,
            preview_marker_revision: None,
            report_scroll: 0,
            report_status: None,
            report_max_scroll: Cell::new(0),
            report_source_kind: ReplaySourceKind::LocalCollector,
            offline_report: None,
            offline_only: false,
            report_export_dir: None,
            last_exported_report_path: None,
            stabilizer: WorkloadStabilizer::new(),
            lens: 0,
            lenses: LensBook::default(),
            lens_picker_idx: 0,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            held_auto_lens: None,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            saved_filter_edit: None,
            palette,
            last_poll_error: None,
            pinned_baseline: None,
            comparison_notice: None,
            pre_preview_workload_id: SavedPreviewSelection::Inactive,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            live_lens: 0,
            peers,
            active_host: clamped,
            host_picker_idx: clamped,
            host_picker_selection: HostPickerSelection::Valid,
            settings_tab: SettingsTab::Daemon,
            settings_daemon_bound: false,
            settings: DaemonSettingsEditor::default(),
            client_prefs: ClientPrefsEditor::default(),
            lens_manager: LensManagerState::default(),
            host_manager: HostManagerState::default(),
            backup_ui: BackupUiState::default(),
            diagnostics: DiagnosticsUiState::default(),
            sizing: SizingUiState::default(),
            mcp: McpUiState::default(),
            fleet: FleetViewState::default(),
            fleet_viewport_rows: Cell::new(12),
            lens_notice: None,
            host_notice: None,
            debug_state_notice: None,
            last_lenses_err: None,
            last_hosts_err: None,
            reconnecting_notice_origin: None,
            help_viewport: Cell::new(HelpViewport::default()),
            handoff_state: None,
            shutdown_report: None,
        }
    }

    /// Initializes TUI state with pre-seeded historical frames (e.g., `--demo` or local backfill),
    /// expanding the history ring capacity when `frames` exceeds the default 5-minute capacity.
    #[must_use]
    pub fn with_history(frames: Vec<SystemSnapshot>, palette: ThemePalette) -> Self {
        let mut state = Self::with_palette(palette);
        let desired_cap = frames.len().max(state.history.capacity());
        if desired_cap > state.history.capacity()
            && let Some(cap) = NonZeroUsize::new(desired_cap)
        {
            state.history = HistoryStore::new(cap);
        }
        for frame in frames {
            state.push_snapshot(frame);
        }
        // Start initial selection on the latest seeded frame rather than a workload that
        // already exited earlier during history replay before the TUI was displayed.
        state.selected_workload_id = None;
        state.reconcile_selection();
        state
    }

    /// Marks this session as simulated demo mode so real local daemon edits are disabled.
    #[must_use]
    pub const fn with_demo_mode(mut self, demo_mode: bool) -> Self {
        self.settings.demo_mode = demo_mode;
        self
    }

    /// Attaches resolved endpoints for each peer slot so remote daemon settings reuse live routes.
    #[must_use]
    pub fn with_peer_endpoints(mut self, endpoints: Vec<Vec<Endpoint>>) -> Self {
        for (slot, eps) in self.peers.iter_mut().zip(endpoints) {
            slot.endpoints = eps;
        }
        self
    }

    /// Attaches resolved endpoints and stable origins from a [`LivePeerPlan`].
    #[must_use]
    pub fn with_plan_metadata(mut self, plan: &LivePeerPlan) -> Self {
        for ((slot, eps), origin) in self
            .peers
            .iter_mut()
            .zip(plan.peer_endpoints())
            .zip(plan.origins.iter().cloned())
        {
            slot.endpoints = eps;
            slot.origin = origin;
        }
        self
    }

    /// Resolves the locked [`SettingsTarget`] for the peer slot at `idx`.
    #[must_use]
    pub fn settings_target_for_peer(&self, idx: usize) -> SettingsTarget {
        let Some(slot) = self.peers.get(idx) else {
            return SettingsTarget::Local;
        };
        if matches!(
            slot.status,
            PeerStatus::Local | PeerStatus::LocalFallback { .. }
        ) {
            return SettingsTarget::Local;
        }
        if self.settings.demo_mode || slot.source_kind == Some(ReplaySourceKind::DemoSimulation) {
            return SettingsTarget::UnsupportedRemote {
                label: slot.label.as_str().to_owned(),
                transport: String::from("demo"),
                reason: String::from(
                    "Demo mode is read-only. Simulated remote daemon configuration is unavailable.",
                ),
            };
        }
        let endpoints: &[Endpoint] = if slot.endpoints.is_empty() {
            self.host_manager
                .registry
                .get(slot.label.as_str())
                .map_or(&[], |entry| entry.endpoints.as_slice())
        } else {
            slot.endpoints.as_slice()
        };
        if endpoints.is_empty() {
            return SettingsTarget::UnsupportedRemote {
                label: slot.label.as_str().to_owned(),
                transport: String::from("unknown"),
                reason: String::from("No authenticated pair:// route is configured for this host."),
            };
        }
        match barod::remote_config::resolve_remote_target_from_endpoints(
            slot.label.as_str(),
            endpoints,
        ) {
            Ok(target) => SettingsTarget::remote(target),
            Err(err) => {
                let transport = endpoints.first().map_or_else(
                    || String::from("unknown"),
                    |ep| match ep {
                        Endpoint::Tcp { .. } => String::from("tcp://"),
                        Endpoint::Ssh { .. } => String::from("ssh://"),
                        Endpoint::Unix(_) => String::from("unix://"),
                        Endpoint::Pair { .. } => String::from("pair://"),
                    },
                );
                SettingsTarget::UnsupportedRemote {
                    label: slot.label.as_str().to_owned(),
                    transport,
                    reason: err.to_string(),
                }
            }
        }
    }

    /// Seeds shared client presentation preferences and applies saved terminal colors unless overridden.
    #[must_use]
    pub fn with_client_preferences(
        mut self,
        loaded: Result<ClientPreferences, String>,
        cli_theme_override: bool,
    ) -> Self {
        self.client_prefs.seed_loaded(loaded);
        self.client_prefs.cli_theme_override = cli_theme_override;
        self.sync_palette_from_client_prefs();
        self
    }

    /// Opens Settings directly on the shared Client Preferences tab.
    pub fn open_client_preferences(&mut self) {
        self.settings_tab = SettingsTab::Preferences;
        self.settings_daemon_bound = false;
        self.client_prefs.open();
        self.input_mode = InputMode::Settings;
        self.sync_palette_from_client_prefs();
    }

    /// Takes the next non-blocking client preferences I/O command, if any.
    pub const fn take_client_prefs_command(&mut self) -> Option<ClientPrefsCommand> {
        self.client_prefs.take_command()
    }

    /// Applies one background client-preferences event and updates the live TUI palette when appropriate.
    pub fn apply_client_prefs_event(&mut self, event: ClientPrefsEvent) {
        self.client_prefs.apply_event(event);
        self.sync_palette_from_client_prefs();
    }

    fn sync_palette_from_client_prefs(&mut self) {
        if self.client_prefs.cli_theme_override {
            return;
        }
        let editing =
            self.input_mode == InputMode::Settings && self.settings_tab == SettingsTab::Preferences;
        let colors = self.client_prefs.effective_terminal_colors(editing);
        self.palette = ThemePalette::from_kind(colors.into());
    }

    /// Takes the next non-blocking settings command requested by the editor, if any.
    pub fn take_settings_command(&mut self) -> Option<SettingsCommand> {
        self.settings.take_command()
    }

    /// Takes the next generation-stamped settings request for the background worker.
    pub fn take_settings_request(&mut self) -> Option<SettingsRequest> {
        self.settings.take_request()
    }

    /// Applies one background settings worker event back into the editor state.
    pub fn apply_settings_event(&mut self, event: SettingsEvent) {
        self.settings.apply_event(event);
    }

    /// Applies one generation-stamped settings worker response, dropping stale events.
    pub fn apply_settings_response(&mut self, response: SettingsResponse) {
        self.settings.apply_response(response);
    }

    /// Seeds the saved host registry displayed inside the Host Manager.
    #[must_use]
    pub fn with_host_registry(mut self, registry: HostRegistry) -> Self {
        self.host_manager.seed_registry(registry);
        self
    }

    /// Takes the next non-blocking lens management command, if any.
    pub fn take_lens_command(&mut self) -> Option<LensCommand> {
        self.lens_manager.take_command()
    }

    /// Takes the next non-blocking host management or probe command, if any.
    pub fn take_host_command(&mut self) -> Option<HostCommand> {
        self.host_manager.take_command()
    }

    /// Whether any background settings, client-prefs, lens, host save, or host probe work is currently active.
    #[must_use]
    pub fn has_pending_background_work(&self) -> bool {
        self.settings.pending_op.is_some()
            || self.client_prefs.pending
            || self.lens_manager.pending
            || self.host_manager.has_pending_work()
            || self.diagnostics.is_loading()
    }

    /// Canonical host label displayed for per-host lens preferences (`"local"` in single-host mode).
    #[must_use]
    pub fn preferred_host_key(&self) -> String {
        if self.is_single_local_peer() {
            String::from("local")
        } else {
            self.active_host_label().unwrap_or("local").to_owned()
        }
    }

    /// Stable [`PeerOrigin`] for the currently focused host slot.
    #[must_use]
    pub fn active_host_origin(&self) -> Option<&PeerOrigin> {
        self.peers.get(self.active_host).map(|slot| &slot.origin)
    }

    /// Whether this TUI session is running simulated demo telemetry (where host registry edits do
    /// not reconcile live demo peers).
    #[must_use]
    pub const fn is_demo_mode(&self) -> bool {
        self.settings.demo_mode
    }

    /// Whether this TUI session is viewing a dedicated offline `--open-report` document.
    #[must_use]
    pub const fn is_offline_only(&self) -> bool {
        self.offline_only
    }

    /// Active modal/panel identifier for `--debug-state` introspection.
    #[must_use]
    pub const fn active_modal_name(&self) -> Option<&'static str> {
        match self.input_mode {
            InputMode::Normal => None,
            InputMode::Filtering => Some("filtering"),
            InputMode::HostSwitcher => Some("host_switcher"),
            InputMode::FleetOverview => Some("fleet_overview"),
            InputMode::HostManager => Some("manage_hosts"),
            InputMode::LensSwitcher => Some("lens_switcher"),
            InputMode::LensManager => Some("manage_lenses"),
            InputMode::Settings => match self.settings_tab {
                SettingsTab::Daemon => Some("settings"),
                SettingsTab::Preferences => Some("preferences"),
            },
            InputMode::Help => Some("help"),
            InputMode::Backup => Some("backup"),
            InputMode::Diagnostics => Some("diagnostics"),
            InputMode::Sizing => Some("sizing"),
            InputMode::Mcp => Some("mcp"),
            InputMode::ReportPreview => {
                if self.offline_only {
                    Some("report_offline")
                } else {
                    Some("report_preview")
                }
            }
        }
    }

    /// Last routed `baro://` handoff metadata applied to this session, if any.
    #[must_use]
    pub const fn handoff_state(&self) -> Option<&DebugHandoffState> {
        self.handoff_state.as_ref()
    }

    /// Records the routed `baro://` handoff metadata for introspection.
    pub fn set_handoff_state(&mut self, state: DebugHandoffState) {
        self.handoff_state = Some(state);
    }

    /// Last clean shutdown guard transition recorded on quit, if any.
    #[must_use]
    pub const fn shutdown_report(&self) -> Option<&ShutdownReport> {
        self.shutdown_report.as_ref()
    }

    /// Records a clean shutdown guard report and surfaces its notice when present.
    pub fn record_shutdown(&mut self, report: ShutdownReport) {
        if let Some(notice) = &report.notice
            && self.host_notice.is_none()
        {
            self.host_notice = Some(notice.clone());
        }
        self.shutdown_report = Some(report);
    }

    fn is_single_local_peer(&self) -> bool {
        matches!(
            self.peers.as_slice(),
            [PeerSlot {
                status: PeerStatus::Local | PeerStatus::LocalFallback { .. },
                ..
            }]
        )
    }

    /// Display label currently targeted by the Lens Manager `[p]` prefer action.
    #[must_use]
    pub fn preferred_host_display_label(&self) -> String {
        let active = self.preferred_host_key();
        self.lens_manager.effective_host_key(&active).to_owned()
    }

    /// Stable storage key in `LensConfig::peer_hosts` for the Lens Manager `[p]` prefer target.
    #[must_use]
    pub fn preferred_host_storage_key(&self) -> String {
        let display = self.preferred_host_display_label();
        self.lens_manager
            .target_host_origin
            .as_ref()
            .or_else(|| self.active_host_origin())
            .map_or_else(|| display, PeerOrigin::preference_key)
    }

    /// Preferred lens name currently configured for the Lens Manager's target host (checking
    /// structured `peer_hosts` first, then unambiguous legacy `hosts` fallback).
    #[must_use]
    pub fn preferred_lens_name_for_manager(&self) -> Option<&str> {
        let display = self.preferred_host_display_label();
        if let Some(origin) = self
            .lens_manager
            .target_host_origin
            .as_ref()
            .or_else(|| self.active_host_origin())
        {
            self.lenses
                .preferred_name_for_origin(origin, Some(&self.host_manager.registry))
        } else {
            self.lenses.config().hosts.get(&display).map(String::as_str)
        }
    }

    /// Applies one background lens worker event and keeps active/background peer lenses consistent.
    pub fn apply_lens_event(&mut self, event: &LensEvent) {
        let prev_reg = self.host_manager.registry.clone();
        let _ = self.apply_lens_event_with_prev_registry(event, &prev_reg);
    }

    fn apply_lens_event_with_prev_registry(
        &mut self,
        event: &LensEvent,
        previous_registry: &HostRegistry,
    ) -> bool {
        let mut applied_book = false;
        match event {
            LensEvent::Reloaded(Ok(book))
            | LensEvent::ExternalUpdated(Ok(book))
            | LensEvent::SaveConflict {
                latest: Ok(book), ..
            } => {
                self.last_lenses_err = None;
                if self
                    .lens_notice
                    .as_deref()
                    .is_some_and(|n| n.starts_with("Invalid lenses.json"))
                {
                    self.lens_notice = None;
                }
                self.replace_lenses_book_with_prev_registry(
                    book.clone(),
                    None,
                    true,
                    previous_registry,
                );
                applied_book = true;
            }
            LensEvent::Saved { book, intent } => {
                self.last_lenses_err = None;
                if self
                    .lens_notice
                    .as_deref()
                    .is_some_and(|n| n.starts_with("Invalid lenses.json"))
                {
                    self.lens_notice = None;
                }
                let renamed = match intent {
                    LensSaveIntent::Replace { original, new_name } => {
                        Some((original.as_str(), new_name.as_str()))
                    }
                    _ => None,
                };
                self.replace_lenses_book_with_prev_registry(
                    book.clone(),
                    renamed,
                    true,
                    previous_registry,
                );
                applied_book = true;
            }
            LensEvent::ExternalUpdated(Err(err))
            | LensEvent::Reloaded(Err(err))
            | LensEvent::SaveConflict {
                latest: Err(err), ..
            } => {
                self.last_lenses_err = Some(err.clone());
                if self.input_mode != InputMode::LensManager {
                    self.lens_notice = Some(format!(
                        "Invalid lenses.json (keeping last valid lenses): {err}"
                    ));
                }
            }
            LensEvent::SaveFailed(_) => {}
        }
        self.lens_manager.apply_event(&self.lenses, event);
        applied_book
    }

    /// Applies one background host worker event to the Host Manager and surfaces malformed-file notices.
    pub fn apply_host_event(&mut self, event: HostEvent) {
        let previous_registry = self.host_manager.registry.clone();
        self.apply_host_event_only(event);
        if self.host_manager.registry != previous_registry {
            self.reconcile_preferences_after_registry_change(&previous_registry);
        }
    }

    fn apply_host_event_only(&mut self, event: HostEvent) {
        match &event {
            HostEvent::Reloaded(Ok(_))
            | HostEvent::Saved { .. }
            | HostEvent::ExternalUpdated(Ok(_))
            | HostEvent::SaveConflict { latest: Ok(_), .. }
            | HostEvent::PairAccepted { hosts: Some(_), .. } => {
                self.last_hosts_err = None;
                if self
                    .host_notice
                    .as_deref()
                    .is_some_and(|n| n.starts_with("Invalid hosts.json"))
                {
                    self.host_notice = None;
                }
            }
            HostEvent::ExternalUpdated(Err(err))
            | HostEvent::Reloaded(Err(err))
            | HostEvent::SaveConflict {
                latest: Err(err), ..
            } => {
                self.last_hosts_err = Some(err.clone());
                if self.input_mode != InputMode::HostManager {
                    self.host_notice = Some(format!(
                        "Invalid hosts.json (keeping last valid hosts): {err}"
                    ));
                }
            }
            _ => {}
        }
        self.host_manager.apply_event(event);
        self.sync_lens_manager_target_host();
    }

    fn live_prefer_host_targets(&self) -> Vec<(String, PeerOrigin)> {
        let single_local = matches!(
            self.peers.as_slice(),
            [PeerSlot {
                status: PeerStatus::Local | PeerStatus::LocalFallback { .. },
                ..
            }]
        );
        if single_local {
            return vec![(String::from("local"), PeerOrigin::Local)];
        }
        self.peers
            .iter()
            .map(|slot| (slot.label.as_str().to_owned(), slot.origin.clone()))
            .collect()
    }

    fn sync_lens_manager_target_host(&mut self) {
        let targets = self.live_prefer_host_targets();
        self.lens_manager
            .sync_target_host(&targets, &self.host_manager.registry);
    }

    /// Applies a simultaneous host-registry and lens-book reload batch in strict order:
    /// 1. Update stored `HostRegistry` first so legacy-ownership resolution sees the incoming registry.
    /// 2. Reconcile surviving pre-existing peer slots against the incoming `LensBook`.
    /// 3. Reconcile live peers last so newly added or replaced peer slots initialize directly from
    ///    both the incoming `LensBook` and the incoming `HostRegistry`.
    pub fn apply_external_prefs_batch(
        &mut self,
        host_event: Option<HostEvent>,
        lens_event: Option<&LensEvent>,
        live_sync: Option<(&mut MultiHostManager, &LiveSessionConfig)>,
    ) {
        let previous_registry = self.host_manager.registry.clone();
        let updated_registry = host_event.as_ref().and_then(|event| match event {
            HostEvent::Saved { registry, .. }
            | HostEvent::ExternalUpdated(Ok(registry))
            | HostEvent::Reloaded(Ok(registry))
            | HostEvent::SaveConflict {
                latest: Ok(registry),
                ..
            }
            | HostEvent::PairAccepted {
                hosts: Some(registry),
                ..
            } => Some(registry.clone()),
            _ => None,
        });
        if let Some(event) = host_event {
            self.apply_host_event_only(event);
        }
        let applied_lenses = if let Some(event) = lens_event {
            self.apply_lens_event_with_prev_registry(event, &previous_registry)
        } else {
            false
        };
        if !applied_lenses && self.host_manager.registry != previous_registry {
            self.reconcile_preferences_after_registry_change(&previous_registry);
        }
        // Filter imported-inactive hosts out of live auto-connect reconciliation so restoring a
        // backup never initiates remote connections until a host is explicitly enabled.
        // (`barod::client::LiveSessionConfig::rebuild_plan_for_reload` can also enforce this
        // directly once `crates/barod/src/client.rs` is updated.)
        if !self.settings.demo_mode
            && let (Some(reg), Some((manager, session))) = (updated_registry, live_sync)
            && let Ok(Some(plan)) = manager.reconcile_registry(session, &reg.active_registry())
        {
            self.reconcile_live_peers(&plan);
        }
    }

    /// Applies one background host worker event and reconciles live peers whenever the event
    /// carries an updated registry snapshot (including save conflicts with a valid disk snapshot).
    pub fn apply_host_event_live(
        &mut self,
        event: HostEvent,
        live_sync: Option<(&mut MultiHostManager, &LiveSessionConfig)>,
    ) {
        self.apply_external_prefs_batch(Some(event), None, live_sync);
    }

    /// Active workspace notice (`debug_state_notice` and host notices take priority over lens notices).
    #[must_use]
    pub fn active_notice(&self) -> Option<&str> {
        self.debug_state_notice
            .as_deref()
            .or(self.host_notice.as_deref())
            .or(self.lens_notice.as_deref())
    }

    /// Configured primary transport label (`unix`, `tcp`, `pair`, `ssh`) for peer slot `idx`, if known.
    #[must_use]
    pub fn peer_transport(&self, idx: usize) -> Option<&'static str> {
        self.peers
            .get(idx)
            .and_then(|slot| Endpoint::primary_transport(&slot.endpoints))
    }

    /// Reconciles live peer slots against a rebuilt [`LivePeerPlan`] without relaunching.
    ///
    /// Preserves slot `0` (`local`) and unchanged remote slots across adds, edits, reorders, and
    /// removals. Resets replaced remote entries (same label with changed endpoints) so identity
    /// and history never bleed across machines. When the currently active peer is removed, switches
    /// explicitly to `local` with a visible [`Self::host_notice`] instead of silently retargeting.
    pub fn reconcile_live_peers(&mut self, plan: &LivePeerPlan) {
        if plan.initial_slots.is_empty() {
            return;
        }
        let old_active_idx = self.active_host;
        self.swap_active_with_slot(old_active_idx);
        let old_active_label = self
            .peers
            .get(old_active_idx)
            .map(|slot| slot.label.clone());
        let old_active_origin = self
            .peers
            .get(old_active_idx)
            .map(|slot| slot.origin.clone());
        let prev_picker_origin = if self.input_mode == InputMode::HostSwitcher
            && self.host_picker_selection == HostPickerSelection::Valid
        {
            self.peers
                .get(self.host_picker_idx)
                .map(|slot| slot.origin.clone())
        } else {
            None
        };

        let mut old_peers = mem::take(&mut self.peers);
        let cap = NonZeroUsize::MIN.saturating_add(899);
        let mut new_peers = Vec::with_capacity(plan.initial_slots.len());

        let mut old_local = if old_peers.is_empty() {
            PeerSlot::new(
                plan.initial_slots
                    .first()
                    .map_or_else(HostId::localhost, |(label, _)| label.clone()),
                PeerStatus::Local,
                cap,
            )
        } else {
            old_peers.remove(0)
        };
        if plan.initial_slots.len() > 1
            && let Some((local_label, _)) = plan.initial_slots.first()
        {
            old_local.label = local_label.clone();
        }
        old_local.origin = PeerOrigin::Local;
        new_peers.push(old_local);

        let mut old_remotes: Vec<Option<PeerSlot>> = old_peers.into_iter().map(Some).collect();
        let active_replaced_label = self.rebuild_remote_slots(
            plan,
            &mut old_remotes,
            old_active_idx,
            old_active_origin.as_ref(),
            cap,
            &mut new_peers,
        );

        let active_replaced = active_replaced_label.is_some();
        let next_active_idx = self.resolve_reconciled_active_host(
            &new_peers,
            old_active_idx,
            old_active_origin.as_ref(),
            old_active_label.as_ref(),
            active_replaced_label,
        );

        let active_changed = old_active_idx > 0 && (next_active_idx == 0 || active_replaced);

        self.peers = new_peers;
        self.active_host = next_active_idx;
        self.sync_lens_manager_target_host();
        self.reconcile_host_picker_selection(next_active_idx, prev_picker_origin);
        self.swap_active_with_slot(next_active_idx);
        self.reconcile_fleet_selection();
        if active_changed {
            self.pre_preview_workload_id = SavedPreviewSelection::Inactive;
            self.lens_picker_idx = self.lens;
            self.sync_auto_hold();
            self.recompute_workloads(self.is_scrubbed());
        }
    }

    fn rebuild_remote_slots(
        &self,
        plan: &LivePeerPlan,
        old_remotes: &mut [Option<PeerSlot>],
        old_active_idx: usize,
        old_active_origin: Option<&PeerOrigin>,
        cap: NonZeroUsize,
        new_peers: &mut Vec<PeerSlot>,
    ) -> Option<String> {
        let mut active_replaced_label: Option<String> = None;
        for (idx, (label, status)) in plan.initial_slots.iter().enumerate().skip(1) {
            let endpoints = match plan.specs.get(idx) {
                Some(PeerSpec::Remote { endpoints, .. }) => endpoints.clone(),
                _ => Vec::new(),
            };
            let origin = plan
                .origins
                .get(idx)
                .cloned()
                .unwrap_or_else(|| PeerOrigin::Registry { key: label.clone() });
            let existing = old_remotes
                .iter_mut()
                .find(|slot| slot.as_ref().is_some_and(|s| s.origin == origin))
                .and_then(Option::take);

            match existing {
                Some(mut slot) if slot.endpoints == endpoints => {
                    slot.label = label.clone();
                    new_peers.push(slot);
                }
                other => {
                    if other.is_some() && old_active_idx > 0 && old_active_origin == Some(&origin) {
                        active_replaced_label = Some(label.as_str().to_owned());
                    }
                    let mut fresh = PeerSlot::new(label.clone(), status.clone(), cap);
                    fresh.origin = origin;
                    fresh.endpoints = endpoints;
                    fresh.lens = self
                        .lenses
                        .preferred_for_origin(&fresh.origin, Some(&self.host_manager.registry));
                    new_peers.push(fresh);
                }
            }
        }
        active_replaced_label
    }

    fn resolve_reconciled_active_host(
        &mut self,
        new_peers: &[PeerSlot],
        old_active_idx: usize,
        old_active_origin: Option<&PeerOrigin>,
        old_active_label: Option<&HostId>,
        active_replaced_label: Option<String>,
    ) -> usize {
        let next_idx = if old_active_idx == 0 {
            0
        } else if let Some(found) = new_peers
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, slot)| (old_active_origin == Some(&slot.origin)).then_some(i))
        {
            if let Some(label) = active_replaced_label {
                self.host_notice = Some(format!("Host '{label}' endpoints changed; reconnecting"));
                self.reconnecting_notice_origin =
                    new_peers.get(found).map(|slot| slot.origin.clone());
                self.dismiss_active_host_ephemeral_modes();
            }
            found
        } else {
            let removed_name = old_active_label.map_or("active peer", HostId::as_str);
            self.host_notice = Some(format!(
                "Switched to local: host '{removed_name}' was removed"
            ));
            self.reconnecting_notice_origin = None;
            self.dismiss_active_host_ephemeral_modes();
            0
        };
        let current_label = self.reconnecting_notice_origin.as_ref().and_then(|o| {
            new_peers
                .iter()
                .find(|s| &s.origin == o)
                .map(|s| s.label.as_str().to_owned())
        });
        baro_core::hosts::sync_reconnecting_notice(
            &mut self.host_notice,
            &mut self.reconnecting_notice_origin,
            current_label.as_deref(),
        );
        next_idx
    }

    fn reconcile_host_picker_selection(
        &mut self,
        next_active_idx: usize,
        prev_picker_origin: Option<PeerOrigin>,
    ) {
        if self.input_mode != InputMode::HostSwitcher {
            self.host_picker_idx = next_active_idx;
            self.host_picker_selection = HostPickerSelection::Valid;
            return;
        }
        if let Some(target_origin) = prev_picker_origin {
            if let Some(found) = self
                .peers
                .iter()
                .position(|slot| slot.origin == target_origin)
            {
                self.host_picker_idx = found;
                self.host_picker_selection = HostPickerSelection::Valid;
            } else {
                self.host_picker_selection = HostPickerSelection::Removed;
                self.host_picker_idx = next_active_idx;
                if self.host_notice.is_none() {
                    self.host_notice = Some(String::from(
                        "Highlighted host was removed; select another host",
                    ));
                }
            }
        } else {
            self.host_picker_idx = self.host_picker_idx.min(self.peers.len().saturating_sub(1));
        }
    }

    fn dismiss_active_host_ephemeral_modes(&mut self) {
        if self.input_mode == InputMode::Filtering {
            self.filter_text.clear();
            self.input_mode = InputMode::Normal;
        } else if self.input_mode == InputMode::LensSwitcher {
            self.input_mode = InputMode::Normal;
        } else if self.input_mode == InputMode::ReportPreview && !self.offline_only {
            self.close_report_preview();
        }
    }

    fn swap_active_with_slot(&mut self, slot_idx: usize) {
        if let Some(slot) = self.peers.get_mut(slot_idx) {
            mem::swap(&mut self.lens, &mut slot.lens);
            mem::swap(&mut self.history, &mut slot.history);
            mem::swap(&mut self.markers, &mut slot.markers);
            mem::swap(&mut self.stabilizer, &mut slot.stabilizer);
            mem::swap(&mut self.playback, &mut slot.playback);
            mem::swap(&mut self.inspector_open, &mut slot.inspector_open);
            mem::swap(&mut self.held_auto_lens, &mut slot.held_auto_lens);
            mem::swap(&mut self.pinned_baseline, &mut slot.pinned_baseline);
            mem::swap(&mut self.comparison_notice, &mut slot.comparison_notice);
            mem::swap(&mut self.last_poll_error, &mut slot.last_poll_error);
            mem::swap(
                &mut self.selected_workload_id,
                &mut slot.selected_workload_id,
            );
            mem::swap(&mut self.cached_workloads, &mut slot.cached_workloads);
            mem::swap(&mut self.live_workloads, &mut slot.live_workloads);
            mem::swap(&mut self.live_lens, &mut slot.live_lens);
            mem::swap(&mut self.last_stabilized_ts, &mut slot.last_stabilized_ts);
        }
    }

    /// Pure live preview of an unsaved lens edit draft evaluated on the active snapshot.
    #[must_use]
    pub fn lens_edit_preview(&self) -> Option<(EvaluatedView, Vec<StabilizedWorkload>)> {
        if self.input_mode != InputMode::LensManager {
            return None;
        }
        let (preview_book, vis_idx) = self.lens_manager.live_preview(&self.lenses)?;
        let snap = self.active_snapshot()?;
        let eval = preview_book.evaluate(vis_idx, &snap);
        let groups = eval.groups(&snap);
        let workloads = classify_historical_sorted(groups, eval.pressure_context, eval.sort);
        Some((eval, workloads))
    }

    fn reconcile_preferences_after_registry_change(&mut self, previous_registry: &HostRegistry) {
        let mut active_changed = false;
        for (idx, peer) in self.peers.iter_mut().enumerate() {
            let old_idx = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(previous_registry));
            let next_idx = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(&self.host_manager.registry));
            if old_idx == next_idx {
                continue;
            }
            if idx == self.active_host {
                if self.lens != next_idx {
                    self.lens = next_idx;
                    active_changed = true;
                }
            } else if peer.lens != next_idx {
                peer.lens = next_idx;
                peer.held_auto_lens = None;
                peer.last_stabilized_ts = None;
                peer.stabilizer = WorkloadStabilizer::new();
                peer.cached_workloads.clear();
                peer.live_workloads.clear();
            }
        }
        if active_changed {
            if self.input_mode != InputMode::LensSwitcher {
                self.lens_picker_idx = self.lens;
            }
            self.held_auto_lens = None;
            self.sync_auto_hold();
            self.project_workloads(self.is_scrubbed(), true);
        }
    }

    fn replace_lenses_book_with_prev_registry(
        &mut self,
        next_book: LensBook,
        renamed: Option<(&str, &str)>,
        notify_on_fallback: bool,
        previous_registry: &HostRegistry,
    ) {
        let resolve_name = |old_name: &str| -> String {
            if let Some((orig, new_name)) = renamed
                && old_name.to_lowercase() == orig.to_lowercase()
            {
                return new_name.to_owned();
            }
            old_name.to_owned()
        };

        let previous = mem::replace(&mut self.lenses, next_book);
        let find_visible = |target: &str| -> Option<usize> {
            self.lenses
                .visible()
                .position(|vis| vis.to_lowercase() == target.to_lowercase())
        };

        let mut active_fallback_from: Option<String> = None;
        for (idx, peer) in self.peers.iter_mut().enumerate() {
            let preferred = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(&self.host_manager.registry));
            let old_eff = resolve_name(
                previous
                    .label(previous.preferred_for_origin(&peer.origin, Some(previous_registry))),
            );
            let new_eff = self.lenses.label(preferred);
            let pref_changed = old_eff.to_lowercase() != new_eff.to_lowercase();

            let current_raw = if idx == self.active_host {
                previous.label(self.lens)
            } else {
                previous.label(peer.lens)
            };
            let current_name = resolve_name(current_raw);
            let visible_match = find_visible(&current_name);

            let next_idx = if visible_match.is_none() {
                if idx == self.active_host
                    && current_name.to_lowercase() != Lens::General.label().to_lowercase()
                {
                    active_fallback_from = Some(current_name);
                }
                0
            } else if pref_changed {
                preferred
            } else {
                visible_match.unwrap_or(0)
            };

            if idx == self.active_host {
                self.lens = next_idx;
            } else {
                peer.lens = next_idx;
                peer.held_auto_lens = None;
                peer.last_stabilized_ts = None;
                peer.stabilizer = WorkloadStabilizer::new();
                peer.cached_workloads.clear();
                peer.live_workloads.clear();
            }
        }

        if let Some(missing) = active_fallback_from
            && notify_on_fallback
        {
            self.lens_notice = Some(format!(
                "Lens '{missing}' is no longer visible; switched to Default"
            ));
        }

        let vis_count = self.lenses.visible().count().max(1);
        self.lens_picker_idx = self.lens_picker_idx.min(vis_count - 1);
        if self.input_mode != InputMode::LensSwitcher {
            self.lens_picker_idx = self.lens;
        }
        self.held_auto_lens = None;
        self.sync_auto_hold();
        self.project_workloads(self.is_scrubbed(), true);
    }

    /// Transport status of the currently focused host slot.
    #[must_use]
    pub fn active_host_status(&self) -> Option<&PeerStatus> {
        self.peers.get(self.active_host).map(|slot| &slot.status)
    }

    /// Number of frames currently inspectable in the local host's client ring buffer.
    #[must_use]
    pub fn local_buffer_frames(&self) -> Option<usize> {
        self.peers
            .iter()
            .enumerate()
            .find(|(_, slot)| {
                matches!(
                    slot.status,
                    PeerStatus::Local | PeerStatus::LocalFallback { .. }
                )
            })
            .map(|(idx, slot)| {
                if idx == self.active_host {
                    self.history.len()
                } else {
                    slot.history.len()
                }
            })
    }

    /// Loads the shared lens catalog and applies each host's saved preference.
    #[must_use]
    pub fn with_lenses(mut self, lenses: LensBook) -> Self {
        self.lenses = lenses;
        for peer in &mut self.peers {
            peer.lens = self
                .lenses
                .preferred_for_origin(&peer.origin, Some(&self.host_manager.registry));
            peer.last_stabilized_ts = None;
            peer.stabilizer = WorkloadStabilizer::new();
            peer.cached_workloads.clear();
            peer.live_workloads.clear();
            peer.selected_workload_id = None;
        }
        let preferred = self.peers.get(self.active_host).map_or(0, |peer| peer.lens);
        self.last_stabilized_ts = None;
        self.stabilizer = WorkloadStabilizer::new();
        // Re-initialize startup selection under the preferred lens rather than keeping
        // a pre-seeded Default grouping ID (e.g. `tree:`/`session:` vs `pid:`).
        self.selected_workload_id = None;
        self.set_lens(preferred);
        self
    }

    /// Changes the current host's lens without advancing live attention hysteresis.
    pub fn set_lens(&mut self, index: usize) {
        if self.lenses.visible().nth(index).is_none() {
            return;
        }
        let changed = self.lens != index || self.live_lens != index;
        self.lens = index;
        self.lens_picker_idx = index;
        if !self
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json"))
        {
            self.lens_notice = None;
        }
        self.sync_auto_hold();
        self.project_workloads(self.is_scrubbed(), changed);
    }

    /// Total number of configured peers (1 in single-host mode).
    #[must_use]
    pub fn host_count(&self) -> usize {
        self.peers.len()
    }

    /// Index of the currently focused peer in `0..host_count()`.
    #[must_use]
    pub const fn active_host_index(&self) -> usize {
        self.active_host
    }

    /// Display label configured for the currently focused peer.
    #[must_use]
    pub fn active_host_label(&self) -> Option<&str> {
        self.peers.get(self.active_host).map(|s| s.label.as_str())
    }

    /// Switches focused host in O(1) while preserving each host's ring buffer, cursor, and workloads.
    pub fn switch_host(&mut self, next_idx: usize) {
        if next_idx >= self.peers.len() || next_idx == self.active_host {
            return;
        }
        if !self
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid hosts.json"))
        {
            self.host_notice = None;
        }
        self.reconnecting_notice_origin = None;
        let prev_idx = self.active_host;
        self.swap_active_with_slot(prev_idx);
        self.swap_active_with_slot(next_idx);
        self.lens_picker_idx = self.lens;
        self.active_host = next_idx;
        self.host_picker_idx = next_idx;
        self.saved_filter_edit = None;
        self.host_picker_selection = HostPickerSelection::Valid;
        self.pre_preview_workload_id = SavedPreviewSelection::Inactive;
        self.sync_auto_hold();
        if self.input_mode == InputMode::ReportPreview && self.preview_marker_revision.is_some() {
            self.refresh_report_preview();
        }
        self.recompute_workloads(self.is_scrubbed());
    }

    /// Polls any attached task-marker file and refreshes marker redaction in an open live preview without shifting telemetry.
    pub fn refresh_markers_file(&mut self) -> bool {
        let before_rev = self.markers.revision();
        let reloaded = self.markers.refresh_attached_file();
        let changed = reloaded || self.markers.revision() != before_rev;
        if changed
            && self.input_mode == InputMode::ReportPreview
            && self.preview_marker_revision.is_some()
        {
            self.sync_live_preview_markers();
        }
        changed
    }

    /// Sets the telemetry source provenance stamped onto TUI-generated incident reports.
    pub const fn set_report_source_kind(&mut self, kind: ReplaySourceKind) {
        self.report_source_kind = kind;
    }

    /// Overrides the local directory used when exporting or reopening reports from the TUI preview.
    pub fn set_report_export_dir(&mut self, dir: PathBuf) {
        self.report_export_dir = Some(dir);
    }

    /// Most recently exported or reopened local report path, if any.
    #[must_use]
    pub fn last_exported_report_path(&self) -> Option<&Path> {
        self.last_exported_report_path.as_deref()
    }

    /// Records the viewport-aware maximum scroll offset computed during report rendering.
    pub fn set_report_max_scroll(&self, max_scroll: usize) {
        self.report_max_scroll.set(max_scroll);
    }

    /// Opens the redacted incident report preview for the currently active host (or preserves the loaded offline report).
    pub fn open_report_preview(&mut self) {
        let _ = self.markers.refresh_attached_file();
        if self.offline_only
            && let Some(doc) = &self.offline_report
        {
            self.report_preview = Some(doc.clone());
            self.preview_marker_revision = None;
            self.report_scroll = 0;
            self.report_status = Some(String::from(
                "Offline report (read-only · original host not required)",
            ));
            self.input_mode = InputMode::ReportPreview;
            return;
        }
        self.refresh_report_preview();
        self.report_scroll = 0;
        self.input_mode = InputMode::ReportPreview;
    }

    /// Opens a previously exported offline redacted incident report without altering live buffers.
    pub fn open_reopened_report(&mut self, report: IncidentReport) {
        self.offline_report = Some(report.clone());
        self.report_preview = Some(report);
        self.preview_marker_revision = None;
        self.report_scroll = 0;
        self.report_status = Some(String::from(
            "Reopened offline report (read-only · original host not required)",
        ));
        self.input_mode = InputMode::ReportPreview;
    }

    /// Opens a dedicated offline `--open-report` viewer where closing exits cleanly without waiting on live telemetry.
    pub fn open_offline_viewer(&mut self, report: IncidentReport, source_path: Option<PathBuf>) {
        self.offline_only = true;
        self.last_exported_report_path = source_path;
        self.open_reopened_report(report);
    }

    /// Closes the incident report preview and returns to the normal dashboard while keeping offline docs intact.
    pub fn close_report_preview(&mut self) {
        self.input_mode = InputMode::Normal;
        self.report_preview = None;
        self.preview_marker_revision = None;
        self.report_scroll = 0;
        self.report_status = None;
    }

    /// Exports the currently displayed frozen report preview atomically to a local neutral filename (never uploads).
    ///
    /// Live previews refresh marker redaction in place before export whenever the attached marker file
    /// changed or overflowed so fail-closed redaction is never bypassed and telemetry never shifts.
    ///
    /// # Errors
    /// Returns [`ReportError`] if no report is currently displayed or writing fails.
    pub fn export_frozen_report_local(&mut self) -> Result<PathBuf, ReportError> {
        if self.preview_marker_revision.is_some() {
            let _ = self.markers.refresh_attached_file();
            if self.preview_marker_revision != Some(self.markers.revision()) {
                self.sync_live_preview_markers();
            }
        }
        let Some(report) = self.report_preview.clone() else {
            self.report_status = Some(String::from("Export failed: no incident report loaded"));
            return Err(ReportError::InvalidData(String::from(
                "no incident report loaded",
            )));
        };
        let dir = self
            .report_export_dir
            .clone()
            .unwrap_or_else(default_reports_dir);
        match save_incident_report_unique_in_dir(&dir, &report) {
            Ok((path, bytes)) => {
                self.last_exported_report_path = Some(path.clone());
                self.report_status = Some(format!("Exported {bytes} bytes locally (no upload)"));
                Ok(path)
            }
            Err(err) => {
                self.report_status = Some(String::from(
                    "Export failed — check local report directory permissions",
                ));
                Err(err)
            }
        }
    }

    /// Reopens the latest saved local incident report offline without mutating live buffers.
    ///
    /// # Errors
    /// Returns [`ReportError`] if no saved report exists or validation fails.
    pub fn reopen_saved_report_local(&mut self) -> Result<PathBuf, ReportError> {
        let target = if let Some(explicit) = self.last_exported_report_path.clone() {
            Some(explicit)
        } else {
            let dir = self
                .report_export_dir
                .clone()
                .unwrap_or_else(default_reports_dir);
            find_latest_report_in_dir(&dir)
        };
        let Some(path) = target else {
            self.report_status = Some(String::from(
                "Reopen failed: no saved local report found yet; press x to export first",
            ));
            return Err(ReportError::Io(String::from("no saved report found")));
        };
        match load_incident_report_file(&path) {
            Ok(report) => {
                self.last_exported_report_path = Some(path.clone());
                self.open_reopened_report(report);
                Ok(path)
            }
            Err(err) => {
                self.report_status = Some(format!("Reopen failed: {err}"));
                Err(err)
            }
        }
    }

    fn sync_live_preview_markers(&mut self) {
        if let Some(report) = self.report_preview.as_mut() {
            match report.refresh_markers(&self.markers) {
                Ok(()) => {
                    self.preview_marker_revision = Some(self.markers.revision());
                }
                Err(err) => {
                    self.report_preview = None;
                    self.preview_marker_revision = None;
                    self.report_status = Some(format!("Unable to refresh report markers: {err}"));
                }
            }
        } else {
            self.refresh_report_preview();
        }
    }

    fn refresh_report_preview(&mut self) {
        let host_alias = HostAlias::new(format!("host-{}", self.active_host.saturating_add(1)))
            .unwrap_or_else(|_| HostAlias::default_alias());
        let active_slot = self.peers.get(self.active_host);
        let source_kind = active_slot
            .and_then(|slot| slot.source_kind)
            .unwrap_or(self.report_source_kind);
        let source_history_capacity_frames = active_slot.and_then(|slot| slot.reported_capacity);
        let advertised_cadence_ms = active_slot.and_then(|slot| slot.reported_tick_ms);
        let baseline_ms = self.pinned_baseline().map(|pin| pin.timestamp_ms);
        let target_ms = self
            .scrub_timestamp_ms()
            .or_else(|| baseline_ms.and_then(|_| self.active_snapshot().map(|s| s.timestamp_ms)));
        let options = ReportBuildOptions {
            host_alias,
            requested_lens: self.lenses.base_lens(self.lens),
            target_ms,
            baseline_ms,
            source_kind,
            history_capacity_frames: self.history.capacity(),
            source_history_capacity_frames,
            advertised_cadence_ms,
            custom_thresholds_active: self.lenses.uses_custom_thresholds(self.lens),
            ..ReportBuildOptions::default()
        };
        match IncidentReport::from_history(&self.history, Some(&self.markers), options) {
            Ok(report) => {
                self.report_preview = Some(report);
                self.preview_marker_revision = Some(self.markers.revision());
                self.report_status = Some(String::from(
                    "Strict redaction active · local only · zero automatic upload",
                ));
            }
            Err(err) => {
                self.report_preview = None;
                self.preview_marker_revision = None;
                self.report_status = Some(format!("Unable to build report: {err}"));
            }
        }
    }

    /// Updates transport status for peer `host_idx`.
    pub fn set_peer_status(&mut self, host_idx: usize, status: PeerStatus) {
        let is_connected = matches!(status, PeerStatus::Connected { .. });
        let err_msg = match &status {
            PeerStatus::Reconnecting { last_error } => last_error.clone(),
            _ => None,
        };
        if let Some(slot) = self.peers.get_mut(host_idx) {
            slot.status = status;
            if host_idx == self.active_host {
                if err_msg.is_some() {
                    self.last_poll_error = err_msg;
                } else {
                    self.last_poll_error = None;
                }
                if is_connected
                    && self
                        .reconnecting_notice_origin
                        .as_ref()
                        .is_some_and(|origin| origin == &slot.origin)
                {
                    if self
                        .host_notice
                        .as_deref()
                        .is_some_and(|notice| notice.ends_with("endpoints changed; reconnecting"))
                    {
                        self.host_notice = None;
                    }
                    self.reconnecting_notice_origin = None;
                }
            } else {
                slot.last_poll_error = err_msg;
            }
        }
        self.reconcile_fleet_selection();
    }

    /// Appends one backfill batch into peer `host_idx` cleanly without displacing the active view.
    pub fn push_peer_backfill(&mut self, host_idx: usize, frames: Vec<SystemSnapshot>) {
        if frames.is_empty() {
            return;
        }
        if host_idx == self.active_host {
            self.last_poll_error = None;
            let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
            if let Some(last) = frames.last()
                && self.peers.len() == 1
                && let Some(slot) = self.peers.get_mut(0)
                && matches!(
                    slot.status,
                    PeerStatus::Local | PeerStatus::LocalFallback { .. }
                )
            {
                slot.label = last.host.id.clone();
            }
            let pinned_ts = self.scrub_timestamp_ms();
            for snap in frames {
                self.history.push(snap);
                if self.history.len() > AGED_FULL_RECENT_FRAMES + 1 {
                    self.history.compact_aged_processes(
                        AGED_FULL_RECENT_FRAMES,
                        AGED_COMPACT_MAX_PROCESSES,
                        pinned_ts,
                    );
                }
            }
            self.history.compact_aged_processes(
                AGED_FULL_RECENT_FRAMES,
                AGED_COMPACT_MAX_PROCESSES,
                pinned_ts,
            );
            self.sync_auto_hold();
            match self.playback {
                PlaybackMode::Live => self.recompute_workloads(false),
                PlaybackMode::Scrubbed { .. } => {
                    if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                        self.recompute_workloads(true);
                    }
                }
            }
            self.reconcile_fleet_selection();
            return;
        }
        let Some(slot) = self.peers.get_mut(host_idx) else {
            return;
        };
        slot.last_poll_error = None;
        let pinned_ts = match slot.playback {
            PlaybackMode::Live => None,
            PlaybackMode::Scrubbed { timestamp_ms } => Some(timestamp_ms),
        };
        for snap in frames {
            slot.history.push(snap);
            if slot.history.len() > AGED_FULL_RECENT_FRAMES + 1 {
                slot.history.compact_aged_processes(
                    AGED_FULL_RECENT_FRAMES,
                    AGED_COMPACT_MAX_PROCESSES,
                    pinned_ts,
                );
            }
        }
        slot.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            pinned_ts,
        );
        self.reconcile_fleet_selection();
    }

    /// Appends a live snapshot for peer `host_idx`.
    pub fn push_peer_snapshot(&mut self, host_idx: usize, snapshot: SystemSnapshot) {
        if host_idx == self.active_host {
            self.push_snapshot(snapshot);
            return;
        }
        let Some(slot) = self.peers.get_mut(host_idx) else {
            return;
        };
        slot.last_poll_error = None;
        let pinned_ts = match slot.playback {
            PlaybackMode::Live => None,
            PlaybackMode::Scrubbed { timestamp_ms } => Some(timestamp_ms),
        };
        slot.history.push(snapshot);
        slot.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            pinned_ts,
        );
        self.reconcile_fleet_selection();
    }

    /// Records a live tick timestamp for peer clock-skew tracking (`client_ms - peer_ms`).
    pub fn observe_peer_live_tick_at(
        &mut self,
        host_idx: usize,
        sample_ts_ms: u64,
        received_at_ms: u64,
    ) {
        if let Some(slot) = self.peers.get_mut(host_idx) {
            slot.clock_skew
                .observe_live_tick(sample_ts_ms, received_at_ms);
        }
    }

    /// Applies a [`PeerUpdate`] received from `barod::client::MultiHostManager`.
    pub fn apply_peer_update(&mut self, update: PeerUpdate) {
        match update {
            PeerUpdate::Backfill {
                host_idx,
                frames,
                status,
            } => {
                // An empty handshake supplies no fresh evidence for the cached readings.
                if frames.is_empty() {
                    return;
                }
                if let Some(last_ts) = frames.last().map(|s| s.timestamp_ms)
                    && let Some(slot) = self.peers.get_mut(host_idx)
                {
                    slot.clock_skew.seed_backfill(last_ts, epoch_ms_now());
                }
                self.set_peer_status(host_idx, status);
                self.push_peer_backfill(host_idx, frames);
            }
            PeerUpdate::Tick {
                host_idx,
                snapshot,
                status,
            } => {
                self.observe_peer_live_tick_at(host_idx, snapshot.timestamp_ms, epoch_ms_now());
                self.set_peer_status(host_idx, status);
                self.push_peer_snapshot(host_idx, *snapshot);
            }
            PeerUpdate::Status { host_idx, status } => {
                self.set_peer_status(host_idx, status);
            }
            PeerUpdate::Provenance {
                host_idx,
                source_kind,
                history_capacity,
                tick_ms,
            } => {
                if let Some(slot) = self.peers.get_mut(host_idx) {
                    slot.source_kind = Some(source_kind);
                    slot.reported_capacity = history_capacity;
                    slot.reported_tick_ms = tick_ms;
                }
            }
            PeerUpdate::StaleGap { host_idx, gap } => {
                if let Some(slot) = self.peers.get_mut(host_idx) {
                    if slot.stale_gaps.len() >= 64 {
                        let _ = slot.stale_gaps.remove(0);
                    }
                    slot.stale_gaps.push(gap);
                }
            }
        }
    }

    /// Explicit reconnect/wake stale-gap markers recorded for the active host (`#24`).
    #[must_use]
    pub fn active_stale_gaps(&self) -> &[StaleGapMarker] {
        self.peers
            .get(self.active_host)
            .map_or(&[], |slot| slot.stale_gaps.as_slice())
    }

    /// Summaries of all configured peers for header indicators and Host Switcher rendering.
    #[must_use]
    pub fn peer_summaries(&self) -> Vec<PeerSummary> {
        self.peers
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let hist = if idx == self.active_host {
                    &self.history
                } else {
                    &slot.history
                };
                let latest = hist.latest();
                // Host-level ambient health stays decoupled from per-lens presentation thresholds
                // so an Auto switch or lens choice never flips a peer's ambient health verdict.
                let (health, total_power_w) = match latest {
                    Some(snap) => {
                        let ev = baro_core::lens::evaluate(snap, Lens::General);
                        (ev.health, ev.total_power_w)
                    }
                    None => (HealthState::Healthy, None),
                };
                PeerSummary {
                    label: slot.label.clone(),
                    status: slot.status.clone(),
                    health,
                    total_power_w,
                    cpu_pct: latest.map(|s| s.cpu.total_pct),
                    frame_count: hist.len(),
                    last_timestamp_ms: latest.map(|s| s.timestamp_ms),
                }
            })
            .collect()
    }

    /// Builds a deterministic `baro.fleet.v1` snapshot at explicit epoch milliseconds `now_ms`.
    #[must_use]
    pub fn fleet_snapshot_at(&self, now_ms: u64) -> FleetSnapshot {
        let inputs: Vec<LivePeerFleetInput<'_>> = self
            .peers
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let hist = if idx == self.active_host {
                    &self.history
                } else {
                    &slot.history
                };
                LivePeerFleetInput {
                    origin: &slot.origin,
                    label: &slot.label,
                    endpoints: &slot.endpoints,
                    status: &slot.status,
                    primary_transport: Endpoint::primary_transport(&slot.endpoints),
                    latest_snapshot: hist.latest(),
                    history_frames: hist.len(),
                    reported_tick_ms: slot.reported_tick_ms,
                    clock_offset_ms: slot.clock_skew.offset_ms(),
                }
            })
            .collect();
        let inactive_reg = (!self.settings.demo_mode).then_some(&self.host_manager.registry);
        build_live_fleet_snapshot(&inputs, inactive_reg, now_ms, self.fleet.sort, "")
    }

    /// Builds a live `baro.fleet.v1` snapshot using the current wall-clock UTC timestamp.
    #[must_use]
    pub fn fleet_snapshot(&self) -> FleetSnapshot {
        self.fleet_snapshot_at(baro_core::fleet::epoch_ms_now())
    }

    /// Updates the rendered viewport row count used by Fleet Overview scrolling.
    pub fn set_fleet_viewport_rows(&self, rows: usize) {
        self.fleet_viewport_rows.set(rows.max(1));
    }

    /// Switches focused host by stable `PeerOrigin::preference_key`, returning whether found.
    pub fn switch_host_by_origin_key(&mut self, origin_key: &str) -> bool {
        if let Some(idx) = self
            .peers
            .iter()
            .position(|slot| slot.origin.preference_key() == origin_key)
        {
            self.switch_host(idx);
            true
        } else {
            false
        }
    }

    /// Opens the Fleet Overview without disturbing previously saved selection, sort, filter, or scroll.
    pub fn open_fleet_overview(&mut self) -> bool {
        if self.offline_only {
            return false;
        }
        self.fleet.return_on_escape = false;
        if self.fleet.selected_origin.is_none()
            && let Some(slot) = self.peers.get(self.active_host)
        {
            self.fleet.selected_origin = Some(slot.origin.preference_key());
        }
        self.reconcile_fleet_selection();
        self.input_mode = InputMode::FleetOverview;
        true
    }

    fn reconcile_fleet_selection(&mut self) {
        if self.fleet.selected_origin.is_none() && self.input_mode != InputMode::FleetOverview {
            return;
        }
        let snapshot = self.fleet_snapshot();
        let visible = self.fleet.project(&snapshot.hosts);
        self.fleet
            .reconcile(&snapshot.hosts, &visible, self.fleet_viewport_rows.get());
    }

    /// Highest non-healthy severity across inactive background peers (`None` when all healthy).
    #[must_use]
    pub fn any_background_peer_alert(&self) -> Option<HealthState> {
        self.peer_summaries()
            .into_iter()
            .enumerate()
            .filter(|(idx, _)| *idx != self.active_host)
            .filter_map(|(_, sum)| (sum.health != HealthState::Healthy).then_some(sum.health))
            .max()
    }

    /// Whether playback is currently paused / pinned at a scrubbed frame.
    #[must_use]
    pub const fn is_scrubbed(&self) -> bool {
        matches!(self.playback, PlaybackMode::Scrubbed { .. })
    }

    /// Pinned timestamp in milliseconds when scrubbed.
    #[must_use]
    pub const fn scrub_timestamp_ms(&self) -> Option<u64> {
        match self.playback {
            PlaybackMode::Live => None,
            PlaybackMode::Scrubbed { timestamp_ms } => Some(timestamp_ms),
        }
    }

    /// Appends a live snapshot into history and updates workloads cleanly without scrub drift.
    pub fn push_snapshot(&mut self, snapshot: SystemSnapshot) {
        self.last_poll_error = None;
        if self.peers.len() == 1
            && let Some(slot) = self.peers.get_mut(0)
            && matches!(
                slot.status,
                PeerStatus::Local | PeerStatus::LocalFallback { .. }
            )
        {
            slot.label = snapshot.host.id.clone();
        }
        let prev_pinned_ts = self.active_snapshot().map(|s| s.timestamp_ms);
        self.history.push(snapshot);
        self.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            self.scrub_timestamp_ms(),
        );
        self.sync_auto_hold();
        match self.playback {
            PlaybackMode::Live => self.recompute_workloads(false),
            PlaybackMode::Scrubbed { .. } => {
                if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                    self.recompute_workloads(true);
                }
            }
        }
        self.reconcile_fleet_selection();
    }

    /// Index into [`HistoryStore`] currently displayed (resolved by timestamp when scrubbed).
    #[must_use]
    pub fn active_index(&self) -> Option<usize> {
        self.history.active_index_for(self.scrub_timestamp_ms())
    }

    /// Active snapshot (live latest or scrubbed historical frame).
    #[must_use]
    pub fn active_snapshot(&self) -> Option<std::borrow::Cow<'_, SystemSnapshot>> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    /// Visible lens index currently driving layout (live-previewed in `LensSwitcher`, else committed).
    #[must_use]
    pub const fn active_lens_index(&self) -> usize {
        if matches!(self.input_mode, InputMode::LensSwitcher) {
            self.lens_picker_idx
        } else {
            self.lens
        }
    }

    /// Whether the lens switcher is currently live-previewing a different visible lens.
    #[must_use]
    pub const fn is_previewing_lens(&self) -> bool {
        matches!(self.input_mode, InputMode::LensSwitcher) && self.lens_picker_idx != self.lens
    }

    #[must_use]
    const fn is_inspecting_auto(&self) -> bool {
        self.inspector_open || self.pinned_baseline.is_some()
    }

    #[must_use]
    fn active_auto_hold(&self) -> Option<usize> {
        (self.is_inspecting_auto()
            && self.lenses.label(self.active_lens_index()) == Lens::Auto.label())
        .then_some(self.held_auto_lens)
        .flatten()
    }

    #[must_use]
    fn committed_auto_hold(&self) -> Option<usize> {
        (self.is_inspecting_auto() && self.lenses.label(self.lens) == Lens::Auto.label())
            .then_some(self.held_auto_lens)
            .flatten()
    }

    fn sync_auto_hold(&mut self) {
        if self.lenses.label(self.lens) != Lens::Auto.label() {
            self.held_auto_lens = None;
        } else if !self.is_inspecting_auto() || self.held_auto_lens.is_none() {
            self.held_auto_lens = Some(self.lenses.resolved_live(self.lens, &self.history));
        }
    }

    fn release_auto_hold_if_done(&mut self) {
        let prev = self.held_auto_lens;
        self.sync_auto_hold();
        if prev != self.held_auto_lens && !self.is_scrubbed() {
            self.project_workloads(false, true);
        }
    }

    /// Readable reason and chosen lens name from `baro-core` when the active requested label is `Auto`.
    #[must_use]
    pub fn auto_reason(&self) -> Option<String> {
        let lens_idx = self.active_lens_index();
        if self.lenses.label(lens_idx) != Lens::Auto.label() {
            return None;
        }
        let snap = self.active_snapshot()?;
        Some(if self.is_scrubbed() {
            self.lenses.auto_reason(&snap)
        } else {
            self.lenses
                .auto_reason_live_with_hold(&self.history, self.active_auto_hold())
        })
    }

    /// Evaluated lens, subsystem health, and anomaly view for the active snapshot.
    #[must_use]
    pub fn evaluated(&self) -> Option<EvaluatedView> {
        if self.is_scrubbed() {
            self.active_snapshot()
                .as_ref()
                .map(|s| self.lenses.evaluate(self.active_lens_index(), s))
        } else {
            self.lenses.evaluate_live_with_hold(
                self.active_lens_index(),
                &self.history,
                self.active_auto_hold(),
            )
        }
    }

    /// Currently pinned baseline sample for the active host, if any.
    #[must_use]
    pub const fn pinned_baseline(&self) -> Option<&PinnedBaseline> {
        self.pinned_baseline.as_ref()
    }

    /// Exact index of the pinned baseline inside the active host's history, or `None` if unpinned or evicted.
    #[must_use]
    pub fn pinned_baseline_index(&self) -> Option<usize> {
        let pin = self.pinned_baseline.as_ref()?;
        self.history.exact_index(pin.timestamp_ms)
    }

    /// Resolves the active comparison strictly through `baro_core::comparison::compare`.
    #[must_use]
    pub fn comparison_state(&self) -> ComparisonState {
        let Some(pin) = self.pinned_baseline.as_ref() else {
            return self
                .comparison_notice
                .map_or(ComparisonState::Inactive, ComparisonState::Notice);
        };
        let Some(baseline_index) = self.pinned_baseline_index() else {
            return ComparisonState::Notice(ComparisonNotice::BaselineEvicted {
                baseline_ms: pin.timestamp_ms,
            });
        };
        let Some(target_index) = self.active_index() else {
            return ComparisonState::Notice(ComparisonNotice::BaselineEvicted {
                baseline_ms: pin.timestamp_ms,
            });
        };
        let (Some(before), Some(after)) = (
            self.history.get(baseline_index),
            self.history.get(target_index),
        ) else {
            return ComparisonState::Notice(ComparisonNotice::BaselineEvicted {
                baseline_ms: pin.timestamp_ms,
            });
        };
        if before.host.id != pin.host_id || before.host.id != after.host.id {
            return ComparisonState::Notice(ComparisonNotice::HostMismatch);
        }
        if before.timestamp_ms == after.timestamp_ms {
            return ComparisonState::Notice(ComparisonNotice::SameSample {
                baseline_ms: pin.timestamp_ms,
            });
        }
        if before.timestamp_ms > after.timestamp_ms {
            return ComparisonState::Notice(ComparisonNotice::InvalidOrder {
                baseline_ms: before.timestamp_ms,
                selected_ms: after.timestamp_ms,
            });
        }
        comparison::compare(&before, &after).map_or(
            ComparisonState::Notice(ComparisonNotice::HostMismatch),
            |comparison| ComparisonState::Ready {
                baseline_index,
                target_index,
                comparison: Box::new(comparison.with_baseline_period(pin.period)),
            },
        )
    }

    /// Whether a pinned baseline or comparison status notice is currently active on this host.
    #[must_use]
    pub const fn has_comparison_state(&self) -> bool {
        self.pinned_baseline.is_some() || self.comparison_notice.is_some()
    }

    /// Returns the active [`Comparison`] when a valid same-host ascending pair is ready.
    #[must_use]
    pub fn active_comparison(&self) -> Option<Comparison> {
        match self.comparison_state() {
            ComparisonState::Ready { comparison, .. } => Some(*comparison),
            ComparisonState::Inactive | ComparisonState::Notice(_) => None,
        }
    }

    /// Pins the currently selected sample on the active host as the comparison baseline.
    pub fn pin_baseline(&mut self) -> bool {
        let Some(snap) = self.active_snapshot() else {
            return false;
        };
        self.pinned_baseline = Some(PinnedBaseline {
            host_id: snap.host.id.clone(),
            timestamp_ms: snap.timestamp_ms,
            period: None,
        });
        self.comparison_notice = None;
        true
    }

    /// Clears any pinned baseline or comparison notice on the active host.
    pub fn clear_baseline(&mut self) -> bool {
        let had_state = self.pinned_baseline.is_some() || self.comparison_notice.is_some();
        self.pinned_baseline = None;
        self.comparison_notice = None;
        self.release_auto_hold_if_done();
        had_state
    }

    /// Compares a scrubbed spike against its preceding healthy sample, or jumps to the peak pair.
    pub fn compare_spike_with_preceding_healthy(&mut self) -> bool {
        if self.active_snapshot().is_none() {
            return false;
        }
        if let (true, Some(at)) = (self.is_scrubbed(), self.active_index())
            && self
                .history
                .frame(at)
                .is_some_and(|frame| frame.default_subsystems().has_non_healthy())
        {
            return self.pin_preceding_healthy_for(at);
        }
        if let Some((healthy_idx, peak_idx)) = comparison::peak_pair(&self.history)
            && let Some(baseline) = self.history.frame(healthy_idx.index)
        {
            self.pinned_baseline = Some(PinnedBaseline {
                host_id: baseline.host_id().clone(),
                timestamp_ms: baseline.timestamp_ms(),
                period: Some(healthy_idx.period),
            });
            self.comparison_notice = None;
            self.set_scrub_index(Some(peak_idx));
            return true;
        }
        self.pinned_baseline = None;
        self.release_auto_hold_if_done();
        if let Some(peak_idx) = self.history.find_peak_spike_index() {
            self.set_scrub_index(Some(peak_idx));
            self.comparison_notice = Some(ComparisonNotice::NoPrecedingHealthy);
        } else {
            self.comparison_notice = Some(ComparisonNotice::NoSpikeInHistory);
        }
        true
    }

    fn pin_preceding_healthy_for(&mut self, spike_idx: usize) -> bool {
        if let Some(healthy_idx) = comparison::preceding_healthy(&self.history, spike_idx)
            && let Some(baseline) = self.history.frame(healthy_idx.index)
        {
            self.pinned_baseline = Some(PinnedBaseline {
                host_id: baseline.host_id().clone(),
                timestamp_ms: baseline.timestamp_ms(),
                period: Some(healthy_idx.period),
            });
            self.comparison_notice = None;
            return true;
        }
        self.pinned_baseline = None;
        self.release_auto_hold_if_done();
        self.comparison_notice = Some(ComparisonNotice::NoPrecedingHealthy);
        true
    }

    /// Moves the time-travel scrub cursor to frame `index` (`None` returns to live).
    pub fn set_scrub_index(&mut self, index: Option<usize>) {
        if let Some(idx) = index {
            let clamped = idx.min(self.history.len().saturating_sub(1));
            if let Some(frame) = self.history.frame(clamped) {
                self.playback = PlaybackMode::Scrubbed {
                    timestamp_ms: frame.timestamp_ms(),
                };
                self.history.compact_aged_processes(
                    AGED_FULL_RECENT_FRAMES,
                    AGED_COMPACT_MAX_PROCESSES,
                    self.scrub_timestamp_ms(),
                );
                self.recompute_workloads(true);
            }
        } else {
            self.return_to_live();
        }
    }

    /// Jumps directly to the highest-pressure frame in the ring buffer.
    pub fn jump_to_peak_spike(&mut self) {
        self.comparison_notice = None;
        if let Some(view) = self.evaluated()
            && let Some(peak_idx) = self
                .history
                .find_peak_spike_index_by_frame(|frame| view.subsystems_for_frame(frame).worst())
        {
            self.set_scrub_index(Some(peak_idx));
        }
    }

    /// Resumes live streaming at the newest frame.
    pub fn return_to_live(&mut self) {
        self.comparison_notice = None;
        self.playback = PlaybackMode::Live;
        self.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            None,
        );
        self.sync_auto_hold();
        self.project_workloads(false, true);
    }

    /// Canonical display-ordered workload rows shared identically by renderer and selection.
    #[must_use]
    pub fn display_workloads(&self) -> Vec<&StabilizedWorkload> {
        self.cached_workloads
            .iter()
            .filter(|w| w.group.matches_query(self.filter_text.trim()))
            .collect()
    }

    pub(crate) fn has_unfiltered_workload(&self, id: &str) -> bool {
        self.cached_workloads.iter().any(|w| w.group.id == id)
    }

    /// Index of the currently selected workload within [`Self::display_workloads`].
    #[must_use]
    pub fn selected_display_index(&self) -> Option<usize> {
        let rows = self.display_workloads();
        if rows.is_empty() {
            return None;
        }
        if let Some(sel_id) = &self.selected_workload_id {
            return rows.iter().position(|w| &w.group.id == sel_id);
        }
        Some(0)
    }

    /// Currently highlighted workload row.
    #[must_use]
    pub fn selected_workload(&self) -> Option<&StabilizedWorkload> {
        let rows = self.display_workloads();
        let idx = self.selected_display_index()?;
        rows.get(idx).copied()
    }

    pub(crate) fn clamp_help_viewport(&self, max_scroll: usize, page_rows: usize) -> usize {
        let scroll = self.help_viewport.get().scroll.min(max_scroll);
        self.help_viewport.set(HelpViewport {
            scroll,
            max_scroll,
            page_rows,
        });
        scroll
    }

    /// Processes one keyboard event while filtering release/duplicate repeats and invalid modifiers.
    pub fn handle_key(&mut self, key: KeyEvent) -> LoopAction {
        if key.kind == KeyEventKind::Release {
            return LoopAction::Ignore;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return LoopAction::Quit;
        }

        match self.input_mode {
            InputMode::Filtering => return self.handle_filter_key(key),
            InputMode::HostSwitcher => return self.handle_host_switcher_key(key),
            InputMode::FleetOverview => return self.handle_fleet_overview_key(key),
            InputMode::HostManager => return self.handle_host_manager_key(key),
            InputMode::LensSwitcher => return self.handle_lens_switcher_key(key),
            InputMode::LensManager => return self.handle_lens_manager_key(key),
            InputMode::Settings => return self.handle_settings_mode_key(key),
            InputMode::Help => return self.handle_help_key(key),
            InputMode::ReportPreview => return self.handle_report_preview_key(key),
            InputMode::Backup => return self.handle_backup_key(key),
            InputMode::Diagnostics => return self.handle_diagnostics_key(key),
            InputMode::Sizing => return self.handle_sizing_mode_key(key),
            InputMode::Mcp => return self.handle_mcp_mode_key(key),
            InputMode::Normal => {}
        }

        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain_mod {
            return LoopAction::Ignore;
        }
        if key.kind == KeyEventKind::Repeat {
            return self.handle_repeat_key(key.code);
        }
        if key.code == KeyCode::Char('b') && self.open_backup() {
            return LoopAction::Redraw;
        }
        if key.code == KeyCode::Char('d')
            && self.open_diagnostics(
                self.active_host,
                DiagnosticsOrigin::Dashboard,
                DiagnosticsFocus::MissingMetric,
            )
        {
            return LoopAction::Redraw;
        }
        self.handle_normal_key(key.code)
    }

    fn open_daemon_settings(&mut self) {
        let target = self.settings_target_for_peer(self.active_host);
        self.settings_tab = SettingsTab::Daemon;
        self.settings.open_for_target(target);
        self.settings_daemon_bound = true;
        self.input_mode = InputMode::Settings;
    }

    fn handle_normal_key(&mut self, code: KeyCode) -> LoopAction {
        match code {
            KeyCode::Char('q') => return LoopAction::Quit,
            KeyCode::Char(',') => {
                self.open_daemon_settings();
                return LoopAction::Redraw;
            }
            KeyCode::Char('F') if self.open_fleet_overview() => return LoopAction::Redraw,
            KeyCode::Char('S') if self.open_sizing() => return LoopAction::Redraw,
            KeyCode::Char('M') if self.open_mcp_access() => return LoopAction::Redraw,
            KeyCode::Char('a') => {
                self.open_client_preferences();
                return LoopAction::Redraw;
            }
            KeyCode::Char('?') => {
                self.help_viewport.set(HelpViewport::default());
                self.input_mode = InputMode::Help;
                return LoopAction::Redraw;
            }
            KeyCode::Char('h' | 'H') => {
                self.host_picker_idx = self.active_host;
                self.host_picker_selection = HostPickerSelection::Valid;
                self.input_mode = InputMode::HostSwitcher;
                return LoopAction::Redraw;
            }
            KeyCode::Tab if self.peers.len() > 1 => {
                let next = (self.active_host + 1) % self.peers.len();
                self.switch_host(next);
                return LoopAction::Redraw;
            }
            KeyCode::Char(ch @ ('1'..='9' | 'v' | 'V')) => {
                return self.handle_lens_shortcut(ch);
            }
            KeyCode::Char(' ') => {
                if self.is_scrubbed() {
                    self.return_to_live();
                } else {
                    self.set_scrub_index(self.active_index());
                }
                return LoopAction::Redraw;
            }
            KeyCode::Char('[') => {
                self.step_scrub(-1);
                return LoopAction::Redraw;
            }
            KeyCode::Char(']') => {
                self.step_scrub(1);
                return LoopAction::Redraw;
            }
            KeyCode::Char('s') => {
                self.jump_to_peak_spike();
                return LoopAction::Redraw;
            }
            KeyCode::Char('p') if self.pin_baseline() => return LoopAction::Redraw,
            KeyCode::Char('P') if self.clear_baseline() => return LoopAction::Redraw,
            KeyCode::Char('c') if self.compare_spike_with_preceding_healthy() => {
                return LoopAction::Redraw;
            }
            KeyCode::Char('l' | 'L') => {
                self.return_to_live();
                return LoopAction::Redraw;
            }
            KeyCode::Char('/') if self.active_snapshot().is_some() => {
                self.saved_filter_edit = Some(SavedFilterEdit {
                    filter_text: self.filter_text.clone(),
                    selected_workload_id: self.selected_workload_id.clone(),
                });
                self.input_mode = InputMode::Filtering;
                return LoopAction::Redraw;
            }
            KeyCode::Char('f') => {
                let frozen = !self.stabilizer.is_hover_frozen();
                self.stabilizer.set_hover_frozen(frozen);
                return LoopAction::Redraw;
            }
            KeyCode::Char('r') => {
                self.open_report_preview();
                return LoopAction::Redraw;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                return LoopAction::Redraw;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                return LoopAction::Redraw;
            }
            KeyCode::Enter
                if self.inspector_open
                    || self.selected_workload().is_some()
                    || self.selected_workload_id.is_some() =>
            {
                self.inspector_open = !self.inspector_open;
                self.release_auto_hold_if_done();
                return LoopAction::Redraw;
            }
            KeyCode::Esc => return self.handle_normal_escape(),
            _ => {}
        }

        LoopAction::Ignore
    }

    fn handle_normal_escape(&mut self) -> LoopAction {
        if self.inspector_open {
            self.inspector_open = false;
            self.release_auto_hold_if_done();
            LoopAction::Redraw
        } else if !self.filter_text.is_empty() {
            self.filter_text.clear();
            self.reconcile_filter_selection();
            LoopAction::Redraw
        } else if self.clear_baseline()
            || self.host_notice.take().is_some()
            || self.lens_notice.take().is_some()
        {
            self.reconnecting_notice_origin = None;
            LoopAction::Redraw
        } else if self.fleet.return_on_escape {
            self.fleet.return_on_escape = false;
            let _ = self.open_fleet_overview();
            LoopAction::Redraw
        } else {
            LoopAction::Ignore
        }
    }

    fn handle_repeat_key(&mut self, code: KeyCode) -> LoopAction {
        match code {
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                LoopAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                LoopAction::Redraw
            }
            KeyCode::Char('[') => {
                self.step_scrub(-1);
                LoopAction::Redraw
            }
            KeyCode::Char(']') => {
                self.step_scrub(1);
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn handle_report_preview_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let is_press = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc if plain_mod && is_press => {
                if self.offline_only {
                    return LoopAction::Quit;
                }
                self.close_report_preview();
                LoopAction::Redraw
            }
            KeyCode::Char('r' | 'R') if plain_mod && is_press => {
                if self.offline_only {
                    return LoopAction::Ignore;
                }
                self.close_report_preview();
                LoopAction::Redraw
            }
            KeyCode::Char('q') if plain_mod && is_press => LoopAction::Quit,
            KeyCode::Char('x' | 'X') if plain_mod && is_press => {
                let _ = self.export_frozen_report_local();
                LoopAction::Redraw
            }
            KeyCode::Char('o' | 'O') if plain_mod && is_press => {
                let _ = self.reopen_saved_report_local();
                LoopAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') if plain_mod => {
                self.scroll_report_lines(1);
                LoopAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') if plain_mod => {
                self.scroll_report_lines(-1);
                LoopAction::Redraw
            }
            KeyCode::PageDown if plain_mod => {
                self.scroll_report_lines(10);
                LoopAction::Redraw
            }
            KeyCode::PageUp if plain_mod => {
                self.scroll_report_lines(-10);
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn scroll_report_lines(&mut self, delta: isize) {
        let fallback_max = self
            .report_preview
            .as_ref()
            .map_or(0, |r| r.render_text_summary().lines().count())
            .saturating_sub(1);
        let max_scroll = self.report_max_scroll.get();
        let cap = if max_scroll > 0 {
            max_scroll
        } else {
            fallback_max
        };
        let clamped_cur = self.report_scroll.min(cap);
        self.report_scroll = clamped_cur.saturating_add_signed(delta).min(cap);
    }

    fn handle_host_switcher_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let is_press = key.kind == KeyEventKind::Press;
        let count = self.peers.len().max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('h' | 'H') if plain_mod && is_press => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            KeyCode::Char('q') if plain_mod && is_press => LoopAction::Quit,
            KeyCode::Down | KeyCode::Char('j') if plain_mod => {
                self.host_picker_idx = (self.host_picker_idx + 1).min(count - 1);
                self.host_picker_selection = HostPickerSelection::Valid;
                LoopAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') if plain_mod => {
                self.host_picker_idx = self.host_picker_idx.saturating_sub(1);
                self.host_picker_selection = HostPickerSelection::Valid;
                LoopAction::Redraw
            }
            KeyCode::Tab if plain_mod => {
                self.host_picker_idx = (self.host_picker_idx + 1) % count;
                self.host_picker_selection = HostPickerSelection::Valid;
                LoopAction::Redraw
            }
            KeyCode::Enter if plain_mod && is_press => {
                if self.host_picker_selection == HostPickerSelection::Removed {
                    self.host_notice = Some(String::from(
                        "Highlighted host was removed; select a host first",
                    ));
                    return LoopAction::Redraw;
                }
                let target = self.host_picker_idx;
                self.input_mode = InputMode::Normal;
                self.switch_host(target);
                LoopAction::Redraw
            }
            KeyCode::Char('c' | 'C') if plain_mod && is_press => {
                if self.host_picker_selection == HostPickerSelection::Removed {
                    self.host_notice = Some(String::from(
                        "Highlighted host was removed; select a host first",
                    ));
                    return LoopAction::Redraw;
                }
                let target = self.settings_target_for_peer(self.host_picker_idx);
                self.settings_tab = SettingsTab::Daemon;
                self.settings.open_for_target(target);
                self.settings_daemon_bound = true;
                self.input_mode = InputMode::Settings;
                LoopAction::Redraw
            }
            KeyCode::Char('m') if plain_mod && is_press => {
                self.host_manager.open();
                self.input_mode = InputMode::HostManager;
                LoopAction::Redraw
            }
            KeyCode::Char('d') if plain_mod && is_press => {
                if self.host_picker_selection == HostPickerSelection::Removed {
                    self.host_notice = Some(String::from(
                        "Highlighted host was removed; select a host first",
                    ));
                    return LoopAction::Redraw;
                }
                let _ = self.open_diagnostics(
                    self.host_picker_idx,
                    DiagnosticsOrigin::HostSwitcher,
                    DiagnosticsFocus::Overview,
                );
                LoopAction::Redraw
            }
            KeyCode::Char('F') if plain_mod && is_press && self.open_fleet_overview() => {
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    /// Opens read-only diagnostics for peer `idx`; unavailable while viewing an offline report.
    fn open_diagnostics(
        &mut self,
        idx: usize,
        origin: DiagnosticsOrigin,
        focus: DiagnosticsFocus,
    ) -> bool {
        if self.offline_only {
            return false;
        }
        let Some(slot) = self.peers.get(idx) else {
            return false;
        };
        let origin_key = slot.origin.preference_key();
        let fp = if self.settings.demo_mode {
            None
        } else {
            peer_endpoint_fingerprint(&self.host_manager.registry, slot)
        };
        let label = slot.label.as_str().to_owned();
        let display_label = match slot.origin {
            PeerOrigin::CliAdHoc { .. } => {
                barod::diagnostics::redacted_adhoc_target_label(&slot.endpoints).to_owned()
            }
            _ => label.clone(),
        };
        self.diagnostics
            .open_with_target(&origin_key, fp, &label, &display_label, origin, focus);
        self.input_mode = InputMode::Diagnostics;
        self.refresh_diagnostics();
        true
    }

    /// Opens read-only diagnostics for a host selected in Fleet Overview (including inactive saved
    /// hosts), returning to Fleet Overview on close.
    fn open_diagnostics_from_fleet(&mut self, origin_key: &str) -> bool {
        if self.offline_only {
            return false;
        }
        if let Some(idx) = self
            .peers
            .iter()
            .position(|slot| slot.origin.preference_key() == origin_key)
        {
            return self.open_diagnostics(
                idx,
                DiagnosticsOrigin::FleetOverview,
                DiagnosticsFocus::Overview,
            );
        }
        if let Some(reg_key) = origin_key.strip_prefix("registry:")
            && let Some(entry) = self.host_manager.registry.get(reg_key)
        {
            let fp = endpoint_fingerprint_for(&entry.endpoints);
            self.diagnostics.open_with_target(
                origin_key,
                fp,
                reg_key,
                reg_key,
                DiagnosticsOrigin::FleetOverview,
                DiagnosticsFocus::Overview,
            );
            self.input_mode = InputMode::Diagnostics;
            self.refresh_diagnostics();
            return true;
        }
        false
    }

    /// Rebuilds the report: demo sessions use the cached simulated sample, live sessions queue a
    /// read-only diagnose call for the worker thread.
    fn refresh_diagnostics(&mut self) {
        let label = self.diagnostics.host_label().to_owned();
        let expected_fp = self.diagnostics.endpoint_fingerprint().map(str::to_owned);
        let peer_idx = match self.diagnostics.origin_key() {
            Some(key) => self
                .peers
                .iter()
                .position(|s| s.origin.preference_key() == key),
            None => self.peers.iter().position(|s| s.label.as_str() == label),
        };
        let Some(idx) = peer_idx else {
            if !self.settings.demo_mode
                && let Some(reg_key) = self
                    .diagnostics
                    .origin_key()
                    .and_then(|k| k.strip_prefix("registry:"))
                && let Some(entry) = self.host_manager.registry.get(reg_key)
            {
                if let Some(expected) = expected_fp.as_deref()
                    && endpoint_fingerprint_for(&entry.endpoints).as_deref() != Some(expected)
                {
                    self.diagnostics.show_error(
                        "This host was replaced or removed. Close and choose another host.",
                    );
                    return;
                }
                let request = DiagnoseRequest {
                    target: DiagnosticsTarget::Host(reg_key.to_owned()),
                    max_log_entries: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
                    dial_inactive: false,
                    cached_snapshot: None,
                };
                let registry = self.host_manager.registry.clone();
                self.diagnostics.request_live(request, registry);
                return;
            }
            self.diagnostics
                .show_error("This host is no longer in the host list");
            return;
        };
        if let Some(expected) = expected_fp.as_deref()
            && let Some(slot) = self.peers.get(idx)
            && !diagnostics_peer_fingerprint_matches(
                &self.host_manager.registry,
                self.settings.demo_mode,
                slot,
                expected,
            )
        {
            self.diagnostics
                .show_error("This host was replaced or removed. Close and choose another host.");
            return;
        }
        let snapshot = if idx == self.active_host {
            self.history.latest()
        } else {
            self.peers.get(idx).and_then(|slot| slot.history.latest())
        };
        let local = self.peers.get(idx).is_some_and(|slot| {
            matches!(
                slot.status,
                PeerStatus::Local | PeerStatus::LocalFallback { .. }
            )
        });
        if self.settings.demo_mode {
            let kind = if local {
                TargetKind::Local
            } else {
                TargetKind::Remote
            };
            let demo_label = if local && label == "local" {
                snapshot.map_or(label.as_str(), |s| s.host.id.as_str())
            } else {
                label.as_str()
            };
            let scenario = DemoDiagnosticsScenario::for_demo_host(demo_label);
            match snapshot {
                Some(snap) => self
                    .diagnostics
                    .show_report(demo_report(scenario, demo_label, kind, snap)),
                None => self
                    .diagnostics
                    .show_error("No simulated sample yet; refresh in a moment"),
            }
            return;
        }
        let request = DiagnoseRequest {
            target: self.diagnostics_target(idx, local),
            max_log_entries: DEFAULT_DIAGNOSTIC_LOG_ENTRIES,
            dial_inactive: false,
            cached_snapshot: snapshot.cloned(),
        };
        let registry = self.host_manager.registry.clone();
        self.diagnostics.request_live(request, registry);
    }

    /// Diagnose the route this session already uses for the peer.
    fn diagnostics_target(&self, idx: usize, local: bool) -> DiagnosticsTarget {
        let Some(slot) = self.peers.get(idx) else {
            return DiagnosticsTarget::Local { socket: None };
        };
        if local || matches!(slot.origin, PeerOrigin::Local) {
            let socket = slot.endpoints.iter().find_map(|ep| match ep {
                Endpoint::Unix(path) => Some(path.clone()),
                _ => None,
            });
            return DiagnosticsTarget::Local { socket };
        }
        match &slot.origin {
            PeerOrigin::Registry { key } => DiagnosticsTarget::Host(key.as_str().to_owned()),
            PeerOrigin::CliAdHoc { .. } if !slot.endpoints.is_empty() => {
                DiagnosticsTarget::Endpoints {
                    label: barod::diagnostics::redacted_adhoc_target_label(&slot.endpoints)
                        .to_owned(),
                    endpoints: slot.endpoints.clone(),
                }
            }
            _ if !slot.endpoints.is_empty() => DiagnosticsTarget::Endpoints {
                label: slot.label.as_str().to_owned(),
                endpoints: slot.endpoints.clone(),
            },
            _ => DiagnosticsTarget::Host(slot.label.as_str().to_owned()),
        }
    }

    fn handle_diagnostics_key(&mut self, key: KeyEvent) -> LoopAction {
        match self.diagnostics.handle_key(key) {
            DiagnosticsKeyOutcome::Ignore => LoopAction::Ignore,
            DiagnosticsKeyOutcome::Redraw => LoopAction::Redraw,
            DiagnosticsKeyOutcome::Quit => {
                self.diagnostics.close();
                LoopAction::Quit
            }
            DiagnosticsKeyOutcome::Refresh => {
                self.refresh_diagnostics();
                LoopAction::Redraw
            }
            DiagnosticsKeyOutcome::Close => {
                self.diagnostics.close();
                self.input_mode = match self.diagnostics.origin() {
                    DiagnosticsOrigin::Dashboard => InputMode::Normal,
                    DiagnosticsOrigin::HostSwitcher => InputMode::HostSwitcher,
                    DiagnosticsOrigin::FleetOverview => InputMode::FleetOverview,
                };
                LoopAction::Redraw
            }
        }
    }

    fn handle_fleet_overview_key(&mut self, key: KeyEvent) -> LoopAction {
        let snapshot = self.fleet_snapshot();
        let rows = self.fleet_viewport_rows.get();
        match handle_fleet_key(&mut self.fleet, &snapshot, rows, key) {
            FleetKeyOutcome::Ignore => LoopAction::Ignore,
            FleetKeyOutcome::Redraw => LoopAction::Redraw,
            FleetKeyOutcome::Close => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            FleetKeyOutcome::Quit => LoopAction::Quit,
            FleetKeyOutcome::OpenHost { origin_key, .. } => {
                if self.switch_host_by_origin_key(&origin_key) {
                    self.input_mode = InputMode::Normal;
                } else {
                    self.fleet.notice = Some(String::from(
                        "Selected host is no longer connected; select another host",
                    ));
                }
                LoopAction::Redraw
            }
            FleetKeyOutcome::OpenDiagnostics { origin_key, .. } => {
                if !self.open_diagnostics_from_fleet(&origin_key) {
                    self.fleet.notice = Some(String::from(
                        "Selected host is no longer available; select another host",
                    ));
                }
                LoopAction::Redraw
            }
        }
    }

    /// Opens the Hardware Sizing view (`S`); unavailable while viewing an offline report.
    pub fn open_sizing(&mut self) -> bool {
        if self.offline_only {
            return false;
        }
        self.input_mode = InputMode::Sizing;
        self.request_sizing_window(self.sizing.load.window);
        true
    }

    fn sizing_demo_scenario(&self) -> Option<SimScenario> {
        if !self.settings.demo_mode {
            return None;
        }
        let scenario = match self.active_host_label() {
            Some("mbp-m4") => SimScenario::AgentsMemory,
            Some("win-gaming") => SimScenario::GamingStutter,
            _ => SimScenario::MlDataloader,
        };
        Some(scenario)
    }

    fn request_sizing_window(&mut self, window: SizingWindow) {
        let demo_scenario = self.sizing_demo_scenario();
        self.sizing.request_load(window, demo_scenario);
    }

    fn handle_sizing_mode_key(&mut self, key: KeyEvent) -> LoopAction {
        match handle_sizing_key(&mut self.sizing, key) {
            SizingKeyOutcome::Ignore => LoopAction::Ignore,
            SizingKeyOutcome::Redraw => LoopAction::Redraw,
            SizingKeyOutcome::Close => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            SizingKeyOutcome::Quit => LoopAction::Quit,
            SizingKeyOutcome::SelectWindow(window) => {
                self.request_sizing_window(window);
                LoopAction::Redraw
            }
            SizingKeyOutcome::Refresh => {
                self.request_sizing_window(self.sizing.load.window);
                LoopAction::Redraw
            }
        }
    }

    /// Opens the MCP read-only access grant panel (`M`); unavailable while viewing an offline report.
    pub fn open_mcp_access(&mut self) -> bool {
        if self.offline_only {
            return false;
        }
        let path = barod::mcp::default_grants_path();
        self.mcp.open(&path, self.settings.demo_mode);
        self.input_mode = InputMode::Mcp;
        true
    }

    fn handle_mcp_mode_key(&mut self, key: KeyEvent) -> LoopAction {
        let path = barod::mcp::default_grants_path();
        match handle_mcp_key(&mut self.mcp, key, &path) {
            McpKeyOutcome::Ignore => LoopAction::Ignore,
            McpKeyOutcome::Redraw => LoopAction::Redraw,
            McpKeyOutcome::Close => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            McpKeyOutcome::Quit => LoopAction::Quit,
        }
    }

    /// Opens the backup and restore flow; unavailable while viewing an offline report.
    fn open_backup(&mut self) -> bool {
        if self.offline_only {
            return false;
        }
        self.backup_ui.open();
        self.input_mode = InputMode::Backup;
        true
    }

    fn handle_backup_key(&mut self, key: KeyEvent) -> LoopAction {
        match self.backup_ui.handle_key(key) {
            BackupKeyOutcome::Ignore => LoopAction::Ignore,
            BackupKeyOutcome::Redraw => LoopAction::Redraw,
            BackupKeyOutcome::Close => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
        }
    }

    fn handle_host_manager_key(&mut self, key: KeyEvent) -> LoopAction {
        match self.host_manager.handle_key(key) {
            HostKeyOutcome::Ignore => LoopAction::Ignore,
            HostKeyOutcome::Redraw => LoopAction::Redraw,
            HostKeyOutcome::Close => {
                self.input_mode = InputMode::Normal;
                if let Some(err) = self.last_hosts_err.as_deref() {
                    self.host_notice = Some(format!(
                        "Invalid hosts.json (keeping last valid hosts): {err}"
                    ));
                }
                LoopAction::Redraw
            }
        }
    }

    fn handle_lens_manager_key(&mut self, key: KeyEvent) -> LoopAction {
        let active_host_key = self.preferred_host_key();
        if matches!(
            self.lens_manager.view,
            crate::lens_manager::LensManagerView::List
        ) && !self.lens_manager.pending
            && key.kind == KeyEventKind::Press
            && key.code == KeyCode::Char('P')
            && (key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT)
        {
            let mut known: Vec<(String, Option<PeerOrigin>)> = self
                .live_prefer_host_targets()
                .into_iter()
                .map(|(label, origin)| (label, Some(origin)))
                .collect();
            for entry in self.host_manager.registry.list() {
                let origin = PeerOrigin::Registry {
                    key: entry.label.clone(),
                };
                if !known
                    .iter()
                    .any(|(h, o)| o.as_ref() == Some(&origin) || h == entry.label.as_str())
                {
                    known.push((entry.label.as_str().to_owned(), Some(origin)));
                }
            }
            let active_origin = self.peers.get(self.active_host).map(|s| &s.origin);
            self.lens_manager.cycle_target_host_with_origins(
                &active_host_key,
                active_origin,
                &known,
            );
            return LoopAction::Redraw;
        }
        let active_name = self.lenses.label(self.lens).to_owned();
        let storage_key = self.preferred_host_storage_key();
        let display_label = self.preferred_host_display_label();
        let current_pref = self.preferred_lens_name_for_manager().map(str::to_owned);
        let guard = self
            .lens_manager
            .target_host_origin
            .as_ref()
            .or_else(|| self.active_host_origin())
            .map(|origin| barod::preferences::PreferTargetGuard {
                expected_hosts: self.host_manager.registry.clone(),
                origin: origin.clone(),
                display_label: display_label.clone(),
            });
        let target = crate::lens_manager::PreferTargetContext {
            storage_key: &storage_key,
            display_label: &display_label,
            current_pref: current_pref.as_deref(),
            guard,
        };
        match self.lens_manager.handle_key_with_prefer_target(
            key,
            &self.lenses,
            &active_name,
            &target,
        ) {
            LensKeyOutcome::Ignore => LoopAction::Ignore,
            LensKeyOutcome::Redraw => LoopAction::Redraw,
            LensKeyOutcome::Close => {
                self.input_mode = InputMode::Normal;
                if let Some(err) = self.last_lenses_err.as_deref() {
                    self.lens_notice = Some(format!(
                        "Invalid lenses.json (keeping last valid lenses): {err}"
                    ));
                }
                LoopAction::Redraw
            }
            LensKeyOutcome::ActivateLens(name) => {
                let vis_idx = self
                    .lenses
                    .visible()
                    .position(|vis| vis.to_lowercase() == name.to_lowercase());
                if let Some(vis_idx) = vis_idx {
                    self.set_lens(vis_idx);
                }
                self.input_mode = InputMode::Normal;
                if let Some(err) = self.last_lenses_err.as_deref() {
                    self.lens_notice = Some(format!(
                        "Invalid lenses.json (keeping last valid lenses): {err}"
                    ));
                }
                LoopAction::Redraw
            }
        }
    }

    fn handle_lens_shortcut(&mut self, ch: char) -> LoopAction {
        match ch {
            'v' => {
                self.lens_picker_idx = self.lens;
                self.pre_preview_workload_id =
                    SavedPreviewSelection::Saved(self.selected_workload_id.clone());
                self.input_mode = InputMode::LensSwitcher;
            }
            'V' => {
                let next = (self.lens + 1) % self.lenses.visible().count().max(1);
                self.set_lens(next);
            }
            '1'..='9' => {
                let index = (u32::from(ch) - u32::from('1')) as usize;
                if self.lenses.visible().nth(index).is_none() {
                    return LoopAction::Ignore;
                }
                self.input_mode = InputMode::Normal;
                if let SavedPreviewSelection::Saved(orig_sel) =
                    mem::take(&mut self.pre_preview_workload_id)
                {
                    self.selected_workload_id = orig_sel;
                }
                self.set_lens(index);
            }
            _ => return LoopAction::Ignore,
        }
        LoopAction::Redraw
    }

    fn preview_lens_at(&mut self, next_idx: usize) {
        self.lens_picker_idx = next_idx;
        if let SavedPreviewSelection::Saved(orig_sel) = &self.pre_preview_workload_id {
            self.selected_workload_id.clone_from(orig_sel);
        }
        self.project_workloads(self.is_scrubbed(), false);
    }

    fn cancel_lens_preview(&mut self) {
        self.input_mode = InputMode::Normal;
        self.lens_picker_idx = self.lens;
        if let SavedPreviewSelection::Saved(orig_sel) = mem::take(&mut self.pre_preview_workload_id)
        {
            self.selected_workload_id = orig_sel;
        }
        self.project_workloads(self.is_scrubbed(), false);
    }

    fn handle_lens_switcher_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if !plain_mod {
            return LoopAction::Ignore;
        }
        let is_press = key.kind == KeyEventKind::Press;
        let count = self.lenses.visible().count().max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('v') if is_press => {
                self.cancel_lens_preview();
            }
            KeyCode::Char('u') | KeyCode::Backspace if is_press => {
                self.preview_lens_at(self.lens);
            }
            KeyCode::Char('q') if is_press => return LoopAction::Quit,
            KeyCode::Char(ch @ '1'..='9') if is_press => return self.handle_lens_shortcut(ch),
            KeyCode::Down | KeyCode::Char('j') => {
                let next = (self.lens_picker_idx + 1).min(count - 1);
                self.preview_lens_at(next);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let next = self.lens_picker_idx.saturating_sub(1);
                self.preview_lens_at(next);
            }
            KeyCode::Tab => {
                let next = (self.lens_picker_idx + 1) % count;
                self.preview_lens_at(next);
            }
            KeyCode::BackTab => {
                let next = (self.lens_picker_idx + count - 1) % count;
                self.preview_lens_at(next);
            }
            KeyCode::Enter if is_press => {
                let chosen = self.lens_picker_idx;
                self.input_mode = InputMode::Normal;
                self.pre_preview_workload_id = SavedPreviewSelection::Inactive;
                self.set_lens(chosen);
            }
            KeyCode::Char('m') if is_press => {
                let focus_name = self.lenses.label(self.lens_picker_idx).to_owned();
                self.cancel_lens_preview();
                self.lens_manager.open_list(&self.lenses, Some(&focus_name));
                self.input_mode = InputMode::LensManager;
            }
            KeyCode::Char('e') if is_press => {
                let focus_name = self.lenses.label(self.lens_picker_idx).to_owned();
                self.cancel_lens_preview();
                self.lens_manager.open_edit(&self.lenses, &focus_name);
                self.input_mode = InputMode::LensManager;
            }
            KeyCode::Char('n') if is_press => {
                let focus_name = self.lenses.label(self.lens_picker_idx).to_owned();
                let source = if focus_name == Lens::Auto.label() {
                    Lens::General.label()
                } else {
                    focus_name.as_str()
                };
                self.cancel_lens_preview();
                self.lens_manager.open_create(&self.lenses, Some(source));
                self.input_mode = InputMode::LensManager;
            }
            _ => return LoopAction::Ignore,
        }
        LoopAction::Redraw
    }

    fn handle_help_key(&mut self, key: KeyEvent) -> LoopAction {
        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return LoopAction::Ignore;
        }
        let press = key.kind == KeyEventKind::Press;
        let viewport = self.help_viewport.get_mut();
        let step = viewport.page_rows.saturating_sub(1).max(1);
        let offset = match key.code {
            KeyCode::Down | KeyCode::Char('j') => viewport.scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => viewport.scroll.saturating_sub(1),
            KeyCode::PageDown => viewport.scroll.saturating_add(step),
            KeyCode::PageUp => viewport.scroll.saturating_sub(step),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => viewport.max_scroll,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') if press => {
                self.input_mode = InputMode::Normal;
                return LoopAction::Redraw;
            }
            KeyCode::Char(',' | 'a' | 'v' | 'h' | 'H' | 'F' | 'r' | 'q') if press => {
                self.input_mode = InputMode::Normal;
                return self.handle_normal_key(key.code);
            }
            _ => return LoopAction::Ignore,
        };
        viewport.scroll = offset.min(viewport.max_scroll);
        LoopAction::Redraw
    }

    fn handle_settings_mode_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        let is_press = key.kind == KeyEventKind::Press;
        match self.settings_tab {
            SettingsTab::Daemon => {
                if plain_mod
                    && is_press
                    && matches!(key.code, KeyCode::Char('p' | 'P'))
                    && self.settings.confirm_action.is_none()
                    && self.settings.pending_op.is_none()
                {
                    self.settings_tab = SettingsTab::Preferences;
                    self.client_prefs.open();
                    self.sync_palette_from_client_prefs();
                    return LoopAction::Redraw;
                }
                match self.settings.handle_key(key) {
                    SettingsKeyOutcome::Ignore => LoopAction::Ignore,
                    SettingsKeyOutcome::Redraw => LoopAction::Redraw,
                    SettingsKeyOutcome::Close => {
                        self.input_mode = InputMode::Normal;
                        self.settings_tab = SettingsTab::Daemon;
                        self.settings_daemon_bound = false;
                        self.client_prefs.cancel();
                        self.sync_palette_from_client_prefs();
                        LoopAction::Redraw
                    }
                }
            }
            SettingsTab::Preferences => match self.client_prefs.handle_key(key) {
                ClientPrefsKeyOutcome::Ignore => LoopAction::Ignore,
                ClientPrefsKeyOutcome::Redraw => {
                    self.sync_palette_from_client_prefs();
                    LoopAction::Redraw
                }
                ClientPrefsKeyOutcome::Close => {
                    self.input_mode = InputMode::Normal;
                    self.settings_tab = SettingsTab::Daemon;
                    self.settings_daemon_bound = false;
                    self.settings.cancel();
                    self.sync_palette_from_client_prefs();
                    LoopAction::Redraw
                }
                ClientPrefsKeyOutcome::SwitchToDaemon => {
                    self.settings_tab = SettingsTab::Daemon;
                    self.sync_palette_from_client_prefs();
                    if !self.settings_daemon_bound {
                        let target = self.settings_target_for_peer(self.active_host);
                        self.settings.open_for_target(target);
                        self.settings_daemon_bound = true;
                    }
                    LoopAction::Redraw
                }
            },
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                self.saved_filter_edit = None;
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            KeyCode::Esc if key.kind == KeyEventKind::Press => {
                if let Some(prev) = self.saved_filter_edit.take() {
                    self.filter_text = prev.filter_text;
                    self.selected_workload_id = prev.selected_workload_id;
                    self.reconcile_selection();
                }
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            KeyCode::Backspace => {
                let _ = self.filter_text.pop();
                self.reconcile_filter_selection();
                LoopAction::Redraw
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.filter_text.clear();
                self.reconcile_filter_selection();
                LoopAction::Redraw
            }
            KeyCode::Char(ch) if plain_mod && key.kind == KeyEventKind::Press => {
                self.filter_text.push(ch);
                self.reconcile_filter_selection();
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn step_scrub(&mut self, delta: isize) {
        let Some(cur) = self.active_index() else {
            return;
        };
        self.comparison_notice = None;
        let last = self.history.len().saturating_sub(1);
        let next = cur.saturating_add_signed(delta).min(last);
        if delta > 0 && next >= last && self.pinned_baseline.is_none() {
            self.return_to_live();
        } else {
            self.set_scrub_index(Some(next));
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let rows = self.display_workloads();
        let count = rows.len();
        if count == 0 {
            return;
        }
        let next = self
            .selected_display_index()
            .map_or(0, |cur| cur.saturating_add_signed(delta).min(count - 1));
        self.selected_workload_id = rows.get(next).map(|w| w.group.id.clone());
    }

    fn recompute_workloads(&mut self, historical: bool) {
        self.project_workloads(historical, false);
    }

    fn project_workloads(&mut self, historical: bool, lens_changed: bool) {
        let Some(snap_ts) = self.active_snapshot().map(|s| s.timestamp_ms) else {
            self.cached_workloads.clear();
            self.selected_workload_id = None;
            self.inspector_open = false;
            return;
        };
        let previewing = self.is_previewing_lens();
        if !historical {
            let needs_live_update = self.last_stabilized_ts != Some(snap_ts)
                || self.live_lens != self.lens
                || lens_changed;
            if needs_live_update && let Some(snap) = self.active_snapshot() {
                let live_eval = self
                    .lenses
                    .evaluate_live_with_hold(self.lens, &self.history, self.committed_auto_hold())
                    .unwrap_or_else(|| self.lenses.evaluate(self.lens, &snap));
                let live_groups = live_eval.groups(&snap);
                self.live_workloads = if self.last_stabilized_ts == Some(snap_ts) {
                    self.stabilizer.reproject(
                        live_groups,
                        live_eval.pressure_context,
                        live_eval.sort,
                    )
                } else {
                    self.last_stabilized_ts = Some(snap_ts);
                    self.stabilizer.update_sorted(
                        live_groups,
                        live_eval.pressure_context,
                        live_eval.sort,
                    )
                };
                self.live_lens = self.lens;
            }
        }
        if (historical || previewing)
            && let Some(snap) = self.active_snapshot()
        {
            let active_lens = self.active_lens_index();
            if historical {
                let eval = self.lenses.evaluate(active_lens, &snap);
                self.cached_workloads = classify_historical_sorted(
                    eval.groups(&snap),
                    eval.pressure_context,
                    eval.sort,
                );
            } else {
                let eval = self
                    .lenses
                    .evaluate_live_with_hold(active_lens, &self.history, self.active_auto_hold())
                    .unwrap_or_else(|| self.lenses.evaluate(active_lens, &snap));
                let mut preview_stab = self.stabilizer.clone();
                self.cached_workloads =
                    preview_stab.reproject(eval.groups(&snap), eval.pressure_context, eval.sort);
            }
        } else {
            self.cached_workloads.clone_from(&self.live_workloads);
        }
        self.reconcile_selection();
    }

    fn reconcile_selection(&mut self) {
        if self.selected_workload_id.is_some() {
            // Never silently retarget an explicit or inspected selection when its workload disappears.
            return;
        }
        let rows = self.display_workloads();
        self.selected_workload_id = rows.first().map(|w| w.group.id.clone());
    }

    fn reconcile_filter_selection(&mut self) {
        if self.inspector_open && self.selected_workload_id.is_some() {
            return;
        }
        let rows = self.display_workloads();
        if rows.is_empty() {
            self.selected_workload_id = None;
            return;
        }
        let still_exists = self
            .selected_workload_id
            .as_ref()
            .is_some_and(|id| rows.iter().any(|w| &w.group.id == id));
        if !still_exists {
            self.selected_workload_id = rows.first().map(|w| w.group.id.clone());
        }
    }
}

fn peer_endpoint_fingerprint(registry: &HostRegistry, slot: &PeerSlot) -> Option<String> {
    if !slot.endpoints.is_empty() {
        return endpoint_fingerprint_for(&slot.endpoints);
    }
    match &slot.origin {
        PeerOrigin::Registry { key } => registry
            .get(key.as_str())
            .and_then(|entry| endpoint_fingerprint_for(&entry.endpoints)),
        _ => None,
    }
}

fn diagnostics_peer_fingerprint_matches(
    registry: &HostRegistry,
    demo_mode: bool,
    slot: &PeerSlot,
    expected: &str,
) -> bool {
    if peer_endpoint_fingerprint(registry, slot).as_deref() != Some(expected) {
        return false;
    }
    if demo_mode {
        return true;
    }
    match &slot.origin {
        PeerOrigin::Registry { key } => registry.get(key.as_str()).is_none_or(|entry| {
            endpoint_fingerprint_for(&entry.endpoints).as_deref() == Some(expected)
        }),
        _ => true,
    }
}
