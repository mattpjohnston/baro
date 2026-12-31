use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::profiles::{Grouping, LensBook, Metric, Profile, SortBy};
use crate::types::{GpuMetrics, HealthState, Lens, SystemSnapshot, Watts};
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

impl SubsystemStates {
    #[must_use]
    pub fn worst(self) -> HealthState {
        self.cpu
            .max(self.memory)
            .max(self.gpu)
            .max(self.storage)
            .max(self.network)
    }

    #[must_use]
    pub fn has_non_healthy(self) -> bool {
        self.worst() != HealthState::Healthy
    }
}

/// Lens-adapted trailing column in the Workloads table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtraWorkloadColumn {
    Io,
    Vram,
}

impl ExtraWorkloadColumn {
    /// Column header label.
    #[must_use]
    pub const fn header(self) -> &'static str {
        match self {
            Self::Io => "I/O",
            Self::Vram => "VRAM",
        }
    }
}

pub(crate) const MEMORY_WARNING: u8 = 65;
pub(crate) const CPU_PSI_WARNING: u8 = 20;

/// Derived lens resolution, health verdict, subsystem states, and diagnostic banner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluatedView {
    pub effective_lens: Lens,
    pub label: String,
    pub ribbon: bool,
    memory_warning: u8,
    cpu_psi_warning: u8,
    #[serde(skip)]
    pub(crate) live_auto_ms: Option<u64>,
    pub(crate) auto_warnings: Vec<(crate::profiles::Trigger, u8, u8)>,
    pub sort: SortBy,
    pub(crate) metrics: Vec<Metric>,
    pub(crate) grouping: Grouping,
    pub(crate) filter: String,
    pub health: HealthState,
    pub subsystems: SubsystemStates,
    pub pressure_context: PressureContext,
    pub extra_col: ExtraWorkloadColumn,
    pub anomaly: Option<Anomaly>,
    #[serde(default = "crate::explain::BottleneckVerdict::healthy_default")]
    pub verdict: crate::explain::BottleneckVerdict,
    pub total_power_w: Option<Watts>,
}

impl EvaluatedView {
    #[must_use]
    pub fn ribbon_subsystems(&self, snapshot: &SystemSnapshot) -> SubsystemStates {
        if self.live_auto_ms == Some(snapshot.timestamp_ms) {
            self.subsystems
        } else {
            self.subsystems_for(snapshot)
        }
    }

    /// Zero-allocation subsystem lookup for ribbon/sparkline scans over [`crate::history::HistoryFrameRef`].
    #[must_use]
    pub fn ribbon_subsystems_for_frame(
        &self,
        frame: crate::history::HistoryFrameRef<'_>,
    ) -> SubsystemStates {
        if self.live_auto_ms == Some(frame.timestamp_ms()) {
            self.subsystems
        } else {
            self.subsystems_for_frame(frame)
        }
    }

    /// Zero-allocation equivalent of [`Self::subsystems_for`] without the `live_auto_ms` shortcut.
    #[must_use]
    pub fn subsystems_for_frame(
        &self,
        frame: crate::history::HistoryFrameRef<'_>,
    ) -> SubsystemStates {
        if self.auto_warnings.is_empty() {
            if !self.has_custom_thresholds() {
                return frame.default_subsystems();
            }
            let mut states = frame.default_subsystems();
            let logical_cores = if frame.host_logical_cores() > 0 {
                frame.host_logical_cores()
            } else {
                u32::try_from(frame.cpu().per_core_pct.len()).unwrap_or(0)
            };
            let (cpu, memory) = evaluate_cpu_memory_states(
                frame.cpu(),
                frame.memory(),
                frame.host_os_name(),
                logical_cores,
                self.memory_warning,
                self.cpu_psi_warning,
            );
            states.cpu = cpu;
            states.memory = if frame.has_cgroup_oom() {
                HealthState::Stalled
            } else {
                memory
            };
            return states;
        }
        let snap = frame.to_snapshot();
        self.subsystems_for(&snap)
    }

    /// Peak searches must use the lens shown when the user scrubs to the sample.
    #[must_use]
    pub fn subsystems_for(&self, snapshot: &SystemSnapshot) -> SubsystemStates {
        if self.auto_warnings.is_empty() {
            return evaluate_with_thresholds(snapshot, self.memory_warning, self.cpu_psi_warning);
        }
        self.auto_warnings
            .iter()
            .find(|(trigger, _, _)| trigger.matches(snapshot))
            .map_or_else(
                || evaluate_subsystems(snapshot),
                |&(_, memory, cpu)| evaluate_with_thresholds(snapshot, memory, cpu),
            )
    }
    #[must_use]
    pub const fn has_custom_thresholds(&self) -> bool {
        !self.auto_warnings.is_empty()
            || self.memory_warning != MEMORY_WARNING
            || self.cpu_psi_warning != CPU_PSI_WARNING
    }
}

