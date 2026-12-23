use std::cell::Cell;
use std::mem;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES, HistoryStore};
use baro_core::hosts::{PeerStatus, PeerSummary};
use baro_core::lens::{EvaluatedView, evaluate};
use baro_core::markers::TaskMarkerStore;
use baro_core::report::{
    HostAlias, IncidentReport, ReplaySourceKind, ReportBuildOptions, ReportError,
    default_reports_dir, find_latest_report_in_dir, load_incident_report_file,
    save_incident_report_unique_in_dir,
};
use baro_core::types::{HealthState, HostId, Lens, SystemSnapshot};
use baro_core::workloads::{
    StabilizedWorkload, WorkloadStabilizer, classify_historical, group_workloads,
};
use barod::client::PeerUpdate;

use crate::theme::{ThemeKind, ThemePalette};

/// Outcome of handling a keyboard event in the TUI loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    Ignore,
    Redraw,
    Quit,
}

/// Interactive input mode for the bottom status/filter line and switcher panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    Filtering,
    HostSwitcher,
    ReportPreview,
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

#[derive(Debug)]
struct PeerSlot {
    label: HostId,
    status: PeerStatus,
    source_kind: Option<ReplaySourceKind>,
    reported_capacity: Option<usize>,
    reported_tick_ms: Option<u64>,
    history: HistoryStore,
    markers: TaskMarkerStore,
    stabilizer: WorkloadStabilizer,
    playback: PlaybackMode,
    last_poll_error: Option<String>,
    selected_workload_id: Option<String>,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
}

impl PeerSlot {
    fn new(label: HostId, status: PeerStatus, cap: NonZeroUsize) -> Self {
        Self {
            label,
            status,
            source_kind: None,
            reported_capacity: None,
            reported_tick_ms: None,
            history: HistoryStore::new(cap),
            markers: TaskMarkerStore::new(),
            stabilizer: WorkloadStabilizer::new(),
            playback: PlaybackMode::Live,
            last_poll_error: None,
            selected_workload_id: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
        }
    }
}

