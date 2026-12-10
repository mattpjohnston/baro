//! Linux procfs/sysfs/drm/hwmon/nvml live telemetry collector.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::types::{
    Bytes, Celsius, CpuMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, NonNegF32, Percent, Pid, ProcessSample, PsiMetric, StorageMetrics,
    SystemSnapshot, Watts,
};

use crate::parsers::{
    CpuStatRaw, DiskDeviceRaw, MemInfoRaw, NetIfaceRaw, is_virtual_iface_name, parse_diskstats,
    parse_drm_fdinfo, parse_environ_session_tag, parse_meminfo, parse_net_dev, parse_proc_io,
    parse_proc_pid_stat, parse_proc_stat, parse_psi, parse_uptime_secs,
};

#[derive(Debug, Clone)]
struct DrmCardInfo {
    card_num: u32,
    dev_dir: PathBuf,
    hwmon_dir: Option<PathBuf>,
    name: String,
}

#[derive(Debug, Clone)]
struct CachedProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    session_tag: Option<Arc<str>>,
    cwd: Option<Arc<str>>,
    dri_fds: Vec<OsString>,
    last_refresh_tick: u64,
}

struct ScratchBuffers {
    text: String,
    bytes: Vec<u8>,
}

impl std::fmt::Debug for ScratchBuffers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScratchBuffers").finish_non_exhaustive()
    }
}

impl ScratchBuffers {
    fn new() -> Self {
        Self {
            text: String::with_capacity(8192),
            bytes: Vec::with_capacity(8192),
        }
    }

    fn read_to_string(&mut self, path: &Path) -> std::io::Result<&str> {
        self.text.clear();
        let mut file = File::open(path)?;
        let _ = file.read_to_string(&mut self.text)?;
        Ok(&self.text)
    }

    fn read_to_bytes(&mut self, path: &Path) -> std::io::Result<&[u8]> {
        self.bytes.clear();
        let mut file = File::open(path)?;
        let _ = file.read_to_end(&mut self.bytes)?;
        Ok(&self.bytes)
    }
}

/// Collects live Linux CPU, PSI, memory, AMD/NVIDIA GPU, hwmon, storage, network, and process metrics.
pub struct LinuxCollector {
    prev_cpu: Option<CpuStatRaw>,
    prev_total_ticks: Option<u64>,
    prev_disks: Option<(HashMap<String, DiskDeviceRaw>, Instant)>,
    prev_net: Option<(HashMap<String, NetIfaceRaw>, Instant)>,
    prev_rapl: Option<(u64, Instant)>,
    prev_proc_ticks: HashMap<(u32, u64), u64>,
    prev_proc_io: HashMap<(u32, u64), (u64, Instant)>,
    proc_meta: HashMap<(u32, u64), CachedProcMeta>,
    tick_counter: u64,
    page_size_bytes: u64,
    cpu_temp_path: Option<PathBuf>,
    rapl_energy_path: Option<PathBuf>,
    drm_cards: Vec<DrmCardInfo>,
    nvml: Option<nvml_wrapper::Nvml>,
    host_info_cache: Option<(HostId, String, String)>,
    scratch: ScratchBuffers,
}

impl std::fmt::Debug for LinuxCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxCollector")
            .field("tick_counter", &self.tick_counter)
            .field("drm_cards", &self.drm_cards.len())
            .field("nvml_available", &self.nvml.is_some())
            .finish_non_exhaustive()
    }
}

impl LinuxCollector {
    /// Initializes a Linux procfs/sysfs/drm collector with cached static sensor paths.
    #[must_use]
    pub fn new() -> Self {
        let drm_cards = discover_drm_cards();
        let nvml = nvml_wrapper::Nvml::init().ok();
        let cpu_temp_path = discover_cpu_temp_path();
        let rapl_energy_path = discover_rapl_path();
        let page_size_bytes = detect_page_size();

        Self {
            prev_cpu: None,
            prev_total_ticks: None,
            prev_disks: None,
            prev_net: None,
            prev_rapl: None,
            prev_proc_ticks: HashMap::new(),
            prev_proc_io: HashMap::new(),
            proc_meta: HashMap::new(),
            tick_counter: 0,
            page_size_bytes,
            cpu_temp_path,
            rapl_energy_path,
            drm_cards,
            nvml,
            host_info_cache: None,
            scratch: ScratchBuffers::new(),
        }
    }

