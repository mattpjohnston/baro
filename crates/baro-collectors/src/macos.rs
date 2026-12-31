use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::types::{
    Bytes, Celsius, CpuMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, NonNegF32, Percent, Pid, ProcessSample, StorageMetrics, SystemSnapshot, Watts,
};

use crate::macos_sys::{
    self, GpuAcceleratorCache, HidTempSampler, IoReportSampler, MachHostPort, MacosBlockDevRaw,
    MacosCpuTicksRaw, MacosGpuRaw, MacosProcBsdLite, MacosProcProbe, MacosProcRaw, MacosProcRusage,
    SmcSampler, StorageDriverCache, SysctlMib,
};
use crate::parsers::{
    CpuStatRaw, CpuTicks, NetIfaceRaw, compute_macos_memory_breakdown,
    compute_macos_memory_pressure, compute_macos_runnable_threads_avg, macos_storage_busy_pct,
    resolve_macos_cpu_power_w, usable_ioreport_cpu_power_w,
};

const THERMAL_FAN_POLL_INTERVAL: Duration = Duration::from_millis(3_850);
const POWER_FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(2_850);
const WARM_BSD_REFRESH_TICKS: u64 = 30;
const DENIED_RECHECK_TICKS: u64 = 30;
const IDLE_STREAK_THRESHOLD: u8 = 2;
const IDLE_RUSAGE_STAGGER_TICKS: u64 = 4;
const ACTIVE_CWD_REFRESH_TICKS: u64 = 15;
const IDLE_CWD_REFRESH_TICKS: u64 = 30;

#[derive(Debug, Clone)]
struct CachedMacosProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    cwd: Option<Arc<str>>,
    session_tag: Option<Arc<str>>,
    uuid: Option<[u8; 16]>,
    cwd_denied: bool,
    last_refresh_tick: u64,
}

#[derive(Debug, Clone, Copy)]
struct CachedMacosProcIdent {
    pid: u32,
    ppid: u32,
    start_tvsec: u64,
    start_tvusec: u64,
    start_abstime: u64,
    uuid: [u8; 16],
    name_buf: [u8; 32],
    name_len: u8,
    last_rss_bytes: u64,
    idle_streak: u8,
    next_idle_poll_tick: u64,
    next_bsd_refresh_tick: u64,
}

#[derive(Debug, Clone)]
enum DeniedMacosPid {
    Unreadable {
        next_recheck_tick: u64,
    },
    BsdOnly {
        raw: MacosProcRaw,
        next_recheck_tick: u64,
    },
}

fn staggered_tick(now_tick: u64, interval: u64, pid: u32) -> u64 {
    let spread = u64::from(pid) % interval.max(1);
    now_tick.saturating_add(interval).saturating_add(spread)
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
    page_size_resolved: bool,
    ioreport: LazyProbe<IoReportSampler>,
    hid_temps: LazyProbe<HidTempSampler>,
    smc: LazyProbe<SmcSampler>,
    storage_cache: StorageDriverCache,
    gpu_cache: GpuAcceleratorCache,
    memstatus_mib: Option<SysctlMib>,
    vm_pressure_mib: Option<SysctlMib>,
    boottime_secs: Option<u64>,
    timebase: (u32, u32),
    page_size_bytes: u64,
    total_mem_bytes: u64,
    euid: u32,
    tick_counter: u64,
    host_info_cache: Option<(HostId, String, String)>,
    prev_cpu: Option<CpuStatRaw>,
    prev_pageouts: Option<(u64, Instant)>,
    prev_disks: Option<(HashMap<u64, MacosBlockDevRaw>, Instant)>,
    prev_net: Option<(HashMap<String, NetIfaceRaw>, Instant)>,
    network_tracker: baro_core::network::NetworkTracker,
    cached_thermals: Option<(macos_sys::MacosTempsRaw, Option<u32>, Instant)>,
    cached_smc_cpu_power: Option<(Option<(f32, crate::parsers::MacosSmcPowerDomain)>, Instant)>,
    prev_proc_cpu: HashMap<ProcKey, (u64, Instant)>,
    prev_proc_io: HashMap<ProcKey, (u64, Instant)>,
    prev_proc_runnable: HashMap<ProcKey, (u64, Instant)>,
    proc_ident: HashMap<i32, CachedMacosProcIdent>,
    proc_meta: HashMap<ProcKey, CachedMacosProcMeta>,
    denied_pids: HashMap<i32, DeniedMacosPid>,
    pids_scratch: Vec<i32>,
    seen_pids_scratch: HashSet<i32>,
    live_keys_scratch: HashSet<ProcKey>,
    net_scratch: Vec<u8>,
    procargs_scratch: Vec<u8>,
    last_cpu_power_outcome: crate::MacosPowerOutcome,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<MacosCollector>();
};

impl MacosCollector {
    fn collect_network(&mut self, start: Instant) -> NetworkMetrics {
        let net_raw = macos_sys::read_net_ifaces_with_scratch(&mut self.net_scratch);
        let (mut network, next_net) = compute_net_deltas(self.prev_net.as_ref(), &net_raw, start);
        network.evidence = if let Some((previous, time)) = &self.prev_net {
            self.network_tracker.observe(
                next_net
                    .values()
                    .filter_map(|iface| previous.get(&iface.name).map(|prev| (iface, prev)))
                    .flat_map(|(iface, prev)| crate::network::intervals(iface, prev)),
                start.duration_since(*time).as_millis() as u64,
            )
        } else {
            None
        };
        self.prev_net = Some((next_net, start));
        network
    }

    /// Initializes fast macOS hardware metadata (`timebase`, `pagesize`, `hw.memsize`, `KERN_BOOTTIME`).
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
            page_size_resolved: false,
            ioreport: LazyProbe::Unprobed,
            hid_temps: LazyProbe::Unprobed,
            smc: LazyProbe::Unprobed,
            storage_cache: StorageDriverCache::default(),
            gpu_cache: GpuAcceleratorCache::default(),
            memstatus_mib: SysctlMib::resolve(c"kern.memorystatus_level"),
            vm_pressure_mib: SysctlMib::resolve(c"kern.memorystatus_vm_pressure_level"),
            boottime_secs: macos_sys::sysctl_boottime_secs(),
            timebase,
            page_size_bytes,
            total_mem_bytes,
            euid: macos_sys::current_euid(),
            tick_counter: 0,
            host_info_cache: None,
            prev_cpu: None,
            prev_pageouts: None,
            prev_disks: None,
            prev_net: None,
            network_tracker: baro_core::network::NetworkTracker::default(),
            cached_thermals: None,
            cached_smc_cpu_power: None,
            prev_proc_cpu: HashMap::with_capacity(256),
            prev_proc_io: HashMap::with_capacity(256),
            prev_proc_runnable: HashMap::with_capacity(256),
            proc_ident: HashMap::with_capacity(512),
            proc_meta: HashMap::with_capacity(256),
            denied_pids: HashMap::with_capacity(256),
            pids_scratch: Vec::with_capacity(1024),
            seen_pids_scratch: HashSet::with_capacity(1024),
            live_keys_scratch: HashSet::with_capacity(512),
            net_scratch: Vec::with_capacity(16_384),
            procargs_scratch: Vec::with_capacity(16_384),
            last_cpu_power_outcome: crate::MacosPowerOutcome::Priming,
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

