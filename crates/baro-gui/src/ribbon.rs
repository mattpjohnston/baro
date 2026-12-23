use std::collections::VecDeque;

use baro_core::history::HistoryStore;
use baro_core::lens::{EvaluatedView, SubsystemStates, evaluate_subsystems};
use baro_core::markers::{MarkerKind, TaskMarkerStore};
use baro_core::types::{HealthState, Lens, SystemSnapshot};

const MAX_RIBBON_POINTS: usize = 300;
const MAX_RIBBON_MARKER_TICKS: usize = 64;

/// Cached per-frame normalized ribbon scalars and USE states computed once on snapshot ingest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonFrameSummary {
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub gpu_busy_pct: f32,
    pub frametime_ms: Option<f32>,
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
            .fold(0.0_f32, f32::max);
        Self {
            cpu_pct: snap.cpu.total_pct.value(),
            mem_pct: snap.memory.used_pct.value(),
            gpu_busy_pct,
            frametime_ms: snap.frame.as_ref().map(|f| f.frametime_ms.value()),
            io_busy_pct: snap.storage.busy_pct.value(),
            subsystems: evaluate_subsystems(snap),
        }
    }

    /// Whether this cached frame had any non-healthy subsystem.
    #[must_use]
    pub const fn is_spike(self) -> bool {
        self.subsystems.has_non_healthy()
    }

    fn cpu_sample(self) -> RibbonSample {
        RibbonSample {
            norm: normalize_pct(self.cpu_pct),
            state: self.subsystems.cpu,
        }
    }

    fn mem_sample(self) -> RibbonSample {
        RibbonSample {
            norm: normalize_pct(self.mem_pct),
            state: self.subsystems.memory,
        }
    }

    fn gpu_sample(self, frametime_mode: bool) -> RibbonSample {
        let norm = if frametime_mode && let Some(ft) = self.frametime_ms {
            (ft / 24.0).clamp(0.0, 1.0)
        } else {
            normalize_pct(self.gpu_busy_pct)
        };
        RibbonSample {
            norm,
            state: self.subsystems.gpu,
        }
    }

    fn io_sample(self) -> RibbonSample {
        RibbonSample {
            norm: normalize_pct(self.io_busy_pct),
            state: self.subsystems.storage,
        }
    }
}

/// Single normalized track sample colored by semantic exception state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonSample {
    pub norm: f32,
    pub state: HealthState,
}

/// Series and current readout for one track of the signature Pressure Ribbon.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonTrackData {
    pub label: &'static str,
    pub readout: String,
    pub note: String,
    pub state: HealthState,
    pub samples: Vec<RibbonSample>,
}

/// Optional task-boundary tick positioned inside the Pressure Ribbon canvas without moving controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RibbonMarkerTick {
    pub ratio: f32,
    pub kind: MarkerKind,
}

/// Complete 4-track Pressure Ribbon snapshot aligned to the scrub cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonSnapshot {
    pub tracks: [RibbonTrackData; 4],
    pub cursor_ratio: f32,
    pub offset_label: String,
    pub is_live: bool,
    pub marker_ticks: Vec<RibbonMarkerTick>,
}

/// Builds the 4-track GPU Pressure Ribbon spanning the full retained [`HistoryStore`] window.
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

