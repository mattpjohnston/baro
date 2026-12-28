//! CLI/TUI `--debug-state` JSON introspection, `baro://` handoff routing, and RAII shutdown guard.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use clap::{Args, ValueEnum};

use baro_core::handoff::{
    DEBUG_STATE_SCHEMA_ID, DEBUG_STATE_SCHEMA_VERSION, DebugCursorMode, DebugCursorState,
    DebugGapState, DebugHandoffState, DebugHostEntry, DebugInterface, DebugPinnedPair,
    DebugSelectionState, DebugStateSnapshot, DebugStreamSummary, DebugWindowState, HandoffError,
    HandoffRequest, HistoryCursorTarget, ShutdownReason, ShutdownReport, debug_transport_tag,
    evaluate_window_close_shutdown, find_matching_workload_id,
    format_handoff_missing_workload_notice, format_handoff_unavailable_sample_notice,
    offline_report_debug_host, peer_status_tag, resolve_handoff_lens_index, resolve_history_cursor,
    sanitize_debug_host_label, sanitize_debug_lens_name, sanitize_debug_workload_id,
    sanitize_debug_workload_label, sanitize_debug_workload_marker, summarize_debug_streams,
    write_debug_state_file,
};
use baro_core::hosts::PeerStatus;
use baro_core::sim::SimScenario;
use barod::client::MultiHostManager;

use crate::app::{AppState, ComparisonState};
use crate::theme::ThemeKind;

/// Demo simulation scenario flag shared by `baro open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OpenDemoScenario {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl From<OpenDemoScenario> for SimScenario {
    fn from(val: OpenDemoScenario) -> Self {
        match val {
            OpenDemoScenario::Ml => Self::MlDataloader,
            OpenDemoScenario::Agents => Self::AgentsMemory,
            OpenDemoScenario::Gaming => Self::GamingStutter,
        }
    }
}

/// Arguments for `baro open <baro://...>`.
#[derive(Debug, Clone, Args)]
// REASON(2026-12-28): Clap subcommand flags map directly to independent CLI options.
#[allow(clippy::struct_excessive_bools)]
pub struct OpenArgs {
    /// Validated `baro://` handoff URI (`baro://host/<alias>?...` or `baro://open?...`).
    #[arg(value_name = "BARO_URI")]
    pub uri: String,

    /// Use deterministic simulated telemetry instead of live OS counters or remote hosts.
    #[arg(long)]
    pub demo: bool,

    /// Populate all three simulated demo hosts (`mbp-m4`, `linux-ml`, `win-gaming`).
    #[arg(long)]
    pub demo_multi_host: bool,

    /// Simulation scenario override when `--demo` is enabled.
    #[arg(long, value_enum)]
    pub demo_scenario: Option<OpenDemoScenario>,

    /// Disable automatic startup of the local `barod` daemon.
    #[arg(long)]
    pub no_autostart: bool,

    /// Resolve the handoff noninteractively and exit immediately.
    #[arg(long)]
    pub once: bool,

    /// Emit the resolved snapshot as JSON to stdout (pair with `--once`).
    #[arg(long, requires = "once")]
    pub json: bool,

    /// Emit structured `baro.debug_state.v1` JSON introspection and exit cleanly.
    #[arg(long)]
    pub debug_state: bool,

    /// Write structured `baro.debug_state.v1` JSON atomically to `PATH`.
    #[arg(long, value_name = "PATH")]
    pub debug_state_out: Option<PathBuf>,

    /// Built-in color theme for interactive TUI launch.
    #[arg(long, value_enum, default_value_t = ThemeKind::Inherit)]
    pub theme: ThemeKind,

    /// Optional Ghostty color theme file overriding `--theme`.
    #[arg(long)]
    pub theme_file: Option<PathBuf>,

    /// Polling interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    pub tick_ms: u64,

    /// Optional NDJSON file of scoped task boundary markers for inspection.
    #[arg(long)]
    pub markers_file: Option<PathBuf>,
}

/// Error returned while routing a validated `baro://` handoff request against TUI/CLI state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffRouteError {
    Usage(String),
    Runtime(String),
}

impl std::fmt::Display for HandoffRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for HandoffRouteError {}