    fn collect_memory_metrics(&mut self, now: Instant) -> Result<MemoryMetrics, CollectError> {
        let vm = {
            let host_port = self.host_port.get_or_insert_with(MachHostPort::current);
            if !self.page_size_resolved {
                if let Some(kern_page_size) = macos_sys::host_page_size_bytes(host_port) {
                    self.page_size_bytes = kern_page_size;
                }
                self.page_size_resolved = true;
            }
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
        let pageouts_rate = compute_pageouts_rate(
            &mut self.prev_pageouts,
            vm.pageouts,
            self.page_size_bytes,
            now,
        );
        let (swap_total, swap_used) = macos_sys::sysctl_swap_usage().unwrap_or((0, 0));
        let memstatus = self.memstatus_mib.as_ref().and_then(SysctlMib::read_i32);
        let vm_press = self.vm_pressure_mib.as_ref().and_then(SysctlMib::read_i32);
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
        let (ioreport_state, power_raw) =
            match self.ioreport.get_mut_or_init(IoReportSampler::try_new) {
                Some(sampler) => {
                    let (raw, refreshed) = sampler.sample_watts(now);
                    let state = if raw.priming {
                        IoReportPowerState::Priming
                    } else if usable_ioreport_cpu_power_w(raw.cpu_w, raw.cpu_alive).is_some() {
                        IoReportPowerState::ActiveCpu
                    } else {
                        IoReportPowerState::ActiveNoCpu { refreshed }
                    };
                    (state, raw)
                }
                None => (
                    IoReportPowerState::Unavailable,
                    macos_sys::MacosPowerRaw::default(),
                ),
            };

        let plan = plan_power_and_thermals(
            now,
            self.cached_thermals.as_ref().map(|&(_, _, at)| at),
            self.cached_smc_cpu_power.as_ref().map(|&(_, at)| at),
            ioreport_state,
        );

        let (temps, fan_rpm) = if plan.refresh_thermals {
            let mut temps = macos_sys::MacosTempsRaw::default();
            let fan_rpm = if let Some(smc) = self.smc.get_mut_or_init(SmcSampler::try_new) {
                temps.cpu_celsius = smc.read_cpu_temp_c();
                if let Some((avg_gpu, max_gpu)) = smc.read_gpu_temp_c() {
                    temps.gpu_celsius = Some(avg_gpu);
                    temps.gpu_junction = Some(max_gpu);
                }
                smc.read_fan_rpm()
            } else {
                None
            };

            let missing_cpu = temps.cpu_celsius.is_none();
            let need_gpu = temps.gpu_celsius.is_none();
            if missing_cpu || need_gpu {
                let hid = self
                    .hid_temps
                    .get_mut_or_init(HidTempSampler::try_new)
                    .map_or_default(|sampler| sampler.sample_temps(missing_cpu, need_gpu));
                if missing_cpu {
                    temps.cpu_celsius = hid.cpu_celsius;
                }
                if need_gpu {
                    temps.gpu_celsius = hid.gpu_celsius;
                    temps.gpu_junction = hid.gpu_junction;
                }
            }
            self.cached_thermals = Some((temps, fan_rpm, now));
            (temps, fan_rpm)
        } else if let Some((temps, fan_rpm, _)) = self.cached_thermals {
            (temps, fan_rpm)
        } else {
            (macos_sys::MacosTempsRaw::default(), None)
        };

        let smc_cpu_power = if !plan.need_smc_power {
            self.cached_smc_cpu_power = None;
            None
        } else if plan.refresh_smc_power {
            let reading = self
                .smc
                .get_mut_or_init(SmcSampler::try_new)
                .and_then(SmcSampler::read_cpu_power_w);
            self.cached_smc_cpu_power = Some((reading, now));
            reading
        } else {
            self.cached_smc_cpu_power.and_then(|(reading, _)| reading)
        };

        let cpu_power_w = if power_raw.priming {
            self.last_cpu_power_outcome = crate::MacosPowerOutcome::Priming;
            None
        } else {
            let resolved = resolve_macos_cpu_power_w(
                power_raw.cpu_w,
                power_raw.cpu_alive,
                power_raw.gpu_w,
                smc_cpu_power,
            );
            self.last_cpu_power_outcome = if resolved.is_some() {
                crate::MacosPowerOutcome::Available
            } else {
                crate::MacosPowerOutcome::Unavailable
            };
            resolved
        };
        (cpu_power_w, power_raw.gpu_w, temps, fan_rpm)
    }
}

impl Default for MacosCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector for MacosCollector {
    fn diagnostic_hints(
        &self,
    ) -> Vec<(
        baro_core::diagnostics::MetricId,
        baro_core::diagnostics::MetricDiagnosticStatus,
        String,
    )> {
        crate::macos_power_diagnostic_hint(self.last_cpu_power_outcome)
            .map(|(status, detail)| {
                (
                    baro_core::diagnostics::MetricId::CpuPower,
                    status,
                    String::from(detail),
                )
            })
            .into_iter()
            .collect()
    }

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

        let raw_gpus = self.gpu_cache.read(start);
        let gpus = build_gpu_metrics(
            raw_gpus,
            self.total_mem_bytes,
            gpu_power_w,
            temps.gpu_celsius,
            temps.gpu_junction,
            fan_rpm,
        );

        let disk_raw = self.storage_cache.read(start);
        let (storage, next_disks) = compute_disk_deltas(self.prev_disks.as_ref(), &disk_raw, start);
        self.prev_disks = Some((next_disks, start));

        let network = self.collect_network(start);

        macos_sys::list_all_pids_into(&mut self.pids_scratch);
        let mut proc_ctx = MacosProcCtx {
            prev_cpu: &mut self.prev_proc_cpu,
            prev_io: &mut self.prev_proc_io,
            prev_runnable: &mut self.prev_proc_runnable,
            proc_ident: &mut self.proc_ident,
            meta_cache: &mut self.proc_meta,
            denied_pids: &mut self.denied_pids,
            seen_pids: &mut self.seen_pids_scratch,
            live_keys: &mut self.live_keys_scratch,
            procargs_scratch: &mut self.procargs_scratch,
            euid: self.euid,
            timebase: self.timebase,
            tick_counter: self.tick_counter,
            now: start,
        };
        let (processes, run_queue_len) = collect_macos_processes_with(
            &mut proc_ctx,
            &self.pids_scratch,
            macos_sys::read_proc_rusage,
            macos_sys::read_proc_bsd_refresh,
            macos_sys::read_proc_sample_cold,
        );

        let (host_id, os_name, hardware_summary) = self.host_identity(cpu_cores);
        let uptime_secs = self.boottime_secs.map_or(0, |boot| {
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
                logical_cores: u32::try_from(per_core_pct.len()).unwrap_or(0),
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
            compacted_omitted_procs: 0,
        })
    }
}

