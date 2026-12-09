//! Linux procfs/sysfs/drm/hwmon live telemetry collector.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::types::{
    Bytes, Celsius, CpuMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, Percent, Pid, ProcessSample, PsiMetric, StorageMetrics, SystemSnapshot, Watts,
};

use crate::parsers::{
    CpuStatRaw, DiskTotalsRaw, MemInfoRaw, NetTotalsRaw, parse_diskstats, parse_drm_fdinfo,
    parse_environ_rex_block, parse_meminfo, parse_net_dev, parse_proc_pid_stat, parse_proc_stat,
    parse_proc_status_rss_bytes, parse_psi, parse_uptime_secs,
};

/// Collects live Linux CPU, PSI, memory, AMD/DRM GPU, hwmon, storage, network, and process metrics.
#[derive(Debug)]
pub struct LinuxCollector {
    prev_cpu: Option<CpuStatRaw>,
    prev_disk: Option<(DiskTotalsRaw, Instant)>,
    prev_net: Option<(NetTotalsRaw, Instant)>,
    prev_proc_ticks: HashMap<u32, u64>,
    prev_total_ticks: Option<u64>,
    cpu_count: usize,
    host_info_cache: Option<(HostId, String, String)>,
}

impl LinuxCollector {
    /// Initializes a Linux procfs/sysfs collector.
    #[must_use]
    pub fn new() -> Self {
        let cpu_count = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            prev_cpu: None,
            prev_disk: None,
            prev_net: None,
            prev_proc_ticks: HashMap::new(),
            prev_total_ticks: None,
            cpu_count,
            host_info_cache: None,
        }
    }

    fn host_identity(&mut self) -> (HostId, String, String) {
        if let Some(cached) = &self.host_info_cache {
            return cached.clone();
        }
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .and_then(|s| HostId::new(s).ok())
            .unwrap_or_else(HostId::localhost);

        let cpu_model = read_cpu_model_name().unwrap_or_else(|| String::from("Linux x86_64"));
        let gpus = read_amd_gpus();
        let hw_summary = if let Some(first_gpu) = gpus.first() {
            format!("{cpu_model} / {}", first_gpu.name)
        } else {
            cpu_model
        };
        let triple = (hostname, String::from("Linux"), hw_summary);
        self.host_info_cache = Some(triple.clone());
        triple
    }
}

impl Default for LinuxCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for LinuxCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let start = Instant::now();
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        let stat_text =
            fs::read_to_string("/proc/stat").map_err(|e| CollectError::Io(e.to_string()))?;
        let cpu_raw = parse_proc_stat(&stat_text)
            .ok_or_else(|| CollectError::Parse(String::from("missing aggregate cpu line")))?;

        let mem_text =
            fs::read_to_string("/proc/meminfo").map_err(|e| CollectError::Io(e.to_string()))?;
        let mem_raw = parse_meminfo(&mem_text)
            .ok_or_else(|| CollectError::Parse(String::from("missing MemTotal in meminfo")))?;

        let uptime_secs = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| parse_uptime_secs(&s))
            .unwrap_or(0);

        let (total_pct, per_core_pct) = compute_cpu_deltas(self.prev_cpu.as_ref(), &cpu_raw);
        let total_cpu_delta = self
            .prev_total_ticks
            .map(|prev| cpu_raw.aggregate.total.saturating_sub(prev));

        let cpu_psi = read_psi_file("/proc/pressure/cpu");
        let mem_psi = read_psi_file("/proc/pressure/memory");
        let io_psi = read_psi_file("/proc/pressure/io");

        let disk_raw =
            fs::read_to_string("/proc/diskstats").map_or_default(|s| parse_diskstats(&s));
        let (read_bps, write_bps, io_busy_pct, await_ms) =
            compute_disk_deltas(self.prev_disk, disk_raw, start);

        let net_raw = fs::read_to_string("/proc/net/dev").map_or_default(|s| parse_net_dev(&s));
        let (recv_bps, send_bps) = compute_net_deltas(self.prev_net, net_raw, start);

        let memory = build_memory_metrics(mem_raw, mem_psi);
        let gpus = read_amd_gpus();
        let cpu_temp_c = read_cpu_package_temp();
        let processes =
            collect_processes(&mut self.prev_proc_ticks, total_cpu_delta, self.cpu_count);

        self.prev_total_ticks = Some(cpu_raw.aggregate.total);
        self.prev_cpu = Some(cpu_raw.clone());
        self.prev_disk = Some((disk_raw, start));
        self.prev_net = Some((net_raw, start));

        let (host_id, os_name, hardware_summary) = self.host_identity();
        let elapsed_us = start.elapsed().as_micros() as u64;

        Ok(SystemSnapshot {
            timestamp_ms,
            host: HostInfo {
                id: host_id,
                os_name,
                hardware_summary,
                uptime_secs,
            },
            cpu: CpuMetrics {
                total_pct,
                per_core_pct,
                temp_c: cpu_temp_c,
                psi: cpu_psi,
                run_queue_len: cpu_raw.run_queue_len,
            },
            memory,
            gpus,
            storage: StorageMetrics {
                read_bytes_per_sec: read_bps,
                write_bytes_per_sec: write_bps,
                busy_pct: io_busy_pct,
                await_ms,
                psi: io_psi,
            },
            network: NetworkMetrics {
                recv_bytes_per_sec: recv_bps,
                send_bytes_per_sec: send_bps,
                drop_count: net_raw.drop_count,
            },
            frame: None,
            processes,
            collector_duration_us: elapsed_us,
        })
    }
}