/// Evaluates normalized telemetry according to the requested [`Lens`].
#[must_use]
pub fn evaluate(snapshot: &SystemSnapshot, requested: Lens) -> EvaluatedView {
    if requested == Lens::Auto {
        LensBook::default().evaluate(1, snapshot)
    } else {
        evaluate_profile(snapshot, &Profile::preset(requested))
    }
}

pub(crate) fn evaluate_profile(snapshot: &SystemSnapshot, profile: &Profile) -> EvaluatedView {
    let subsystems =
        evaluate_with_thresholds(snapshot, profile.memory_warning, profile.cpu_psi_warning);
    let (anomaly, domain) = detect_anomaly(snapshot, subsystems, profile.cpu_psi_warning);
    let verdict = crate::explain::explain_snapshot_with_thresholds(
        snapshot,
        f32::from(profile.cpu_psi_warning),
    );
    let health = crate::explain::effective_banner_state(anomaly.as_ref(), &verdict);
    let total_power_w = crate::presentation::measured_power(snapshot).map(|(_, watts)| watts);
    EvaluatedView {
        effective_lens: profile.base,
        label: profile.name.clone(),
        metrics: profile.metrics.clone(),
        sort: profile.sort,
        grouping: profile.grouping,
        filter: profile.filter.clone(),
        ribbon: profile.ribbon,
        live_auto_ms: None,
        auto_warnings: Vec::new(),
        memory_warning: profile.memory_warning,
        cpu_psi_warning: profile.cpu_psi_warning,
        health,
        subsystems,
        pressure_context: PressureContext {
            domain,
            total_ram: snapshot.memory.total,
        },
        extra_col: profile.column,
        anomaly,
        verdict,
        total_power_w,
    }
}

fn possible_io_limited_gpu(
    snapshot: &SystemSnapshot,
    gpu: &GpuMetrics,
    io_some: f32,
    io_full: f32,
) -> Option<HealthState> {
    const FOUR_GIB: u64 = 4 * 1_073_741_824;
    const TWO_GIB: u64 = 2 * 1_073_741_824;
    const ONE_MIB_PER_SEC: u64 = 1_048_576;

    let (io_pressured, io_stalled) = if snapshot.storage.psi.is_some() {
        (io_some >= 25.0 || io_full >= 5.0, io_full >= 5.0)
    } else {
        // Non-PSI hosts (Windows, macOS): require high storage latency paired with direct disk-read
        // throughput so unrelated network/pipe I/O or an idle slow peripheral never falsely blames a dataloader.
        let await_ms = snapshot.storage.await_ms.value();
        let active_disk_read = snapshot.storage.read_bytes_per_sec >= ONE_MIB_PER_SEC;
        (
            active_disk_read && await_ms >= 15.0,
            active_disk_read && await_ms >= 50.0,
        )
    };
    if !io_pressured {
        return None;
    }
    let has_compute_proc = snapshot.gpus.len() == 1
        && snapshot
            .processes
            .iter()
            .any(|p| p.vram.as_u64() >= TWO_GIB);
    let possible_limit = gpu.vram_used.as_u64() >= FOUR_GIB
        && gpu.busy_pct.value() < 65.0
        && (gpu.busy_pct.value() >= 5.0 || has_compute_proc);
    if !possible_limit {
        return None;
    }
    Some(if io_stalled {
        HealthState::Stalled
    } else {
        HealthState::Pressured
    })
}

/// Evaluates an individual GPU's health state without masking per-device faults on multi-GPU hosts.
#[must_use]
pub fn evaluate_gpu_health(snapshot: &SystemSnapshot, gpu: &GpuMetrics) -> HealthState {
    if gpu.throttled {
        return HealthState::Stalled;
    }
    let io_some = snapshot
        .storage
        .psi
        .map_or(0.0, |p| p.primary_some().value());
    let io_full = snapshot.storage.psi.map_or(0.0, |p| p.full_avg10.value());
    possible_io_limited_gpu(snapshot, gpu, io_some, io_full)
        .map_or(HealthState::Healthy, |_| HealthState::Notice)
}

