use serde::{Deserialize, Serialize};

use crate::types::{HealthState, Lens, SystemSnapshot, Watts};
use crate::workloads::{PressureContext, PressureDomain};

/// Concrete bottleneck or throttle diagnosis produced by lens evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anomaly {
    pub state: HealthState,
    pub title: String,
    pub detail: String,
}

/// Per-subsystem health states used to color the Pressure Ribbon and Subsystem rows accurately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemStates {
    pub cpu: HealthState,
    pub memory: HealthState,
    pub gpu: HealthState,
    pub storage: HealthState,
    pub network: HealthState,
}

/// Lens-adapted trailing column in the Workloads table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtraWorkloadColumn {
    Io,
    Vram,
    Footprint,
}

impl ExtraWorkloadColumn {
    /// Column header label.
    #[must_use]
    pub const fn header(self) -> &'static str {
        match self {
            Self::Io => "I/O",
            Self::Vram => "VRAM",
            Self::Footprint => "IO/Net",
        }
    }
}

/// Derived lens resolution, health verdict, subsystem states, and diagnostic banner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluatedView {
    pub effective_lens: Lens,
    pub health: HealthState,
    pub subsystems: SubsystemStates,
    pub pressure_context: PressureContext,
    pub extra_col: ExtraWorkloadColumn,
    pub anomaly: Option<Anomaly>,
    pub total_power_w: Option<Watts>,
}