/// Applies a validated [`HandoffRequest`] to `state`, selecting host, lens, window, and workload.
///
/// Never connects to unconfigured endpoints or exits offline report mode.
///
/// # Errors
/// Returns [`HandoffRouteError`] if the requested host or lens is unknown/hidden.
pub fn apply_handoff_to_tui_state(
    state: &mut AppState,
    request: &HandoffRequest,
) -> Result<DebugHandoffState, HandoffRouteError> {
    if state.is_offline_only() {
        let handoff = DebugHandoffState::from_request(
            request,
            false,
            Some(String::from("Handoff URI ignored in offline report mode")),
        );
        state.set_handoff_state(handoff.clone());
        return Ok(handoff);
    }

    if let Some(target_host) = request.host.as_deref() {
        let idx = find_tui_host_index(state, target_host).ok_or_else(|| {
            HandoffRouteError::Runtime(format!(
                "unknown host `{target_host}` (add via `baro hosts add` before opening via `baro://`)"
            ))
        })?;
        state.switch_host(idx);
    }

    if let Some(raw_lens) = request.lens.as_deref() {
        let idx = resolve_handoff_lens_index(&state.lenses, raw_lens).ok_or_else(|| {
            HandoffRouteError::Usage(format!(
                "unknown or hidden lens `{raw_lens}` (inspect available lenses with `baro lenses list`)"
            ))
        })?;
        state.set_lens(idx);
    }

    let mut notices: Vec<String> = Vec::new();
    let mut time_unavailable = false;
    match resolve_history_cursor(&state.history, request) {
        HistoryCursorTarget::Live => {}
        HistoryCursorTarget::EmptyHistory => {
            notices.push(String::from(
                "Requested time window pending telemetry samples",
            ));
        }
        HistoryCursorTarget::Unavailable {
            missing_timestamp_ms,
        } => {
            time_unavailable = true;
            let msg = format_handoff_unavailable_sample_notice(missing_timestamp_ms);
            state.host_notice = Some(msg.clone());
            notices.push(msg);
        }
        HistoryCursorTarget::Single { index, .. } => {
            state.set_scrub_index(Some(index));
        }
        HistoryCursorTarget::Pair {
            baseline_index,
            target_index,
            ..
        } => {
            state.set_scrub_index(Some(baseline_index));
            let _ = state.pin_baseline();
            state.set_scrub_index(Some(target_index));
        }
    }

    if let Some(marker) = request.workload.as_deref() {
        let matched =
            find_matching_workload_id(state.display_workloads(), marker).map(str::to_owned);
        if let Some(id) = matched {
            state.selected_workload_id = Some(id);
        } else {
            notices.push(format_handoff_missing_workload_notice(marker));
        }
    }

    let notice = (!notices.is_empty()).then(|| notices.join("; "));
    let handoff = DebugHandoffState::from_request(request, !time_unavailable, notice);
    state.set_handoff_state(handoff.clone());
    Ok(handoff)
}

fn find_tui_host_index(state: &AppState, alias: &str) -> Option<usize> {
    let summaries = state.peer_summaries();
    if let Some(idx) = summaries
        .iter()
        .position(|peer| peer.label.as_str() == alias)
    {
        return Some(idx);
    }
    if let Some(idx) = summaries
        .iter()
        .position(|peer| peer.label.as_str().eq_ignore_ascii_case(alias))
    {
        return Some(idx);
    }
    if alias.eq_ignore_ascii_case("local") {
        return summaries.iter().position(|peer| {
            matches!(
                peer.status,
                PeerStatus::Local | PeerStatus::LocalFallback { .. }
            )
        });
    }
    None
}