fn detect_possible_io_limited_gpu(
    snapshot: &SystemSnapshot,
    io_some: f32,
    io_full: f32,
) -> Option<(&GpuMetrics, HealthState)> {
    snapshot.gpus.iter().find_map(|g| {
        possible_io_limited_gpu(snapshot, g, io_some, io_full).map(|state| (g, state))
    })
}

/// Evaluates frame-pacing health from optional [`crate::types::FrameMetrics`] without materializing a full snapshot.
#[must_use]
pub fn evaluate_frame_metrics_health(frame: Option<&crate::types::FrameMetrics>) -> HealthState {
    let frame_stutter = frame.is_some_and(|f| {
        let ft = f.frametime_ms.value();
        let low_fps = f.one_pct_low_fps.value();
        let avg_fps = if ft > 0.0 { 1_000.0 / ft } else { 0.0 };
        // Require a real pacing tail deviation (1% low >= 10% below average cadence) so steady
        // VSync or frame-capped gameplay (e.g. locked 60 FPS with low GPU work) stays Healthy.
        let tail_jitter = low_fps > 0.0 && avg_fps > 0.0 && low_fps < avg_fps * 0.90;
        ft > 13.0 && f.gpu_busy_ms.value() < ft * 0.65 && tail_jitter
    });
    if frame_stutter {
        HealthState::Stalled
    } else {
        HealthState::Healthy
    }
}

/// Evaluates frame-pacing health independently of GPU thermal throttling.
#[must_use]
pub fn evaluate_frame_health(snapshot: &SystemSnapshot) -> HealthState {
    evaluate_frame_metrics_health(snapshot.frame.as_ref())
}

/// Evaluates per-subsystem health strictly from saturation/pressure/errors rather than raw occupancy.
#[must_use]
pub fn evaluate_subsystems(snapshot: &SystemSnapshot) -> SubsystemStates {
    evaluate_with_thresholds(snapshot, MEMORY_WARNING, CPU_PSI_WARNING)
}

fn evaluate_cpu_memory_states(
    cpu_metrics: &crate::types::CpuMetrics,
    mem_metrics: &crate::types::MemoryMetrics,
    os_name: &str,
    logical_cores: u32,
    memory_warning: u8,
    cpu_psi_warning: u8,
) -> (HealthState, HealthState) {
    let cpu_psi_some = cpu_metrics.psi.map_or(0.0, |p| p.primary_some().value());
    let cpu_psi_full = cpu_metrics.psi.map_or(0.0, |p| p.full_avg10.value());
    let irq_full = cpu_metrics.irq_psi.map_or(0.0, |p| p.full_avg10.value());
    let cpu = if cpu_psi_full >= 5.0 || irq_full >= 10.0 {
        HealthState::Stalled
    } else if cpu_psi_some >= f32::from(cpu_psi_warning) || irq_full >= 3.0 {
        HealthState::Pressured
    } else if cpu_metrics.psi.is_none() && logical_cores > 0 {
        // Non-PSI platforms: normalize to waiting threads (Windows PDH reports waiting-only;
        // Linux `procs_running` and macOS runnable threads include currently executing tasks).
        let waiting = if os_name.starts_with("Windows") {
            cpu_metrics.run_queue_len
        } else {
            cpu_metrics.run_queue_len.saturating_sub(logical_cores)
        };
        let total = cpu_metrics.total_pct.value();
        if total >= 90.0 && waiting >= logical_cores.saturating_mul(2).max(4) {
            HealthState::Stalled
        } else if total >= 80.0 && waiting >= logical_cores.max(2) {
            HealthState::Pressured
        } else {
            HealthState::Healthy
        }
    } else {
        HealthState::Healthy
    };

    let mem_some = mem_metrics.psi.map_or(0.0, |p| p.primary_some().value());
    let mem_full = mem_metrics.psi.map_or(0.0, |p| p.full_avg10.value());
    let mem_press = mem_metrics.pressure_pct.value();
    let total_ram = mem_metrics.total.as_u64();
    let crit_low_headroom = total_ram > 0
        && u128::from(mem_metrics.available.as_u64()) * 100 < u128::from(total_ram) * 8;

    let swap_thrashing = mem_metrics.swap_out_pages_per_sec.is_some_and(|n| n > 0)
        && mem_metrics.swap_total.as_u64() > 0
        && u128::from(mem_metrics.swap_used.as_u64()) * 100
            >= u128::from(mem_metrics.swap_total.as_u64()) * 90;
    let memory = if mem_metrics.oom_kills_delta.is_some_and(|n| n > 0)
        || mem_full >= 5.0
        || mem_press >= 82.0
        || (crit_low_headroom && mem_some >= 5.0)
    {
        HealthState::Stalled
    } else if swap_thrashing
        || mem_some >= 20.0
        || mem_press >= f32::from(memory_warning)
        || crit_low_headroom
    {
        HealthState::Pressured
    } else {
        HealthState::Healthy
    };
    (cpu, memory)
}

