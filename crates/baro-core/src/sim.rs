use std::sync::{Arc, OnceLock};

use crate::collector::{CollectError, Collector};
use crate::types::{
    Bytes, Celsius, CgroupSample, CpuMetrics, FrameMetrics, GpuMetrics, HostId, HostInfo,
    MemoryMetrics, Millis, NetworkMetrics, NonNegF32, Percent, Pid, ProcessSample, PsiMetric,
    StorageMetrics, SystemSnapshot, Watts,
};

/// Deterministic tick interval in milliseconds emitted by [`SimCollector`].
pub const SIM_CADENCE_MS: u64 = 1_000;

/// Selectable simulation scenario for cross-platform demos and UI verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SimScenario {
    #[default]
    MlDataloader,
    AgentsMemory,
    GamingStutter,
}

impl SimScenario {
    #[must_use]
    pub const fn host_name(self) -> &'static str {
        match self {
            Self::MlDataloader => "linux-ml",
            Self::AgentsMemory => "mbp-m4",
            Self::GamingStutter => "win-gaming",
        }
    }
}

pub const DEMO_HOSTS: [(SimScenario, u64); 3] = [
    (SimScenario::AgentsMemory, 11),
    (SimScenario::MlDataloader, 7),
    (SimScenario::GamingStutter, 33),
];

/// # Errors
/// Rejects unknown targets so a typo cannot silently select another machine.
pub fn demo_host_index(target: Option<&str>) -> Result<usize, String> {
    let name = match target {
        None | Some("ml-rig-01") => SimScenario::MlDataloader.host_name(),
        Some("mac-studio") => SimScenario::AgentsMemory.host_name(),
        Some("gaming-pc") => SimScenario::GamingStutter.host_name(),
        Some(name) => name,
    };
    DEMO_HOSTS
        .iter()
        .position(|(scenario, _)| scenario.host_name() == name)
        .ok_or_else(|| format!("unknown demo host {name}. Choose linux-ml, mbp-m4 or win-gaming"))
}

/// Deterministic seeded telemetry simulator for `--demo` mode and contract tests.
#[derive(Debug, Clone)]
pub struct SimCollector {
    tick: u64,
    seed: u64,
    scenario: SimScenario,
    base_timestamp_ms: u64,
}

