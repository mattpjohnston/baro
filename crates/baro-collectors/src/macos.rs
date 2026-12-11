use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::types::{
    Bytes, Celsius, CpuMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, NonNegF32, Percent, Pid, ProcessSample, StorageMetrics, SystemSnapshot, Watts,
};

use crate::macos_sys::{
    self, HidTempSampler, IoReportSampler, MachHostPort, MacosBlockDevRaw, MacosCpuTicksRaw,
    MacosProcRaw, SmcSampler,
};
use crate::parsers::{
    CpuStatRaw, CpuTicks, NetIfaceRaw, compute_macos_memory_breakdown,
    compute_macos_memory_pressure,
};

#[derive(Debug, Clone)]
struct CachedMacosProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    cwd: Option<Arc<str>>,
    session_tag: Option<Arc<str>>,
    last_refresh_tick: u64,
}

type ProcKey = (u32, u64, u64);

#[derive(Debug)]
enum LazyProbe<T> {
    Unprobed,
    Available(T),
    Unavailable,
}

impl<T> LazyProbe<T> {
    fn get_mut_or_init(&mut self, init: impl FnOnce() -> Option<T>) -> Option<&mut T> {
        if matches!(self, Self::Unprobed) {
            *self = match init() {
                Some(v) => Self::Available(v),
                None => Self::Unavailable,
            };
        }
        match self {
            Self::Available(v) => Some(v),
            Self::Unprobed | Self::Unavailable => None,
        }
    }
}

/// Native macOS [`Collector`] backed by Mach, `libproc`, `sysctl`, `IOKit`, `IOReport`, and `IOHID`.
#[derive(Debug)]
pub struct MacosCollector {
    host_port: Option<MachHostPort>,
    ioreport: LazyProbe<IoReportSampler>,
    hid_temps: LazyProbe<HidTempSampler>,
    smc: LazyProbe<SmcSampler>,
    timebase: (u32, u32),
    page_size_bytes: u64,
    total_mem_bytes: u64,
    tick_counter: u64,
    host_info_cache: Option<(HostId, String, String)>,
    prev_cpu: Option<CpuStatRaw>,
    prev_pageouts: Option<(u64, Instant)>,
    prev_disks: Option<(HashMap<u64, MacosBlockDevRaw>, Instant)>,
    prev_net: Option<(HashMap<String, NetIfaceRaw>, Instant)>,
    prev_proc_cpu: HashMap<ProcKey, (u64, Instant)>,
    prev_proc_io: HashMap<ProcKey, (u64, Instant)>,
    proc_meta: HashMap<ProcKey, CachedMacosProcMeta>,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<MacosCollector>();
};

impl MacosCollector {
    /// Initializes fast macOS hardware metadata (`timebase`, `pagesize`, `hw.memsize`).
    #[must_use]
    pub fn new() -> Self {
        let timebase = macos_sys::mach_timebase();
        let default_page = if cfg!(target_arch = "aarch64") {
            16_384
        } else {
            4_096
        };
        let page_size_bytes = macos_sys::sysctl_u64(c"hw.pagesize")
            .filter(|&p| p > 0)
            .unwrap_or(default_page);
        let total_mem_bytes = macos_sys::sysctl_u64(c"hw.memsize")
            .filter(|&m| m > 0)
            .unwrap_or(page_size_bytes.saturating_mul(1024 * 1024));

        Self {
            host_port: None,
            ioreport: LazyProbe::Unprobed,
            hid_temps: LazyProbe::Unprobed,
            smc: LazyProbe::Unprobed,
            timebase,
            page_size_bytes,
            total_mem_bytes,
            tick_counter: 0,
            host_info_cache: None,
            prev_cpu: None,
            prev_pageouts: None,
            prev_disks: None,
            prev_net: None,
            prev_proc_cpu: HashMap::with_capacity(256),
            prev_proc_io: HashMap::with_capacity(256),
            proc_meta: HashMap::with_capacity(256),
        }
    }

    fn host_identity(&mut self, cores: usize) -> (HostId, String, String) {
        if let Some(cached) = &self.host_info_cache {
            return cached.clone();
        }
        let host_id = macos_sys::hostname()
            .and_then(|raw| {
                let short = raw.strip_suffix(".local").unwrap_or(&raw);
                HostId::new(short).ok()
            })
            .unwrap_or_else(HostId::localhost);
        let os_name = macos_sys::read_os_name();
        let hw_summary = macos_sys::format_hardware_summary(self.total_mem_bytes, cores);
        let triple = (host_id, os_name, hw_summary);
        self.host_info_cache = Some(triple.clone());
        triple
    }

