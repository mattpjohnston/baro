use std::collections::VecDeque;

use baro_core::history::{HistoryFrameRef, HistoryStore};
use baro_core::lens::{
    EvaluatedView, SubsystemStates, evaluate_frame_health, evaluate_frame_metrics_health,
    evaluate_subsystems,
};
use baro_core::markers::{MarkerKind, TaskMarkerStore};
use baro_core::presentation::{HistoryPeaks, history_span};
use baro_core::profiles::Metric;
use baro_core::types::{HealthState, SystemSnapshot};

const MAX_RIBBON_POINTS: usize = 300;
const MAX_RIBBON_MARKER_TICKS: usize = 64;

/// Cached per-frame normalized ribbon scalars and USE states computed once on snapshot ingest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonFrameSummary {
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub gpu_busy_pct: Option<f32>,
    pub frametime_ms: Option<f32>,
    pub frame_health: HealthState,
    pub io_busy_pct: f32,
    pub subsystems: SubsystemStates,
}

impl RibbonFrameSummary {
    /// Extracts ribbon track values and subsystem USE states once per telemetry tick.
    #[must_use]
    pub fn from_snapshot(snap: &SystemSnapshot) -> Self {
        let gpu_busy_pct = snap
            .gpus
            .iter()
            .map(|g| g.busy_pct.value())
            .reduce(f32::max);
        Self {
            cpu_pct: snap.cpu.total_pct.value(),
            mem_pct: snap.memory.used_pct.value(),
            gpu_busy_pct,
            frame_health: evaluate_frame_health(snap),
            frametime_ms: snap.frame.as_ref().map(|f| f.frametime_ms.value()),
            io_busy_pct: snap.storage.busy_pct.value(),
            subsystems: evaluate_subsystems(snap),
        }
    }

    /// Extracts ribbon track values and subsystem USE states from a zero-alloc frame view.
    #[must_use]
    pub fn from_frame(frame: HistoryFrameRef<'_>) -> Self {
        let gpu_busy_pct = frame
            .gpus()
            .iter()
            .map(|g| g.busy_pct.value())
            .reduce(f32::max);
        Self {
            cpu_pct: frame.cpu().total_pct.value(),
            mem_pct: frame.memory().used_pct.value(),
            gpu_busy_pct,
            frame_health: evaluate_frame_metrics_health(frame.frame()),
            frametime_ms: frame.frame().map(|f| f.frametime_ms.value()),
            io_busy_pct: frame.storage().busy_pct.value(),
            subsystems: frame.default_subsystems(),
        }
    }

    /// Whether this cached frame had any non-healthy subsystem.
    #[must_use]
    pub fn is_spike(self) -> bool {
        self.subsystems.has_non_healthy()
    }

    fn cpu_sample(self) -> RibbonSample {
        RibbonSample {
            norm: Some(normalize_pct(self.cpu_pct)),
            state: self.subsystems.cpu,
        }
    }

    fn mem_sample(self) -> RibbonSample {
        RibbonSample {
            norm: Some(normalize_pct(self.mem_pct)),
            state: self.subsystems.memory,
        }
    }

    fn gpu_sample(self, frametime_mode: bool) -> RibbonSample {
        let norm = if frametime_mode {
            self.frametime_ms.map(|ft| (ft / 24.0).clamp(0.0, 1.0))
        } else {
            self.gpu_busy_pct.map(normalize_pct)
        };
        RibbonSample {
            norm,
            state: if frametime_mode {
                self.frame_health
            } else {
                self.subsystems.gpu
            },
        }
    }

    fn net_sample(self) -> RibbonSample {
        RibbonSample {
            norm: Some(if self.subsystems.network == HealthState::Healthy {
                0.0
            } else {
                1.0
            }),
            state: self.subsystems.network,
        }
    }

    fn io_sample(self) -> RibbonSample {
        RibbonSample {
            norm: Some(normalize_pct(self.io_busy_pct)),
            state: self.subsystems.storage,
        }
    }
}

/// Single normalized track sample colored by semantic exception state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonSample {
    pub norm: Option<f32>,
    pub state: HealthState,
}