fn compute_pageouts_rate(
    prev_pageouts: &mut Option<(u64, Instant)>,
    pageouts_pages: u64,
    page_size_bytes: u64,
    now: Instant,
) -> u64 {
    let rate = prev_pageouts.map_or(0, |(prev_pages, prev_at)| {
        let dt = now.duration_since(prev_at).as_secs_f64();
        if dt > 0.001 {
            let delta_bytes = pageouts_pages
                .saturating_sub(prev_pages)
                .saturating_mul(page_size_bytes);
            (delta_bytes as f64 / dt) as u64
        } else {
            0
        }
    });
    *prev_pageouts = Some((pageouts_pages, now));
    rate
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
    raw_gpus: Vec<MacosGpuRaw>,
    total_mem_bytes: u64,
    gpu_power_w: Option<f32>,
    gpu_temp_c: Option<f32>,
    gpu_max_c: Option<f32>,
    fan_rpm: Option<u32>,
) -> Vec<GpuMetrics> {
    let mut out = Vec::with_capacity(raw_gpus.len());
    for (idx, raw) in raw_gpus.into_iter().enumerate() {
        let primary = idx == 0;
        let vram_total = raw
            .vram_total
            .filter(|&bytes| bytes > 0)
            .unwrap_or(total_mem_bytes)
            .max(raw.vram_used);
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
    let mut max_busy = Percent::ZERO;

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

        let dev_busy = macos_storage_busy_pct(ns, dt);
        if dev_busy.value() > max_busy.value() {
            max_busy = dev_busy;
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
            busy_pct: max_busy,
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
                evidence: None,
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
                evidence: None,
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
            evidence: None,
        },
        next_map,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IoReportPowerState {
    Priming,
    ActiveCpu,
    ActiveNoCpu { refreshed: bool },
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PowerThermalPlan {
    refresh_thermals: bool,
    need_smc_power: bool,
    refresh_smc_power: bool,
}

fn plan_power_and_thermals(
    now: Instant,
    cached_thermals_at: Option<Instant>,
    cached_smc_power_at: Option<Instant>,
    ioreport: IoReportPowerState,
) -> PowerThermalPlan {
    let refresh_thermals =
        cached_thermals_at.is_none_or(|at| now.duration_since(at) >= THERMAL_FAN_POLL_INTERVAL);
    let (need_smc_power, refresh_smc_power) = match ioreport {
        IoReportPowerState::Priming | IoReportPowerState::ActiveCpu => (false, false),
        IoReportPowerState::ActiveNoCpu { refreshed } => {
            (true, refreshed || cached_smc_power_at.is_none())
        }
        IoReportPowerState::Unavailable => (
            true,
            cached_smc_power_at
                .is_none_or(|at| now.duration_since(at) >= POWER_FALLBACK_POLL_INTERVAL),
        ),
    };
    PowerThermalPlan {
        refresh_thermals,
        need_smc_power,
        refresh_smc_power,
    }
}

struct MacosProcCtx<'a> {
    prev_cpu: &'a mut HashMap<ProcKey, (u64, Instant)>,
    prev_io: &'a mut HashMap<ProcKey, (u64, Instant)>,
    prev_runnable: &'a mut HashMap<ProcKey, (u64, Instant)>,
    proc_ident: &'a mut HashMap<i32, CachedMacosProcIdent>,
    meta_cache: &'a mut HashMap<ProcKey, CachedMacosProcMeta>,
    denied_pids: &'a mut HashMap<i32, DeniedMacosPid>,
    seen_pids: &'a mut HashSet<i32>,
    live_keys: &'a mut HashSet<ProcKey>,
    procargs_scratch: &'a mut Vec<u8>,
    euid: u32,
    timebase: (u32, u32),
    tick_counter: u64,
    now: Instant,
}

#[derive(Clone, Copy)]
enum RunnableContrib {
    Warm(f64),
    Cold(u32),
}

struct BuiltProcSample {
    sample: ProcessSample,
    contrib: RunnableContrib,
    quiet: bool,
}

enum WarmRusageOutcome {
    Hit(ProcessSample, RunnableContrib),
    SkippedDuplicate,
    Miss,
}

fn build_skipped_idle_sample(
    ctx: &mut MacosProcCtx<'_>,
    cached: CachedMacosProcIdent,
) -> WarmRusageOutcome {
    let Some(pid) = Pid::new(cached.pid) else {
        return WarmRusageOutcome::Miss;
    };
    let key: ProcKey = (cached.pid, cached.start_tvsec, cached.start_tvusec);
    let Some(meta) = ctx.meta_cache.get(&key) else {
        return WarmRusageOutcome::Miss;
    };
    if !ctx.live_keys.insert(key) {
        return WarmRusageOutcome::SkippedDuplicate;
    }
    let sample = ProcessSample {
        pid,
        ppid: cached.ppid,
        name: Arc::clone(&meta.name),
        cmdline: Arc::clone(&meta.cmdline),
        cwd: meta.cwd.clone(),
        session_tag: meta.session_tag.clone(),
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(cached.last_rss_bytes),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    };
    WarmRusageOutcome::Hit(sample, RunnableContrib::Warm(0.0))
}

fn push_sample(
    samples: &mut Vec<ProcessSample>,
    warm_runnable: &mut f64,
    cold_runnable: &mut u32,
    sample: ProcessSample,
    contrib: RunnableContrib,
) {
    match contrib {
        RunnableContrib::Warm(v) => *warm_runnable += v,
        RunnableContrib::Cold(v) => *cold_runnable = cold_runnable.saturating_add(v),
    }
    samples.push(sample);
}

fn try_warm_denied(
    ctx: &mut MacosProcCtx<'_>,
    pid_raw: i32,
    samples: &mut Vec<ProcessSample>,
) -> bool {
    if ctx.euid == 0 {
        return false;
    }
    let Some(denied) = ctx.denied_pids.get(&pid_raw) else {
        return false;
    };
    match denied {
        DeniedMacosPid::Unreadable { next_recheck_tick }
            if ctx.tick_counter < *next_recheck_tick =>
        {
            true
        }
        DeniedMacosPid::BsdOnly {
            raw,
            next_recheck_tick,
        } if ctx.tick_counter < *next_recheck_tick => {
            let cached_raw = raw.clone();
            if let Some(built) = build_proc_sample(ctx, pid_raw, &cached_raw, None, None) {
                samples.push(built.sample);
            }
            true
        }
        _ => false,
    }
}

fn update_idle_schedule(cached: &mut CachedMacosProcIdent, tick_counter: u64, quiet: bool) {
    if quiet {
        cached.idle_streak = cached.idle_streak.saturating_add(1);
        cached.next_idle_poll_tick = match cached.idle_streak.cmp(&IDLE_STREAK_THRESHOLD) {
            std::cmp::Ordering::Equal => {
                let spread = 1 + (u64::from(cached.pid) % IDLE_RUSAGE_STAGGER_TICKS);
                tick_counter.saturating_add(spread)
            }
            std::cmp::Ordering::Greater => tick_counter.saturating_add(IDLE_RUSAGE_STAGGER_TICKS),
            std::cmp::Ordering::Less => tick_counter.saturating_add(1),
        };
    } else {
        cached.idle_streak = 0;
        cached.next_idle_poll_tick = tick_counter.saturating_add(1);
    }
}

fn try_warm_rusage<FR, FB>(
    ctx: &mut MacosProcCtx<'_>,
    pid_raw: i32,
    read_rusage: &mut FR,
    read_bsd_refresh: &mut FB,
) -> WarmRusageOutcome
where
    FR: FnMut(i32) -> Option<MacosProcRusage>,
    FB: FnMut(i32) -> Option<MacosProcBsdLite>,
{
    let Some(mut cached) = ctx.proc_ident.get(&pid_raw).copied() else {
        return WarmRusageOutcome::Miss;
    };
    if cached.idle_streak >= IDLE_STREAK_THRESHOLD
        && ctx.tick_counter < cached.next_idle_poll_tick
        && ctx.tick_counter < cached.next_bsd_refresh_tick
    {
        let skipped = build_skipped_idle_sample(ctx, cached);
        if !matches!(skipped, WarmRusageOutcome::Miss) {
            return skipped;
        }
    }
    if let Some(ru) = read_rusage(pid_raw)
        && ru.exit_abstime == 0
        && ru.start_abstime != 0
        && ru.start_abstime == cached.start_abstime
        && ru.uuid == cached.uuid
    {
        let mut refreshed_ok = true;
        if ctx.tick_counter >= cached.next_bsd_refresh_tick {
            match read_bsd_refresh(pid_raw) {
                Some(bsd)
                    if !bsd.is_zombie
                        && bsd.pid == cached.pid
                        && bsd.start_tvsec == cached.start_tvsec
                        && bsd.start_tvusec == cached.start_tvusec =>
                {
                    cached.ppid = bsd.ppid;
                    cached.name_buf = bsd.name_buf;
                    cached.name_len = bsd.name_len;
                    cached.next_bsd_refresh_tick =
                        ctx.tick_counter.saturating_add(WARM_BSD_REFRESH_TICKS);
                }
                _ => refreshed_ok = false,
            }
        }
        if refreshed_ok {
            let raw = MacosProcRaw::from_cached_rusage(
                (cached.pid, cached.start_tvsec, cached.start_tvusec),
                cached.ppid,
                cached.name_buf,
                cached.name_len,
                &ru,
            );
            return match build_proc_sample(
                ctx,
                pid_raw,
                &raw,
                Some(ru.runnable_time_raw),
                Some(ru.uuid),
            ) {
                Some(built) => {
                    let quiet = built.quiet && ru.rss_bytes == cached.last_rss_bytes;
                    cached.last_rss_bytes = ru.rss_bytes;
                    update_idle_schedule(&mut cached, ctx.tick_counter, quiet);
                    ctx.proc_ident.insert(pid_raw, cached);
                    WarmRusageOutcome::Hit(built.sample, built.contrib)
                }
                None => WarmRusageOutcome::SkippedDuplicate,
            };
        }
    }
    ctx.proc_ident.remove(&pid_raw);
    WarmRusageOutcome::Miss
}

fn apply_cold_probe(
    ctx: &mut MacosProcCtx<'_>,
    pid_raw: i32,
    probe: MacosProcProbe,
) -> Option<(ProcessSample, RunnableContrib)> {
    let pid_u32 = pid_raw.cast_unsigned();
    match probe {
        MacosProcProbe::Gone => {
            ctx.proc_ident.remove(&pid_raw);
            ctx.denied_pids.remove(&pid_raw);
            None
        }
        MacosProcProbe::DeniedUnreadable => {
            ctx.proc_ident.remove(&pid_raw);
            if ctx.euid != 0 {
                ctx.denied_pids.insert(
                    pid_raw,
                    DeniedMacosPid::Unreadable {
                        next_recheck_tick: staggered_tick(
                            ctx.tick_counter,
                            DENIED_RECHECK_TICKS,
                            pid_u32,
                        ),
                    },
                );
            }
            None
        }
        MacosProcProbe::Sample { raw, rusage } => {
            if raw.task_denied && ctx.euid != 0 {
                ctx.proc_ident.remove(&pid_raw);
                ctx.denied_pids.insert(
                    pid_raw,
                    DeniedMacosPid::BsdOnly {
                        raw: raw.clone(),
                        next_recheck_tick: staggered_tick(
                            ctx.tick_counter,
                            DENIED_RECHECK_TICKS,
                            pid_u32,
                        ),
                    },
                );
            } else {
                ctx.denied_pids.remove(&pid_raw);
                if let Some(ru) = rusage
                    && ru.exit_abstime == 0
                    && ru.start_abstime != 0
                {
                    let (name_buf, name_len) = raw.name_bytes();
                    ctx.proc_ident.insert(
                        pid_raw,
                        CachedMacosProcIdent {
                            pid: raw.pid,
                            ppid: raw.ppid,
                            start_tvsec: raw.start_tvsec,
                            start_tvusec: raw.start_tvusec,
                            start_abstime: ru.start_abstime,
                            uuid: ru.uuid,
                            name_buf,
                            name_len,
                            last_rss_bytes: ru.rss_bytes,
                            idle_streak: 0,
                            next_idle_poll_tick: ctx.tick_counter.saturating_add(1),
                            next_bsd_refresh_tick: staggered_tick(
                                ctx.tick_counter,
                                WARM_BSD_REFRESH_TICKS,
                                raw.pid,
                            ),
                        },
                    );
                } else {
                    ctx.proc_ident.remove(&pid_raw);
                }
            }
            let runnable_time = rusage.map(|ru| ru.runnable_time_raw);
            let uuid = rusage.map(|ru| ru.uuid);
            build_proc_sample(ctx, pid_raw, &raw, runnable_time, uuid)
                .map(|built| (built.sample, built.contrib))
        }
    }
}

fn collect_macos_processes_with<FR, FB, FC>(
    ctx: &mut MacosProcCtx<'_>,
    raw_pids: &[i32],
    mut read_rusage: FR,
    mut read_bsd_refresh: FB,
    mut read_cold: FC,
) -> (Vec<ProcessSample>, u32)
where
    FR: FnMut(i32) -> Option<MacosProcRusage>,
    FB: FnMut(i32) -> Option<MacosProcBsdLite>,
    FC: FnMut(i32, u32) -> MacosProcProbe,
{
    ctx.seen_pids.clear();
    ctx.live_keys.clear();
    let mut samples = Vec::with_capacity(raw_pids.len());
    let mut warm_runnable_threads = 0.0_f64;
    let mut cold_runnable_threads = 0_u32;

    for &pid_raw in raw_pids {
        if pid_raw <= 0 || !ctx.seen_pids.insert(pid_raw) {
            continue;
        }
        if try_warm_denied(ctx, pid_raw, &mut samples) {
            continue;
        }
        match try_warm_rusage(ctx, pid_raw, &mut read_rusage, &mut read_bsd_refresh) {
            WarmRusageOutcome::Hit(sample, contrib) => {
                push_sample(
                    &mut samples,
                    &mut warm_runnable_threads,
                    &mut cold_runnable_threads,
                    sample,
                    contrib,
                );
                continue;
            }
            WarmRusageOutcome::SkippedDuplicate => continue,
            WarmRusageOutcome::Miss => {}
        }
        let probe = read_cold(pid_raw, ctx.euid);
        if let Some((sample, contrib)) = apply_cold_probe(ctx, pid_raw, probe) {
            push_sample(
                &mut samples,
                &mut warm_runnable_threads,
                &mut cold_runnable_threads,
                sample,
                contrib,
            );
        }
    }

    ctx.proc_ident.retain(|p, _| ctx.seen_pids.contains(p));
    ctx.denied_pids.retain(|p, _| ctx.seen_pids.contains(p));
    ctx.prev_cpu.retain(|k, _| ctx.live_keys.contains(k));
    ctx.prev_io.retain(|k, _| ctx.live_keys.contains(k));
    ctx.prev_runnable.retain(|k, _| ctx.live_keys.contains(k));
    ctx.meta_cache.retain(|k, _| ctx.live_keys.contains(k));
    let run_queue_len =
        (warm_runnable_threads.max(0.0).round() as u32).saturating_add(cold_runnable_threads);
    (samples, run_queue_len)
}

fn compute_mach_cpu_pct(
    prev_raw: u64,
    cur_raw: u64,
    prev_at: Instant,
    now: Instant,
    timebase: (u32, u32),
) -> NonNegF32 {
    let dt_ns = now.duration_since(prev_at).as_secs_f64() * 1_000_000_000.0;
    if dt_ns <= 1_000_000.0 {
        return NonNegF32::ZERO;
    }
    let d_ticks = cur_raw.saturating_sub(prev_raw);
    let numer = f64::from(timebase.0.max(1));
    let denom = f64::from(timebase.1.max(1));
    let proc_ns = (d_ticks as f64) * numer / denom;
    NonNegF32::new(((proc_ns / dt_ns) * 100.0) as f32)
}

fn build_proc_sample(
    ctx: &mut MacosProcCtx<'_>,
    pid_i32: i32,
    raw: &MacosProcRaw,
    runnable_time_raw: Option<u64>,
    uuid_opt: Option<[u8; 16]>,
) -> Option<BuiltProcSample> {
    let pid = Pid::new(raw.pid)?;
    let key: ProcKey = (raw.pid, raw.start_tvsec, raw.start_tvusec);
    if !ctx.live_keys.insert(key) {
        return None;
    }

    let (prev_cpu_sample, cpu_pct) = match raw.cpu_time_raw {
        Some(cur_raw) => match ctx.prev_cpu.insert(key, (cur_raw, ctx.now)) {
            Some((prev_raw, prev_at)) => (
                Some((prev_raw, prev_at)),
                compute_mach_cpu_pct(prev_raw, cur_raw, prev_at, ctx.now, ctx.timebase),
            ),
            None => (None, NonNegF32::ZERO),
        },
        None => (None, NonNegF32::ZERO),
    };
    let cpu_quiet = matches!(
        (prev_cpu_sample, raw.cpu_time_raw),
        (Some((prev_cpu, _)), Some(cur_cpu)) if cur_cpu == prev_cpu
    );

    let runnable_contrib = if let Some(cur_run) = runnable_time_raw {
        let prev_run = ctx.prev_runnable.insert(key, (cur_run, ctx.now));
        match (prev_run, prev_cpu_sample, raw.cpu_time_raw) {
            (Some((prev_run_val, run_at)), Some((prev_cpu_val, cpu_at)), Some(cur_cpu_val))
                if run_at == cpu_at =>
            {
                let dt_ns = ctx.now.duration_since(run_at).as_secs_f64() * 1_000_000_000.0;
                RunnableContrib::Warm(compute_macos_runnable_threads_avg(
                    prev_run_val,
                    cur_run,
                    prev_cpu_val,
                    cur_cpu_val,
                    dt_ns,
                    ctx.timebase,
                ))
            }
            _ => RunnableContrib::Cold(raw.runnable_threads),
        }
    } else {
        ctx.prev_runnable.remove(&key);
        RunnableContrib::Cold(raw.runnable_threads)
    };

    let (prev_io_sample, io_bytes_per_sec) = match raw.io_bytes_total {
        Some(total_io) => match ctx.prev_io.insert(key, (total_io, ctx.now)) {
            Some((prev_io, prev_at)) => {
                let dt = ctx.now.duration_since(prev_at).as_secs_f64();
                let rate = if dt > 0.001 {
                    (total_io.saturating_sub(prev_io) as f64 / dt) as u64
                } else {
                    0
                };
                (Some(prev_io), rate)
            }
            None => (None, 0),
        },
        None => (None, 0),
    };
    let io_quiet = match (prev_io_sample, raw.io_bytes_total) {
        (Some(prev_io), Some(cur_io)) => cur_io == prev_io,
        (None, None) => true,
        _ => false,
    };

    let proc_name = raw.name_cow();
    let proc_active = cpu_pct.value() > 0.0;
    let meta = get_or_refresh_meta(
        ctx.meta_cache,
        key,
        pid_i32,
        proc_name.as_ref(),
        uuid_opt,
        raw.task_denied,
        proc_active,
        ctx.tick_counter,
        ctx.procargs_scratch,
    );

    Some(BuiltProcSample {
        sample: ProcessSample {
            pid,
            ppid: raw.ppid,
            name: Arc::clone(&meta.name),
            cmdline: Arc::clone(&meta.cmdline),
            cwd: meta.cwd.clone(),
            session_tag: meta.session_tag.clone(),
            cpu_pct,
            rss: Bytes(raw.rss_bytes),
            vram: Bytes(0),
            io_bytes_per_sec,
        },
        contrib: runnable_contrib,
        quiet: cpu_quiet && io_quiet,
    })
}

// REASON(2026-12-31): Internal process-metadata cache lookup avoids allocating an extra parameter struct per PID.
#[allow(clippy::too_many_arguments)]
fn get_or_refresh_meta<'a>(
    cache: &'a mut HashMap<ProcKey, CachedMacosProcMeta>,
    key: ProcKey,
    pid_i32: i32,
    proc_name: &str,
    uuid_opt: Option<[u8; 16]>,
    task_denied: bool,
    proc_active: bool,
    tick_counter: u64,
    procargs_scratch: &mut Vec<u8>,
) -> &'a mut CachedMacosProcMeta {
    match cache.entry(key) {
        Entry::Occupied(occupied) => {
            let entry = occupied.into_mut();
            if entry.name.as_ref() != proc_name || entry.uuid != uuid_opt {
                *entry = read_fresh_meta(
                    pid_i32,
                    proc_name,
                    uuid_opt,
                    task_denied,
                    tick_counter,
                    procargs_scratch,
                );
                return entry;
            }
            let refresh_interval = if proc_active {
                ACTIVE_CWD_REFRESH_TICKS
            } else {
                IDLE_CWD_REFRESH_TICKS
            };
            if !entry.cwd_denied
                && tick_counter.saturating_sub(entry.last_refresh_tick) >= refresh_interval
                && (tick_counter.saturating_add(u64::from(key.0))) % 5 == 0
            {
                entry.cwd = macos_sys::read_proc_cwd(pid_i32).map(|p| Arc::from(p.as_str()));
                if entry.cwd.is_none() && task_denied {
                    entry.cwd_denied = true;
                }
                entry.last_refresh_tick = tick_counter;
            }
            entry
        }
        Entry::Vacant(vacant) => vacant.insert(read_fresh_meta(
            pid_i32,
            proc_name,
            uuid_opt,
            task_denied,
            tick_counter,
            procargs_scratch,
        )),
    }
}