    fn compute_pageouts_rate(&mut self, pageouts_pages: u64, now: Instant) -> u64 {
        let rate = self.prev_pageouts.map_or(0, |(prev_pages, prev_at)| {
            let dt = now.duration_since(prev_at).as_secs_f64();
            if dt > 0.001 {
                let delta_bytes = pageouts_pages
                    .saturating_sub(prev_pages)
                    .saturating_mul(self.page_size_bytes);
                (delta_bytes as f64 / dt) as u64
            } else {
                0
            }
        });
        self.prev_pageouts = Some((pageouts_pages, now));
        rate
    }
    fn collect_memory_metrics(&mut self, now: Instant) -> Result<MemoryMetrics, CollectError> {
        let vm = {
            let host_port = self.host_port.get_or_insert_with(MachHostPort::current);
            macos_sys::read_vm_statistics(host_port).map_err(CollectError::Io)?
        };
        let breakdown = compute_macos_memory_breakdown(
            self.total_mem_bytes,
            self.page_size_bytes,
            vm.internal_page_count,
            vm.purgeable_count,
            vm.wire_count,
            vm.compressor_page_count,
            vm.external_page_count,
        );
        let pageouts_rate = self.compute_pageouts_rate(vm.pageouts, now);
        let (swap_total, swap_used) = macos_sys::sysctl_swap_usage().unwrap_or((0, 0));
        let memstatus = macos_sys::sysctl_i32(c"kern.memorystatus_level");
        let vm_press = macos_sys::sysctl_i32(c"kern.memorystatus_vm_pressure_level");
        let pressure_pct = compute_macos_memory_pressure(
            memstatus,
            vm_press,
            breakdown.available_bytes,
            self.total_mem_bytes,
        );

        Ok(MemoryMetrics {
            total: Bytes(self.total_mem_bytes),
            available: Bytes(breakdown.available_bytes),
            used_pct: breakdown.used_pct,
            active_anon: Bytes(breakdown.active_anon_bytes),
            cache: Bytes(breakdown.cache_bytes),
            swap_total: Bytes(swap_total),
            swap_used: Bytes(swap_used),
            compressed: Some(Bytes(breakdown.compressed_bytes)),
            pageouts_per_sec: Some(pageouts_rate),
            pressure_pct,
            psi: None,
        })
    }

    fn collect_power_and_thermals(
        &mut self,
        now: Instant,
    ) -> (
        Option<f32>,
        Option<f32>,
        macos_sys::MacosTempsRaw,
        Option<u32>,
    ) {
        let (cpu_power_w, gpu_power_w) = self
            .ioreport
            .get_mut_or_init(IoReportSampler::try_new)
            .map_or((None, None), |sampler| sampler.sample_watts(now));

        let mut temps = self
            .hid_temps
            .get_mut_or_init(HidTempSampler::try_new)
            .map_or_default(HidTempSampler::sample_temps);

        let fan_rpm = if let Some(smc) = self.smc.get_mut_or_init(SmcSampler::try_new) {
            if temps.cpu_celsius.is_none() {
                temps.cpu_celsius = smc.read_temp_c(*b"TC0P");
            }
            if temps.gpu_celsius.is_none() {
                temps.gpu_celsius = smc.read_temp_c(*b"TG0P");
            }
            smc.read_fan_rpm()
        } else {
            None
        };

        (cpu_power_w, gpu_power_w, temps, fan_rpm)
    }
}