/// Series and historical peak for one track of the signature Pressure Ribbon.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonTrackData {
    pub metric: Metric,
    pub label: &'static str,
    pub peak: String,
    pub state: HealthState,
    pub samples: Vec<RibbonSample>,
}

/// Optional task-boundary tick positioned inside the Pressure Ribbon canvas without moving controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonMarkerTick {
    pub ratio: f32,
    pub kind: MarkerKind,
}

/// Complete five-track Pressure Ribbon snapshot aligned to the scrub cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonSnapshot {
    pub tracks: [RibbonTrackData; 5],
    pub span_label: String,
    pub cursor_ratio: f32,
    pub offset_label: String,
    pub is_live: bool,
    pub marker_ticks: Vec<RibbonMarkerTick>,
}

#[derive(Debug)]
pub(crate) struct RibbonViewport {
    pub(crate) end_timestamp_ms: u64,
    pub(crate) original_len: usize,
    span_label: String,
}

impl RibbonViewport {
    pub(crate) fn capture(history: &HistoryStore) -> Option<Self> {
        Some(Self {
            end_timestamp_ms: history.latest()?.timestamp_ms,
            original_len: history.len(),
            span_label: history_span(history),
        })
    }

    pub(crate) fn retained_len(&self, history: &HistoryStore) -> usize {
        history
            .exact_index(self.end_timestamp_ms)
            .map_or(0, |idx| idx + 1)
    }
}

/// Builds the five-track GPU Pressure Ribbon spanning the full retained [`HistoryStore`] window.
#[must_use]
pub fn build_ribbon(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    active_index: Option<usize>,
    active_eval: Option<&EvaluatedView>,
    is_live: bool,
) -> RibbonSnapshot {
    build_ribbon_with_markers(history, summaries, active_index, active_eval, is_live, None)
}

/// Builds the five-track GPU Pressure Ribbon with optional scoped task-boundary ticks.
#[must_use]
pub fn build_ribbon_with_markers(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    active_index: Option<usize>,
    active_eval: Option<&EvaluatedView>,
    is_live: bool,
    markers: Option<&TaskMarkerStore>,
) -> RibbonSnapshot {
    build_ribbon_in_viewport(
        history,
        summaries,
        active_index,
        active_eval,
        is_live,
        None,
        markers,
    )
}

pub(crate) fn build_ribbon_in_viewport(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    active_index: Option<usize>,
    active_eval: Option<&EvaluatedView>,
    is_live: bool,
    viewport: Option<&RibbonViewport>,
    markers: Option<&TaskMarkerStore>,
) -> RibbonSnapshot {
    let retained_len = viewport.map_or(history.len(), |view| view.retained_len(history));
    let total_len = viewport.map_or(retained_len, |view| view.original_len);
    let expired = total_len.saturating_sub(retained_len);
    let Some(active_idx) = active_index.filter(|&idx| idx < retained_len) else {
        return empty_ribbon(is_live);
    };

    let active_snap = history.frame(active_idx);
    let frametime_mode = active_eval.is_some_and(|ev| {
        ev.shows(Metric::Frame)
            && (!ev.shows(Metric::Gpu) || active_snap.is_some_and(|s| s.frame().is_some()))
    });

    let [
        cpu_samples,
        mem_samples,
        gpu_samples,
        io_samples,
        net_samples,
    ] = collect_ribbon_series(
        history,
        summaries,
        total_len,
        expired,
        frametime_mode,
        active_eval.filter(|ev| ev.has_custom_thresholds()),
    );

    let peaks = HistoryPeaks::from_frames(history.frames().take(retained_len));
    let graphics = if frametime_mode {
        Metric::Frame
    } else {
        Metric::Gpu
    };
    let states = active_eval.map_or([HealthState::Healthy; 5], |ev| {
        [
            ev.subsystems.cpu,
            ev.subsystems.memory,
            if frametime_mode {
                active_snap.map_or(HealthState::Healthy, |f| {
                    evaluate_frame_metrics_health(f.frame())
                })
            } else {
                ev.subsystems.gpu
            },
            ev.subsystems.storage,
            ev.subsystems.network,
        ]
    });

    let cursor_ratio = if total_len <= 1 {
        1.0
    } else {
        ((active_idx + expired) as f32 / (total_len.saturating_sub(1) as f32)).clamp(0.0, 1.0)
    };
    let end = history.frame(retained_len.saturating_sub(1));
    let marker_ticks = collect_marker_ticks(history, retained_len, total_len, expired, markers);

    RibbonSnapshot {
        tracks: [
            RibbonTrackData {
                metric: Metric::Cpu,
                label: "CPU",
                peak: peaks.label(Metric::Cpu),
                state: states[0],
                samples: cpu_samples,
            },
            RibbonTrackData {
                metric: Metric::Memory,
                label: "Memory",
                peak: peaks.label(Metric::Memory),
                state: states[1],
                samples: mem_samples,
            },
            RibbonTrackData {
                metric: graphics,
                label: if frametime_mode { "Frame" } else { "GPU" },
                peak: peaks.label(graphics),
                state: states[2],
                samples: gpu_samples,
            },
            RibbonTrackData {
                metric: Metric::Storage,
                label: "I/O",
                peak: peaks.label(Metric::Storage),
                state: states[3],
                samples: io_samples,
            },
            RibbonTrackData {
                metric: Metric::Network,
                label: "Net events",
                peak: peaks.label(Metric::Network),
                state: states[4],
                samples: net_samples,
            },
        ],
        span_label: viewport.map_or_else(|| history_span(history), |view| view.span_label.clone()),
        cursor_ratio,
        offset_label: offset_label(is_live, end, active_snap),
        is_live,
        marker_ticks,
    }
}

