//! Desktop GUI `--debug-state` JSON introspection, `baro://` URL-scheme handoff routing,
//! and bounded async URL delivery for GPUI `on_open_urls`.

use std::collections::VecDeque;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use baro_core::handoff::{
    DEBUG_STATE_SCHEMA_ID, DEBUG_STATE_SCHEMA_VERSION, DebugCursorMode, DebugCursorState,
    DebugGapState, DebugHandoffState, DebugHostEntry, DebugInterface, DebugPinnedPair,
    DebugSelectionState, DebugStateSnapshot, DebugWindowState, HandoffError, HandoffRequest,
    HistoryCursorTarget, debug_transport_tag, find_matching_workload_id, offline_report_debug_host,
    peer_status_tag, resolve_handoff_lens_index, resolve_history_cursor, sanitize_debug_host_label,
    sanitize_debug_lens_name, sanitize_debug_workload_id, sanitize_debug_workload_label,
    sanitize_debug_workload_marker, write_debug_state_file,
};
use baro_core::hosts::PeerStatus;

use crate::actions::GuiAction;
use crate::state::GuiState;
use crate::view::BaroGuiView;

const MAX_PENDING_HANDOFF_URLS: usize = 16;

/// Live GPUI window dimensions, scale factor, and focus state captured during render.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DebugWindowMetrics {
    pub width_px: f32,
    pub height_px: f32,
    pub scale_factor: f32,
    pub focused: bool,
    pub visible: bool,
}

/// Configuration for desktop `--debug-state` and `--debug-state-out` emission.
#[derive(Debug, Clone)]
pub struct GuiDebugStateConfig {
    /// When `true`, emit one rendered snapshot and request a clean app quit.
    pub one_shot: bool,
    /// Optional atomic output file path (when `None`, writes JSON to stdout).
    pub out_path: Option<PathBuf>,
    /// Optional error slot populated when one-shot `--debug-state` emission fails so `main`
    /// exits non-zero instead of silently returning `0`.
    pub exit_error_slot: Option<Arc<Mutex<Option<String>>>>,
}

#[derive(Debug, Default)]
struct UrlQueueInner {
    urls: VecDeque<String>,
    closed: bool,
    waker: Option<Waker>,
}

/// Bounded wake-driven queue bridging GPUI's `Application::on_open_urls` callback into
/// the foreground UI event loop without polling.
#[derive(Debug, Clone, Default)]
pub struct HandoffUrlQueue {
    inner: Arc<Mutex<UrlQueueInner>>,
}

impl HandoffUrlQueue {
    /// Creates an empty open URL queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueues incoming platform URLs, dropping oldest entries if bounded capacity is exceeded.
    pub fn push_all(&self, urls: impl IntoIterator<Item = String>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.closed {
            return;
        }
        for url in urls {
            if guard.urls.len() >= MAX_PENDING_HANDOFF_URLS {
                let _ = guard.urls.pop_front();
            }
            guard.urls.push_back(url);
        }
        if let Some(waker) = guard.waker.take() {
            waker.wake();
        }
    }

    /// Closes the queue and wakes any waiting foreground receiver so shutdown exits promptly.
    pub fn close(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
        if let Some(waker) = guard.waker.take() {
            waker.wake();
        }
    }