/// Evaluates normalized telemetry according to the requested [`Lens`].
#[must_use]
pub fn evaluate(snapshot: &SystemSnapshot, requested: Lens) -> EvaluatedView {
    let effective_lens = resolve_lens(snapshot, requested);
    let subsystems = evaluate_subsystems(snapshot);
    let (anomaly, domain) = detect_anomaly(snapshot, subsystems);
    let health = anomaly
        .as_ref()
        .map_or(HealthState::Healthy, |found| found.state);
    let total_power_w = sum_power(snapshot);
    let extra_col = match effective_lens {
        Lens::Agents => ExtraWorkloadColumn::Footprint,
        Lens::MlCompute | Lens::Gaming => ExtraWorkloadColumn::Vram,
        Lens::Auto => {
            if snapshot.gpus.is_empty() {
                ExtraWorkloadColumn::Io
            } else {
                ExtraWorkloadColumn::Vram
            }
        }
    };

    EvaluatedView {
        effective_lens,
        health,
        subsystems,
        pressure_context: PressureContext {
            domain,
            total_ram: snapshot.memory.total,
        },
        extra_col,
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
        .filter(|p| p.session_tag.is_some())
        .count()
        >= 2
    {
        return Lens::Agents;
    }
    Lens::Auto
}

/// Evaluates per-subsystem health strictly from saturation/pressure/errors rather than raw occupancy.
#[must_use]
pub fn evaluate_subsystems(snapshot: &SystemSnapshot) -> SubsystemStates {
    let cpu_psi_some = snapshot.cpu.psi.map_or(0.0, |p| p.primary_some().value());
    let cpu_psi_full = snapshot.cpu.psi.map_or(0.0, |p| p.full_avg10.value());
    let cpu = if cpu_psi_full >= 5.0 {
        HealthState::Stalled
    } else if cpu_psi_some >= 35.0 {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };

    let mem_some = snapshot
        .memory
        .psi
        .map_or(0.0, |p| p.primary_some().value());
    let mem_full = snapshot.memory.psi.map_or(0.0, |p| p.full_avg10.value());
    let mem_press = snapshot.memory.pressure_pct.value();
    let total_ram = snapshot.memory.total.as_u64();
    let crit_low_headroom = total_ram > 0
        && u128::from(snapshot.memory.available.as_u64()) * 100 < u128::from(total_ram) * 8;

    let memory = if mem_full >= 5.0 || mem_press >= 82.0 || (crit_low_headroom && mem_some >= 5.0) {
        HealthState::Stalled
    } else if mem_some >= 20.0 || mem_press >= 65.0 || crit_low_headroom {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };

    let io_some = snapshot
        .storage
        .psi
        .map_or(0.0, |p| p.primary_some().value());
    let io_full = snapshot.storage.psi.map_or(0.0, |p| p.full_avg10.value());
    let storage = if io_full >= 5.0 || snapshot.storage.await_ms.value() >= 50.0 {
        HealthState::Stalled
    } else if io_some >= 25.0 || snapshot.storage.await_ms.value() >= 15.0 {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };

    let any_throttled = snapshot.gpus.iter().any(|g| g.throttled);
    let dataloader_starved = snapshot
        .gpus
        .iter()
        .any(|g| g.vram_used.as_u64() >= 1_073_741_824 && g.busy_pct.value() < 65.0)
        && (io_some >= 25.0 || io_full >= 5.0);
    let frame_stutter = snapshot.frame.as_ref().is_some_and(|f| {
        let ft = f.frametime_ms.value();
        ft > 13.0 && f.gpu_busy_ms.value() < ft * 0.65
    });

    let gpu = if any_throttled || frame_stutter {
        HealthState::Stalled
    } else if dataloader_starved {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };

    let network = if snapshot.network.drops_per_sec > 0 || snapshot.network.errs_per_sec > 0 {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };

    SubsystemStates {
        cpu,
        memory,
        gpu,
        storage,
        network,
    }
}

fn detect_anomaly(
    snapshot: &SystemSnapshot,
    subsystems: SubsystemStates,
) -> (Option<Anomaly>, PressureDomain) {
    if let Some(frame) = &snapshot.frame {
        let ft = frame.frametime_ms.value();
        let gpu_busy = frame.gpu_busy_ms.value();
        if ft > 13.0 && gpu_busy < ft * 0.65 {
            return (
                Some(Anomaly {
                    state: HealthState::Stalled,
                    title: String::from("CPU-bound frame pacing spike"),
                    detail: format!(
                        "Frametime {ft:.1} ms (1% low {:.0} fps) while GPU busy stayed at {gpu_busy:.1} ms",
                        frame.one_pct_low_fps.value()
                    ),
                }),
                PressureDomain::Cpu,
            );
        }
    }

    let io_some = snapshot
        .storage
        .psi
        .map_or(0.0, |p| p.primary_some().value());
    let io_full = snapshot.storage.psi.map_or(0.0, |p| p.full_avg10.value());

    if let Some(starved_gpu) = snapshot
        .gpus
        .iter()
        .find(|g| g.vram_used.as_u64() >= 1_073_741_824 && g.busy_pct.value() < 65.0)
        && (io_some >= 25.0 || io_full >= 5.0)
    {
        return (
            Some(Anomaly {
                state: HealthState::Stalled,
                title: String::from("Dataloader I/O starvation detected"),
                detail: format!(
                    "I/O PSI {io_some:.0}% some / {io_full:.0}% full while {} dipped to {:.0}%",
                    starved_gpu.name,
                    starved_gpu.busy_pct.value()
                ),
            }),
            PressureDomain::Io,
        );
    }

    if let Some(throttled_gpu) = snapshot.gpus.iter().find(|g| g.throttled) {
        return (
            Some(Anomaly {
                state: HealthState::Stalled,
                title: String::from("GPU thermal or power throttling"),
                detail: format!("{} is currently throttling", throttled_gpu.name),
            }),
            PressureDomain::Gpu,
        );
    }

    detect_subsystem_anomaly(snapshot, subsystems, io_some, io_full)
}

fn detect_subsystem_anomaly(
    snapshot: &SystemSnapshot,
    subsystems: SubsystemStates,
    io_some: f32,
    io_full: f32,
) -> (Option<Anomaly>, PressureDomain) {
    if subsystems.memory != HealthState::Healthy {
        let mem_some = snapshot
            .memory
            .psi
            .map_or(0.0, |p| p.primary_some().value());
        let mem_full = snapshot.memory.psi.map_or(0.0, |p| p.full_avg10.value());
        let mem_press = snapshot.memory.pressure_pct.value();
        let title = if subsystems.memory == HealthState::Stalled {
            "Memory reclaim stall"
        } else {
            "Memory pressure rising"
        };
        return (
            Some(Anomaly {
                state: subsystems.memory,
                title: String::from(title),
                detail: format!(
                    "Pressure {mem_press:.0}%, PSI {mem_some:.0}% some / {mem_full:.0}% full, swap {}",
                    snapshot.memory.swap_used.format_compact()
                ),
            }),
            PressureDomain::Memory,
        );
    }

    if subsystems.storage != HealthState::Healthy {
        let title = if subsystems.storage == HealthState::Stalled {
            "Storage I/O stall"
        } else {
            "Storage I/O saturation"
        };
        return (
            Some(Anomaly {
                state: subsystems.storage,
                title: String::from(title),
                detail: format!(
                    "I/O PSI {io_some:.0}% some / {io_full:.0}% full, await {:.1}ms",
                    snapshot.storage.await_ms.value()
                ),
            }),
            PressureDomain::Io,
        );
    }

    if subsystems.cpu != HealthState::Healthy {
        let cpu_some = snapshot.cpu.psi.map_or(0.0, |p| p.primary_some().value());
        return (
            Some(Anomaly {
                state: subsystems.cpu,
                title: String::from("CPU run-queue saturation"),
                detail: format!(
                    "CPU PSI {cpu_some:.1}% some (runq {})",
                    snapshot.cpu.run_queue_len
                ),
            }),
            PressureDomain::Cpu,
        );
    }

    if subsystems.network != HealthState::Healthy {
        return (
            Some(Anomaly {
                state: subsystems.network,
                title: String::from("Network packet drops detected"),
                detail: format!(
                    "{}/s drops, {}/s errors",
                    snapshot.network.drops_per_sec, snapshot.network.errs_per_sec
                ),
            }),
            PressureDomain::None,
        );
    }

    (None, PressureDomain::None)
}

fn sum_power(snapshot: &SystemSnapshot) -> Option<Watts> {
    let cpu_w = snapshot.cpu.power_w.map_or(0.0, Watts::value);
    let gpu_w: f32 = snapshot
        .gpus
        .iter()
        .filter_map(|g| g.power_w.map(Watts::value))
        .sum();
    let total = cpu_w + gpu_w;
    if total > 0.0 {
        Some(Watts::new(total))
    } else {
        None
    }
}