    fn host_identity(&mut self, gpu_names: &[String]) -> (HostId, String, String) {
        if let Some(cached) = &self.host_info_cache {
            return cached.clone();
        }
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .and_then(|s| HostId::new(s).ok())
            .unwrap_or_else(HostId::localhost);

        let cpu_model = read_cpu_model_name().unwrap_or_else(|| String::from("Linux x86_64"));
        let hw_summary = if let Some(first_gpu) = gpu_names.first() {
            format!("{cpu_model} / {first_gpu}")
        } else {
            cpu_model
        };
        let triple = (hostname, String::from("Linux"), hw_summary);
        self.host_info_cache = Some(triple.clone());
        triple
    }

    fn read_cpu_power(&mut self, now: Instant) -> Option<Watts> {
        let path = self.rapl_energy_path.as_ref()?;
        let energy_uj = self
            .scratch
            .read_to_string(path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        let out = self.prev_rapl.and_then(|(prev_uj, prev_at)| {
            let dt = now.duration_since(prev_at).as_secs_f64();
            if dt > 0.001 && energy_uj >= prev_uj {
                let watts = ((energy_uj - prev_uj) as f64) / (dt * 1_000_000.0);
                Some(Watts::new(watts as f32))
            } else {
                None
            }
        });
        self.prev_rapl = Some((energy_uj, now));
        out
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
        self.tick_counter = self.tick_counter.saturating_add(1);
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        let stat_text = self
            .scratch
            .read_to_string(Path::new("/proc/stat"))
            .map_err(|e| CollectError::Io(e.to_string()))?;
        let cpu_raw = parse_proc_stat(stat_text)
            .ok_or_else(|| CollectError::Parse(String::from("missing aggregate cpu line")))?;

        let mem_text = self
            .scratch
            .read_to_string(Path::new("/proc/meminfo"))
            .map_err(|e| CollectError::Io(e.to_string()))?;
        let mem_raw = parse_meminfo(mem_text)
            .ok_or_else(|| CollectError::Parse(String::from("missing MemTotal in meminfo")))?;

        let uptime_secs = self
            .scratch
            .read_to_string(Path::new("/proc/uptime"))
            .ok()
            .and_then(parse_uptime_secs)
            .unwrap_or(0);

        let (total_pct, per_core_pct) = compute_cpu_deltas(self.prev_cpu.as_ref(), &cpu_raw);
        let total_cpu_delta = self
            .prev_total_ticks
            .map(|prev| cpu_raw.aggregate.total.saturating_sub(prev));
        let cpu_cores = cpu_raw.per_core.len().max(1);

        let cpu_psi = read_psi_file(&mut self.scratch, Path::new("/proc/pressure/cpu"));
        let irq_psi = read_psi_file(&mut self.scratch, Path::new("/proc/pressure/irq"));
        let mem_psi = read_psi_file(&mut self.scratch, Path::new("/proc/pressure/memory"));
        let io_psi = read_psi_file(&mut self.scratch, Path::new("/proc/pressure/io"));

        let disk_devices = self
            .scratch
            .read_to_string(Path::new("/proc/diskstats"))
            .map_or_default(parse_diskstats);
        let (storage, next_disks) =
            compute_disk_deltas(self.prev_disks.as_ref(), &disk_devices, io_psi, start);

        let net_ifaces = self
            .scratch
            .read_to_string(Path::new("/proc/net/dev"))
            .map_or_default(parse_net_dev);
        let (network, next_net) = compute_net_deltas(self.prev_net.as_ref(), &net_ifaces, start);

        let memory = build_memory_metrics(mem_raw, mem_psi);
        let mut gpus = read_amd_gpus(&self.drm_cards, &mut self.scratch);
        if let Some(nvml) = &self.nvml {
            append_nvml_gpus(nvml, &mut gpus);
        }

        let cpu_temp_c = self
            .cpu_temp_path
            .as_ref()
            .and_then(|p| read_hwmon_temp_millic(&mut self.scratch, p));
        let cpu_power_w = self.read_cpu_power(start);

        let processes = collect_processes(&mut ProcessCollectCtx {
            prev_ticks: &mut self.prev_proc_ticks,
            prev_io: &mut self.prev_proc_io,
            meta_cache: &mut self.proc_meta,
            scratch: &mut self.scratch,
            total_cpu_delta,
            cpu_cores,
            page_size_bytes: self.page_size_bytes,
            tick_counter: self.tick_counter,
            now: start,
        });

        self.prev_total_ticks = Some(cpu_raw.aggregate.total);
        self.prev_cpu = Some(cpu_raw.clone());
        self.prev_disks = Some((next_disks, start));
        self.prev_net = Some((next_net, start));

        let gpu_names: Vec<String> = gpus.iter().map(|g| g.name.clone()).collect();
        let (host_id, os_name, hardware_summary) = self.host_identity(&gpu_names);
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
                power_w: cpu_power_w,
                psi: cpu_psi,
                irq_psi,
                run_queue_len: cpu_raw.run_queue_len,
            },
            memory,
            gpus,
            storage,
            network,
            frame: None,
            processes,
            collector_duration_us: elapsed_us,
        })
    }
}