/// Pure, testable TUI state machine supporting single-host and multi-host peer switching.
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
    pub lens: Lens,
    pub playback: PlaybackMode,
    pub selected_workload_id: Option<String>,
    pub inspector_open: bool,
    pub input_mode: InputMode,
    pub filter_text: String,
    pub palette: ThemePalette,
    pub last_poll_error: Option<String>,
    cached_workloads: Vec<StabilizedWorkload>,
    live_workloads: Vec<StabilizedWorkload>,
    last_stabilized_ts: Option<u64>,
    peers: Vec<PeerSlot>,
    active_host: usize,
    pub host_picker_idx: usize,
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
            lens: Lens::Auto,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            palette,
            last_poll_error: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            peers: vec![PeerSlot::new(
                HostId::localhost(),
                PeerStatus::Local,
                NonZeroUsize::MIN,
            )],
            active_host: 0,
            host_picker_idx: 0,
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
        let mut peers: Vec<PeerSlot> = specs
            .into_iter()
            .map(|(label, status)| PeerSlot::new(label, status, cap))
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
            lens: Lens::Auto,
            playback: PlaybackMode::Live,
            selected_workload_id: None,
            inspector_open: false,
            input_mode: InputMode::Normal,
            filter_text: String::new(),
            palette,
            last_poll_error: None,
            cached_workloads: Vec::new(),
            live_workloads: Vec::new(),
            last_stabilized_ts: None,
            peers,
            active_host: clamped,
            host_picker_idx: clamped,
        }
    }

    /// Initializes TUI state with pre-seeded historical frames (e.g., `--demo`).
    #[must_use]
    pub fn with_history(frames: Vec<SystemSnapshot>, palette: ThemePalette) -> Self {
        let mut state = Self::with_palette(palette);
        for frame in frames {
            state.push_snapshot(frame);
        }
        state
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
        let prev_idx = self.active_host;
        if let Some(prev_slot) = self.peers.get_mut(prev_idx) {
            mem::swap(&mut self.history, &mut prev_slot.history);
            mem::swap(&mut self.markers, &mut prev_slot.markers);
            mem::swap(&mut self.stabilizer, &mut prev_slot.stabilizer);
            mem::swap(&mut self.playback, &mut prev_slot.playback);
            mem::swap(&mut self.last_poll_error, &mut prev_slot.last_poll_error);
            mem::swap(
                &mut self.selected_workload_id,
                &mut prev_slot.selected_workload_id,
            );
            mem::swap(&mut self.cached_workloads, &mut prev_slot.cached_workloads);
            mem::swap(&mut self.live_workloads, &mut prev_slot.live_workloads);
            mem::swap(
                &mut self.last_stabilized_ts,
                &mut prev_slot.last_stabilized_ts,
            );
        }
        if let Some(next_slot) = self.peers.get_mut(next_idx) {
            mem::swap(&mut self.history, &mut next_slot.history);
            mem::swap(&mut self.markers, &mut next_slot.markers);
            mem::swap(&mut self.stabilizer, &mut next_slot.stabilizer);
            mem::swap(&mut self.playback, &mut next_slot.playback);
            mem::swap(&mut self.last_poll_error, &mut next_slot.last_poll_error);
            mem::swap(
                &mut self.selected_workload_id,
                &mut next_slot.selected_workload_id,
            );
            mem::swap(&mut self.cached_workloads, &mut next_slot.cached_workloads);
            mem::swap(&mut self.live_workloads, &mut next_slot.live_workloads);
            mem::swap(
                &mut self.last_stabilized_ts,
                &mut next_slot.last_stabilized_ts,
            );
        }
        self.active_host = next_idx;
        self.host_picker_idx = next_idx;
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
        let options = ReportBuildOptions {
            host_alias,
            requested_lens: self.lens,
            target_ms: self.scrub_timestamp_ms(),
            source_kind,
            history_capacity_frames: self.history.capacity(),
            source_history_capacity_frames,
            advertised_cadence_ms,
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
            } else {
                slot.last_poll_error = err_msg;
            }
        }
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
            {
                slot.label = last.host.id.clone();
            }
            let pinned_ts = self.scrub_timestamp_ms();
            for snap in frames {
                self.history.push(snap);
            }
            self.history.compact_aged_processes(
                AGED_FULL_RECENT_FRAMES,
                AGED_COMPACT_MAX_PROCESSES,
                pinned_ts,
            );
            match self.playback {
                PlaybackMode::Live => self.recompute_workloads(false),
                PlaybackMode::Scrubbed { .. } => {
                    if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                        self.recompute_workloads(true);
                    }
                }
            }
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
        }
        slot.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            pinned_ts,
        );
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
    }

    /// Applies a [`PeerUpdate`] received from `barod::client::MultiHostManager`.
    pub fn apply_peer_update(&mut self, update: PeerUpdate) {
        match update {
            PeerUpdate::Backfill {
                host_idx,
                frames,
                status,
            } => {
                self.set_peer_status(host_idx, status);
                self.push_peer_backfill(host_idx, frames);
            }
            PeerUpdate::Tick {
                host_idx,
                snapshot,
                status,
            } => {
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
        }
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
                let (health, total_power_w) = match latest.map(|s| evaluate(s, self.lens)) {
                    Some(ev) => (ev.health, ev.total_power_w),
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
        match self.playback {
            PlaybackMode::Live => self.recompute_workloads(false),
            PlaybackMode::Scrubbed { .. } => {
                // If the pinned frame was evicted off the left edge, re-evaluate the new oldest frame.
                if self.active_snapshot().map(|s| s.timestamp_ms) != prev_pinned_ts {
                    self.recompute_workloads(true);
                }
            }
        }
    }

    /// Index into [`HistoryStore`] currently displayed (resolved by timestamp when scrubbed).
    #[must_use]
    pub fn active_index(&self) -> Option<usize> {
        if self.history.is_empty() {
            return None;
        }
        match self.playback {
            PlaybackMode::Live => Some(self.history.len().saturating_sub(1)),
            PlaybackMode::Scrubbed { timestamp_ms } => {
                self.history.index_by_timestamp(timestamp_ms)
            }
        }
    }

    /// Active snapshot (live latest or scrubbed historical frame).
    #[must_use]
    pub fn active_snapshot(&self) -> Option<&SystemSnapshot> {
        self.active_index().and_then(|idx| self.history.get(idx))
    }

    /// Evaluated lens, subsystem health, and anomaly view for the active snapshot.
    #[must_use]
    pub fn evaluated(&self) -> Option<EvaluatedView> {
        self.active_snapshot().map(|s| evaluate(s, self.lens))
    }

    /// Moves the time-travel scrub cursor to frame `index` (`None` returns to live).
    pub fn set_scrub_index(&mut self, index: Option<usize>) {
        if let Some(idx) = index {
            let clamped = idx.min(self.history.len().saturating_sub(1));
            if let Some(snap) = self.history.get(clamped) {
                self.playback = PlaybackMode::Scrubbed {
                    timestamp_ms: snap.timestamp_ms,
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
        if let Some(peak_idx) = self.history.find_peak_pressure_index() {
            self.set_scrub_index(Some(peak_idx));
        }
    }

    /// Resumes live streaming at the newest frame.
    pub fn return_to_live(&mut self) {
        self.playback = PlaybackMode::Live;
        self.history.compact_aged_processes(
            AGED_FULL_RECENT_FRAMES,
            AGED_COMPACT_MAX_PROCESSES,
            None,
        );
        self.recompute_workloads(false);
    }

    /// Canonical display-ordered workload rows shared identically by renderer and selection.
    #[must_use]
    pub fn display_workloads(&self) -> Vec<&StabilizedWorkload> {
        let needle = self.filter_text.trim().to_ascii_lowercase();
        self.cached_workloads
            .iter()
            .filter(|w| {
                needle.is_empty()
                    || w.group.label.to_ascii_lowercase().contains(&needle)
                    || w.group.directory.to_ascii_lowercase().contains(&needle)
                    || w.group
                        .session_tag
                        .as_deref()
                        .is_some_and(|tag| tag.to_ascii_lowercase().contains(&needle))
                    || w.group
                        .members
                        .iter()
                        .any(|m| m.name.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Index of the currently selected workload within [`Self::display_workloads`].
    #[must_use]
    pub fn selected_display_index(&self) -> Option<usize> {
        let rows = self.display_workloads();
        if rows.is_empty() {
            return None;
        }
        if let Some(sel_id) = &self.selected_workload_id
            && let Some(pos) = rows.iter().position(|w| &w.group.id == sel_id)
        {
            return Some(pos);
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
            InputMode::ReportPreview => return self.handle_report_preview_key(key),
            InputMode::Normal => {}
        }

        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        if key.kind == KeyEventKind::Repeat {
            if !plain_mod {
                return LoopAction::Ignore;
            }
            return self.handle_repeat_key(key.code);
        }
        if !plain_mod {
            return LoopAction::Ignore;
        }
        self.handle_normal_key(key.code)
    }

    fn handle_normal_key(&mut self, code: KeyCode) -> LoopAction {
        match code {
            KeyCode::Char('q') => return LoopAction::Quit,
            KeyCode::Char('h' | 'H') => {
                self.host_picker_idx = self.active_host;
                self.input_mode = InputMode::HostSwitcher;
                return LoopAction::Redraw;
            }
            KeyCode::Tab if self.peers.len() > 1 => {
                let next = (self.active_host + 1) % self.peers.len();
                self.switch_host(next);
                return LoopAction::Redraw;
            }
            KeyCode::Char(ch @ ('1' | '2' | '3' | '4')) => {
                if let Some(lens) = Lens::from_key(ch) {
                    self.lens = lens;
                    return LoopAction::Redraw;
                }
                return LoopAction::Ignore;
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
            KeyCode::Char('l' | 'L') => {
                self.return_to_live();
                return LoopAction::Redraw;
            }
            KeyCode::Char('/') if self.active_snapshot().is_some() => {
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
            KeyCode::Enter => {
                if self.selected_workload().is_some() {
                    self.inspector_open = !self.inspector_open;
                    return LoopAction::Redraw;
                }
            }
            KeyCode::Esc => {
                if self.inspector_open {
                    self.inspector_open = false;
                    return LoopAction::Redraw;
                } else if !self.filter_text.is_empty() {
                    self.filter_text.clear();
                    self.reconcile_selection();
                    return LoopAction::Redraw;
                }
            }
            _ => {}
        }

        LoopAction::Ignore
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
                LoopAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') if plain_mod => {
                self.host_picker_idx = self.host_picker_idx.saturating_sub(1);
                LoopAction::Redraw
            }
            KeyCode::Tab if plain_mod => {
                self.host_picker_idx = (self.host_picker_idx + 1) % count;
                LoopAction::Redraw
            }
            KeyCode::Enter if plain_mod && is_press => {
                let target = self.host_picker_idx;
                self.input_mode = InputMode::Normal;
                self.switch_host(target);
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> LoopAction {
        let plain_mod = key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Esc | KeyCode::Enter if key.kind == KeyEventKind::Press => {
                self.input_mode = InputMode::Normal;
                LoopAction::Redraw
            }
            KeyCode::Backspace => {
                let _ = self.filter_text.pop();
                self.reconcile_selection();
                LoopAction::Redraw
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.filter_text.clear();
                self.reconcile_selection();
                LoopAction::Redraw
            }
            KeyCode::Char(ch) if plain_mod && key.kind == KeyEventKind::Press => {
                self.filter_text.push(ch);
                self.reconcile_selection();
                LoopAction::Redraw
            }
            _ => LoopAction::Ignore,
        }
    }

    fn step_scrub(&mut self, delta: isize) {
        let Some(cur) = self.active_index() else {
            return;
        };
        let last = self.history.len().saturating_sub(1);
        let next = cur.saturating_add_signed(delta).min(last);
        if delta > 0 && next >= last {
            self.return_to_live();
        } else {
            self.set_scrub_index(Some(next));
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let rows = self.display_workloads();
        let count = rows.len();
        if count == 0 {
            self.selected_workload_id = None;
            return;
        }
        let cur = self.selected_display_index().unwrap_or(0);
        let next = cur.saturating_add_signed(delta).min(count - 1);
        self.selected_workload_id = rows.get(next).map(|w| w.group.id.clone());
    }

    fn recompute_workloads(&mut self, historical: bool) {
        let Some(snap) = self.active_snapshot() else {
            self.cached_workloads.clear();
            self.selected_workload_id = None;
            return;
        };
        let snap_ts = snap.timestamp_ms;
        if !historical && self.last_stabilized_ts == Some(snap_ts) {
            self.cached_workloads = self.live_workloads.clone();
            self.reconcile_selection();
            return;
        }
        let eval = evaluate(snap, self.lens);
        let groups = group_workloads(&snap.processes);
        self.cached_workloads = if historical {
            classify_historical(groups, eval.pressure_context)
        } else {
            self.last_stabilized_ts = Some(snap_ts);
            let updated = self.stabilizer.update(groups, eval.pressure_context);
            self.live_workloads.clone_from(&updated);
            updated
        };
        self.reconcile_selection();
    }

    fn reconcile_selection(&mut self) {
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