fn read_psi_file(path: &str) -> Option<PsiMetric> {
    fs::read_to_string(path).ok().and_then(|s| parse_psi(&s))
}

fn build_memory_metrics(mem_raw: MemInfoRaw, mem_psi: Option<PsiMetric>) -> MemoryMetrics {
    let swap_used = mem_raw
        .swap_total_bytes
        .saturating_sub(mem_raw.swap_free_bytes);
    let used_mem = mem_raw.total_bytes.saturating_sub(mem_raw.available_bytes);
    let base_pct = Percent::from_ratio(used_mem, mem_raw.total_bytes);
    let pressure_pct = mem_psi.map_or(base_pct, |psi| {
        let psi_weighted = psi.some_avg10.value() + psi.full_avg10.value() * 2.0;
        Percent::new(base_pct.value().max(psi_weighted))
    });

    MemoryMetrics {
        total: Bytes(mem_raw.total_bytes),
        available: Bytes(mem_raw.available_bytes),
        active_anon: Bytes(mem_raw.active_anon_bytes),
        cache: Bytes(mem_raw.cache_bytes),
        swap_total: Bytes(mem_raw.swap_total_bytes),
        swap_used: Bytes(swap_used),
        compressed: None,
        pageouts_per_sec: None,
        pressure_pct,
        psi: mem_psi,
    }
}

fn compute_cpu_deltas(prev: Option<&CpuStatRaw>, cur: &CpuStatRaw) -> (Percent, Vec<Percent>) {
    let Some(prev_stat) = prev else {
        let cores = vec![Percent::ZERO; cur.per_core.len()];
        return (Percent::ZERO, cores);
    };
    let agg = prev_stat.aggregate.delta_percent(cur.aggregate);
    let cores = prev_stat
        .per_core
        .iter()
        .zip(cur.per_core.iter())
        .map(|(p, c)| p.delta_percent(*c))
        .collect();
    (agg, cores)
}

fn compute_disk_deltas(
    prev: Option<(DiskTotalsRaw, Instant)>,
    cur: DiskTotalsRaw,
    now: Instant,
) -> (u64, u64, Percent, Millis) {
    let Some((prev_disk, prev_at)) = prev else {
        return (0, 0, Percent::ZERO, Millis::ZERO);
    };
    let dt = now.duration_since(prev_at).as_secs_f64();
    if dt <= 0.001 {
        return (0, 0, Percent::ZERO, Millis::ZERO);
    }
    let read_bps = (cur.read_bytes.saturating_sub(prev_disk.read_bytes) as f64 / dt) as u64;
    let write_bps = (cur.write_bytes.saturating_sub(prev_disk.write_bytes) as f64 / dt) as u64;
    let io_ms = cur.io_ticks_ms.saturating_sub(prev_disk.io_ticks_ms) as f64;
    let busy_pct = Percent::new(((io_ms / (dt * 1000.0)) * 100.0) as f32);
    let await_ms = Millis::new((io_ms / 100.0).min(500.0) as f32);
    (read_bps, write_bps, busy_pct, await_ms)
}

