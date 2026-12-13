use baro_core::history::HistoryStore;
use baro_core::lens::evaluate;
use baro_core::types::{HealthState, Lens, SystemSnapshot};

const MAX_RIBBON_POINTS: usize = 300;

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

/// Complete 4-track Pressure Ribbon snapshot aligned to the scrub cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct RibbonSnapshot {
    pub tracks: [RibbonTrackData; 4],
    pub cursor_ratio: f32,
    pub offset_label: String,
    pub is_live: bool,
}

/// Builds the 4-track GPU Pressure Ribbon view-model from retained ring-buffer frames.
#[must_use]
pub fn build_ribbon(
    history: &HistoryStore,
    active_index: Option<usize>,
    lens: Lens,
    is_live: bool,
) -> RibbonSnapshot {
    let total_len = history.len();
    let Some(active_idx) = active_index.filter(|&idx| idx < total_len) else {
        return empty_ribbon(is_live);
    };

    let start = total_len.saturating_sub(MAX_RIBBON_POINTS);
    let visible_len = total_len.saturating_sub(start);

    let mut cpu_samples = Vec::with_capacity(visible_len);
    let mut mem_samples = Vec::with_capacity(visible_len);
    let mut gpu_samples = Vec::with_capacity(visible_len);
    let mut io_samples = Vec::with_capacity(visible_len);

    let active_snap = history.get(active_idx);
    let active_eval = active_snap.map(|s| evaluate(s, lens));
    let frametime_mode = active_eval.as_ref().is_some_and(|ev| {
        ev.effective_lens == Lens::Gaming && active_snap.is_some_and(|s| s.frame.is_some())
    });

    for idx in start..total_len {
        let Some(frame) = history.get(idx) else {
            continue;
        };
        let ev = evaluate(frame, lens);
        cpu_samples.push(RibbonSample {
            norm: normalize_pct(frame.cpu.total_pct.value()),
            state: ev.subsystems.cpu,
        });
        mem_samples.push(RibbonSample {
            norm: normalize_pct(frame.memory.used_pct.value()),
            state: ev.subsystems.memory,
        });
        gpu_samples.push(RibbonSample {
            norm: gpu_or_frametime_norm(frame, frametime_mode),
            state: ev.subsystems.gpu,
        });
        io_samples.push(RibbonSample {
            norm: normalize_pct(frame.storage.busy_pct.value()),
            state: ev.subsystems.storage,
        });
    }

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

    let local_cursor = active_idx.saturating_sub(start);
    let cursor_ratio = if visible_len <= 1 {
        1.0
    } else {
        (local_cursor as f32 / (visible_len.saturating_sub(1) as f32)).clamp(0.0, 1.0)
    };
    let offset_label = if is_live {
        String::from("Live")
    } else {
        let secs = history.offset_secs(active_idx).unwrap_or(0);
        format!("-{:02}:{:02}", secs / 60, secs % 60)
    };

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

fn gpu_or_frametime_norm(frame: &SystemSnapshot, frametime_mode: bool) -> f32 {
    if frametime_mode && let Some(fm) = &frame.frame {
        return (fm.frametime_ms.value() / 24.0).clamp(0.0, 1.0);
    }
    let max_busy = frame
        .gpus
        .iter()
        .map(|g| g.busy_pct.value())
        .fold(0.0_f32, f32::max);
    normalize_pct(max_busy)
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