fn read_fresh_meta(
    pid_i32: i32,
    proc_name: &str,
    uuid_opt: Option<[u8; 16]>,
    task_denied: bool,
    tick_counter: u64,
    procargs_scratch: &mut Vec<u8>,
) -> CachedMacosProcMeta {
    let name: Arc<str> = Arc::from(proc_name);
    let (cmdline, session_tag) =
        if !task_denied && let Some(args) = macos_sys::read_proc_args(pid_i32, procargs_scratch) {
            (
                Arc::from(args.cmdline.as_str()),
                args.session_tag.map(|s| Arc::from(s.as_str())),
            )
        } else if let Some(path) = macos_sys::read_proc_path(pid_i32) {
            (Arc::from(path.as_str()), None)
        } else {
            (Arc::clone(&name), None)
        };
    let cwd = if task_denied {
        None
    } else {
        macos_sys::read_proc_cwd(pid_i32).map(|p| Arc::from(p.as_str()))
    };
    let cwd_denied = task_denied;

    CachedMacosProcMeta {
        name,
        cmdline,
        cwd,
        session_tag,
        uuid: uuid_opt,
        cwd_denied,
        last_refresh_tick: tick_counter,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn cpu_deltas_compute_aggregate_and_per_core_with_zero_first_tick() {
        let c1 = CpuStatRaw {
            aggregate: CpuTicks {
                active: 200,
                total: 1000,
            },
            per_core: vec![
                CpuTicks {
                    active: 100,
                    total: 500,
                },
                CpuTicks {
                    active: 100,
                    total: 500,
                },
            ],
            run_queue_len: 0,
        };
        let (t0, cores0) = compute_cpu_deltas(None, &c1);
        assert_eq!(t0, Percent::ZERO);
        assert_eq!(cores0, vec![Percent::ZERO, Percent::ZERO]);

        let c2 = CpuStatRaw {
            aggregate: CpuTicks {
                active: 300,
                total: 1200,
            },
            per_core: vec![
                CpuTicks {
                    active: 175,
                    total: 600,
                },
                CpuTicks {
                    active: 125,
                    total: 600,
                },
            ],
            run_queue_len: 2,
        };
        let (t1, cores1) = compute_cpu_deltas(Some(&c1), &c2);
        assert!((t1.value() - 50.0).abs() < 0.01);
        assert!((cores1.first().expect("core 0").value() - 75.0).abs() < 0.01);
        assert!((cores1.get(1).expect("core 1").value() - 25.0).abs() < 0.01);
    }

    #[test]
    fn pageouts_and_mach_timebase_scale_accurately() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(2);
        let mut prev_pages = None;
        assert_eq!(compute_pageouts_rate(&mut prev_pages, 100, 16_384, t0), 0);
        let rate = compute_pageouts_rate(&mut prev_pages, 1100, 16_384, t1);
        assert_eq!(rate, 1000 * 16_384 / 2);

        // Apple Silicon timebase 125/3 ns per tick: 24_000_000 ticks * 125/3 = 1_000_000_000 ns (100% of 1s).
        let pct_silicon =
            compute_mach_cpu_pct(0, 24_000_000, t0, t0 + Duration::from_secs(1), (125, 3));
        assert!((pct_silicon.value() - 100.0).abs() < 0.1);
    }

    #[test]
    fn disk_net_and_gpu_deltas_preserve_subsecond_drops_and_thermal_state() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        let d0 = vec![MacosBlockDevRaw {
            entry_id: 1,
            read_bytes: 1_000_000,
            write_bytes: 500_000,
            read_ops: 100,
            write_ops: 50,
            total_time_ns: 10_000_000,
        }];
        let (_, disk_state) = compute_disk_deltas(None, &d0, t0);

        let d1 = vec![MacosBlockDevRaw {
            entry_id: 1,
            read_bytes: 3_000_000,
            write_bytes: 1_500_000,
            read_ops: 150,
            write_ops: 100,
            total_time_ns: 210_000_000,
        }];
        let (storage, _) = compute_disk_deltas(Some(&(disk_state, t0)), &d1, t1);
        assert_eq!(storage.read_bytes_per_sec, 2_000_000);
        assert_eq!(storage.write_bytes_per_sec, 1_000_000);
        assert!((storage.await_ms.value() - 2.0).abs() < 0.01);
        assert!(storage.busy_pct.value() > 15.0 && storage.busy_pct.value() < 25.0);

        let n0 = vec![NetIfaceRaw {
            name: String::from("en0"),
            kind: baro_core::network::InterfaceKind::Unknown,
            recv_packets: None,
            send_packets: None,
            recv_bytes: 1000,
            recv_errs: 0,
            recv_drops: 0,
            send_bytes: 2000,
            send_errs: 0,
            send_drops: 0,
        }];
        let (_, net_state) = compute_net_deltas(None, &n0, t0);
        let n1 = vec![NetIfaceRaw {
            name: String::from("en0"),
            kind: baro_core::network::InterfaceKind::Unknown,
            recv_packets: None,
            send_packets: None,
            recv_bytes: 11_000,
            recv_errs: 1,
            recv_drops: 2,
            send_bytes: 7_000,
            send_errs: 0,
            send_drops: 1,
        }];
        let (net, _) =
            compute_net_deltas(Some(&(net_state, t0 + Duration::from_millis(900))), &n1, t1);
        assert_eq!(net.drops_per_sec, 3);
        assert_eq!(net.errs_per_sec, 1);

        let gpus = build_gpu_metrics(
            vec![
                MacosGpuRaw {
                    name: String::from("Apple M3 Max"),
                    busy_pct: 64.0,
                    vram_used: 8_000_000_000,
                    vram_total: None,
                },
                MacosGpuRaw {
                    name: String::from("Secondary"),
                    busy_pct: 5.0,
                    vram_used: 0,
                    vram_total: Some(4_000_000_000),
                },
                MacosGpuRaw {
                    name: String::from("ReportedZero"),
                    busy_pct: 0.0,
                    vram_used: 0,
                    vram_total: Some(0),
                },
            ],
            64_000_000_000,
            Some(28.5),
            Some(92.0),
            Some(106.0),
            Some(2100),
        );
        assert_eq!(gpus.len(), 3);
        let primary = gpus.first().expect("primary gpu");
        assert_eq!(primary.vram_total.as_u64(), 64_000_000_000);
        assert!(primary.throttled);
        assert_eq!(primary.fan_rpm, Some(2100));
        let secondary = gpus.get(1).expect("secondary gpu");
        assert!(!secondary.throttled);
        assert!(secondary.fan_rpm.is_none());
        assert_eq!(
            gpus.get(2).map(|g| g.vram_total.as_u64()),
            Some(64_000_000_000)
        );
    }

    #[derive(Default)]
    struct TestProcState {
        prev_cpu: HashMap<ProcKey, (u64, Instant)>,
        prev_io: HashMap<ProcKey, (u64, Instant)>,
        prev_runnable: HashMap<ProcKey, (u64, Instant)>,
        proc_ident: HashMap<i32, CachedMacosProcIdent>,
        meta_cache: HashMap<ProcKey, CachedMacosProcMeta>,
        denied_pids: HashMap<i32, DeniedMacosPid>,
        seen_pids: HashSet<i32>,
        live_keys: HashSet<ProcKey>,
        scratch: Vec<u8>,
    }

    impl TestProcState {
        fn ctx(
            &mut self,
            tick_counter: u64,
            now: Instant,
            timebase: (u32, u32),
        ) -> MacosProcCtx<'_> {
            MacosProcCtx {
                prev_cpu: &mut self.prev_cpu,
                prev_io: &mut self.prev_io,
                prev_runnable: &mut self.prev_runnable,
                proc_ident: &mut self.proc_ident,
                meta_cache: &mut self.meta_cache,
                denied_pids: &mut self.denied_pids,
                seen_pids: &mut self.seen_pids,
                live_keys: &mut self.live_keys,
                procargs_scratch: &mut self.scratch,
                euid: 501,
                timebase,
                tick_counter,
                now,
            }
        }
    }

    fn cached_meta(name: &str, uuid: Option<[u8; 16]>) -> CachedMacosProcMeta {
        CachedMacosProcMeta {
            name: Arc::from(name),
            cmdline: Arc::from(format!("{name} --run")),
            cwd: None,
            session_tag: None,
            uuid,
            cwd_denied: true,
            last_refresh_tick: 1,
        }
    }

    fn make_rusage(
        start_abstime: u64,
        exit_abstime: u64,
        uuid: [u8; 16],
        cpu_time_raw: u64,
        rss_bytes: u64,
        io_bytes_total: u64,
        runnable_time_raw: u64,
    ) -> MacosProcRusage {
        MacosProcRusage {
            start_abstime,
            exit_abstime,
            uuid,
            cpu_time_raw,
            rss_bytes,
            io_bytes_total,
            runnable_time_raw,
        }
    }

    #[test]
    fn duplicate_keys_and_transient_cpu_none_never_poison() {
        let mut st = TestProcState::default();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        let key = (4242_u32, 1000_u64, 0_u64);
        st.meta_cache.insert(key, cached_meta("worker", None));

        let raw_ok = MacosProcRaw::with_test_data(4242, "worker", Some(500_000_000));
        {
            let mut ctx0 = st.ctx(1, t0, (1, 1));
            let s0 = build_proc_sample(&mut ctx0, 4242, &raw_ok, None, None)
                .expect("first sample")
                .sample;
            assert_eq!(s0.cpu_pct, NonNegF32::ZERO);
            // Duplicate PID in the same tick buffer is skipped cleanly.
            assert!(build_proc_sample(&mut ctx0, 4242, &raw_ok, None, None).is_none());
        }

        st.live_keys.clear();
        let raw_err = MacosProcRaw::with_test_data(4242, "worker", None);
        {
            let mut ctx1 = st.ctx(2, t1, (1, 1));
            let s_err = build_proc_sample(&mut ctx1, 4242, &raw_err, None, None)
                .expect("transient none")
                .sample;
            assert_eq!(s_err.cpu_pct, NonNegF32::ZERO);
        }
        // Transient `cpu_time_raw == None` leaves `prev_cpu` untouched at 500_000_000 ns.
        assert_eq!(st.prev_cpu.get(&key).map(|&(v, _)| v), Some(500_000_000));
    }

    #[test]
    fn duplicate_pids_do_not_double_count_run_queue_or_emit_duplicate_pid() {
        let mut st = TestProcState::default();
        let now = Instant::now();

        for tvsec in [1000_u64, 2000_u64] {
            st.meta_cache
                .insert((4242_u32, tvsec, 0_u64), cached_meta("worker", None));
        }

        let mut calls = 0_u32;
        let mut ctx = st.ctx(1, now, (1, 1));
        let (samples, run_queue_len) = collect_macos_processes_with(
            &mut ctx,
            &[4242, 4242, 4243, 0, -1],
            |_| None,
            |_| None,
            |pid, _| {
                calls = calls.saturating_add(1);
                if pid == 4243 {
                    let mut rejected = MacosProcRaw::with_test_data(0, "invalid", Some(100));
                    rejected.runnable_threads = 5;
                    return MacosProcProbe::Sample {
                        raw: rejected,
                        rusage: None,
                    };
                }
                let Ok(pid_u32) = u32::try_from(pid) else {
                    return MacosProcProbe::Gone;
                };
                let mut raw = MacosProcRaw::with_test_data(pid_u32, "worker", Some(100));
                raw.start_tvsec = u64::from(calls) * 1000;
                raw.runnable_threads = 3;
                MacosProcProbe::Sample { raw, rusage: None }
            },
        );

        assert_eq!(calls, 2);
        assert_eq!(samples.len(), 1);
        assert_eq!(run_queue_len, 3);
    }

    #[test]
    fn warm_rusage_hit_skips_cold_probe_and_computes_metrics() {
        let mut st = TestProcState::default();
        let uuid = [7_u8; 16];
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        st.meta_cache
            .insert((100_u32, 1000, 0), cached_meta("worker", Some(uuid)));

        let mut cold_calls = 0_u32;
        let mut rusage_calls = 0_u32;
        {
            let mut ctx = st.ctx(1, t0, (125, 3));
            let (samples, rq) = collect_macos_processes_with(
                &mut ctx,
                &[100],
                |_| None,
                |_| None,
                |pid, _| {
                    cold_calls += 1;
                    let mut raw = MacosProcRaw::with_test_data(pid as u32, "worker", Some(0));
                    raw.io_bytes_total = Some(1_000);
                    raw.runnable_threads = 2;
                    MacosProcProbe::Sample {
                        raw,
                        rusage: Some(make_rusage(999, 0, uuid, 0, 4_096, 1_000, 0)),
                    }
                },
            );
            assert_eq!(cold_calls, 1);
            assert_eq!(samples.len(), 1);
            assert_eq!(rq, 2);
        }

        // Tick 2 hits `proc_ident` warm path with zero cold probes.
        let mut bsd_calls = 0_u32;
        let mut ctx = st.ctx(2, t1, (125, 3));
        let (samples, rq) = collect_macos_processes_with(
            &mut ctx,
            &[100],
            |_| {
                rusage_calls += 1;
                Some(make_rusage(
                    999, 0, uuid, 24_000_000, 8_192, 5_000, 48_000_000,
                ))
            },
            |_| {
                bsd_calls += 1;
                None
            },
            |_, _| {
                cold_calls += 1;
                MacosProcProbe::Gone
            },
        );
        assert_eq!(rusage_calls, 1);
        assert_eq!(bsd_calls, 0);
        assert_eq!(cold_calls, 1);
        assert_eq!(samples.len(), 1);
        let s = samples.first().expect("warm sample");
        assert!((s.cpu_pct.value() - 100.0).abs() < 0.2);
        assert_eq!(s.rss.as_u64(), 8_192);
        assert_eq!(s.io_bytes_per_sec, 4_000);
        assert_eq!(rq, 2);
    }

    #[test]
    fn pid_reuse_exec_uuid_change_and_exit_evict_warm_ident() {
        let mut st = TestProcState::default();
        let uuid_a = [1_u8; 16];
        let uuid_b = [2_u8; 16];
        let t0 = Instant::now();
        st.meta_cache
            .insert((200_u32, 1000, 0), cached_meta("app", Some(uuid_a)));
        st.meta_cache
            .insert((200_u32, 2000, 0), cached_meta("app", Some(uuid_b)));

        let seed = |st: &mut TestProcState, tick: u64| {
            let mut ctx = st.ctx(tick, t0, (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[200],
                |_| None,
                |_| None,
                |_, _| MacosProcProbe::Sample {
                    raw: MacosProcRaw::with_test_data(200, "app", Some(10)),
                    rusage: Some(make_rusage(100, 0, uuid_a, 10, 1024, 0, 10)),
                },
            );
        };

        // Case 1: PID reuse (`start_abstime` mismatch).
        seed(&mut st, 1);
        let mut cold_hits = 0_u32;
        {
            let mut ctx = st.ctx(2, t0 + Duration::from_secs(1), (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[200],
                |_| Some(make_rusage(999, 0, uuid_a, 20, 2048, 0, 20)),
                |_| None,
                |_, _| {
                    cold_hits += 1;
                    let mut raw = MacosProcRaw::with_test_data(200, "app", Some(20));
                    raw.start_tvsec = 2000;
                    MacosProcProbe::Sample {
                        raw,
                        rusage: Some(make_rusage(999, 0, uuid_b, 20, 2048, 0, 20)),
                    }
                },
            );
        }
        assert_eq!(cold_hits, 1);
        assert_eq!(st.proc_ident.get(&200).map(|i| i.start_abstime), Some(999));

        // Case 2: `exec()` (`uuid` mismatch with identical `start_abstime`).
        seed(&mut st, 3);
        let mut cold_exec = 0_u32;
        {
            let mut ctx = st.ctx(4, t0 + Duration::from_secs(2), (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[200],
                |_| Some(make_rusage(100, 0, uuid_b, 30, 2048, 0, 30)),
                |_| None,
                |_, _| {
                    cold_exec += 1;
                    let mut raw = MacosProcRaw::with_test_data(200, "app", Some(30));
                    raw.start_tvsec = 2000;
                    MacosProcProbe::Sample {
                        raw,
                        rusage: Some(make_rusage(100, 0, uuid_b, 30, 2048, 0, 30)),
                    }
                },
            );
        }
        assert_eq!(cold_exec, 1);
        assert_eq!(st.proc_ident.get(&200).map(|i| i.uuid), Some(uuid_b));

        // Case 3: Exited process (`exit_abstime != 0`).
        seed(&mut st, 5);
        let mut cold_exit = 0_u32;
        {
            let mut ctx = st.ctx(6, t0 + Duration::from_secs(3), (125, 3));
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[200],
                |_| Some(make_rusage(100, 500, uuid_a, 30, 0, 0, 30)),
                |_| None,
                |_, _| {
                    cold_exit += 1;
                    MacosProcProbe::Gone
                },
            );
            assert_eq!(samples.len(), 0);
        }
        assert_eq!(cold_exit, 1);
        assert!(!st.proc_ident.contains_key(&200));
    }

    #[test]
    fn denied_unreadable_and_bsd_only_skip_syscalls_and_evict_when_gone() {
        let mut st = TestProcState::default();
        let t0 = Instant::now();
        st.meta_cache
            .insert((301_u32, 1000, 0), cached_meta("daemon", None));

        let mut cold_300 = 0_u32;
        let mut cold_301 = 0_u32;
        let mut unexpected_rusage = 0_u32;
        let mut unexpected_bsd = 0_u32;
        {
            let mut ctx = st.ctx(1, t0, (125, 3));
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[300, 301],
                |_| {
                    unexpected_rusage += 1;
                    None
                },
                |_| {
                    unexpected_bsd += 1;
                    None
                },
                |pid, _| match pid {
                    300 => {
                        cold_300 += 1;
                        MacosProcProbe::DeniedUnreadable
                    }
                    301 => {
                        cold_301 += 1;
                        let mut raw = MacosProcRaw::with_test_data(301, "daemon", None);
                        raw.task_denied = true;
                        raw.rss_bytes = 0;
                        MacosProcProbe::Sample { raw, rusage: None }
                    }
                    _ => MacosProcProbe::Gone,
                },
            );
            assert_eq!(samples.len(), 1);
        }
        assert_eq!((unexpected_rusage, unexpected_bsd), (0, 0));
        assert_eq!((cold_300, cold_301), (1, 1));
        assert!(matches!(
            st.denied_pids.get(&300),
            Some(DeniedMacosPid::Unreadable { .. })
        ));
        assert!(matches!(
            st.denied_pids.get(&301),
            Some(DeniedMacosPid::BsdOnly { .. })
        ));

        // Next tick emits BSD-only PID 301 and skips unreadable PID 300 with zero probes.
        {
            let mut ctx = st.ctx(2, t0 + Duration::from_secs(1), (125, 3));
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[300, 301],
                |_| None,
                |_| None,
                |_, _| {
                    cold_300 += 1;
                    cold_301 += 1;
                    MacosProcProbe::Gone
                },
            );
            assert_eq!(samples.len(), 1);
            assert_eq!((cold_300, cold_301), (1, 1));
        }

        // Recheck deadline triggers cold probe again.
        let recheck_300 = staggered_tick(1, DENIED_RECHECK_TICKS, 300);
        {
            let mut ctx = st.ctx(recheck_300, t0 + Duration::from_secs(60), (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[300],
                |_| None,
                |_| None,
                |pid, _| {
                    if pid == 300 {
                        cold_300 += 1;
                    }
                    MacosProcProbe::DeniedUnreadable
                },
            );
        }
        assert_eq!(cold_300, 2);
        // PID 301 disappeared from raw_pids and must be evicted immediately.
        assert!(!st.denied_pids.contains_key(&301));
    }

    #[test]
    fn staggered_bsd_refresh_updates_ppid_and_evicts_zombie() {
        let mut st = TestProcState::default();
        let uuid = [9_u8; 16];
        let t0 = Instant::now();
        st.meta_cache
            .insert((400_u32, 1000, 0), cached_meta("child", Some(uuid)));

        {
            let mut ctx = st.ctx(1, t0, (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[400],
                |_| None,
                |_| None,
                |_, _| MacosProcProbe::Sample {
                    raw: MacosProcRaw::with_test_data(400, "child", Some(10)),
                    rusage: Some(make_rusage(55, 0, uuid, 10, 4096, 0, 10)),
                },
            );
        }

        let due = staggered_tick(1, WARM_BSD_REFRESH_TICKS, 400);
        let (name_buf, name_len) =
            MacosProcRaw::with_test_data(400, "child", Some(20)).name_bytes();
        let mut cold_on_warm = 0_u32;
        {
            let mut ctx = st.ctx(due, t0 + Duration::from_secs(40), (125, 3));
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[400],
                |_| Some(make_rusage(55, 0, uuid, 20, 4096, 0, 20)),
                |_| {
                    Some(MacosProcBsdLite {
                        pid: 400,
                        ppid: 1,
                        start_tvsec: 1000,
                        start_tvusec: 0,
                        name_buf,
                        name_len,
                        is_zombie: false,
                    })
                },
                |_, _| {
                    cold_on_warm += 1;
                    MacosProcProbe::Gone
                },
            );
            assert_eq!(samples.first().map(|s| s.ppid), Some(1));
        }
        assert_eq!(cold_on_warm, 0);

        // Next refresh observes zombie and evicts warm ident via cold probe.
        let mut cold_after_zombie = 0_u32;
        {
            let mut ctx = st.ctx(
                due + WARM_BSD_REFRESH_TICKS,
                t0 + Duration::from_secs(70),
                (125, 3),
            );
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[400],
                |_| Some(make_rusage(55, 0, uuid, 20, 4096, 0, 20)),
                |_| {
                    Some(MacosProcBsdLite {
                        pid: 400,
                        ppid: 1,
                        start_tvsec: 1000,
                        start_tvusec: 0,
                        name_buf,
                        name_len,
                        is_zombie: true,
                    })
                },
                |_, _| {
                    cold_after_zombie += 1;
                    MacosProcProbe::Gone
                },
            );
            assert_eq!(samples.len(), 0);
        }
        assert_eq!(cold_after_zombie, 1);
        assert!(!st.proc_ident.contains_key(&400));
    }

    #[test]
    fn power_and_thermal_schedule_rate_limits_and_syncs_smc_fallback() {
        let t0 = Instant::now();
        // Tick 1: thermals refresh immediately; priming skips SMC power.
        let p1 = plan_power_and_thermals(t0, None, None, IoReportPowerState::Priming);
        assert!(p1.refresh_thermals);
        assert!(!p1.need_smc_power);
        assert!(!p1.refresh_smc_power);

        // Tick 2 (+1s): thermals cached, IOReport refreshed without usable CPU -> SMC fallback refreshes in lockstep.
        let p2 = plan_power_and_thermals(
            t0 + Duration::from_secs(1),
            Some(t0),
            None,
            IoReportPowerState::ActiveNoCpu { refreshed: true },
        );
        assert!(!p2.refresh_thermals);
        assert!(p2.need_smc_power);
        assert!(p2.refresh_smc_power);

        // Tick 3 (+2s): IOReport cached -> SMC fallback stays cached to stay aligned with GPU watts.
        let p3 = plan_power_and_thermals(
            t0 + Duration::from_secs(2),
            Some(t0),
            Some(t0 + Duration::from_secs(1)),
            IoReportPowerState::ActiveNoCpu { refreshed: false },
        );
        assert!(!p3.refresh_thermals);
        assert!(p3.need_smc_power);
        assert!(!p3.refresh_smc_power);

        // Tick 5 (+4s >= 3.85s): thermals refresh again.
        let p5 = plan_power_and_thermals(
            t0 + Duration::from_secs(4),
            Some(t0),
            Some(t0 + Duration::from_secs(3)),
            IoReportPowerState::ActiveCpu,
        );
        assert!(p5.refresh_thermals);
        assert!(!p5.need_smc_power);
        assert!(!p5.refresh_smc_power);

        // No IOReport: SMC fallback polls on POWER_FALLBACK_POLL_INTERVAL (~3s).
        let no_ior_cached = plan_power_and_thermals(
            t0 + Duration::from_secs(2),
            Some(t0),
            Some(t0),
            IoReportPowerState::Unavailable,
        );
        assert!(!no_ior_cached.refresh_smc_power);
        let no_ior_due = plan_power_and_thermals(
            t0 + Duration::from_secs(3),
            Some(t0),
            Some(t0),
            IoReportPowerState::Unavailable,
        );
        assert!(no_ior_due.refresh_smc_power);
    }

    fn seed_dormant_pid_502(
        st: &mut TestProcState,
        t0: Instant,
        uuid: [u8; 16],
    ) -> (i32, ProcKey, u32, u32) {
        let pid = 502_i32;
        let key = (502_u32, 1000_u64, 0_u64);
        st.meta_cache
            .insert(key, cached_meta("idle_svc", Some(uuid)));
        let mut cold_calls = 0_u32;
        let mut rusage_calls = 0_u32;
        {
            let mut ctx = st.ctx(1, t0, (125, 3));
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[pid],
                |_| None,
                |_| None,
                |_, _| {
                    cold_calls += 1;
                    let mut raw = MacosProcRaw::with_test_data(502, "idle_svc", Some(100));
                    raw.rss_bytes = 8_192;
                    raw.io_bytes_total = Some(2_000);
                    MacosProcProbe::Sample {
                        raw,
                        rusage: Some(make_rusage(77, 0, uuid, 100, 8_192, 2_000, 100)),
                    }
                },
            );
            assert_eq!(samples.len(), 1);
        }
        for tick in [2_u64, 3_u64] {
            let mut ctx = st.ctx(tick, t0 + Duration::from_secs(tick - 1), (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[pid],
                |_| {
                    rusage_calls += 1;
                    Some(make_rusage(77, 0, uuid, 100, 8_192, 2_000, 100))
                },
                |_| None,
                |_, _| {
                    cold_calls += 1;
                    MacosProcProbe::Gone
                },
            );
        }
        (pid, key, cold_calls, rusage_calls)
    }

    #[test]
    fn dormant_pid_staggers_rusage_amortizes_wake_delta_and_evicts_when_gone() {
        let mut st = TestProcState::default();
        let uuid = [5_u8; 16];
        let t0 = Instant::now();
        // Choose pid 502 so `1 + (502 % 4) == 3`, skipping ticks 4-5 and polling live on tick 6.
        let (pid, key, mut cold_calls, mut rusage_calls) = seed_dormant_pid_502(&mut st, t0, uuid);
        assert_eq!((cold_calls, rusage_calls), (1, 2));
        assert_eq!(st.proc_ident.get(&pid).map(|i| i.idle_streak), Some(2));
        assert_eq!(
            st.proc_ident.get(&pid).map(|i| i.next_idle_poll_tick),
            Some(6)
        );

        for tick in [4_u64, 5_u64] {
            let mut ctx = st.ctx(tick, t0 + Duration::from_secs(tick - 1), (125, 3));
            let (samples, _) = collect_macos_processes_with(
                &mut ctx,
                &[pid],
                |_| {
                    rusage_calls += 1;
                    None
                },
                |_| None,
                |_, _| {
                    cold_calls += 1;
                    MacosProcProbe::Gone
                },
            );
            let s = samples.first().expect("skipped sample");
            assert_eq!(s.cpu_pct, NonNegF32::ZERO);
            assert_eq!(s.rss.as_u64(), 8_192);
            assert_eq!(s.io_bytes_per_sec, 0);
            assert!(st.prev_cpu.contains_key(&key) && st.meta_cache.contains_key(&key));
        }
        assert_eq!((cold_calls, rusage_calls), (1, 2));

        // Tick 6 (3 s elapsed): wakes with 3.0 core-s CPU, +9_000 IO bytes, RSS growth.
        let wake_ru = make_rusage(
            77,
            0,
            uuid,
            100 + 72_000_000,
            16_384,
            11_000,
            100 + 72_000_000,
        );
        {
            let mut ctx = st.ctx(6, t0 + Duration::from_secs(5), (125, 3));
            let (samples, rq) = collect_macos_processes_with(
                &mut ctx,
                &[pid],
                |_| {
                    rusage_calls += 1;
                    Some(wake_ru)
                },
                |_| None,
                |_, _| MacosProcProbe::Gone,
            );
            let s = samples.first().expect("wake sample");
            assert!((s.cpu_pct.value() - 100.0).abs() < 0.2);
            assert_eq!((s.io_bytes_per_sec, s.rss.as_u64(), rq), (3_000, 16_384, 1));
        }
        assert_eq!(st.proc_ident.get(&pid).map(|i| i.idle_streak), Some(0));
        assert_eq!(
            st.proc_ident.get(&pid).map(|i| i.next_idle_poll_tick),
            Some(7)
        );

        // Tick 7 polls immediately at 1 Hz; tick 8 disappearance evicts all cached state.
        {
            let mut ctx = st.ctx(7, t0 + Duration::from_secs(6), (125, 3));
            let _ = collect_macos_processes_with(
                &mut ctx,
                &[pid],
                |_| {
                    rusage_calls += 1;
                    Some(wake_ru)
                },
                |_| None,
                |_, _| MacosProcProbe::Gone,
            );
        }
        assert_eq!(rusage_calls, 4);
        let mut ctx = st.ctx(8, t0 + Duration::from_secs(7), (125, 3));
        let (samples, _) = collect_macos_processes_with(
            &mut ctx,
            &[],
            |_| None,
            |_| None,
            |_, _| MacosProcProbe::Gone,
        );
        assert_eq!(samples.len(), 0);
        assert!(!st.proc_ident.contains_key(&pid));
        assert!(!st.prev_cpu.contains_key(&key) && !st.meta_cache.contains_key(&key));
    }
}