fn compute_net_deltas(
    prev: Option<(NetTotalsRaw, Instant)>,
    cur: NetTotalsRaw,
    now: Instant,
) -> (u64, u64) {
    let Some((prev_net, prev_at)) = prev else {
        return (0, 0);
    };
    let dt = now.duration_since(prev_at).as_secs_f64();
    if dt <= 0.001 {
        return (0, 0);
    }
    let rx = (cur.recv_bytes.saturating_sub(prev_net.recv_bytes) as f64 / dt) as u64;
    let tx = (cur.send_bytes.saturating_sub(prev_net.send_bytes) as f64 / dt) as u64;
    (rx, tx)
}

fn read_cpu_model_name() -> Option<String> {
    let text = fs::read_to_string("/proc/cpuinfo").ok()?;
    for line in text.lines() {
        if let Some((key, val)) = line.split_once(':')
            && key.trim() == "model name"
        {
            return Some(
                val.trim()
                    .replace(" 8-Core Processor", "")
                    .replace(" 16-Core Processor", ""),
            );
        }
    }
    None
}

fn read_cpu_package_temp() -> Option<Celsius> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        let driver = name.trim();
        if !matches!(driver, "k10temp" | "coretemp" | "zenpower") {
            continue;
        }
        if let Some(temp) = read_hwmon_temp_millic(&dir.join("temp1_input")) {
            return Some(temp);
        }
    }
    None
}

fn read_hwmon_temp_millic(path: &Path) -> Option<Celsius> {
    let raw = fs::read_to_string(path).ok()?;
    let millic = raw.trim().parse::<f32>().ok()?;
    Celsius::new(millic / 1000.0)
}