impl SimCollector {
    /// Creates a simulator starting at a deterministic seed in the ML dataloader scenario.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self::with_scenario(seed, SimScenario::MlDataloader)
    }

    /// Creates a simulator for a specific workload scenario.
    #[must_use]
    pub const fn with_scenario(seed: u64, scenario: SimScenario) -> Self {
        Self {
            tick: 0,
            seed,
            scenario,
            base_timestamp_ms: 1_765_320_000_000,
        }
    }

    /// Generates `count` historical snapshots with periodic spikes around phase 80/120.
    #[must_use]
    pub fn preseed_history(&mut self, count: usize) -> Vec<SystemSnapshot> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.snapshot_for_tick(self.tick));
            self.tick = self.tick.saturating_add(1);
        }
        out
    }

    fn next_unit(&mut self) -> f32 {
        self.seed = self
            .seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let bits = (self.seed >> 40) as u32;
        (bits as f32) / ((1_u32 << 24) as f32)
    }

    fn snapshot_for_tick(&mut self, tick: u64) -> SystemSnapshot {
        let jitter = (self.next_unit() - 0.5) * 4.0;
        let phase = tick % 120;
        let spike_distance = phase.abs_diff(80);
        let spike_weight = if spike_distance <= 4 {
            1.0 - (spike_distance as f32) * 0.2
        } else {
            0.0
        };

        match self.scenario {
            SimScenario::MlDataloader => self.ml_snapshot(tick, jitter, spike_weight),
            SimScenario::AgentsMemory => self.agents_snapshot(tick, jitter, spike_weight),
            SimScenario::GamingStutter => self.gaming_snapshot(tick, jitter, spike_weight),
        }
    }

    fn ml_snapshot(&self, tick: u64, jitter: f32, stall_weight: f32) -> SystemSnapshot {
        let in_stall = stall_weight > 0.0;
        let cpu_total = Percent::new(58.0 + jitter + stall_weight * 28.0);
        let gpu_busy = Percent::new((94.0 + jitter * 0.5) - stall_weight * 58.0);
        let io_busy = Percent::new(16.0 + jitter.abs() + stall_weight * 66.0);
        let io_some = Percent::new(stall_weight * 44.0);
        let io_full = Percent::new(stall_weight * 12.0);
        let cpu_some = Percent::new(if in_stall { stall_weight * 18.0 } else { 0.4 });
        let total_mem = 64 * 1024 * 1024 * 1024_u64;
        let avail_mem = (22 * 1024 * 1024 * 1024_u64)
            .saturating_sub((stall_weight * 3.0 * 1_073_741_824.0) as u64);

        SystemSnapshot {
            timestamp_ms: self.base_timestamp_ms + tick * SIM_CADENCE_MS,
            host: HostInfo {
                id: HostId::new(self.scenario.host_name()).unwrap_or_else(|_| HostId::localhost()),
                os_name: String::from("Linux"),
                hardware_summary: String::from("AMD Ryzen 7 5800X3D / RX 6800 XT (simulated)"),
                uptime_secs: 14 * 86_400 + 3 * 3_600 + tick,
                logical_cores: 16,
            },
            cpu: CpuMetrics {
                total_pct: cpu_total,
                per_core_pct: per_core_series(16, cpu_total),
                temp_c: Celsius::new(66.0 + stall_weight * 11.0),
                power_w: Some(Watts::new(72.0 + stall_weight * 24.0)),
                psi: Some(PsiMetric::new(cpu_some, Percent::ZERO)),
                irq_psi: Some(PsiMetric::new(Percent::ZERO, Percent::ZERO)),
                run_queue_len: if in_stall { 11 } else { 3 },
            },
            memory: MemoryMetrics {
                total: Bytes(total_mem),
                available: Bytes(avail_mem),
                used_pct: Percent::from_ratio(total_mem - avail_mem, total_mem),
                active_anon: Bytes(36 * 1024 * 1024 * 1024),
                cache: Bytes(18 * 1024 * 1024 * 1024),
                swap_total: Bytes(8 * 1024 * 1024 * 1024),
                swap_used: Bytes(256 * 1024 * 1024),
                compressed: None,
                pageouts_per_sec: Some(0),
                // Keep healthy memory pressure separate from occupancy (~8% when healthy).
                pressure_pct: Percent::new(8.0 + stall_weight * 6.0),
                psi: Some(PsiMetric::new(
                    Percent::new(stall_weight * 8.0),
                    Percent::ZERO,
                )),
                swap_in_pages_per_sec: Some(0),
                swap_out_pages_per_sec: Some(0),
                major_faults_per_sec: Some((stall_weight * 6.0) as u64),
                oom_kills_delta: Some(0),
            },
            gpus: vec![GpuMetrics {
                index: 0,
                name: String::from("Radeon RX 6800 XT"),
                busy_pct: gpu_busy,
                vram_used: Bytes(13_421_772_800),
                vram_total: Bytes(17_163_091_968),
                power_w: Some(Watts::new(212.0 - stall_weight * 98.0)),
                temp_c: Celsius::new(71.0 - stall_weight * 9.0),
                junction_temp_c: Celsius::new(82.0 - stall_weight * 12.0),
                fan_rpm: Some(1_640),
                throttled: false,
            }],
            storage: StorageMetrics {
                read_bytes_per_sec: (640.0 + stall_weight * 2_100.0) as u64 * 1024 * 1024,
                write_bytes_per_sec: 88 * 1024 * 1024,
                busy_pct: io_busy,
                await_ms: Millis::new(0.3 + stall_weight * 4.4),
                psi: Some(PsiMetric::new(io_some, io_full)),
                queue_depth: Some(NonNegF32::new(0.4 + stall_weight * 11.6)),
            },
            network: NetworkMetrics {
                recv_bytes_per_sec: 12_400_000,
                send_bytes_per_sec: 1_900_000,
                drops_per_sec: 0,
                errs_per_sec: 0,
                evidence: None,
            },
            frame: None,
            processes: ml_processes(stall_weight),
            collector_duration_us: 420,
            compacted_omitted_procs: 0,
            cgroups: ml_cgroups(cpu_total, stall_weight),
        }
    }

    fn agents_snapshot(&self, tick: u64, jitter: f32, press_weight: f32) -> SystemSnapshot {
        let cpu_total = Percent::new(36.0 + jitter + press_weight * 40.0);
        let total_mem = 64 * 1024 * 1024 * 1024_u64;
        let avail_mem = (20 * 1024 * 1024 * 1024_u64)
            .saturating_sub((press_weight * 14.0 * 1_073_741_824.0) as u64);
        let mem_press = Percent::new(14.0 + press_weight * 58.0);

        SystemSnapshot {
            timestamp_ms: self.base_timestamp_ms + tick * SIM_CADENCE_MS,
            host: HostInfo {
                id: HostId::new(self.scenario.host_name()).unwrap_or_else(|_| HostId::localhost()),
                os_name: String::from("macOS"),
                hardware_summary: String::from("Apple M4 Max (16C / 40G) (simulated)"),
                uptime_secs: 6 * 86_400 + 14 * 3_600 + tick,
                logical_cores: 16,
            },
            cpu: CpuMetrics {
                total_pct: cpu_total,
                per_core_pct: per_core_series(16, cpu_total),
                temp_c: Celsius::new(58.0 + press_weight * 18.0),
                power_w: Some(Watts::new(26.0 + press_weight * 28.0)),
                psi: None,
                irq_psi: None,
                run_queue_len: 4,
            },
            memory: MemoryMetrics {
                total: Bytes(total_mem),
                available: Bytes(avail_mem),
                used_pct: Percent::from_ratio(total_mem - avail_mem, total_mem),
                active_anon: Bytes(28 * 1024 * 1024 * 1024),
                cache: Bytes(12 * 1024 * 1024 * 1024),
                swap_total: Bytes(16 * 1024 * 1024 * 1024),
                swap_used: Bytes(((0.4 + press_weight * 3.0) * 1_073_741_824.0) as u64),
                compressed: Some(Bytes(((9.2 + press_weight * 7.6) * 1_073_741_824.0) as u64)),
                pageouts_per_sec: Some((press_weight * 48.0 * 1024.0 * 1024.0) as u64),
                pressure_pct: mem_press,
                psi: None,
                swap_in_pages_per_sec: None,
                swap_out_pages_per_sec: None,
                major_faults_per_sec: None,
                oom_kills_delta: None,
            },
            gpus: vec![GpuMetrics {
                index: 0,
                name: String::from("Apple M4 Max GPU"),
                busy_pct: Percent::new(14.0 + jitter.abs()),
                vram_used: Bytes(2 * 1024 * 1024 * 1024),
                vram_total: Bytes(48 * 1024 * 1024 * 1024),
                power_w: Some(Watts::new(6.0)),
                temp_c: Celsius::new(54.0),
                junction_temp_c: None,
                fan_rpm: None,
                throttled: false,
            }],
            storage: StorageMetrics {
                read_bytes_per_sec: (120.0 + press_weight * 290.0) as u64 * 1024 * 1024,
                write_bytes_per_sec: (45.0 + press_weight * 845.0) as u64 * 1024 * 1024,
                busy_pct: Percent::new(8.0 + press_weight * 34.0),
                await_ms: Millis::new(0.2 + press_weight * 1.7),
                psi: None,
                queue_depth: None,
            },
            network: NetworkMetrics {
                recv_bytes_per_sec: 1_050_000,
                send_bytes_per_sec: 150_000,
                drops_per_sec: 0,
                errs_per_sec: 0,
                evidence: None,
            },
            frame: None,
            processes: agent_processes(press_weight),
            collector_duration_us: 380,
            compacted_omitted_procs: 0,
            cgroups: Vec::new(),
        }
    }

    fn gaming_snapshot(&self, tick: u64, jitter: f32, stutter_weight: f32) -> SystemSnapshot {
        let cpu_total = Percent::new(46.0 + jitter + stutter_weight * 42.0);
        let ft_ms = 8.1 + jitter.abs() * 0.2 + stutter_weight * 13.3;
        let gpu_busy_ms = 6.9 + stutter_weight * 0.3;
        let one_pct = (1000.0 / (ft_ms * 1.15)).max(30.0);
        let total_mem = 32 * 1024 * 1024 * 1024_u64;
        let avail_mem = 13 * 1024 * 1024 * 1024_u64;

        SystemSnapshot {
            timestamp_ms: self.base_timestamp_ms + tick * SIM_CADENCE_MS,
            host: HostInfo {
                id: HostId::new(self.scenario.host_name()).unwrap_or_else(|_| HostId::localhost()),
                os_name: String::from("Windows"),
                hardware_summary: String::from("Ryzen 7 7800X3D / RTX 4080 Super (simulated)"),
                uptime_secs: 4 * 3_600 + 22 * 60 + tick,
                logical_cores: 16,
            },
            cpu: CpuMetrics {
                total_pct: cpu_total,
                per_core_pct: per_core_series(16, cpu_total),
                temp_c: Celsius::new(64.0 + stutter_weight * 12.0),
                power_w: Some(Watts::new(78.0 + stutter_weight * 34.0)),
                psi: None,
                irq_psi: None,
                run_queue_len: 3,
            },
            memory: MemoryMetrics {
                total: Bytes(total_mem),
                available: Bytes(avail_mem),
                used_pct: Percent::from_ratio(total_mem - avail_mem, total_mem),
                active_anon: Bytes(18 * 1024 * 1024 * 1024),
                cache: Bytes(6 * 1024 * 1024 * 1024),
                swap_total: Bytes(8 * 1024 * 1024 * 1024),
                swap_used: Bytes(0),
                compressed: None,
                pageouts_per_sec: None,
                pressure_pct: Percent::new(12.0),
                psi: None,
                swap_in_pages_per_sec: None,
                swap_out_pages_per_sec: None,
                major_faults_per_sec: None,
                oom_kills_delta: None,
            },
            gpus: vec![GpuMetrics {
                index: 0,
                name: String::from("RTX 4080 Super"),
                busy_pct: Percent::new(88.0 - stutter_weight * 27.0),
                vram_used: Bytes(11_700 * 1024 * 1024),
                vram_total: Bytes(16 * 1024 * 1024 * 1024),
                power_w: Some(Watts::new(224.0 - stutter_weight * 48.0)),
                temp_c: Celsius::new(68.0),
                junction_temp_c: Celsius::new(79.0),
                fan_rpm: Some(1_520),
                throttled: false,
            }],
            storage: StorageMetrics {
                read_bytes_per_sec: (240.0 + stutter_weight * 900.0) as u64 * 1024 * 1024,
                write_bytes_per_sec: 12 * 1024 * 1024,
                busy_pct: Percent::new(9.0 + stutter_weight * 28.0),
                await_ms: Millis::new(0.1 + stutter_weight * 1.1),
                psi: None,
                queue_depth: None,
            },
            network: NetworkMetrics {
                recv_bytes_per_sec: 450_000,
                send_bytes_per_sec: 120_000,
                drops_per_sec: 0,
                errs_per_sec: 0,
                evidence: None,
            },
            frame: Some(FrameMetrics {
                frametime_ms: Millis::new(ft_ms),
                gpu_busy_ms: Millis::new(gpu_busy_ms),
                one_pct_low_fps: NonNegF32::new(one_pct),
                target_name: String::from("Cyberpunk2077.exe"),
            }),
            processes: vec![ProcessSample {
                pid: Pid::new(18420).unwrap_or(Pid::ONE),
                ppid: 1,
                name: Arc::clone(&sim_strings().cyberpunk_name),
                cmdline: Arc::clone(&sim_strings().cyberpunk_cmd),
                cwd: Some(Arc::clone(&sim_strings().cyberpunk_cwd)),
                session_tag: None,
                cpu_pct: NonNegF32::new(44.0 + stutter_weight * 58.0),
                rss: Bytes(12_600 * 1024 * 1024),
                vram: Bytes(11_400 * 1024 * 1024),
                io_bytes_per_sec: (40.0 + stutter_weight * 280.0) as u64 * 1024 * 1024,
            }],
            collector_duration_us: 390,
            compacted_omitted_procs: 0,
            cgroups: Vec::new(),
        }
    }
}