fn evaluate_with_thresholds(
    snapshot: &SystemSnapshot,
    memory_warning: u8,
    cpu_psi_warning: u8,
) -> SubsystemStates {
    let (cpu, mut memory) = evaluate_cpu_memory_states(
        &snapshot.cpu,
        &snapshot.memory,
        &snapshot.host.os_name,
        snapshot.logical_core_count(),
        memory_warning,
        cpu_psi_warning,
    );
    if snapshot.cgroups.iter().any(|cg| cg.oom_kills_delta > 0) {
        memory = HealthState::Stalled;
    }

    let io_some = snapshot
        .storage
        .psi
        .map_or(0.0, |p| p.primary_some().value());
    let io_full = snapshot.storage.psi.map_or(0.0, |p| p.full_avg10.value());
    let queued_saturation = snapshot.storage.busy_pct.value() >= 90.0
        && snapshot
            .storage
            .queue_depth
            .is_some_and(|q| q.value() >= 8.0);
    let mut storage = if snapshot.storage.psi.is_some() {
        if io_full >= 5.0 {
            HealthState::Stalled
        } else if io_some >= 25.0 {
            HealthState::Pressured
        } else {
            HealthState::Healthy
        }
    } else {
        let active_disk = snapshot
            .storage
            .read_bytes_per_sec
            .saturating_add(snapshot.storage.write_bytes_per_sec)
            >= 64 * 1024
            || snapshot.storage.busy_pct.value() >= 5.0;
        let await_ms = snapshot.storage.await_ms.value();
        if active_disk && await_ms >= 50.0 {
            HealthState::Stalled
        } else if active_disk && await_ms >= 15.0 {
            HealthState::Pressured
        } else {
            HealthState::Healthy
        }
    };
    if queued_saturation {
        let target = if snapshot.storage.await_ms.value() >= 50.0 || io_full >= 5.0 {
            HealthState::Stalled
        } else {
            HealthState::Pressured
        };
        storage = storage.max(target);
    }

    let any_throttled = snapshot.gpus.iter().any(|g| g.throttled);
    let dl_state = detect_possible_io_limited_gpu(snapshot, io_some, io_full).map(|(_, s)| s);
    let frame_stutter = evaluate_frame_health(snapshot) != HealthState::Healthy;

    let mut gpu = if any_throttled || frame_stutter {
        HealthState::Stalled
    } else {
        HealthState::Healthy
    };
    if dl_state.is_some() {
        gpu = gpu.max(HealthState::Notice);
    }

    let notice = if snapshot.network.drops_per_sec > 0 || snapshot.network.errs_per_sec > 0 {
        HealthState::Notice
    } else {
        HealthState::Healthy
    };

    let network = snapshot
        .network
        .evidence
        .as_ref()
        .map_or(notice, |e| e.health.max(notice));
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
    cpu_psi_warning: u8,
) -> (Option<Anomaly>, PressureDomain) {
    let mut candidates: Vec<(Anomaly, PressureDomain)> = Vec::with_capacity(7);
    push_oom_anomaly(&mut candidates, snapshot);

    if evaluate_frame_health(snapshot) != HealthState::Healthy
        && let Some(frame) = &snapshot.frame
    {
        let ft = frame.frametime_ms.value();
        let gpu_busy = frame.gpu_busy_ms.value();
        candidates.push((
            Anomaly {
                state: HealthState::Stalled,
                title: String::from("Frame pacing spike"),
                detail: format!(
                    "Frametime {ft:.1} ms (1% low {:.0} fps) with GPU busy at {gpu_busy:.1} ms",
                    frame.one_pct_low_fps.value()
                ),
            },
            if subsystems.cpu >= HealthState::Pressured {
                PressureDomain::Cpu
            } else {
                PressureDomain::None
            },
        ));
    }

    let io_some = snapshot
        .storage
        .psi
        .map_or(0.0, |p| p.primary_some().value());
    let io_full = snapshot.storage.psi.map_or(0.0, |p| p.full_avg10.value());

    if let Some((candidate_gpu, dl_state)) =
        detect_possible_io_limited_gpu(snapshot, io_some, io_full)
    {
        let detail = if snapshot.storage.psi.is_some() {
            format!(
                "I/O PSI {io_some:.0}% some / {io_full:.0}% full with {} at {:.0}% busy",
                candidate_gpu.name,
                candidate_gpu.busy_pct.value()
            )
        } else {
            format!(
                "Storage await {:.1}ms with {} at {:.0}% busy",
                snapshot.storage.await_ms.value(),
                candidate_gpu.name,
                candidate_gpu.busy_pct.value()
            )
        };
        candidates.push((
            Anomaly {
                state: dl_state,
                title: String::from("Possible I/O-limited GPU workload"),
                detail,
            },
            PressureDomain::Io,
        ));
    }

    if let Some(throttled_gpu) = snapshot.gpus.iter().find(|g| g.throttled) {
        let detail = if snapshot.gpus.len() > 1 {
            format!(
                "GPU {} ({}) is currently throttling",
                throttled_gpu.index, throttled_gpu.name
            )
        } else {
            format!("{} is currently throttling", throttled_gpu.name)
        };
        candidates.push((
            Anomaly {
                state: HealthState::Stalled,
                title: String::from("GPU thermal or power throttling"),
                detail,
            },
            PressureDomain::Gpu,
        ));
    }

    push_subsystem_anomalies(
        &mut candidates,
        snapshot,
        subsystems,
        io_some,
        io_full,
        cpu_psi_warning,
    );

    // Pick the highest-severity anomaly (`Stalled` beats `Pressured`), keeping list order on ties.
    let mut best: Option<(Anomaly, PressureDomain)> = None;
    for item in candidates {
        match &best {
            None => best = Some(item),
            Some((cur, _)) if item.0.state > cur.state => best = Some(item),
            Some(_) => {}
        }
    }

    best.map_or((None, PressureDomain::None), |(a, d)| (Some(a), d))
}