fn read_amd_gpus() -> Vec<GpuMetrics> {
    let mut gpus = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return gpus;
    };

    let mut card_dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                name.starts_with("card")
                    && !name.contains('-')
                    && name[4..].bytes().all(|b| b.is_ascii_digit())
            })
        })
        .collect();
    card_dirs.sort();

    for (idx, card_path) in card_dirs.into_iter().enumerate() {
        let dev = card_path.join("device");
        let busy_path = dev.join("gpu_busy_percent");
        if !busy_path.exists() {
            continue;
        }
        let busy_pct = fs::read_to_string(&busy_path)
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map_or(Percent::ZERO, Percent::new);

        let vram_used = fs::read_to_string(dev.join("mem_info_vram_used"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let vram_total = fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        let name = read_gpu_name(&dev);
        let (temp_c, junction_temp_c, power_w, fan_rpm) = read_gpu_hwmon(&dev);

        let throttled = junction_temp_c.is_some_and(|t| t.value() >= 105.0);

        gpus.push(GpuMetrics {
            index: idx as u32,
            name,
            busy_pct,
            vram_used: Bytes(vram_used),
            vram_total: Bytes(vram_total),
            power_w,
            temp_c,
            junction_temp_c,
            fan_rpm,
            throttled,
        });
    }

    gpus
}

fn read_gpu_name(dev: &Path) -> String {
    if let Ok(uevent) = fs::read_to_string(dev.join("uevent")) {
        for line in uevent.lines() {
            if let Some(pci_id) = line.strip_prefix("PCI_ID=")
                && pci_id == "1002:73BF"
            {
                return String::from("Radeon RX 6800/6900 XT");
            }
        }
    }
    if let Ok(product) = fs::read_to_string(dev.join("product_name")) {
        let trimmed = product.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    String::from("AMD Radeon GPU")
}

fn read_gpu_hwmon(dev: &Path) -> (Option<Celsius>, Option<Celsius>, Option<Watts>, Option<u32>) {
    let Ok(entries) = fs::read_dir(dev.join("hwmon")) else {
        return (None, None, None, None);
    };
    let Some(hwmon_dir) = entries.flatten().map(|e| e.path()).next() else {
        return (None, None, None, None);
    };

    let mut edge = None;
    let mut junction = None;

    for idx in 1..=6 {
        let label = fs::read_to_string(hwmon_dir.join(format!("temp{idx}_label"))).ok();
        let temp = read_hwmon_temp_millic(&hwmon_dir.join(format!("temp{idx}_input")));
        match label.as_deref().map(str::trim) {
            Some("edge") => edge = temp,
            Some("junction") => junction = temp,
            _ if idx == 1 && edge.is_none() => edge = temp,
            _ => {}
        }
    }

    let power_w = fs::read_to_string(hwmon_dir.join("power1_average"))
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .map(|uw| Watts::new(uw / 1_000_000.0));

    let fan_rpm = fs::read_to_string(hwmon_dir.join("fan1_input"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());

    (edge, junction, power_w, fan_rpm)
}

fn collect_processes(
    prev_ticks: &mut HashMap<u32, u64>,
    total_cpu_delta: Option<u64>,
    cpu_count: usize,
) -> Vec<ProcessSample> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };

    let mut samples = Vec::new();
    let mut next_ticks = HashMap::new();

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid_raw) = pid_str.parse::<u32>() else {
            continue;
        };
        let Some(pid) = Pid::new(pid_raw) else {
            continue;
        };

        let proc_dir = entry.path();
        let Ok(stat_text) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some(stat) = parse_proc_pid_stat(&stat_text) else {
            continue;
        };

        let proc_tick_sum = stat.utime.saturating_add(stat.stime);
        next_ticks.insert(pid_raw, proc_tick_sum);

        let cpu_pct = match (prev_ticks.get(&pid_raw), total_cpu_delta) {
            (Some(&prev), Some(total_dt)) if total_dt > 0 => {
                let d_proc = proc_tick_sum.saturating_sub(prev) as f32;
                (d_proc / (total_dt as f32)) * (cpu_count as f32) * 100.0
            }
            _ => 0.0,
        };

        let rss = fs::read_to_string(proc_dir.join("status"))
            .map_or(0, |s| parse_proc_status_rss_bytes(&s));

        let cmdline = fs::read(proc_dir.join("cmdline")).map_or_else(
            |_| stat.comm.clone(),
            |bytes| {
                let text = bytes
                    .split(|b| *b == 0)
                    .filter(|part| !part.is_empty())
                    .map(|part| String::from_utf8_lossy(part).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ");
                if text.is_empty() {
                    stat.comm.clone()
                } else {
                    text
                }
            },
        );

        let cwd = fs::read_link(proc_dir.join("cwd"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned());

        let rex_block = fs::read(proc_dir.join("environ"))
            .ok()
            .and_then(|b| parse_environ_rex_block(&b));

        let vram = read_proc_drm_vram(&proc_dir);

        samples.push(ProcessSample {
            pid,
            ppid: stat.ppid,
            name: stat.comm,
            cmdline,
            cwd,
            rex_block,
            cpu_pct,
            rss: Bytes(rss),
            vram: Bytes(vram),
            io_bytes_per_sec: 0,
        });
    }

    *prev_ticks = next_ticks;
    // Retain top 250 processes by CPU+RSS to keep snapshot payloads compact while keeping tree links intact.
    if samples.len() > 250 {
        samples.sort_by(|a, b| {
            b.cpu_pct
                .partial_cmp(&a.cpu_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.rss.cmp(&a.rss))
        });
        samples.truncate(250);
    }
    samples
}

fn read_proc_drm_vram(proc_dir: &Path) -> u64 {
    let Ok(fdinfo_dir) = fs::read_dir(proc_dir.join("fdinfo")) else {
        return 0;
    };
    let mut total = 0_u64;
    // Bounded read so processes with thousands of non-GPU file descriptors stay sub-millisecond.
    for entry in fdinfo_dir.flatten().take(64) {
        if let Ok(content) = fs::read_to_string(entry.path())
            && content.contains("drm-memory-vram:")
        {
            total = total.saturating_add(parse_drm_fdinfo(&content));
        }
    }
    total
}