impl Collector for SimCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let snap = self.snapshot_for_tick(self.tick);
        self.tick = self.tick.saturating_add(1);
        Ok(snap)
    }
}

fn ml_cgroups(cpu_total: Percent, stall_weight: f32) -> Vec<CgroupSample> {
    vec![
        CgroupSample {
            path: Arc::from(
                "/user.slice/user-1000.slice/user@1000.service/compute.slice/ml-train.scope",
            ),
            cpu_pct: NonNegF32::new(cpu_total.value() * 8.0),
            cpu_throttled_pct: Some(NonNegF32::ZERO),
            memory_current: Bytes(32 * 1_073_741_824),
            memory_peak: Some(Bytes(36 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(
                Percent::new(stall_weight * 6.0),
                Percent::ZERO,
            )),
            io_read_bytes_per_sec: (600.0 + stall_weight * 2_000.0) as u64 * 1_048_576,
            io_write_bytes_per_sec: 80 * 1_048_576,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: true,
        },
        CgroupSample {
            path: Arc::from("/user.slice/user-1000.slice/user@1000.service/compute.slice"),
            cpu_pct: NonNegF32::new(cpu_total.value() * 9.0),
            cpu_throttled_pct: Some(NonNegF32::ZERO),
            memory_current: Bytes(34 * 1_073_741_824),
            memory_peak: Some(Bytes(38 * 1_073_741_824)),
            memory_psi: Some(PsiMetric::new(
                Percent::new(stall_weight * 6.0),
                Percent::ZERO,
            )),
            io_read_bytes_per_sec: (620.0 + stall_weight * 2_050.0) as u64 * 1_048_576,
            io_write_bytes_per_sec: 84 * 1_048_576,
            oom_kills_delta: 0,
            memory_high_events_delta: 0,
            memory_max_events_delta: 0,
            is_leaf: false,
        },
    ]
}

fn per_core_series(count: usize, avg: Percent) -> Vec<Percent> {
    (0..count)
        .map(|c| {
            let offset = ((c as f32) - (count as f32) * 0.5) * 1.4;
            Percent::new(avg.value() + offset)
        })
        .collect()
}

struct SimStrings {
    cyberpunk_name: Arc<str>,
    cyberpunk_cmd: Arc<str>,
    cyberpunk_cwd: Arc<str>,
    train_name: Arc<str>,
    train_cmd: Arc<str>,
    vision_cwd: Arc<str>,
    worker_name: Arc<str>,
    worker_cmd: Arc<str>,
    claude_name: Arc<str>,
    claude_cmd: Arc<str>,
    baro_cwd: Arc<str>,
    agents_core_tag: Arc<str>,
    ra_name: Arc<str>,
    ra_cmd: Arc<str>,
    codex_name: Arc<str>,
    codex_cmd: Arc<str>,
    webapp_cwd: Arc<str>,
    agents_web_tag: Arc<str>,
    vitest_name: Arc<str>,
    vitest_cmd: Arc<str>,
    agents_baro_tag: Arc<str>,
}

fn sim_strings() -> &'static SimStrings {
    static STRINGS: OnceLock<SimStrings> = OnceLock::new();
    STRINGS.get_or_init(|| SimStrings {
        cyberpunk_name: Arc::from("Cyberpunk2077.exe"),
        cyberpunk_cmd: Arc::from("Cyberpunk2077.exe -dx12"),
        cyberpunk_cwd: Arc::from("C:\\Games\\Cyberpunk 2077"),
        train_name: Arc::from("train_eval.py"),
        train_cmd: Arc::from("python3 train_eval.py --bf16"),
        vision_cwd: Arc::from("~/work/vision-ft"),
        worker_name: Arc::from("pt_data_worker"),
        worker_cmd: Arc::from("python3 -m torch.utils.data"),
        claude_name: Arc::from("claude"),
        claude_cmd: Arc::from("claude --session baro"),
        baro_cwd: Arc::from("~/repos/baro"),
        agents_core_tag: Arc::from("agents/core"),
        ra_name: Arc::from("rust-analyzer"),
        ra_cmd: Arc::from("rust-analyzer --stdio"),
        codex_name: Arc::from("codex"),
        codex_cmd: Arc::from("codex-cli --full-auto"),
        webapp_cwd: Arc::from("~/repos/web-app"),
        agents_web_tag: Arc::from("agents/web"),
        vitest_name: Arc::from("vitest"),
        vitest_cmd: Arc::from("node vitest --watch"),
        agents_baro_tag: Arc::from("agents/baro"),
    })
}