fn offset_label(
    is_live: bool,
    end: Option<HistoryFrameRef<'_>>,
    active: Option<HistoryFrameRef<'_>>,
) -> String {
    if is_live {
        return String::from("Live");
    }
    let secs = end.zip(active).map_or(0, |(end, active)| {
        end.timestamp_ms().saturating_sub(active.timestamp_ms()) / 1_000
    });
    format!("-{:02}:{:02}", secs / 60, secs % 60)
}

fn collect_marker_ticks(
    history: &HistoryStore,
    retained_len: usize,
    total_len: usize,
    expired: usize,
    markers: Option<&TaskMarkerStore>,
) -> Vec<RibbonMarkerTick> {
    let retained_last = retained_len.checked_sub(1);
    let (Some(store), Some(first), Some(last)) = (
        markers,
        history.frame(0),
        retained_last.and_then(|idx| history.frame(idx)),
    ) else {
        return Vec::new();
    };
    if store.is_empty() {
        return Vec::new();
    }
    let first_ts = first.timestamp_ms();
    let last_ts = last.timestamp_ms();
    let in_range = store.markers_in_range(first_ts, last_ts);
    if in_range.is_empty() {
        return Vec::new();
    }

    // Render only boundaries that actually occurred inside the retained ribbon window `[first_ts, last_ts]`
    // so long-running tasks that started before retention never fabricate a Start tick at frame 0.
    let mut raw_ticks: Vec<RibbonMarkerTick> = Vec::with_capacity(in_range.len());
    for marker in in_range {
        if marker.timestamp_ms >= first_ts && marker.timestamp_ms <= last_ts {
            raw_ticks.push(RibbonMarkerTick {
                ratio: frame_index_ratio_for_timestamp(
                    history,
                    retained_len,
                    total_len,
                    expired,
                    marker.timestamp_ms,
                ),
                kind: marker.kind,
            });
        }
        if let Some(end_ts) = marker.end_timestamp_ms
            && end_ts >= first_ts
            && end_ts <= last_ts
            && end_ts != marker.timestamp_ms
        {
            let end_kind = if marker.kind == MarkerKind::Start {
                MarkerKind::Finish
            } else {
                marker.kind
            };
            raw_ticks.push(RibbonMarkerTick {
                ratio: frame_index_ratio_for_timestamp(
                    history,
                    retained_len,
                    total_len,
                    expired,
                    end_ts,
                ),
                kind: end_kind,
            });
        }
    }
    if raw_ticks.is_empty() {
        return Vec::new();
    }

    if raw_ticks.len() <= MAX_RIBBON_MARKER_TICKS {
        return raw_ticks;
    }

    // Aggregate excess markers into horizontal bins while prioritizing Fail > Finish > Start.
    let mut bins: Vec<Option<RibbonMarkerTick>> = vec![None; MAX_RIBBON_MARKER_TICKS];
    for tick in raw_ticks {
        let max_bin = MAX_RIBBON_MARKER_TICKS.saturating_sub(1);
        let bin = ((tick.ratio.clamp(0.0, 1.0) * (max_bin as f32)).round() as usize).min(max_bin);
        if let Some(slot) = bins.get_mut(bin) {
            let replace = slot
                .as_ref()
                .is_none_or(|cur| marker_kind_priority(tick.kind) > marker_kind_priority(cur.kind));
            if replace {
                *slot = Some(tick);
            }
        }
    }
    bins.into_iter().flatten().collect()
}

