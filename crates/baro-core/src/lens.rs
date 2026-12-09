use serde::{Deserialize, Serialize};

use crate::types::{HealthState, Lens, SystemSnapshot, Watts};

/// Concrete bottleneck or throttle diagnosis produced by lens evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anomaly {
    pub state: HealthState,
    pub title: String,
    pub detail: String,
}

/// Derived lens resolution, health verdict, and diagnostic banner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluatedView {
    pub effective_lens: Lens,
    pub health: HealthState,
    pub anomaly: Option<Anomaly>,
    pub total_power_w: Option<Watts>,
}

/// Evaluates normalized telemetry according to the requested [`Lens`].
#[must_use]
pub fn evaluate(snapshot: &SystemSnapshot, requested: Lens) -> EvaluatedView {
    let effective_lens = resolve_lens(snapshot, requested);
    let anomaly = detect_anomaly(snapshot);
    let health = anomaly
        .as_ref()
        .map_or(HealthState::Healthy, |found| found.state);
    let total_power_w = sum_power(snapshot);

    EvaluatedView {
        effective_lens,
        health,
        anomaly,
        total_power_w,
    }
}

fn resolve_lens(snapshot: &SystemSnapshot, requested: Lens) -> Lens {
    if requested != Lens::Auto {
        return requested;
    }
    if snapshot.frame.is_some() {
        return Lens::Gaming;
    }
    if snapshot
        .gpus
        .iter()
        .any(|g| g.busy_pct.value() >= 25.0 || g.vram_used.as_u64() >= 1_073_741_824)
    {
        return Lens::MlCompute;
    }
    if snapshot
        .processes
        .iter()
        .filter(|p| p.rex_block.is_some())
        .count()
        >= 2
    {
        return Lens::Agents;
    }
    Lens::Auto
}

fn detect_anomaly(snapshot: &SystemSnapshot) -> Option<Anomaly> {
    if let Some(frame) = &snapshot.frame {
        let ft = frame.frametime_ms.value();
        let gpu_busy = frame.gpu_busy_ms.value();
        if ft > 13.0 && gpu_busy < ft * 0.65 {
            return Some(Anomaly {
                state: HealthState::Stalled,
                title: String::from("CPU-bound frame pacing spike"),
                detail: format!(
                    "Frametime {ft:.1} ms (1% low {:.0} fps) while GPU busy stayed at {gpu_busy:.1} ms",
                    frame.one_pct_low_fps
                ),
            });
        }
    }

    let io_some = snapshot.storage.psi.map_or(0.0, |p| p.some_avg10.value());
    let io_full = snapshot.storage.psi.map_or(0.0, |p| p.full_avg10.value());

    if let Some(starved_gpu) = snapshot
        .gpus
        .iter()
        .find(|g| g.vram_used.as_u64() >= 1_073_741_824 && g.busy_pct.value() < 65.0)
        && (io_some >= 25.0 || io_full >= 5.0)
    {
        return Some(Anomaly {
            state: HealthState::Stalled,
            title: String::from("Dataloader I/O starvation detected"),
            detail: format!(
                "I/O PSI {io_some:.0}% some / {io_full:.0}% full while {} dipped to {:.0}%",
                starved_gpu.name,
                starved_gpu.busy_pct.value()
            ),
        });
    }

    let mem_some = snapshot.memory.psi.map_or(0.0, |p| p.some_avg10.value());
    let mem_full = snapshot.memory.psi.map_or(0.0, |p| p.full_avg10.value());
    let mem_pressure = snapshot.memory.pressure_pct.value();

    if mem_full >= 5.0 || mem_pressure >= 82.0 {
        return Some(Anomaly {
            state: HealthState::Stalled,
            title: String::from("Memory reclaim stall"),
            detail: format!(
                "Memory pressure {mem_pressure:.0}%, PSI {mem_some:.0}% some / {mem_full:.0}% full"
            ),
        });
    }

    if mem_some >= 20.0 || mem_pressure >= 65.0 {
        return Some(Anomaly {
            state: HealthState::Pressured,
            title: String::from("Memory pressure rising"),
            detail: format!(
                "Pressure {mem_pressure:.0}%, swap used {}",
                snapshot.memory.swap_used.format_compact()
            ),
        });
    }

    let cpu_some = snapshot.cpu.psi.map_or(0.0, |p| p.some_avg10.value());
    if cpu_some >= 35.0 {
        return Some(Anomaly {
            state: HealthState::Pressured,
            title: String::from("CPU run-queue saturation"),
            detail: format!(
                "CPU PSI {cpu_some:.1}% some (runq {})",
                snapshot.cpu.run_queue_len
            ),
        });
    }

    if let Some(throttled_gpu) = snapshot.gpus.iter().find(|g| g.throttled) {
        return Some(Anomaly {
            state: HealthState::Pressured,
            title: String::from("GPU thermal or power throttling"),
            detail: format!("{} is currently throttling", throttled_gpu.name),
        });
    }

    None
}

fn sum_power(snapshot: &SystemSnapshot) -> Option<Watts> {
    let gpu_w: f32 = snapshot
        .gpus
        .iter()
        .filter_map(|g| g.power_w.map(Watts::value))
        .sum();
    if gpu_w > 0.0 {
        Some(Watts::new(gpu_w))
    } else {
        None
    }
}