/// Builds a versioned, sanitized [`DebugStateSnapshot`] from [`AppState`].
#[must_use]
pub fn build_tui_debug_state(
    state: &AppState,
    interface: DebugInterface,
    window: Option<DebugWindowState>,
    streams_detached: bool,
) -> DebugStateSnapshot {
    let summaries = state.peer_summaries();
    let offline_mode = state.is_offline_only();
    let active_idx = state.active_host_index();
    let is_demo = state.is_demo_mode();

    let (active_host, hosts) = if offline_mode {
        offline_report_debug_host(state.report_preview.as_ref())
    } else {
        let active_label = state.active_host_label().map(sanitize_debug_host_label);
        let hosts = summaries
            .iter()
            .enumerate()
            .map(|(idx, peer)| DebugHostEntry {
                index: idx,
                label: sanitize_debug_host_label(peer.label.as_str()),
                active: idx == active_idx,
                status: peer_status_tag(&peer.status).to_owned(),
                transport: debug_transport_tag(&peer.status, state.peer_transport(idx), is_demo),
                health: peer.health.label().to_owned(),
                frame_count: peer.frame_count,
            })
            .collect();
        (active_label, hosts)
    };

    let requested_lens = sanitize_debug_lens_name(state.lenses.label(state.active_lens_index()));
    let active_lens = state.evaluated().map_or_else(
        || requested_lens.clone(),
        |ev| sanitize_debug_lens_name(&ev.label),
    );

    let trimmed_filter = state.filter_text.trim();
    let raw_workload_id = state.selected_workload_id.as_deref();
    let selection = DebugSelectionState {
        workload_id: raw_workload_id.map(sanitize_debug_workload_id),
        workload_label: state
            .selected_workload()
            .map(|row| sanitize_debug_workload_label(&row.group.display_name(), raw_workload_id)),
        workload_marker: state
            .handoff_state()
            .and_then(|handoff| handoff.requested_workload.as_deref())
            .map(sanitize_debug_workload_marker),
        filter_active: !trimmed_filter.is_empty(),
        filter_len: trimmed_filter.chars().count(),
        inspector_open: state.inspector_open,
    };

    let pinned_pair = state.pinned_baseline().map(|pin| {
        let comparison_ready = matches!(state.comparison_state(), ComparisonState::Ready { .. });
        DebugPinnedPair {
            baseline_ms: pin.timestamp_ms,
            target_ms: state.active_snapshot().map(|s| s.timestamp_ms),
            comparison_ready,
        }
    });

    let cursor = DebugCursorState {
        mode: if state.is_scrubbed() {
            DebugCursorMode::Scrubbed
        } else {
            DebugCursorMode::Live
        },
        active_timestamp_ms: state.active_snapshot().map(|s| s.timestamp_ms),
        active_index: state.active_index(),
        history_len: state.history.len(),
        pinned_pair,
    };

    let detached = streams_detached
        || state
            .shutdown_report()
            .is_some_and(|report| report.remaining_streams == 0 && !report.kept_alive_in_tray);
    let active_streams = summarize_debug_streams(
        summaries.iter().map(|peer| &peer.status),
        is_demo,
        offline_mode,
        detached,
    );

    DebugStateSnapshot {
        schema: String::from(DEBUG_STATE_SCHEMA_ID),
        schema_version: DEBUG_STATE_SCHEMA_VERSION,
        interface,
        window,
        active_host,
        hosts,
        active_lens,
        requested_lens,
        selection,
        cursor,
        gaps: DebugGapState::from_markers(state.active_stale_gaps()),
        offline_mode,
        modal: state.active_modal_name().map(str::to_owned),
        active_streams,
        handoff: state.handoff_state().cloned(),
        shutdown: state.shutdown_report().cloned(),
    }
}

/// Validates and writes a [`DebugStateSnapshot`] to `out_path` (atomically) or `out`.
///
/// # Errors
/// Returns [`HandoffError`] if validation, serialization, or I/O fails.
pub fn emit_debug_state(
    snapshot: &DebugStateSnapshot,
    out_path: Option<&Path>,
    out: &mut impl Write,
) -> Result<(), HandoffError> {
    if let Some(path) = out_path {
        let _ = write_debug_state_file(path, snapshot)?;
        return Ok(());
    }
    let payload = snapshot.to_json_pretty()?;
    out.write_all(payload.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush())
        .map_err(|err| HandoffError::Io(err.to_string()))
}