    /// Awaits the next queued URL, or `None` once closed and drained.
    #[must_use]
    pub fn recv(&self) -> HandoffUrlRecv {
        HandoffUrlRecv {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Future returned by [`HandoffUrlQueue::recv`].
#[derive(Debug)]
pub struct HandoffUrlRecv {
    inner: Arc<Mutex<UrlQueueInner>>,
}

impl Future for HandoffUrlRecv {
    type Output = Option<String>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(url) = guard.urls.pop_front() {
            return Poll::Ready(Some(url));
        }
        if guard.closed {
            return Poll::Ready(None);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Applies a validated [`HandoffRequest`] onto [`GuiState`] while strictly guarding offline mode.
///
/// Offline `--open-report` sessions refuse all host switches, live connections, or timeline jumps.
#[must_use]
pub fn apply_handoff_to_gui_state(
    state: &mut GuiState,
    request: &HandoffRequest,
    offline_mode: bool,
) -> DebugHandoffState {
    if offline_mode || state.is_offline_report_session() {
        return DebugHandoffState::from_request(
            request,
            false,
            Some(String::from("Handoff URL ignored in offline report mode")),
        );
    }

    let mut notices: Vec<String> = Vec::new();
    if let Some(target_host) = request.host.as_deref() {
        let Some(idx) = find_gui_host_index(state, target_host) else {
            let safe_host = sanitize_debug_host_label(target_host);
            let msg = format!("Handoff host `{safe_host}` is not configured in this session");
            state.host_notice = Some(msg.clone());
            return DebugHandoffState::from_request(request, false, Some(msg));
        };
        state.select_host(idx);
    }

    if let Some(raw_lens) = request.lens.as_deref() {
        if let Some(idx) = resolve_handoff_lens_index(&state.lenses, raw_lens) {
            state.set_lens(idx);
        } else {
            let safe_lens = sanitize_debug_lens_name(raw_lens);
            notices.push(format!("Unknown or hidden handoff lens `{safe_lens}`"));
        }
    }

    let mut time_unavailable = false;
    match resolve_history_cursor(state.history(), request) {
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
            notices.push(format!(
                "Requested sample at {missing_timestamp_ms} ms is unavailable in retained history"
            ));
        }
        HistoryCursorTarget::Single { index, .. } => {
            scrub_gui_to_index(state, index);
        }
        HistoryCursorTarget::Pair {
            baseline_index,
            target_index,
            ..
        } => {
            scrub_gui_to_index(state, baseline_index);
            state.apply_action(GuiAction::PinSample);
            step_gui_to_index(state, target_index);
        }
    }

    if let Some(marker) = request.workload.as_deref() {
        let matched =
            find_matching_workload_id(state.active_view().workloads, marker).map(str::to_owned);
        if let Some(id) = matched {
            state.select_workload(id, false);
        } else {
            let safe_marker = sanitize_debug_workload_marker(marker);
            notices.push(format!(
                "Workload marker `{safe_marker}` not active in current sample"
            ));
        }
    }

    let notice = (!notices.is_empty()).then(|| notices.join("; "));
    DebugHandoffState::from_request(request, !time_unavailable, notice)
}

/// Returns `true` when `state`'s active host matches `alias` (or `alias` is `None`).
#[must_use]
pub fn gui_active_host_matches_handoff(state: &GuiState, alias: Option<&str>) -> bool {
    let Some(alias) = alias else {
        return true;
    };
    find_gui_host_index(state, alias) == Some(state.active_host_index())
}

fn find_gui_host_index(state: &GuiState, alias: &str) -> Option<usize> {
    let summaries = state.peer_summaries();
    if let Some(peer) = summaries.iter().find(|p| p.label.as_str() == alias) {
        return Some(peer.host_idx);
    }
    if let Some(peer) = summaries
        .iter()
        .find(|p| p.label.as_str().eq_ignore_ascii_case(alias))
    {
        return Some(peer.host_idx);
    }
    if alias.eq_ignore_ascii_case("local") {
        return summaries
            .iter()
            .find(|p| {
                matches!(
                    p.status,
                    PeerStatus::Local | PeerStatus::LocalFallback { .. }
                )
            })
            .map(|p| p.host_idx);
    }
    None
}

fn scrub_gui_to_index(state: &mut GuiState, target_idx: usize) {
    state.return_to_live();
    state.toggle_pause();
    step_gui_to_index(state, target_idx);
}

fn step_gui_to_index(state: &mut GuiState, target_idx: usize) {
    let Some(cur) = state.active_index() else {
        return;
    };
    if cur == target_idx {
        return;
    }
    let delta = isize::try_from(target_idx)
        .unwrap_or(isize::MAX)
        .saturating_sub(isize::try_from(cur).unwrap_or(0));
    state.step_scrub(delta);
}

/// Builds a versioned, sanitized [`DebugStateSnapshot`] from [`BaroGuiView`].
#[must_use]
pub fn build_gui_debug_state(
    view: &BaroGuiView,
    metrics: Option<DebugWindowMetrics>,
) -> DebugStateSnapshot {
    let state = &view.state;
    let offline_mode = view.is_offline_report_mode();
    let is_demo = view.is_demo_source();
    let active_idx = state.active_host_index();
    let active_view = state.active_view();

    let (active_host, hosts) = if offline_mode {
        offline_report_debug_host(state.report_preview())
    } else {
        let peers = state.peer_summaries();
        let active_label = Some(sanitize_debug_host_label(active_view.host_label));
        let hosts = peers
            .iter()
            .map(|peer| DebugHostEntry {
                index: peer.host_idx,
                label: sanitize_debug_host_label(peer.label.as_str()),
                active: peer.host_idx == active_idx,
                status: peer_status_tag(&peer.status).to_owned(),
                transport: debug_transport_tag(&peer.status, peer.primary_transport, is_demo),
                health: peer.health.label().to_owned(),
                frame_count: peer.frame_count,
            })
            .collect();
        (active_label, hosts)
    };

    let requested_lens = sanitize_debug_lens_name(state.lenses.label(state.lens));
    let active_lens = sanitize_debug_lens_name(&state.lens_label());

    let raw_workload_id = state.selected_workload_id.as_deref();
    let selection = DebugSelectionState {
        workload_id: raw_workload_id.map(sanitize_debug_workload_id),
        workload_label: active_view
            .selected_workload
            .map(|row| sanitize_debug_workload_label(&row.group.display_name(), raw_workload_id)),
        workload_marker: view
            .handoff_state()
            .and_then(|handoff| handoff.requested_workload.as_deref())
            .map(sanitize_debug_workload_marker),
        filter_active: false,
        filter_len: 0,
        inspector_open: state.inspector_open,
    };

    let active_ts = active_view.snapshot.map(|s| s.timestamp_ms);
    let pinned_pair = state.pinned_time().map(|baseline_ms| {
        let comparison_ready = state.changes().is_some()
            || active_ts.is_some_and(|target| {
                baseline_ms < target && state.history().exact_index(baseline_ms).is_some()
            });
        DebugPinnedPair {
            baseline_ms,
            target_ms: active_ts,
            comparison_ready,
        }
    });

    let cursor = DebugCursorState {
        mode: if state.is_scrubbed() {
            DebugCursorMode::Scrubbed
        } else {
            DebugCursorMode::Live
        },
        active_timestamp_ms: active_ts,
        active_index: state.active_index(),
        history_len: state.history().len(),
        pinned_pair,
    };

    let window = metrics.map(|m| DebugWindowState {
        width: m.width_px,
        height: m.height_px,
        scale_factor: Some(m.scale_factor),
        focused: m.focused,
        visible: m.visible,
        rail_collapsed: state.rail_collapsed || state.is_rail_auto_collapsed(),
    });

    DebugStateSnapshot {
        schema: String::from(DEBUG_STATE_SCHEMA_ID),
        schema_version: DEBUG_STATE_SCHEMA_VERSION,
        interface: DebugInterface::Gui,
        window,
        active_host,
        hosts,
        active_lens,
        requested_lens,
        selection,
        cursor,
        gaps: DebugGapState::from_markers(state.active_stale_gaps()),
        offline_mode,
        modal: view.active_modal_name().map(str::to_owned),
        active_streams: view.active_stream_summary(),
        handoff: view.handoff_state().cloned(),
        shutdown: view.shutdown_report().cloned(),
    }
}

/// Validates and emits a desktop [`DebugStateSnapshot`] to `out_path` (atomically) or stdout.
///
/// # Errors
/// Returns [`HandoffError`] if validation, serialization, or I/O fails.
pub fn emit_gui_debug_state(
    snapshot: &DebugStateSnapshot,
    out_path: Option<&Path>,
) -> Result<String, HandoffError> {
    let payload = snapshot.to_json_pretty()?;
    if let Some(path) = out_path {
        let _ = write_debug_state_file(path, snapshot)?;
        return Ok(payload);
    }
    let mut out = std::io::stdout().lock();
    out.write_all(payload.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush())
        .map_err(|err| HandoffError::Io(err.to_string()))?;
    Ok(payload)
}