/// Builds the 4-track GPU Pressure Ribbon with optional scoped task-boundary ticks.
#[must_use]
pub fn build_ribbon_with_markers(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    active_index: Option<usize>,
    active_eval: Option<&EvaluatedView>,
    is_live: bool,
    markers: Option<&TaskMarkerStore>,
) -> RibbonSnapshot {
    let total_len = history.len();
    let Some(active_idx) = active_index.filter(|&idx| idx < total_len) else {
        return empty_ribbon(is_live);
    };

    let active_snap = history.get(active_idx);
    let frametime_mode = active_eval.is_some_and(|ev| {
        ev.effective_lens == Lens::Gaming && active_snap.is_some_and(|s| s.frame.is_some())
    });

    let (cpu_samples, mem_samples, gpu_samples, io_samples) =
        collect_ribbon_series(history, summaries, total_len, frametime_mode);

    let (cpu_readout, cpu_note, mem_readout, mem_note, gpu_readout, gpu_note, io_readout, io_note) =
        active_snap.map_or_else(default_readouts, |snap| {
            readouts_for_frame(snap, frametime_mode)
        });

    let states = active_eval.map_or([HealthState::Healthy; 4], |ev| {
        [
            ev.subsystems.cpu,
            ev.subsystems.memory,
            ev.subsystems.gpu,
            ev.subsystems.storage,
        ]
    });

    let cursor_ratio = if total_len <= 1 {
        1.0
    } else {
        (active_idx as f32 / (total_len.saturating_sub(1) as f32)).clamp(0.0, 1.0)
    };
    let offset_label = if is_live {
        String::from("Live")
    } else {
        let secs = history.offset_secs(active_idx).unwrap_or(0);
        format!("-{:02}:{:02}", secs / 60, secs % 60)
    };
    let marker_ticks = collect_marker_ticks(history, markers);

    RibbonSnapshot {
        tracks: [
            RibbonTrackData {
                label: "CPU",
                readout: cpu_readout,
                note: cpu_note,
                state: states[0],
                samples: cpu_samples,
            },
            RibbonTrackData {
                label: "Memory",
                readout: mem_readout,
                note: mem_note,
                state: states[1],
                samples: mem_samples,
            },
            RibbonTrackData {
                label: if frametime_mode { "Frame" } else { "GPU" },
                readout: gpu_readout,
                note: gpu_note,
                state: states[2],
                samples: gpu_samples,
            },
            RibbonTrackData {
                label: "I/O",
                readout: io_readout,
                note: io_note,
                state: states[3],
                samples: io_samples,
            },
        ],
        cursor_ratio,
        offset_label,
        is_live,
        marker_ticks,
    }
}