/// Applies the result of a continuous TUI `--debug-state-out` write to [`AppState::debug_state_notice`].
///
/// Returns `true` when the visible notice changed so the caller schedules an immediate redraw
/// (both when surfacing an error and when clearing it after write recovery).
pub fn sync_tui_debug_state_write_result(
    state: &mut AppState,
    result: Result<(), HandoffError>,
    last_write_error: &mut Option<String>,
) -> bool {
    match result {
        Ok(()) => {
            *last_write_error = None;
            state.debug_state_notice.take().is_some()
        }
        Err(err) => {
            *last_write_error = Some(err.to_string());
            if state.debug_state_notice.is_none() {
                state.debug_state_notice =
                    Some(String::from("Could not write debug state output file"));
                true
            } else {
                false
            }
        }
    }
}

/// Default maximum time [`TuiSessionGuard::detach`] waits for background peer joins before
/// returning control to terminal teardown (stalled connect/startup workers finish on the reaper).
pub const DEFAULT_TUI_DETACH_BUDGET: Duration = Duration::from_millis(250);

/// RAII shutdown guard ensuring TUI `MultiHostManager` streams and SSH helpers detach cleanly
/// on normal quit, early error return, or drop without blocking terminal teardown on stalled peers.
#[derive(Debug)]
pub struct TuiSessionGuard {
    manager: Option<MultiHostManager>,
    streams_snapshot: DebugStreamSummary,
    report: Option<ShutdownReport>,
    detach_budget: Duration,
}

impl TuiSessionGuard {
    /// Wraps an active [`MultiHostManager`] along with its current [`DebugStreamSummary`].
    #[must_use]
    pub const fn new(manager: MultiHostManager, streams: DebugStreamSummary) -> Self {
        Self {
            manager: Some(manager),
            streams_snapshot: streams,
            report: None,
            detach_budget: DEFAULT_TUI_DETACH_BUDGET,
        }
    }

    /// Configures the bounded wait budget for joining peer workers on detach.
    #[must_use]
    pub const fn with_detach_budget(mut self, budget: Duration) -> Self {
        self.detach_budget = budget;
        self
    }

    /// Updates the tracked stream summary as live peers connect or disconnect.
    pub fn update_streams(&mut self, streams: DebugStreamSummary) {
        if self.manager.is_some() {
            self.streams_snapshot = streams;
        }
    }

    /// Mutable access to the underlying [`MultiHostManager`] while attached.
    pub const fn manager_mut(&mut self) -> Option<&mut MultiHostManager> {
        self.manager.as_mut()
    }

    /// Number of currently active streams still owned by this guard (`0` after detach).
    #[must_use]
    pub const fn active_stream_count(&self) -> usize {
        if self.manager.is_some() {
            self.streams_snapshot.total
        } else {
            0
        }
    }

    /// Whether all managed sessions have already been detached from this guard.
    #[must_use]
    pub const fn is_detached(&self) -> bool {
        self.manager.is_none()
    }

    /// Idempotently detaches and retires the [`MultiHostManager`] on a short-lived background
    /// reaper thread with a bounded wait so stalled TCP connects never block TUI teardown.
    pub fn detach(&mut self, reason: ShutdownReason) -> ShutdownReport {
        if let Some(existing) = &self.report {
            return existing.clone();
        }
        let mut report = evaluate_window_close_shutdown(false, &self.streams_snapshot, reason);
        if let Some(manager) = self.manager.take() {
            manager.set_consumer_active(false);
            manager.signal_shutdown();
            let slot = Arc::new(Mutex::new(Some(manager)));
            let worker_slot = Arc::clone(&slot);
            let (tx, rx) = mpsc::sync_channel::<()>(1);
            let spawned = thread::Builder::new()
                .name(String::from("baro-tui-reap"))
                .spawn(move || {
                    let mgr = worker_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    drop(mgr);
                    let _ = tx.send(());
                });
            if spawned.is_ok() {
                if rx.recv_timeout(self.detach_budget).is_err() && report.notice.is_none() {
                    report.notice = Some(String::from(
                        "Detached active streams cleanly (background teardown continuing)",
                    ));
                }
            } else if let Some(mgr) = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                mgr.detach_without_joining();
            }
        }
        self.streams_snapshot.detached = true;
        self.report = Some(report.clone());
        report
    }
}

impl Drop for TuiSessionGuard {
    fn drop(&mut self) {
        let _ = self.detach(ShutdownReason::SignalOrDrop);
    }
}