impl Default for MacosCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for MacosCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let start = Instant::now();
        self.tick_counter = self.tick_counter.saturating_add(1);
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        let cpu_raw_vec = {
            let host_port = self.host_port.get_or_insert_with(MachHostPort::current);
            macos_sys::read_cpu_ticks(host_port).map_err(CollectError::Io)?
        };
        let cpu_raw = build_cpu_stat(&cpu_raw_vec);
        let (total_pct, per_core_pct) = compute_cpu_deltas(self.prev_cpu.as_ref(), &cpu_raw);
        let cpu_cores = cpu_raw.per_core.len().max(1);
        self.prev_cpu = Some(cpu_raw);

        let memory = self.collect_memory_metrics(start)?;
        let (cpu_power_w, gpu_power_w, temps, fan_rpm) = self.collect_power_and_thermals(start);

        let (raw_gpus, proc_vram) = macos_sys::read_gpu_accelerators();
        let gpus = build_gpu_metrics(
            raw_gpus,
            self.total_mem_bytes,
            gpu_power_w,
            temps.gpu_celsius,
            temps.gpu_junction,
            fan_rpm,
        );

        let disk_raw = macos_sys::read_storage_drivers();
        let (storage, next_disks) = compute_disk_deltas(self.prev_disks.as_ref(), &disk_raw, start);
        self.prev_disks = Some((next_disks, start));

        let net_raw = macos_sys::read_net_ifaces();
        let (network, next_net) = compute_net_deltas(self.prev_net.as_ref(), &net_raw, start);
        self.prev_net = Some((next_net, start));

        let mut proc_ctx = MacosProcCtx {
            prev_cpu: &mut self.prev_proc_cpu,
            prev_io: &mut self.prev_proc_io,
            meta_cache: &mut self.proc_meta,
            proc_vram: &proc_vram,
            timebase: self.timebase,
            tick_counter: self.tick_counter,
            now: start,
        };
        let (processes, run_queue_len) = collect_macos_processes(&mut proc_ctx);

        let (host_id, os_name, hardware_summary) = self.host_identity(cpu_cores);
        let uptime_secs = macos_sys::sysctl_boottime_secs().map_or(0, |boot| {
            let now_secs = timestamp_ms / 1000;
            now_secs.saturating_sub(boot)
        });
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
                temp_c: temps.cpu_celsius.and_then(Celsius::new),
                power_w: cpu_power_w.map(Watts::new),
                psi: None,
                irq_psi: None,
                run_queue_len,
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

fn build_cpu_stat(raw_cores: &[MacosCpuTicksRaw]) -> CpuStatRaw {
    let mut agg_active = 0_u64;
    let mut agg_total = 0_u64;
    let mut per_core = Vec::with_capacity(raw_cores.len());

    for core in raw_cores {
        let active = u64::from(core.user)
            .saturating_add(u64::from(core.system))
            .saturating_add(u64::from(core.nice));
        let total = active.saturating_add(u64::from(core.idle));
        agg_active = agg_active.saturating_add(active);
        agg_total = agg_total.saturating_add(total);
        per_core.push(CpuTicks { active, total });
    }

    CpuStatRaw {
        aggregate: CpuTicks {
            active: agg_active,
            total: agg_total,
        },
        per_core,
        run_queue_len: 0,
    }
}

