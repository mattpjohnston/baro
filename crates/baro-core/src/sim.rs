use crate::collector::{CollectError, Collector};
use crate::types::{
    Bytes, Celsius, CpuMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, Percent, Pid, ProcessSample, PsiMetric, StorageMetrics, SystemSnapshot, Watts,
};

/// Deterministic seeded telemetry simulator for cross-platform `--demo` mode and contract tests.
#[derive(Debug, Clone)]
pub struct SimCollector {
    tick: u64,
    seed: u64,
    base_timestamp_ms: u64,
}

impl SimCollector {
    /// Creates a simulator starting at a deterministic seed.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            tick: 0,
            seed,
            base_timestamp_ms: 1_765_320_000_000,
        }
    }

    /// Generates `count` historical snapshots including a realistic dataloader I/O stall around
    /// two-thirds of the timeline so time-travel scrubbing can inspect a real spike immediately.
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
        // 64-bit LCG constants from Knuth.
        self.seed = self
            .seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let bits = (self.seed >> 40) as u32;
        (bits as f32) / ((1_u32 << 24) as f32)
    }

    fn snapshot_for_tick(&mut self, tick: u64) -> SystemSnapshot {
        let jitter = (self.next_unit() - 0.5) * 4.0;
        let spike_distance = tick.abs_diff(80);
        let in_stall = tick <= 119 && spike_distance <= 4;
        let stall_weight = if in_stall {
            1.0 - (spike_distance as f32) * 0.2
        } else {
            0.0
        };

        let cpu_total = Percent::new(58.0 + jitter + stall_weight * 28.0);
        let gpu_busy = Percent::new((94.0 + jitter * 0.5) - stall_weight * 58.0);
        let io_busy = Percent::new(16.0 + jitter.abs() + stall_weight * 66.0);
        let io_some = Percent::new(stall_weight * 44.0);
        let io_full = Percent::new(stall_weight * 12.0);
        let cpu_some = Percent::new(if in_stall { stall_weight * 18.0 } else { 0.4 });
        let cpu_temp = Celsius::new(66.0 + stall_weight * 11.0);
        let gpu_edge = Celsius::new(71.0 - stall_weight * 9.0);
        let gpu_junc = Celsius::new(82.0 - stall_weight * 12.0);

        let total_mem = 64 * 1024 * 1024 * 1024;
        let avail_mem = (22 * 1024 * 1024 * 1024_u64)
            .saturating_sub((stall_weight * 3.0 * 1_073_741_824.0) as u64);
        let gpu_watts = 212.0 - stall_weight * 98.0;

        let per_core: Vec<Percent> = (0..16)
            .map(|c| {
                let offset = ((c as f32) - 7.5) * 1.4;
                Percent::new(cpu_total.value() + offset)
            })
            .collect();

        let host_id = HostId::new("linux-ml").unwrap_or_else(|_| HostId::localhost());

        SystemSnapshot {
            timestamp_ms: self.base_timestamp_ms + tick * 1_000,
            host: HostInfo {
                id: host_id,
                os_name: String::from("Linux"),
                hardware_summary: String::from("AMD Ryzen 7 5800X3D / RX 6800 XT"),
                uptime_secs: 14 * 86_400 + 3 * 3_600 + tick,
            },
            cpu: CpuMetrics {
                total_pct: cpu_total,
                per_core_pct: per_core,
                temp_c: cpu_temp,
                psi: Some(PsiMetric {
                    some_avg10: cpu_some,
                    full_avg10: Percent::ZERO,
                }),
                run_queue_len: if in_stall { 11 } else { 3 },
            },
            memory: MemoryMetrics {
                total: Bytes(total_mem),
                available: Bytes(avail_mem),
                active_anon: Bytes(36 * 1024 * 1024 * 1024),
                cache: Bytes(18 * 1024 * 1024 * 1024),
                swap_total: Bytes(8 * 1024 * 1024 * 1024),
                swap_used: Bytes(256 * 1024 * 1024),
                compressed: None,
                pageouts_per_sec: None,
                pressure_pct: Percent::from_ratio(total_mem - avail_mem, total_mem),
                psi: Some(PsiMetric {
                    some_avg10: Percent::new(stall_weight * 8.0),
                    full_avg10: Percent::ZERO,
                }),
            },
            gpus: vec![GpuMetrics {
                index: 0,
                name: String::from("Radeon RX 6800 XT"),
                busy_pct: gpu_busy,
                vram_used: Bytes(13_421_772_800),
                vram_total: Bytes(17_163_091_968),
                power_w: Some(Watts::new(gpu_watts)),
                temp_c: gpu_edge,
                junction_temp_c: gpu_junc,
                fan_rpm: Some(1_640),
                throttled: false,
            }],
            storage: StorageMetrics {
                read_bytes_per_sec: (640.0 + stall_weight * 2_100.0) as u64 * 1024 * 1024,
                write_bytes_per_sec: 88 * 1024 * 1024,
                busy_pct: io_busy,
                await_ms: Millis::new(0.3 + stall_weight * 4.4),
                psi: Some(PsiMetric {
                    some_avg10: io_some,
                    full_avg10: io_full,
                }),
            },
            network: NetworkMetrics {
                recv_bytes_per_sec: 12_400_000,
                send_bytes_per_sec: 1_900_000,
                drop_count: 0,
            },
            frame: None,
            processes: sim_processes(stall_weight),
            collector_duration_us: 420,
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

fn sim_processes(stall_weight: f32) -> Vec<ProcessSample> {
    vec![
        ProcessSample {
            pid: Pid::new(1010).unwrap_or(Pid::ONE),
            ppid: 1,
            name: String::from("train_eval.py"),
            cmdline: String::from("python3 train_eval.py --bf16"),
            cwd: Some(String::from("~/work/vision-ft")),
            rex_block: None,
            cpu_pct: 145.0 + stall_weight * 90.0,
            rss: Bytes(14 * 1024 * 1024 * 1024),
            vram: Bytes(13_100_000_000),
            io_bytes_per_sec: (120.0 + stall_weight * 480.0) as u64 * 1024 * 1024,
        },
        ProcessSample {
            pid: Pid::new(1011).unwrap_or(Pid::ONE),
            ppid: 1010,
            name: String::from("pt_data_worker"),
            cmdline: String::from("python3 -m torch.utils.data"),
            cwd: Some(String::from("~/work/vision-ft")),
            rex_block: None,
            cpu_pct: 235.0 + stall_weight * 210.0,
            rss: Bytes(9 * 1024 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: (300.0 + stall_weight * 1_600.0) as u64 * 1024 * 1024,
        },
        ProcessSample {
            pid: Pid::new(2010).unwrap_or(Pid::ONE),
            ppid: 1,
            name: String::from("claude"),
            cmdline: String::from("claude --session baro"),
            cwd: Some(String::from("~/repos/baro")),
            rex_block: Some(String::from("agents/core")),
            cpu_pct: 12.0,
            rss: Bytes(360 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 512 * 1024,
        },
        ProcessSample {
            pid: Pid::new(2011).unwrap_or(Pid::ONE),
            ppid: 2010,
            name: String::from("rust-analyzer"),
            cmdline: String::from("rust-analyzer --stdio"),
            cwd: Some(String::from("~/repos/baro")),
            rex_block: Some(String::from("agents/core")),
            cpu_pct: 48.0,
            rss: Bytes(1_800 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 128 * 1024,
        },
        ProcessSample {
            pid: Pid::new(3010).unwrap_or(Pid::ONE),
            ppid: 1,
            name: String::from("rex-server"),
            cmdline: String::from("rex-server --daemon"),
            cwd: Some(String::from("~/")),
            rex_block: None,
            cpu_pct: 1.5,
            rss: Bytes(180 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 0,
        },
    ]
}