const fn marker_kind_priority(kind: MarkerKind) -> u8 {
    match kind {
        MarkerKind::Start => 1,
        MarkerKind::Finish => 2,
        MarkerKind::Fail => 3,
    }
}

/// Maps a marker timestamp onto the exact same frame-index coordinate space as ribbon samples and scrub cursor.
fn frame_index_ratio_for_timestamp(
    history: &HistoryStore,
    retained_len: usize,
    total_len: usize,
    expired: usize,
    ts: u64,
) -> f32 {
    if total_len <= 1 || retained_len == 0 {
        return 1.0;
    }
    let last_retained = retained_len.saturating_sub(1);
    let last_total = total_len.saturating_sub(1);
    let first_ts = history.frame(0).map_or(0, HistoryFrameRef::timestamp_ms);
    let last_ts = history
        .frame(last_retained)
        .map_or(first_ts, HistoryFrameRef::timestamp_ms);
    if ts <= first_ts {
        return ((expired as f64) / (last_total as f64)).clamp(0.0, 1.0) as f32;
    }
    if ts >= last_ts {
        return (((last_retained + expired) as f64) / (last_total as f64)).clamp(0.0, 1.0) as f32;
    }

    // Binary search for the rightmost frame with timestamp <= ts inside the retained viewport.
    let mut lo = 0_usize;
    let mut hi = last_retained;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mid_ts = history
            .frame(mid)
            .map_or(last_ts, HistoryFrameRef::timestamp_ms);
        if mid_ts <= ts {
            lo = mid;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    let t0 = history
        .frame(lo)
        .map_or(first_ts, HistoryFrameRef::timestamp_ms);
    let t1 = if lo < last_retained {
        history
            .frame(lo + 1)
            .map_or(t0, HistoryFrameRef::timestamp_ms)
    } else {
        t0
    };
    let frac = if t1 > t0 {
        (ts.saturating_sub(t0) as f64) / (t1.saturating_sub(t0) as f64)
    } else {
        0.0
    };
    ((((lo + expired) as f64) + frac) / (last_total as f64)).clamp(0.0, 1.0) as f32
}

fn collect_ribbon_series(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    total_len: usize,
    expired: usize,
    frametime_mode: bool,
    custom_thresholds: Option<&EvaluatedView>,
) -> [Vec<RibbonSample>; 5] {
    let point_count = total_len.min(MAX_RIBBON_POINTS);
    let mut cpu_samples = Vec::with_capacity(point_count);
    let mut mem_samples = Vec::with_capacity(point_count);
    let mut gpu_samples = Vec::with_capacity(point_count);
    let mut io_samples = Vec::with_capacity(point_count);
    let mut net_samples = Vec::with_capacity(point_count);

    for bucket in 0..point_count {
        let lo = (bucket * total_len) / point_count;
        let hi = (((bucket + 1) * total_len) / point_count)
            .max(lo + 1)
            .min(total_len);
        let mut cpu = RibbonSample {
            norm: None,
            state: HealthState::Healthy,
        };
        let mut mem = cpu;
        let mut gpu = cpu;
        let mut io = cpu;
        let mut net = cpu;

        for idx in lo.saturating_sub(expired)..hi.saturating_sub(expired) {
            let Some(summary) = resolve_summary(history, summaries, idx, custom_thresholds) else {
                continue;
            };
            cpu = max_sample(cpu, summary.cpu_sample());
            mem = max_sample(mem, summary.mem_sample());
            gpu = max_sample(gpu, summary.gpu_sample(frametime_mode));
            io = max_sample(io, summary.io_sample());
            net = max_sample(net, summary.net_sample());
        }

        cpu_samples.push(cpu);
        mem_samples.push(mem);
        gpu_samples.push(gpu);
        io_samples.push(io);
        net_samples.push(net);
    }

    [
        cpu_samples,
        mem_samples,
        gpu_samples,
        io_samples,
        net_samples,
    ]
}

pub(crate) fn recent_trace(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    end: usize,
    eval: &EvaluatedView,
    metric: Metric,
) -> Vec<RibbonSample> {
    let custom = eval.has_custom_thresholds().then_some(eval);
    (end.saturating_sub(60)..end)
        .filter_map(|i| {
            let frame = resolve_summary(history, summaries, i, custom)?;
            match metric {
                Metric::Cpu => Some(frame.cpu_sample()),
                Metric::Memory => Some(frame.mem_sample()),
                Metric::Storage => Some(frame.io_sample()),
                Metric::Gpu => Some(frame.gpu_sample(false)),
                Metric::Frame => Some(frame.gpu_sample(true)),
                Metric::Network => Some(frame.net_sample()),
            }
        })
        .collect()
}

fn resolve_summary(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    idx: usize,
    custom_thresholds: Option<&EvaluatedView>,
) -> Option<RibbonFrameSummary> {
    let mut summary = summaries
        .get(idx)
        .copied()
        .or_else(|| history.frame(idx).map(RibbonFrameSummary::from_frame))?;
    if let Some(ev) = custom_thresholds
        && let Some(frame) = history.frame(idx)
    {
        let states = ev.ribbon_subsystems_for_frame(frame);
        // Only CPU and memory use configurable thresholds. Retain the full-frame
        // GPU diagnosis cached before the process inventory was compacted.
        summary.subsystems.cpu = states.cpu;
        summary.subsystems.memory = states.memory;
    }
    Some(summary)
}

fn max_sample(a: RibbonSample, b: RibbonSample) -> RibbonSample {
    RibbonSample {
        norm: match (a.norm, b.norm) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (a, b) => a.or(b),
        },
        state: a.state.max(b.state),
    }
}