fn compute_cpu_deltas(prev: Option<&CpuStatRaw>, cur: &CpuStatRaw) -> (Percent, Vec<Percent>) {
    let Some(prev_stat) = prev else {
        return (Percent::ZERO, vec![Percent::ZERO; cur.per_core.len()]);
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

fn build_gpu_metrics(
    raw_gpus: Vec<macos_sys::MacosGpuRaw>,
    total_mem_bytes: u64,
    gpu_power_w: Option<f32>,
    gpu_temp_c: Option<f32>,
    gpu_max_c: Option<f32>,
    fan_rpm: Option<u32>,
) -> Vec<GpuMetrics> {
    let mut out = Vec::with_capacity(raw_gpus.len());
    for (idx, raw) in raw_gpus.into_iter().enumerate() {
        let primary = idx == 0;
        let vram_total = raw.vram_total.unwrap_or(total_mem_bytes).max(raw.vram_used);
        let junc_c = if primary {
            gpu_max_c.and_then(Celsius::new)
        } else {
            None
        };
        let throttled = junc_c.is_some_and(|t| t.value() >= 105.0);

        out.push(GpuMetrics {
            index: idx as u32,
            name: raw.name,
            busy_pct: Percent::new(raw.busy_pct),
            vram_used: Bytes(raw.vram_used),
            vram_total: Bytes(vram_total),
            power_w: if primary {
                gpu_power_w.map(Watts::new)
            } else {
                None
            },
            temp_c: if primary {
                gpu_temp_c.and_then(Celsius::new)
            } else {
                None
            },
            junction_temp_c: junc_c,
            fan_rpm: if primary { fan_rpm } else { None },
            throttled,
        });
    }
    out
}

fn compute_disk_deltas(
    prev: Option<&(HashMap<u64, MacosBlockDevRaw>, Instant)>,
    devices: &[MacosBlockDevRaw],
    now: Instant,
) -> (StorageMetrics, HashMap<u64, MacosBlockDevRaw>) {
    let mut next_map = HashMap::with_capacity(devices.len());
    for &dev in devices {
        next_map.insert(dev.entry_id, dev);
    }

    let Some((prev_map, prev_at)) = prev else {
        return (
            StorageMetrics {
                read_bytes_per_sec: 0,
                write_bytes_per_sec: 0,
                busy_pct: Percent::ZERO,
                await_ms: Millis::ZERO,
                psi: None,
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
                psi: None,
            },
            next_map,
        );
    }

    let mut d_read_bytes = 0_u64;
    let mut d_write_bytes = 0_u64;
    let mut d_ops = 0_u64;
    let mut d_time_ns = 0_u64;
    let mut max_busy_pct = 0.0_f32;

    for &cur in devices {
        let Some(&prev_dev) = prev_map.get(&cur.entry_id) else {
            continue;
        };
        d_read_bytes =
            d_read_bytes.saturating_add(cur.read_bytes.saturating_sub(prev_dev.read_bytes));
        d_write_bytes =
            d_write_bytes.saturating_add(cur.write_bytes.saturating_sub(prev_dev.write_bytes));
        let ops = cur
            .read_ops
            .saturating_sub(prev_dev.read_ops)
            .saturating_add(cur.write_ops.saturating_sub(prev_dev.write_ops));
        let ns = cur.total_time_ns.saturating_sub(prev_dev.total_time_ns);
        d_ops = d_ops.saturating_add(ops);
        d_time_ns = d_time_ns.saturating_add(ns);

        let dev_busy = ((ns as f64 / (dt * 1_000_000_000.0)) * 100.0) as f32;
        if dev_busy > max_busy_pct {
            max_busy_pct = dev_busy;
        }
    }

    let await_ms = if d_ops > 0 {
        Millis::new(((d_time_ns as f64 / 1_000_000.0) / d_ops as f64) as f32)
    } else {
        Millis::ZERO
    };

    (
        StorageMetrics {
            read_bytes_per_sec: (d_read_bytes as f64 / dt) as u64,
            write_bytes_per_sec: (d_write_bytes as f64 / dt) as u64,
            busy_pct: Percent::new(max_busy_pct),
            await_ms,
            psi: None,
        },
        next_map,
    )
}

fn compute_net_deltas(
    prev: Option<&(HashMap<String, NetIfaceRaw>, Instant)>,
    ifaces: &[NetIfaceRaw],
    now: Instant,
) -> (NetworkMetrics, HashMap<String, NetIfaceRaw>) {
    let mut next_map = HashMap::with_capacity(ifaces.len());
    for iface in ifaces {
        next_map.insert(iface.name.clone(), iface.clone());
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

    let rate_floor = |delta: u64| -> u64 {
        if delta == 0 {
            0
        } else if dt < 0.2 {
            delta
        } else {
            ((delta as f64 / dt).round() as u64).max(1)
        }
    };

    (
        NetworkMetrics {
            recv_bytes_per_sec: (d_rx as f64 / dt) as u64,
            send_bytes_per_sec: (d_tx as f64 / dt) as u64,
            drops_per_sec: rate_floor(d_drops),
            errs_per_sec: rate_floor(d_errs),
        },
        next_map,
    )
}

struct MacosProcCtx<'a> {
    prev_cpu: &'a mut HashMap<ProcKey, (u64, Instant)>,
    prev_io: &'a mut HashMap<ProcKey, (u64, Instant)>,
    meta_cache: &'a mut HashMap<ProcKey, CachedMacosProcMeta>,
    proc_vram: &'a HashMap<u32, u64>,
    timebase: (u32, u32),
    tick_counter: u64,
    now: Instant,
}

fn collect_macos_processes(ctx: &mut MacosProcCtx<'_>) -> (Vec<ProcessSample>, u32) {
    let raw_pids = macos_sys::list_all_pids();
    let mut live_keys = HashSet::with_capacity(raw_pids.len());
    let mut samples = Vec::with_capacity(raw_pids.len());
    let mut run_queue_len = 0_u32;

    for pid_raw in raw_pids {
        let Some(raw) = macos_sys::read_proc_sample(pid_raw) else {
            continue;
        };
        run_queue_len = run_queue_len.saturating_add(raw.runnable_threads);
        if let Some(sample) = build_proc_sample(ctx, pid_raw, &raw, &mut live_keys) {
            samples.push(sample);
        }
    }

    ctx.prev_cpu.retain(|k, _| live_keys.contains(k));
    ctx.prev_io.retain(|k, _| live_keys.contains(k));
    ctx.meta_cache.retain(|k, _| live_keys.contains(k));
    (samples, run_queue_len)
}

fn build_proc_sample(
    ctx: &mut MacosProcCtx<'_>,
    pid_i32: i32,
    raw: &MacosProcRaw,
    live_keys: &mut HashSet<ProcKey>,
) -> Option<ProcessSample> {
    let pid = Pid::new(raw.pid)?;
    let key: ProcKey = (raw.pid, raw.start_tvsec, raw.start_tvusec);
    let _ = live_keys.insert(key);

    let cpu_pct = match ctx.prev_cpu.insert(key, (raw.cpu_time_raw, ctx.now)) {
        Some((prev_raw, prev_at)) => {
            let dt_ns = ctx.now.duration_since(prev_at).as_secs_f64() * 1_000_000_000.0;
            if dt_ns > 1_000_000.0 {
                let d_ticks = raw.cpu_time_raw.saturating_sub(prev_raw);
                let numer = f64::from(ctx.timebase.0.max(1));
                let denom = f64::from(ctx.timebase.1.max(1));
                let proc_ns = (d_ticks as f64) * numer / denom;
                NonNegF32::new(((proc_ns / dt_ns) * 100.0) as f32)
            } else {
                NonNegF32::ZERO
            }
        }
        None => NonNegF32::ZERO,
    };

    let io_bytes_per_sec = match raw.io_bytes_total {
        Some(total_io) => match ctx.prev_io.insert(key, (total_io, ctx.now)) {
            Some((prev_io, prev_at)) => {
                let dt = ctx.now.duration_since(prev_at).as_secs_f64();
                if dt > 0.001 {
                    (total_io.saturating_sub(prev_io) as f64 / dt) as u64
                } else {
                    0
                }
            }
            None => 0,
        },
        None => 0,
    };

    let meta = get_or_refresh_meta(ctx.meta_cache, key, pid_i32, &raw.name, ctx.tick_counter);
    let vram = ctx.proc_vram.get(&raw.pid).copied().unwrap_or(0);

    Some(ProcessSample {
        pid,
        ppid: raw.ppid,
        name: Arc::clone(&meta.name),
        cmdline: Arc::clone(&meta.cmdline),
        cwd: meta.cwd.clone(),
        session_tag: meta.session_tag.clone(),
        cpu_pct,
        rss: Bytes(raw.rss_bytes),
        vram: Bytes(vram),
        io_bytes_per_sec,
    })
}

fn get_or_refresh_meta<'a>(
    cache: &'a mut HashMap<ProcKey, CachedMacosProcMeta>,
    key: ProcKey,
    pid_i32: i32,
    proc_name: &str,
    tick_counter: u64,
) -> &'a mut CachedMacosProcMeta {
    match cache.entry(key) {
        Entry::Occupied(occupied) => {
            let entry = occupied.into_mut();
            if entry.name.as_ref() != proc_name {
                *entry = read_fresh_meta(pid_i32, proc_name, tick_counter);
                return entry;
            }
            if tick_counter.saturating_sub(entry.last_refresh_tick) >= 2
                && (tick_counter.saturating_add(u64::from(key.0))) % 5 == 0
            {
                entry.cwd = macos_sys::read_proc_cwd(pid_i32).map(|p| Arc::from(p.as_str()));
                entry.last_refresh_tick = tick_counter;
            }
            entry
        }
        Entry::Vacant(vacant) => vacant.insert(read_fresh_meta(pid_i32, proc_name, tick_counter)),
    }
}

fn read_fresh_meta(pid_i32: i32, proc_name: &str, tick_counter: u64) -> CachedMacosProcMeta {
    let name: Arc<str> = Arc::from(proc_name);
    let (cmdline, session_tag) = if let Some(args) = macos_sys::read_proc_args(pid_i32) {
        (
            Arc::from(args.cmdline.as_str()),
            args.session_tag.map(|s| Arc::from(s.as_str())),
        )
    } else if let Some(path) = macos_sys::read_proc_path(pid_i32) {
        (Arc::from(path.as_str()), None)
    } else {
        (Arc::clone(&name), None)
    };
    let cwd = macos_sys::read_proc_cwd(pid_i32).map(|p| Arc::from(p.as_str()));

    CachedMacosProcMeta {
        name,
        cmdline,
        cwd,
        session_tag,
        last_refresh_tick: tick_counter,
    }
}