fn ml_processes(stall_weight: f32) -> Vec<ProcessSample> {
    let s = sim_strings();
    vec![
        ProcessSample {
            pid: Pid::new(1010).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::clone(&s.train_name),
            cmdline: Arc::clone(&s.train_cmd),
            cwd: Some(Arc::clone(&s.vision_cwd)),
            session_tag: None,
            cpu_pct: NonNegF32::new(145.0 + stall_weight * 90.0),
            rss: Bytes(14 * 1024 * 1024 * 1024),
            vram: Bytes(13_100_000_000),
            io_bytes_per_sec: (120.0 + stall_weight * 480.0) as u64 * 1024 * 1024,
        },
        ProcessSample {
            pid: Pid::new(1011).unwrap_or(Pid::ONE),
            ppid: 1010,
            name: Arc::clone(&s.worker_name),
            cmdline: Arc::clone(&s.worker_cmd),
            cwd: Some(Arc::clone(&s.vision_cwd)),
            session_tag: None,
            cpu_pct: NonNegF32::new(235.0 + stall_weight * 210.0),
            rss: Bytes(9 * 1024 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: (300.0 + stall_weight * 1_600.0) as u64 * 1024 * 1024,
        },
        ProcessSample {
            pid: Pid::new(2010).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::clone(&s.claude_name),
            cmdline: Arc::clone(&s.claude_cmd),
            cwd: Some(Arc::clone(&s.baro_cwd)),
            session_tag: Some(Arc::clone(&s.agents_core_tag)),
            cpu_pct: NonNegF32::new(12.0),
            rss: Bytes(360 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 512 * 1024,
        },
        ProcessSample {
            pid: Pid::new(2011).unwrap_or(Pid::ONE),
            ppid: 2010,
            name: Arc::clone(&s.ra_name),
            cmdline: Arc::clone(&s.ra_cmd),
            cwd: Some(Arc::clone(&s.baro_cwd)),
            session_tag: Some(Arc::clone(&s.agents_core_tag)),
            cpu_pct: NonNegF32::new(48.0),
            rss: Bytes(1_800 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 128 * 1024,
        },
    ]
}

fn agent_processes(press_weight: f32) -> Vec<ProcessSample> {
    let s = sim_strings();
    vec![
        ProcessSample {
            pid: Pid::new(4010).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::clone(&s.codex_name),
            cmdline: Arc::clone(&s.codex_cmd),
            cwd: Some(Arc::clone(&s.webapp_cwd)),
            session_tag: Some(Arc::clone(&s.agents_web_tag)),
            cpu_pct: NonNegF32::new(44.0 + press_weight * 48.0),
            rss: Bytes(((3.2 + press_weight * 8.4) * 1_073_741_824.0) as u64),
            vram: Bytes(0),
            io_bytes_per_sec: 1_400_000,
        },
        ProcessSample {
            pid: Pid::new(4011).unwrap_or(Pid::ONE),
            ppid: 4010,
            name: Arc::clone(&s.vitest_name),
            cmdline: Arc::clone(&s.vitest_cmd),
            cwd: Some(Arc::clone(&s.webapp_cwd)),
            session_tag: Some(Arc::clone(&s.agents_web_tag)),
            cpu_pct: NonNegF32::new(42.0 + press_weight * 30.0),
            rss: Bytes(((2.1 + press_weight * 6.0) * 1_073_741_824.0) as u64),
            vram: Bytes(0),
            io_bytes_per_sec: 900_000,
        },
        ProcessSample {
            pid: Pid::new(4020).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::clone(&s.claude_name),
            cmdline: Arc::clone(&s.claude_cmd),
            cwd: Some(Arc::clone(&s.baro_cwd)),
            session_tag: Some(Arc::clone(&s.agents_baro_tag)),
            cpu_pct: NonNegF32::new(36.0),
            rss: Bytes(2 * 1024 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 600_000,
        },
    ]
}