fn push_oom_anomaly(candidates: &mut Vec<(Anomaly, PressureDomain)>, snapshot: &SystemSnapshot) {
    let host_oom = snapshot.memory.oom_kills_delta.unwrap_or(0);
    let oom_cgroup = snapshot
        .cgroups
        .iter()
        .filter(|cg| cg.oom_kills_delta > 0)
        .max_by_key(|cg| (cg.is_leaf, cg.oom_kills_delta));
    if host_oom > 0 || oom_cgroup.is_some() {
        let detail = oom_cgroup.map_or_else(
            || format!("{host_oom} process(es) killed by OOM killer"),
            |cg| {
                if host_oom > cg.oom_kills_delta {
                    format!(
                        "{host_oom} OOM kill(s) ({} in cgroup {})",
                        cg.oom_kills_delta,
                        cg.short_name()
                    )
                } else {
                    format!(
                        "{} kill(s) in cgroup {}",
                        cg.oom_kills_delta,
                        cg.short_name()
                    )
                }
            },
        );
        candidates.push((
            Anomaly {
                state: HealthState::Stalled,
                title: String::from("OOM killer triggered"),
                detail,
            },
            PressureDomain::Memory,
        ));
    }
}

fn push_subsystem_anomalies(
    candidates: &mut Vec<(Anomaly, PressureDomain)>,
    snapshot: &SystemSnapshot,
    subsystems: SubsystemStates,
    io_some: f32,
    io_full: f32,
    cpu_psi_warning: u8,
) {
    if subsystems.memory != HealthState::Healthy {
        let title = if snapshot
            .memory
            .psi
            .is_some_and(|psi| psi.full_avg10.value() >= 5.0)
        {
            "Memory stall"
        } else {
            "High memory pressure"
        };
        candidates.push((
            Anomaly {
                state: subsystems.memory,
                title: String::from(title),
                detail: format_memory_anomaly_detail(snapshot),
            },
            PressureDomain::Memory,
        ));
    }

    if subsystems.storage != HealthState::Healthy {
        let title = if subsystems.storage == HealthState::Stalled {
            "Storage I/O stall"
        } else {
            "Storage I/O saturation"
        };
        candidates.push((
            Anomaly {
                state: subsystems.storage,
                title: String::from(title),
                detail: format_storage_anomaly_detail(snapshot, io_some, io_full),
            },
            PressureDomain::Io,
        ));
    }

    if subsystems.cpu != HealthState::Healthy {
        let cpu_some = snapshot.cpu.psi.map_or(0.0, |p| p.primary_some().value());
        let cpu_full = snapshot.cpu.psi.map_or(0.0, |p| p.full_avg10.value());
        let irq_full = snapshot.cpu.irq_psi.map_or(0.0, |p| p.full_avg10.value());
        let title = if irq_full >= 10.0 {
            "Hardware IRQ contention stall"
        } else if irq_full >= 3.0 && cpu_some < f32::from(cpu_psi_warning) && cpu_full < 5.0 {
            "Hardware IRQ contention"
        } else {
            "CPU run-queue saturation"
        };
        let cores = snapshot.logical_core_count();
        let detail = if snapshot.cpu.psi.is_some() || snapshot.cpu.irq_psi.is_some() {
            let cpu = snapshot.cpu.psi.map_or_else(
                || String::from("unavailable"),
                |p| format!("{:.1}% some", p.primary_some().value()),
            );
            let irq = snapshot.cpu.irq_psi.map_or_else(
                || String::from("unavailable"),
                |p| format!("{:.1}% full", p.full_avg10.value()),
            );
            format!(
                "CPU PSI {cpu}, IRQ PSI {irq} (runq {})",
                snapshot.cpu.run_queue_len
            )
        } else {
            format!(
                "Run queue {} across {} logical cores (CPU {:.0}%)",
                snapshot.cpu.run_queue_len,
                cores,
                snapshot.cpu.total_pct.value()
            )
        };
        candidates.push((
            Anomaly {
                state: subsystems.cpu,
                title: String::from(title),
                detail,
            },
            PressureDomain::Cpu,
        ));
    }

    push_network_anomaly(candidates, snapshot, subsystems.network);
}