fn collect_marker_ticks(
    history: &HistoryStore,
    markers: Option<&TaskMarkerStore>,
) -> Vec<RibbonMarkerTick> {
    let (Some(store), Some(first), Some(last)) = (markers, history.get(0), history.latest()) else {
        return Vec::new();
    };
    if store.is_empty() {
        return Vec::new();
    }
    let first_ts = first.timestamp_ms;
    let last_ts = last.timestamp_ms;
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
                ratio: frame_index_ratio_for_timestamp(history, marker.timestamp_ms),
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
                ratio: frame_index_ratio_for_timestamp(history, end_ts),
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
fn frame_index_ratio_for_timestamp(history: &HistoryStore, ts: u64) -> f32 {
    let len = history.len();
    if len <= 1 {
        return 1.0;
    }
    let last_idx = len.saturating_sub(1);
    let first_ts = history.get(0).map_or(0, |s| s.timestamp_ms);
    let last_ts = history.get(last_idx).map_or(first_ts, |s| s.timestamp_ms);
    if ts <= first_ts {
        return 0.0;
    }
    if ts >= last_ts {
        return 1.0;
    }

    // Binary search for the rightmost frame with timestamp <= ts.
    let mut lo = 0_usize;
    let mut hi = last_idx;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mid_ts = history.get(mid).map_or(last_ts, |s| s.timestamp_ms);
        if mid_ts <= ts {
            lo = mid;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    let t0 = history.get(lo).map_or(first_ts, |s| s.timestamp_ms);
    let t1 = history.get(lo + 1).map_or(t0, |s| s.timestamp_ms);
    let frac = if t1 > t0 {
        (ts.saturating_sub(t0) as f64) / (t1.saturating_sub(t0) as f64)
    } else {
        0.0
    };
    (((lo as f64) + frac) / (last_idx as f64)).clamp(0.0, 1.0) as f32
}

fn collect_ribbon_series(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    total_len: usize,
    frametime_mode: bool,
) -> (
    Vec<RibbonSample>,
    Vec<RibbonSample>,
    Vec<RibbonSample>,
    Vec<RibbonSample>,
) {
    let point_count = total_len.min(MAX_RIBBON_POINTS);
    let mut cpu_samples = Vec::with_capacity(point_count);
    let mut mem_samples = Vec::with_capacity(point_count);
    let mut gpu_samples = Vec::with_capacity(point_count);
    let mut io_samples = Vec::with_capacity(point_count);

    if total_len <= MAX_RIBBON_POINTS {
        for idx in 0..total_len {
            let Some(summary) = resolve_summary(history, summaries, idx) else {
                continue;
            };
            cpu_samples.push(summary.cpu_sample());
            mem_samples.push(summary.mem_sample());
            gpu_samples.push(summary.gpu_sample(frametime_mode));
            io_samples.push(summary.io_sample());
        }
        return (cpu_samples, mem_samples, gpu_samples, io_samples);
    }

    for bucket in 0..MAX_RIBBON_POINTS {
        let lo = (bucket * total_len) / MAX_RIBBON_POINTS;
        let hi = (((bucket + 1) * total_len) / MAX_RIBBON_POINTS)
            .max(lo + 1)
            .min(total_len);
        let mut cpu = RibbonSample {
            norm: 0.0,
            state: HealthState::Healthy,
        };
        let mut mem = cpu;
        let mut gpu = cpu;
        let mut io = cpu;

        for idx in lo..hi {
            let Some(summary) = resolve_summary(history, summaries, idx) else {
                continue;
            };
            cpu = max_sample(cpu, summary.cpu_sample());
            mem = max_sample(mem, summary.mem_sample());
            gpu = max_sample(gpu, summary.gpu_sample(frametime_mode));
            io = max_sample(io, summary.io_sample());
        }

        cpu_samples.push(cpu);
        mem_samples.push(mem);
        gpu_samples.push(gpu);
        io_samples.push(io);
    }

    (cpu_samples, mem_samples, gpu_samples, io_samples)
}

fn resolve_summary(
    history: &HistoryStore,
    summaries: &VecDeque<RibbonFrameSummary>,
    idx: usize,
) -> Option<RibbonFrameSummary> {
    if let Some(summary) = summaries.get(idx).copied() {
        return Some(summary);
    }
    history.get(idx).map(RibbonFrameSummary::from_snapshot)
}

fn max_sample(a: RibbonSample, b: RibbonSample) -> RibbonSample {
    RibbonSample {
        norm: a.norm.max(b.norm),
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
                label: "CPU",
                readout: String::from("--"),
                note: String::from("waiting"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                label: "Memory",
                readout: String::from("--"),
                note: String::from("waiting"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                label: "GPU",
                readout: String::from("--"),
                note: String::from("waiting"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
            RibbonTrackData {
                label: "I/O",
                readout: String::from("--"),
                note: String::from("waiting"),
                state: HealthState::Healthy,
                samples: Vec::new(),
            },
        ],
        cursor_ratio: 1.0,
        offset_label: if is_live {
            String::from("Live")
        } else {
            String::from("-00:00")
        },
        is_live,
        marker_ticks: Vec::new(),
    }
}

fn default_readouts() -> (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    (
        String::from("--"),
        String::new(),
        String::from("--"),
        String::new(),
        String::from("--"),
        String::new(),
        String::from("--"),
        String::new(),
    )
}

fn normalize_pct(raw: f32) -> f32 {
    if raw.is_finite() {
        (raw / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn readouts_for_frame(
    snap: &SystemSnapshot,
    frametime_mode: bool,
) -> (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    let cpu_readout = format!("{:.0}%", snap.cpu.total_pct.value());
    let cpu_note = snap.cpu.psi.map_or_else(
        || format!("q{}", snap.cpu.run_queue_len),
        |psi| {
            let full = psi.full_avg10.value();
            if full > 0.0 {
                format!("{full:.0}% stall")
            } else {
                format!("{:.0}% wait", psi.primary_some().value())
            }
        },
    );

    let mem_readout = format!("{:.0}%", snap.memory.used_pct.value());
    let mem_note = format!("{:.0}% press", snap.memory.pressure_pct.value());

    let (gpu_readout, gpu_note) = if frametime_mode && let Some(fm) = &snap.frame {
        (
            format!("{:.1}ms", fm.frametime_ms.value()),
            format!("{:.0} 1% low", fm.one_pct_low_fps.value()),
        )
    } else if let Some(gpu) = snap
        .gpus
        .iter()
        .max_by(|a, b| a.busy_pct.value().total_cmp(&b.busy_pct.value()))
    {
        let temp = gpu
            .junction_temp_c
            .or(gpu.temp_c)
            .map_or_else(String::new, |t| format!("{:.0}C", t.value()));
        let watts = gpu
            .power_w
            .map_or_else(String::new, |w| format!("{:.0}W", w.value()));
        let note = match (watts.is_empty(), temp.is_empty()) {
            (false, false) => format!("{watts} {temp}"),
            (false, true) => watts,
            (true, false) => temp,
            (true, true) => String::from("active"),
        };
        (format!("{:.0}%", gpu.busy_pct.value()), note)
    } else {
        (String::from("--"), String::from("no gpu"))
    };

    let io_readout = format!("{:.0}%", snap.storage.busy_pct.value());
    let io_note = format!("{:.1}ms wait", snap.storage.await_ms.value());

    (
        cpu_readout,
        cpu_note,
        mem_readout,
        mem_note,
        gpu_readout,
        gpu_note,
        io_readout,
        io_note,
    )
}