fn read_psi_file(scratch: &mut ScratchBuffers, path: &Path) -> Option<PsiMetric> {
    scratch.read_to_string(path).ok().and_then(parse_psi)
}

fn build_memory_metrics(mem_raw: MemInfoRaw, mem_psi: Option<PsiMetric>) -> MemoryMetrics {
    let swap_used = mem_raw
        .swap_total_bytes
        .saturating_sub(mem_raw.swap_free_bytes);
    let used_mem = mem_raw.total_bytes.saturating_sub(mem_raw.available_bytes);
    let used_pct = Percent::from_ratio(used_mem, mem_raw.total_bytes);

    // Derive OS pressure strictly from PSI + critical headroom (< 10% available), never raw occupancy.
    let psi_pressure = mem_psi.map_or(0.0, |psi| {
        psi.primary_some().value() + psi.full_avg10.value() * 2.0
    });
    let avail_pct = Percent::from_ratio(mem_raw.available_bytes, mem_raw.total_bytes).value();
    let headroom_pressure = if avail_pct < 10.0 {
        ((10.0 - avail_pct) / 10.0) * 100.0
    } else {
        0.0
    };
    let pressure_pct = Percent::new(psi_pressure.max(headroom_pressure));

    MemoryMetrics {
        total: Bytes(mem_raw.total_bytes),
        available: Bytes(mem_raw.available_bytes),
        used_pct,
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
    prev: Option<&(HashMap<String, DiskDeviceRaw>, Instant)>,
    devices: &[DiskDeviceRaw],
    psi: Option<PsiMetric>,
    now: Instant,
) -> (StorageMetrics, HashMap<String, DiskDeviceRaw>) {
    let mut next_map = HashMap::with_capacity(devices.len());
    for dev in devices {
        next_map.insert(dev.name.clone(), dev.clone());
    }

    let Some((prev_map, prev_at)) = prev else {
        return (
            StorageMetrics {
                read_bytes_per_sec: 0,
                write_bytes_per_sec: 0,
                busy_pct: Percent::ZERO,
                await_ms: Millis::ZERO,
                psi,
            },
            next_map,
        );
    };

    let dt = now.duration_since(*prev_at).as_secs_f64();
    if dt <= 0.001 {
        return (
            StorageMetrics {
                read_bytes_per_sec: 0,
                write_bytes_per_sec: 0,
                busy_pct: Percent::ZERO,
                await_ms: Millis::ZERO,
                psi,
            },
            next_map,
        );
    }

    let mut d_read_bytes = 0_u64;
    let mut d_write_bytes = 0_u64;
    let mut d_ios = 0_u64;
    let mut d_io_time_ms = 0_u64;
    let mut max_busy_pct = 0.0_f32;

    for cur in devices {
        let Some(p) = prev_map.get(&cur.name) else {
            continue;
        };
        d_read_bytes = d_read_bytes.saturating_add(cur.read_bytes.saturating_sub(p.read_bytes));
        d_write_bytes = d_write_bytes.saturating_add(cur.write_bytes.saturating_sub(p.write_bytes));
        let ios = cur
            .reads_completed
            .saturating_sub(p.reads_completed)
            .saturating_add(cur.writes_completed.saturating_sub(p.writes_completed));
        let io_time = cur
            .read_time_ms
            .saturating_sub(p.read_time_ms)
            .saturating_add(cur.write_time_ms.saturating_sub(p.write_time_ms));
        d_ios = d_ios.saturating_add(ios);
        d_io_time_ms = d_io_time_ms.saturating_add(io_time);

        let dev_ticks = cur.io_ticks_ms.saturating_sub(p.io_ticks_ms) as f64;
        let dev_busy = ((dev_ticks / (dt * 1000.0)) * 100.0) as f32;
        if dev_busy > max_busy_pct {
            max_busy_pct = dev_busy;
        }
    }

    let read_bps = (d_read_bytes as f64 / dt) as u64;
    let write_bps = (d_write_bytes as f64 / dt) as u64;
    let await_ms = if d_ios > 0 {
        Millis::new((d_io_time_ms as f64 / d_ios as f64) as f32)
    } else {
        Millis::ZERO
    };

    (
        StorageMetrics {
            read_bytes_per_sec: read_bps,
            write_bytes_per_sec: write_bps,
            busy_pct: Percent::new(max_busy_pct),
            await_ms,
            psi,
        },
        next_map,
    )
}

fn is_physical_iface(name: &str) -> bool {
    !is_virtual_iface_name(name)
        && Path::new("/sys/class/net")
            .join(name)
            .join("device")
            .exists()
}

fn compute_net_deltas(
    prev: Option<&(HashMap<String, NetIfaceRaw>, Instant)>,
    ifaces: &[NetIfaceRaw],
    now: Instant,
) -> (NetworkMetrics, HashMap<String, NetIfaceRaw>) {
    let mut next_map = HashMap::with_capacity(ifaces.len());
    for iface in ifaces {
        if is_physical_iface(&iface.name) {
            next_map.insert(iface.name.clone(), iface.clone());
        }
    }

    let Some((prev_map, prev_at)) = prev else {
        return (
            NetworkMetrics {
                recv_bytes_per_sec: 0,
                send_bytes_per_sec: 0,
                drops_per_sec: 0,
                errs_per_sec: 0,
            },
            next_map,
        );
    };

    let dt = now.duration_since(*prev_at).as_secs_f64();
    if dt <= 0.001 {
        return (
            NetworkMetrics {
                recv_bytes_per_sec: 0,
                send_bytes_per_sec: 0,
                drops_per_sec: 0,
                errs_per_sec: 0,
            },
            next_map,
        );
    }

    let mut d_rx = 0_u64;
    let mut d_tx = 0_u64;
    let mut d_drops = 0_u64;
    let mut d_errs = 0_u64;

    for cur in next_map.values() {
        let Some(p) = prev_map.get(&cur.name) else {
            continue;
        };
        d_rx = d_rx.saturating_add(cur.recv_bytes.saturating_sub(p.recv_bytes));
        d_tx = d_tx.saturating_add(cur.send_bytes.saturating_sub(p.send_bytes));
        d_drops = d_drops
            .saturating_add(cur.recv_drops.saturating_sub(p.recv_drops))
            .saturating_add(cur.send_drops.saturating_sub(p.send_drops));
        d_errs = d_errs
            .saturating_add(cur.recv_errs.saturating_sub(p.recv_errs))
            .saturating_add(cur.send_errs.saturating_sub(p.send_errs));
    }

    (
        NetworkMetrics {
            recv_bytes_per_sec: (d_rx as f64 / dt) as u64,
            send_bytes_per_sec: (d_tx as f64 / dt) as u64,
            drops_per_sec: (d_drops as f64 / dt).round() as u64,
            errs_per_sec: (d_errs as f64 / dt).round() as u64,
        },
        next_map,
    )
}

fn detect_page_size() -> u64 {
    if let Ok(smaps) = fs::read_to_string("/proc/self/smaps") {
        for line in smaps.lines() {
            if let Some(rest) = line.strip_prefix("KernelPageSize:")
                && let Some(kib) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                && kib > 0
            {
                return kib.saturating_mul(1024);
            }
        }
    }
    4096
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

fn discover_cpu_temp_path() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        let driver = name.trim();
        if matches!(driver, "k10temp" | "coretemp" | "zenpower") {
            let candidate = dir.join("temp1_input");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

fn discover_rapl_path() -> Option<PathBuf> {
    let candidate = PathBuf::from("/sys/class/powercap/intel-rapl:0/energy_uj");
    fs::read_to_string(&candidate).ok().map(|_| candidate)
}

fn read_hwmon_temp_millic(scratch: &mut ScratchBuffers, path: &Path) -> Option<Celsius> {
    let raw = scratch.read_to_string(path).ok()?;
    let millic = raw.trim().parse::<f32>().ok()?;
    Celsius::new(millic / 1000.0)
}

fn discover_drm_cards() -> Vec<DrmCardInfo> {
    let mut cards = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return cards;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(num_str) = name.strip_prefix("card") else {
            continue;
        };
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(card_num) = num_str.parse::<u32>() else {
            continue;
        };
        let dev_dir = path.join("device");
        if !dev_dir.join("gpu_busy_percent").exists() {
            continue;
        }
        let hwmon_dir = fs::read_dir(dev_dir.join("hwmon"))
            .ok()
            .and_then(|mut it| it.find_map(Result::ok))
            .map(|e| e.path());
        let gpu_name = read_gpu_name(&dev_dir);

        cards.push(DrmCardInfo {
            card_num,
            dev_dir,
            hwmon_dir,
            name: gpu_name,
        });
    }

    cards.sort_by_key(|c| c.card_num);
    cards
}

fn read_amd_gpus(cards: &[DrmCardInfo], scratch: &mut ScratchBuffers) -> Vec<GpuMetrics> {
    let mut gpus = Vec::with_capacity(cards.len());

    for (seq_idx, card) in cards.iter().enumerate() {
        let busy_pct = scratch
            .read_to_string(&card.dev_dir.join("gpu_busy_percent"))
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map_or(Percent::ZERO, Percent::new);

        let vram_used = scratch
            .read_to_string(&card.dev_dir.join("mem_info_vram_used"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let vram_total = scratch
            .read_to_string(&card.dev_dir.join("mem_info_vram_total"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        let (temp_c, junction_temp_c, power_w, fan_rpm) = card
            .hwmon_dir
            .as_deref()
            .map_or((None, None, None, None), |hw| read_gpu_hwmon(hw, scratch));

        let throttled = junction_temp_c.is_some_and(|t| t.value() >= 105.0);

        gpus.push(GpuMetrics {
            index: seq_idx as u32,
            name: card.name.clone(),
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

fn append_nvml_gpus(nvml: &nvml_wrapper::Nvml, gpus: &mut Vec<GpuMetrics>) {
    let Ok(count) = nvml.device_count() else {
        return;
    };
    let base_idx = gpus.len() as u32;
    for i in 0..count {
        let Ok(dev) = nvml.device_by_index(i) else {
            continue;
        };
        let name = dev.name().unwrap_or_else(|_| format!("NVIDIA GPU {i}"));
        let busy_pct = dev
            .utilization_rates()
            .map_or(Percent::ZERO, |u| Percent::new(u.gpu as f32));
        let (vram_used, vram_total) = dev.memory_info().map_or((0, 0), |m| (m.used, m.total));
        let power_w = dev
            .power_usage()
            .ok()
            .map(|mw| Watts::new((mw as f32) / 1000.0));
        let temp_c = dev
            .temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu)
            .ok()
            .and_then(|c| Celsius::new(c as f32));
        let fan_rpm = dev.fan_speed(0).ok();
        let throttled = dev.current_throttle_reasons().is_ok_and(|r| {
            !r.is_empty() && r != nvml_wrapper::bitmasks::device::ThrottleReasons::GPU_IDLE
        });

        gpus.push(GpuMetrics {
            index: base_idx + i,
            name,
            busy_pct,
            vram_used: Bytes(vram_used),
            vram_total: Bytes(vram_total),
            power_w,
            temp_c,
            junction_temp_c: None,
            fan_rpm,
            throttled,
        });
    }
}

fn read_gpu_name(dev: &Path) -> String {
    if let Ok(uevent) = fs::read_to_string(dev.join("uevent")) {
        for line in uevent.lines() {
            if let Some(pci_id) = line.strip_prefix("PCI_ID=")
                && let Some(known) = lookup_amd_pci_name(pci_id)
            {
                return String::from(known);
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

fn lookup_amd_pci_name(pci_id: &str) -> Option<&'static str> {
    match pci_id {
        "1002:73BF" => Some("Radeon RX 6800/6900 XT"),
        "1002:73DF" => Some("Radeon RX 6700 XT"),
        "1002:73FF" => Some("Radeon RX 6600"),
        "1002:744C" => Some("Radeon RX 7900 XT/XTX"),
        "1002:747E" => Some("Radeon RX 7800 XT"),
        "1002:7480" => Some("Radeon RX 7600"),
        "1002:740F" => Some("Instinct MI210"),
        "1002:74A1" => Some("Instinct MI300X"),
        _ => None,
    }
}

fn read_gpu_hwmon(
    hwmon_dir: &Path,
    scratch: &mut ScratchBuffers,
) -> (Option<Celsius>, Option<Celsius>, Option<Watts>, Option<u32>) {
    let mut edge = None;
    let mut junction = None;

    for idx in 1..=6 {
        let label = scratch
            .read_to_string(&hwmon_dir.join(format!("temp{idx}_label")))
            .ok()
            .map(|s| s.trim().to_string());
        let temp = read_hwmon_temp_millic(scratch, &hwmon_dir.join(format!("temp{idx}_input")));
        match label.as_deref() {
            Some("edge") => edge = temp,
            Some("junction") => junction = temp,
            _ if idx == 1 && edge.is_none() => edge = temp,
            _ => {}
        }
    }

    let microwatts = scratch
        .read_to_string(&hwmon_dir.join("power1_average"))
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .or_else(|| {
            scratch
                .read_to_string(&hwmon_dir.join("power1_input"))
                .ok()
                .and_then(|s| s.trim().parse::<f32>().ok())
        });
    let power_w = microwatts.map(|uw| Watts::new(uw / 1_000_000.0));

    let fan_rpm = scratch
        .read_to_string(&hwmon_dir.join("fan1_input"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());

    (edge, junction, power_w, fan_rpm)
}

struct ProcessCollectCtx<'a> {
    prev_ticks: &'a mut HashMap<(u32, u64), u64>,
    prev_io: &'a mut HashMap<(u32, u64), (u64, Instant)>,
    meta_cache: &'a mut HashMap<(u32, u64), CachedProcMeta>,
    scratch: &'a mut ScratchBuffers,
    total_cpu_delta: Option<u64>,
    cpu_cores: usize,
    page_size_bytes: u64,
    tick_counter: u64,
    now: Instant,
}

fn collect_processes(ctx: &mut ProcessCollectCtx<'_>) -> Vec<ProcessSample> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };

    let mut samples = Vec::with_capacity(200);
    let mut next_ticks = HashMap::with_capacity(200);
    let mut next_io = HashMap::with_capacity(200);
    let mut live_keys = HashSet::with_capacity(200);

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

        let mut proc_dir = entry.path();
        proc_dir.push("stat");
        let Ok(stat_text) = ctx.scratch.read_to_string(&proc_dir) else {
            continue;
        };
        let _ = proc_dir.pop();
        let Some(stat) = parse_proc_pid_stat(stat_text) else {
            continue;
        };

        // Filter out kernel threads (`kthreadd` and zero-RSS kernel workers).
        if stat.pid == 2 || stat.ppid == 2 || stat.rss_pages == 0 {
            continue;
        }

        let key = (pid_raw, stat.starttime);
        let _ = live_keys.insert(key);
        let proc_tick_sum = stat.utime.saturating_add(stat.stime);
        next_ticks.insert(key, proc_tick_sum);

        let cpu_pct = match (ctx.prev_ticks.get(&key), ctx.total_cpu_delta) {
            (Some(&prev), Some(total_dt)) if total_dt > 0 => {
                let d_proc = proc_tick_sum.saturating_sub(prev) as f32;
                NonNegF32::new((d_proc / (total_dt as f32)) * (ctx.cpu_cores as f32) * 100.0)
            }
            _ => NonNegF32::ZERO,
        };

        let rss = stat.rss_pages.saturating_mul(ctx.page_size_bytes);
        let io_bps = collect_proc_io_rate(
            &mut proc_dir,
            key,
            ctx.prev_io,
            &mut next_io,
            ctx.scratch,
            ctx.now,
        );

        let meta = get_or_refresh_meta(
            ctx.meta_cache,
            key,
            &mut proc_dir,
            &stat.comm,
            ctx.tick_counter,
            ctx.scratch,
        );
        let vram = read_proc_drm_vram(&mut proc_dir, &meta.dri_fds, ctx.scratch);

        samples.push(ProcessSample {
            pid,
            ppid: stat.ppid,
            name: Arc::clone(&meta.name),
            cmdline: Arc::clone(&meta.cmdline),
            cwd: meta.cwd.clone(),
            session_tag: meta.session_tag.clone(),
            cpu_pct,
            rss: Bytes(rss),
            vram: Bytes(vram),
            io_bytes_per_sec: io_bps,
        });
    }

    *ctx.prev_ticks = next_ticks;
    *ctx.prev_io = next_io;
    ctx.meta_cache.retain(|k, _| live_keys.contains(k));

    truncate_preserving_ancestors(samples, 160, 120)
}

fn collect_proc_io_rate(
    proc_dir: &mut PathBuf,
    key: (u32, u64),
    prev_io: &HashMap<(u32, u64), (u64, Instant)>,
    next_io: &mut HashMap<(u32, u64), (u64, Instant)>,
    scratch: &mut ScratchBuffers,
    now: Instant,
) -> u64 {
    proc_dir.push("io");
    let io_res = scratch.read_to_string(proc_dir);
    let _ = proc_dir.pop();
    let Ok(io_text) = io_res else {
        return 0;
    };
    let Some((read_b, write_b)) = parse_proc_io(io_text) else {
        return 0;
    };
    let total_b = read_b.saturating_add(write_b);
    next_io.insert(key, (total_b, now));

    if let Some(&(prev_b, prev_at)) = prev_io.get(&key) {
        let dt = now.duration_since(prev_at).as_secs_f64();
        if dt > 0.001 {
            return (total_b.saturating_sub(prev_b) as f64 / dt) as u64;
        }
    }
    0
}

fn get_or_refresh_meta<'a>(
    cache: &'a mut HashMap<(u32, u64), CachedProcMeta>,
    key: (u32, u64),
    proc_dir: &mut PathBuf,
    comm: &str,
    tick_counter: u64,
    scratch: &mut ScratchBuffers,
) -> &'a CachedProcMeta {
    match cache.entry(key) {
        Entry::Occupied(occupied) => {
            let entry = occupied.into_mut();
            let staggered_due = (tick_counter.saturating_add(u64::from(key.0))) % 5 == 0;
            if staggered_due || !entry.dri_fds.is_empty() {
                entry.dri_fds = scan_dri_fds(proc_dir);
            }
            if tick_counter.saturating_sub(entry.last_refresh_tick) >= 5 {
                proc_dir.push("cwd");
                entry.cwd = fs::read_link(&*proc_dir)
                    .ok()
                    .map(|p| Arc::from(p.to_string_lossy().as_ref()));
                let _ = proc_dir.pop();
                entry.last_refresh_tick = tick_counter;
            }
            entry
        }
        Entry::Vacant(vacant) => {
            let name: Arc<str> = Arc::from(comm);
            proc_dir.push("cmdline");
            let cmdline: Arc<str> = scratch.read_to_bytes(proc_dir).map_or_else(
                |_| Arc::clone(&name),
                |bytes| {
                    let text = bytes
                        .split(|b| *b == 0)
                        .filter(|part| !part.is_empty())
                        .map(|part| String::from_utf8_lossy(part).into_owned())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if text.is_empty() {
                        Arc::clone(&name)
                    } else {
                        Arc::from(text)
                    }
                },
            );
            let _ = proc_dir.pop();

            proc_dir.push("cwd");
            let cwd = fs::read_link(&*proc_dir)
                .ok()
                .map(|p| Arc::from(p.to_string_lossy().as_ref()));
            let _ = proc_dir.pop();

            proc_dir.push("environ");
            let session_tag = scratch
                .read_to_bytes(proc_dir)
                .ok()
                .and_then(parse_environ_session_tag)
                .map(Arc::from);
            let _ = proc_dir.pop();

            let dri_fds = scan_dri_fds(proc_dir);

            vacant.insert(CachedProcMeta {
                name,
                cmdline,
                session_tag,
                cwd,
                dri_fds,
                last_refresh_tick: tick_counter,
            })
        }
    }
}

fn scan_dri_fds(proc_dir: &mut PathBuf) -> Vec<OsString> {
    proc_dir.push("fd");
    let fd_iter = fs::read_dir(&*proc_dir).ok();
    let _ = proc_dir.pop();
    let Some(fd_dir) = fd_iter else {
        return Vec::new();
    };

    let mut dri_fds = Vec::new();
    for entry in fd_dir.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if target.to_string_lossy().starts_with("/dev/dri/") {
            dri_fds.push(entry.file_name());
        }
    }
    dri_fds
}

fn read_proc_drm_vram(
    proc_dir: &mut PathBuf,
    dri_fds: &[OsString],
    scratch: &mut ScratchBuffers,
) -> u64 {
    if dri_fds.is_empty() {
        return 0;
    }

    let mut clients: HashMap<(String, String), u64> = HashMap::new();
    proc_dir.push("fdinfo");
    for fd_name in dri_fds {
        proc_dir.push(fd_name);
        let read_res = scratch.read_to_string(proc_dir);
        let _ = proc_dir.pop();
        let Ok(text) = read_res else {
            continue;
        };
        let parsed = parse_drm_fdinfo(text);
        if parsed.vram_bytes == 0 {
            continue;
        }
        let client_key = (
            parsed.pdev.unwrap_or_default(),
            parsed
                .client_id
                .unwrap_or_else(|| fd_name.to_string_lossy().into_owned()),
        );
        let slot = clients.entry(client_key).or_insert(0);
        if parsed.vram_bytes > *slot {
            *slot = parsed.vram_bytes;
        }
    }
    let _ = proc_dir.pop();

    clients.into_values().sum()
}

fn truncate_preserving_ancestors(
    samples: Vec<ProcessSample>,
    max_total: usize,
    keep_top: usize,
) -> Vec<ProcessSample> {
    if samples.len() <= max_total {
        return samples;
    }

    let by_pid: HashMap<u32, usize> = samples
        .iter()
        .enumerate()
        .map(|(i, s)| (s.pid.get(), i))
        .collect();

    let mut ranked: Vec<usize> = (0..samples.len()).collect();
    ranked.sort_by(|&a, &b| {
        let Some(sa) = samples.get(a) else {
            return std::cmp::Ordering::Equal;
        };
        let Some(sb) = samples.get(b) else {
            return std::cmp::Ordering::Equal;
        };
        sb.cpu_pct
            .cmp(&sa.cpu_pct)
            .then_with(|| sb.vram.cmp(&sa.vram))
            .then_with(|| sb.io_bytes_per_sec.cmp(&sa.io_bytes_per_sec))
            .then_with(|| sb.rss.cmp(&sa.rss))
    });

    let mut keep = vec![false; samples.len()];
    for &idx in ranked.iter().take(keep_top) {
        if let Some(slot) = keep.get_mut(idx) {
            *slot = true;
        }
        let mut cur_idx = idx;
        let mut visited = HashSet::new();
        while let Some(proc_item) = samples.get(cur_idx) {
            if !visited.insert(proc_item.pid.get()) || proc_item.ppid <= 1 {
                break;
            }
            let Some(&parent_idx) = by_pid.get(&proc_item.ppid) else {
                break;
            };
            if let Some(slot) = keep.get_mut(parent_idx) {
                *slot = true;
            }
            cur_idx = parent_idx;
        }
    }

    samples
        .into_iter()
        .enumerate()
        .filter(|(idx, _)| keep.get(*idx).copied().unwrap_or(false))
        .map(|(_, s)| s)
        .collect()
}