fn push_network_anomaly(
    candidates: &mut Vec<(Anomaly, PressureDomain)>,
    snapshot: &SystemSnapshot,
    state: HealthState,
) {
    if state != HealthState::Healthy {
        candidates.push((
            Anomaly {
                state,
                title: if state >= HealthState::Pressured {
                    String::from("Network pressure")
                } else {
                    String::from("Network packet drops or errors")
                },
                detail: snapshot
                    .network
                    .evidence
                    .as_ref()
                    .filter(|e| e.health != HealthState::Healthy)
                    .map_or_else(
                        || {
                            format!(
                                "{}/s drops, {}/s errors (packet denominator unavailable)",
                                snapshot.network.drops_per_sec, snapshot.network.errs_per_sec
                            )
                        },
                        crate::network::NetworkEvidence::detail,
                    ),
            },
            PressureDomain::None,
        ));
    }
}

fn format_memory_anomaly_detail(snapshot: &SystemSnapshot) -> String {
    let mem_press = snapshot.memory.pressure_pct.value();
    let mut detail = if let Some(psi) = snapshot.memory.psi {
        format!(
            "Pressure score {mem_press:.0}/100, PSI {:.1}% some / {:.1}% full, swap {}",
            psi.primary_some().value(),
            psi.full_avg10.value(),
            snapshot.memory.swap_used.format_compact()
        )
    } else {
        format!(
            "Pressure score {mem_press:.0}/100, avail {} / {}, swap {}",
            snapshot.memory.available.format_compact(),
            snapshot.memory.total.format_compact(),
            snapshot.memory.swap_used.format_compact()
        )
    };
    if let Some(swap_out) = snapshot.memory.swap_out_pages_per_sec.filter(|&n| n > 0) {
        let _ = write!(detail, ", swap-out {swap_out} pg/s");
    }
    if let Some(majflt) = snapshot.memory.major_faults_per_sec.filter(|&n| n > 0) {
        let _ = write!(detail, ", majflt {majflt}/s");
    }
    detail
}

fn format_storage_anomaly_detail(snapshot: &SystemSnapshot, io_some: f32, io_full: f32) -> String {
    let mut detail = if snapshot.storage.psi.is_some() {
        format!(
            "I/O PSI {io_some:.0}% some / {io_full:.0}% full, await {:.1}ms",
            snapshot.storage.await_ms.value()
        )
    } else {
        format!(
            "Disk await {:.1}ms, busy {:.0}%",
            snapshot.storage.await_ms.value(),
            snapshot.storage.busy_pct.value()
        )
    };
    if let Some(qd) = snapshot.storage.queue_depth.filter(|q| q.value() >= 0.5) {
        let _ = write!(detail, ", qdepth {:.1}", qd.value());
    }
    detail
}