/// Converts a normalized `[0.0..=1.0]` horizontal scrub ratio into a safe frame index.
#[must_use]
pub fn scrub_index_from_ratio(frame_count: usize, ratio: f32) -> Option<usize> {
    if frame_count == 0 {
        return None;
    }
    let last = frame_count.saturating_sub(1);
    let clamped = if ratio.is_nan() {
        1.0
    } else {
        ratio.clamp(0.0, 1.0)
    };
    Some(((clamped * (last as f32)).round() as usize).min(last))
}

fn empty_ribbon(is_live: bool) -> RibbonSnapshot {
    RibbonSnapshot {
        tracks: [
            RibbonTrackData {
                metric: Metric::Cpu,
                label: "CPU",
                peak: String::from("--"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                metric: Metric::Memory,
                label: "Memory",
                peak: String::from("--"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                metric: Metric::Gpu,
                label: "GPU",
                peak: String::from("--"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                metric: Metric::Storage,
                label: "I/O",
                peak: String::from("--"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                metric: Metric::Network,
                label: "Net events",
                peak: "--".into(),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
        ],
        span_label: "0s".into(),
        cursor_ratio: 1.0,
        offset_label: String::from(if is_live { "Waiting" } else { "Expired" }),
        is_live,
        marker_ticks: Vec::new(),
    }
}

fn normalize_pct(raw: f32) -> f32 {
    if raw.is_finite() {
        (raw / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}
