use std::borrow::Cow;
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
    compute_macos_memory_pressure, macos_storage_busy_pct, resolve_macos_cpu_power_w,
    usable_ioreport_cpu_power_w,
};

const THERMAL_FAN_POLL_INTERVAL: Duration = Duration::from_millis(4_850);
const POWER_FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(2_850);
const WARM_BSD_REFRESH_TICKS: u64 = 30;
const INITIAL_DENIED_RECHECK_TICKS: u64 = 2;
const DENIED_RECHECK_TICKS: u64 = 30;
const ACTIVE_CWD_REFRESH_TICKS: u64 = 5;
const BUSY_RUNQ_CPU_PCT_THRESHOLD: f32 = 5.0;
const HOST_BUSY_RUNQ_CPU_PCT_THRESHOLD: f32 = 65.0;

#[derive(Debug, Clone)]
struct CachedMacosProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    cwd: Option<Arc<str>>,
    session_tag: Option<Arc<str>>,
    uuid: Option<[u8; 16]>,
    cwd_denied: bool,
}

#[derive(Debug, Clone)]
struct WarmMacosProc {
    pid: u32,
    ppid: u32,
    start_tvsec: u64,
    start_tvusec: u64,
    start_abstime: u64,
    uuid: [u8; 16],
    name_buf: [u8; 32],
    name_len: u8,
    prev_cpu: Option<(u64, Instant)>,
    prev_io: Option<(u64, Instant)>,
    meta: CachedMacosProcMeta,
    cwd_dirty: bool,
    next_cwd_refresh_tick: u64,
    next_bsd_refresh_tick: u64,
    last_seen_tick: u64,
}

#[derive(Debug, Clone)]
struct ColdOnlyMacosProc {
    pid: u32,
    start_tvsec: u64,
    start_tvusec: u64,
    prev_cpu: Option<(u64, Instant)>,
    prev_io: Option<(u64, Instant)>,
    meta: CachedMacosProcMeta,
    cwd_dirty: bool,
    next_cwd_refresh_tick: u64,
    last_seen_tick: u64,
}

#[derive(Debug, Clone)]
enum CachedMacosPid {
    Warm(Box<WarmMacosProc>),
    ColdOnly(Box<ColdOnlyMacosProc>),
    DeniedUnreadable {
        denial_count: u8,
        next_recheck_tick: u64,
        last_seen_tick: u64,
    },
    DeniedBsdOnly {
        raw: MacosProcRaw,
        meta: CachedMacosProcMeta,
        denial_count: u8,
        next_recheck_tick: u64,
        last_seen_tick: u64,
    },
}

impl CachedMacosPid {
    fn last_seen_tick(&self) -> u64 {
        match self {
            Self::Warm(w) => w.last_seen_tick,
            Self::ColdOnly(c) => c.last_seen_tick,
            Self::DeniedUnreadable { last_seen_tick, .. }
            | Self::DeniedBsdOnly { last_seen_tick, .. } => *last_seen_tick,
        }
    }

    fn set_last_seen_tick(&mut self, tick: u64) {
        match self {
            Self::Warm(w) => w.last_seen_tick = tick,
            Self::ColdOnly(c) => c.last_seen_tick = tick,
            Self::DeniedUnreadable { last_seen_tick, .. }
            | Self::DeniedBsdOnly { last_seen_tick, .. } => *last_seen_tick = tick,
        }
    }
}

fn staggered_tick(now_tick: u64, interval: u64, pid: u32) -> u64 {
    let spread = u64::from(pid) % interval.max(1);
    now_tick.saturating_add(interval).saturating_add(spread)
}

fn next_denied_recheck_tick(tick_counter: u64, denial_count: u8, pid_u32: u32) -> u64 {
    if denial_count <= 1 {
        tick_counter.saturating_add(INITIAL_DENIED_RECHECK_TICKS)
    } else {
        staggered_tick(tick_counter, DENIED_RECHECK_TICKS, pid_u32)
    }
}

fn name_cow_from_buf(name_buf: &[u8; 32], name_len: u8, pid: u32) -> Cow<'_, str> {
    let len = usize::from(name_len).min(name_buf.len());
    match name_buf.get(..len) {
        Some(bytes) if !bytes.is_empty() => String::from_utf8_lossy(bytes),
        _ => Cow::Owned(format!("pid-{pid}")),
    }
}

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
    proc_cache: HashMap<i32, CachedMacosPid>,
    pids_scratch: Vec<i32>,
    seen_pids_scratch: HashSet<i32>,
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
            page_size_resolved: false,
            ioreport: LazyProbe::Unprobed,
            hid_temps: LazyProbe::Unprobed,
            smc: LazyProbe::Unprobed,
            storage_cache: StorageDriverCache::default(),
            gpu_cache: GpuAcceleratorCache::default(),
            memstatus_mib: SysctlMib::resolve(c"kern.memorystatus_level"),
            vm_pressure_mib: SysctlMib::resolve(c"kern.memorystatus_vm_pressure_level"),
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
            proc_cache: HashMap::with_capacity(768),
            pids_scratch: Vec::with_capacity(1024),
            seen_pids_scratch: HashSet::with_capacity(1024),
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
            swap_in_pages_per_sec: None,
            swap_out_pages_per_sec: None,
            major_faults_per_sec: None,
            oom_kills_delta: None,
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
            proc_cache: &mut self.proc_cache,
            seen_pids: &mut self.seen_pids_scratch,
            euid: self.euid,
            timebase: self.timebase,
            tick_counter: self.tick_counter,
            host_cpu_busy: total_pct.value() >= HOST_BUSY_RUNQ_CPU_PCT_THRESHOLD,
            now: start,
        };
        let mut ops = SysMacosProcOps {
            procargs_scratch: &mut self.procargs_scratch,
        };
        let (processes, run_queue_len) =
            collect_macos_processes_with(&mut proc_ctx, &self.pids_scratch, &mut ops);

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
            cgroups: Vec::new(),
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
                queue_depth: None,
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
                queue_depth: None,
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
            queue_depth: None,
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
    proc_cache: &'a mut HashMap<i32, CachedMacosPid>,
    seen_pids: &'a mut HashSet<i32>,
    euid: u32,
    timebase: (u32, u32),
    tick_counter: u64,
    host_cpu_busy: bool,
    now: Instant,
}

trait MacosProcOps {
    fn read_rusage(&mut self, pid: i32) -> Option<MacosProcRusage>;
    fn read_runnable_threads(&mut self, pid: i32) -> Option<u32>;
    fn read_bsd_refresh(&mut self, pid: i32) -> Option<MacosProcBsdLite>;
    fn read_cold(&mut self, pid: i32, euid: u32) -> MacosProcProbe;
    fn read_cwd(&mut self, pid: i32) -> Option<String>;
    fn read_fresh_meta(
        &mut self,
        pid: i32,
        proc_name: &str,
        uuid_opt: Option<[u8; 16]>,
        task_denied: bool,
    ) -> CachedMacosProcMeta;
}

struct SysMacosProcOps<'a> {
    procargs_scratch: &'a mut Vec<u8>,
}

impl MacosProcOps for SysMacosProcOps<'_> {
    fn read_rusage(&mut self, pid: i32) -> Option<MacosProcRusage> {
        macos_sys::read_proc_rusage(pid)
    }

    fn read_runnable_threads(&mut self, pid: i32) -> Option<u32> {
        macos_sys::read_proc_runnable_threads(pid)
    }

    fn read_bsd_refresh(&mut self, pid: i32) -> Option<MacosProcBsdLite> {
        macos_sys::read_proc_bsd_refresh(pid)
    }

    fn read_cold(&mut self, pid: i32, euid: u32) -> MacosProcProbe {
        macos_sys::read_proc_sample_cold(pid, euid)
    }

    fn read_cwd(&mut self, pid: i32) -> Option<String> {
        macos_sys::read_proc_cwd(pid)
    }

    fn read_fresh_meta(
        &mut self,
        pid: i32,
        proc_name: &str,
        uuid_opt: Option<[u8; 16]>,
        task_denied: bool,
    ) -> CachedMacosProcMeta {
        read_fresh_meta(pid, proc_name, uuid_opt, task_denied, self.procargs_scratch)
    }
}

#[derive(Default)]
struct RunQueueAccum {
    exact: u32,
    frac: f64,
}

impl RunQueueAccum {
    fn record_warm<O: MacosProcOps>(
        &mut self,
        ops: &mut O,
        pid_raw: i32,
        cpu_pct: NonNegF32,
        d_cpu_positive: bool,
        host_cpu_busy: bool,
    ) {
        if cpu_pct.value() >= BUSY_RUNQ_CPU_PCT_THRESHOLD || (host_cpu_busy && d_cpu_positive) {
            match ops.read_runnable_threads(pid_raw) {
                Some(n) => self.exact = self.exact.saturating_add(n),
                None => self.frac += f64::from(cpu_pct.value()) / 100.0,
            }
        } else if cpu_pct.value() > 0.0 {
            self.frac += f64::from(cpu_pct.value()) / 100.0;
        }
    }

    fn total(self) -> u32 {
        self.exact.saturating_add(self.frac.max(0.0).round() as u32)
    }
}

#[derive(Default)]
struct PriorProcState {
    ident: Option<(u32, u64, u64)>,
    prev_cpu: Option<(u64, Instant)>,
    prev_io: Option<(u64, Instant)>,
    meta: Option<CachedMacosProcMeta>,
    cwd_dirty: bool,
    next_cwd_refresh_tick: u64,
    denial_count: u8,
}

impl PriorProcState {
    fn from_cached(entry: CachedMacosPid) -> Self {
        match entry {
            CachedMacosPid::Warm(w) => Self {
                ident: Some((w.pid, w.start_tvsec, w.start_tvusec)),
                prev_cpu: w.prev_cpu,
                prev_io: w.prev_io,
                meta: Some(w.meta),
                cwd_dirty: w.cwd_dirty,
                next_cwd_refresh_tick: w.next_cwd_refresh_tick,
                denial_count: 0,
            },
            CachedMacosPid::ColdOnly(c) => Self {
                ident: Some((c.pid, c.start_tvsec, c.start_tvusec)),
                prev_cpu: c.prev_cpu,
                prev_io: c.prev_io,
                meta: Some(c.meta),
                cwd_dirty: c.cwd_dirty,
                next_cwd_refresh_tick: c.next_cwd_refresh_tick,
                denial_count: 0,
            },
            CachedMacosPid::DeniedUnreadable { denial_count, .. } => Self {
                denial_count,
                ..Self::default()
            },
            CachedMacosPid::DeniedBsdOnly {
                raw,
                meta,
                denial_count,
                ..
            } => Self {
                ident: Some((raw.pid, raw.start_tvsec, raw.start_tvusec)),
                meta: Some(meta),
                denial_count,
                ..Self::default()
            },
        }
    }
}

enum CachedStepOutcome {
    Handled(Option<ProcessSample>),
    AlreadySeen,
    NeedsCold,
}

fn update_cpu_metric(
    prev_cpu: &mut Option<(u64, Instant)>,
    cpu_time_raw: Option<u64>,
    now: Instant,
    timebase: (u32, u32),
) -> (NonNegF32, bool) {
    let Some(cur_raw) = cpu_time_raw else {
        return (NonNegF32::ZERO, false);
    };
    let prev = prev_cpu.replace((cur_raw, now));
    match prev {
        Some((prev_raw, prev_at)) => (
            compute_mach_cpu_pct(prev_raw, cur_raw, prev_at, now, timebase),
            cur_raw > prev_raw,
        ),
        None => (NonNegF32::ZERO, false),
    }
}

fn update_io_metric(
    prev_io: &mut Option<(u64, Instant)>,
    io_bytes_total: Option<u64>,
    now: Instant,
) -> u64 {
    let Some(total_io) = io_bytes_total else {
        return 0;
    };
    let prev = prev_io.replace((total_io, now));
    match prev {
        Some((prev_val, prev_at)) => {
            let dt = now.duration_since(prev_at).as_secs_f64();
            if dt > 0.001 {
                (total_io.saturating_sub(prev_val) as f64 / dt) as u64
            } else {
                0
            }
        }
        None => 0,
    }
}

fn refresh_cwd_if_dirty<O: MacosProcOps>(
    ops: &mut O,
    pid_raw: i32,
    meta: &mut CachedMacosProcMeta,
    cwd_dirty: &mut bool,
    next_cwd_refresh_tick: &mut u64,
    d_cpu_positive: bool,
    tick_counter: u64,
) {
    if d_cpu_positive {
        *cwd_dirty = true;
    }
    if !meta.cwd_denied && *cwd_dirty && tick_counter >= *next_cwd_refresh_tick {
        meta.cwd = ops.read_cwd(pid_raw).map(|p| Arc::from(p.as_str()));
        *cwd_dirty = false;
        *next_cwd_refresh_tick = tick_counter.saturating_add(ACTIVE_CWD_REFRESH_TICKS);
    }
}

#[derive(Clone, Copy)]
struct TickParams {
    tick_counter: u64,
    now: Instant,
    timebase: (u32, u32),
    host_cpu_busy: bool,
}

fn try_warm_proc<O: MacosProcOps>(
    w: &mut WarmMacosProc,
    pid_raw: i32,
    tick: TickParams,
    runq: &mut RunQueueAccum,
    ops: &mut O,
) -> Option<ProcessSample> {
    let ru = ops.read_rusage(pid_raw)?;
    if ru.exit_abstime != 0
        || ru.start_abstime == 0
        || ru.start_abstime != w.start_abstime
        || ru.uuid != w.uuid
    {
        return None;
    }
    if tick.tick_counter >= w.next_bsd_refresh_tick {
        let bsd = ops.read_bsd_refresh(pid_raw)?;
        if bsd.is_zombie
            || bsd.pid != w.pid
            || bsd.start_tvsec != w.start_tvsec
            || bsd.start_tvusec != w.start_tvusec
        {
            return None;
        }
        w.ppid = bsd.ppid;
        w.next_bsd_refresh_tick = tick.tick_counter.saturating_add(WARM_BSD_REFRESH_TICKS);
        if bsd.name_buf != w.name_buf || bsd.name_len != w.name_len {
            w.name_buf = bsd.name_buf;
            w.name_len = bsd.name_len;
            let new_name = name_cow_from_buf(&w.name_buf, w.name_len, w.pid);
            w.meta = ops.read_fresh_meta(pid_raw, new_name.as_ref(), Some(w.uuid), false);
            w.cwd_dirty = false;
            w.next_cwd_refresh_tick = tick.tick_counter.saturating_add(ACTIVE_CWD_REFRESH_TICKS);
        }
    }

    let pid = Pid::new(w.pid)?;
    let (cpu_pct, d_cpu_positive) = update_cpu_metric(
        &mut w.prev_cpu,
        Some(ru.cpu_time_raw),
        tick.now,
        tick.timebase,
    );
    let io_bytes_per_sec = update_io_metric(&mut w.prev_io, Some(ru.io_bytes_total), tick.now);
    refresh_cwd_if_dirty(
        ops,
        pid_raw,
        &mut w.meta,
        &mut w.cwd_dirty,
        &mut w.next_cwd_refresh_tick,
        d_cpu_positive,
        tick.tick_counter,
    );
    runq.record_warm(ops, pid_raw, cpu_pct, d_cpu_positive, tick.host_cpu_busy);

    Some(ProcessSample {
        pid,
        ppid: w.ppid,
        name: Arc::clone(&w.meta.name),
        cmdline: Arc::clone(&w.meta.cmdline),
        cwd: w.meta.cwd.clone(),
        session_tag: w.meta.session_tag.clone(),
        cpu_pct,
        rss: Bytes(ru.rss_bytes),
        vram: Bytes(0),
        io_bytes_per_sec,
    })
}

fn try_cached_step<O: MacosProcOps>(
    ctx: &mut MacosProcCtx<'_>,
    pid_raw: i32,
    runq: &mut RunQueueAccum,
    ops: &mut O,
) -> Option<CachedStepOutcome> {
    let entry = ctx.proc_cache.get_mut(&pid_raw)?;
    if entry.last_seen_tick() == ctx.tick_counter {
        return Some(CachedStepOutcome::AlreadySeen);
    }
    entry.set_last_seen_tick(ctx.tick_counter);

    match entry {
        CachedMacosPid::DeniedUnreadable {
            next_recheck_tick, ..
        } if ctx.euid != 0 && ctx.tick_counter < *next_recheck_tick => {
            Some(CachedStepOutcome::Handled(None))
        }
        CachedMacosPid::DeniedBsdOnly {
            raw,
            meta,
            next_recheck_tick,
            ..
        } if ctx.euid != 0 && ctx.tick_counter < *next_recheck_tick => {
            let sample = Pid::new(raw.pid).map(|pid| ProcessSample {
                pid,
                ppid: raw.ppid,
                name: Arc::clone(&meta.name),
                cmdline: Arc::clone(&meta.cmdline),
                cwd: meta.cwd.clone(),
                session_tag: meta.session_tag.clone(),
                cpu_pct: NonNegF32::ZERO,
                rss: Bytes(raw.rss_bytes),
                vram: Bytes(0),
                io_bytes_per_sec: 0,
            });
            Some(CachedStepOutcome::Handled(sample))
        }
        CachedMacosPid::Warm(w) => {
            let tick = TickParams {
                tick_counter: ctx.tick_counter,
                now: ctx.now,
                timebase: ctx.timebase,
                host_cpu_busy: ctx.host_cpu_busy,
            };
            match try_warm_proc(w, pid_raw, tick, runq, ops) {
                Some(sample) => Some(CachedStepOutcome::Handled(Some(sample))),
                None => Some(CachedStepOutcome::NeedsCold),
            }
        }
        CachedMacosPid::ColdOnly(_)
        | CachedMacosPid::DeniedUnreadable { .. }
        | CachedMacosPid::DeniedBsdOnly { .. } => Some(CachedStepOutcome::NeedsCold),
    }
}

fn build_cold_cache_entry(
    raw: &MacosProcRaw,
    rusage: Option<MacosProcRusage>,
    prev_cpu: Option<(u64, Instant)>,
    prev_io: Option<(u64, Instant)>,
    meta: CachedMacosProcMeta,
    cwd_state: (bool, u64),
    tick_counter: u64,
) -> CachedMacosPid {
    let (cwd_dirty, next_cwd_refresh_tick) = cwd_state;
    if let Some(ru) = rusage
        && ru.exit_abstime == 0
        && ru.start_abstime != 0
    {
        let (name_buf, name_len) = raw.name_bytes();
        CachedMacosPid::Warm(Box::new(WarmMacosProc {
            pid: raw.pid,
            ppid: raw.ppid,
            start_tvsec: raw.start_tvsec,
            start_tvusec: raw.start_tvusec,
            start_abstime: ru.start_abstime,
            uuid: ru.uuid,
            name_buf,
            name_len,
            prev_cpu,
            prev_io,
            meta,
            cwd_dirty,
            next_cwd_refresh_tick,
            next_bsd_refresh_tick: staggered_tick(tick_counter, WARM_BSD_REFRESH_TICKS, raw.pid),
            last_seen_tick: tick_counter,
        }))
    } else {
        CachedMacosPid::ColdOnly(Box::new(ColdOnlyMacosProc {
            pid: raw.pid,
            start_tvsec: raw.start_tvsec,
            start_tvusec: raw.start_tvusec,
            prev_cpu,
            prev_io,
            meta,
            cwd_dirty,
            next_cwd_refresh_tick,
            last_seen_tick: tick_counter,
        }))
    }
}

fn cache_denied_bsd_only(
    ctx: &mut MacosProcCtx<'_>,
    pid_raw: i32,
    pid: Pid,
    raw: MacosProcRaw,
    meta: CachedMacosProcMeta,
    prior_denial: u8,
) -> ProcessSample {
    let denial_count = prior_denial.saturating_add(1);
    let sample = ProcessSample {
        pid,
        ppid: raw.ppid,
        name: Arc::clone(&meta.name),
        cmdline: Arc::clone(&meta.cmdline),
        cwd: meta.cwd.clone(),
        session_tag: meta.session_tag.clone(),
        cpu_pct: NonNegF32::ZERO,
        rss: Bytes(raw.rss_bytes),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    };
    ctx.proc_cache.insert(
        pid_raw,
        CachedMacosPid::DeniedBsdOnly {
            raw,
            meta,
            denial_count,
            next_recheck_tick: next_denied_recheck_tick(
                ctx.tick_counter,
                denial_count,
                pid_raw.cast_unsigned(),
            ),
            last_seen_tick: ctx.tick_counter,
        },
    );
    sample
}

fn apply_cold_probe<O: MacosProcOps>(
    ctx: &mut MacosProcCtx<'_>,
    pid_raw: i32,
    prior: PriorProcState,
    probe: MacosProcProbe,
    runq: &mut RunQueueAccum,
    ops: &mut O,
) -> Option<ProcessSample> {
    match probe {
        MacosProcProbe::Gone => None,
        MacosProcProbe::DeniedUnreadable => {
            if ctx.euid != 0 {
                let denial_count = prior.denial_count.saturating_add(1);
                ctx.proc_cache.insert(
                    pid_raw,
                    CachedMacosPid::DeniedUnreadable {
                        denial_count,
                        next_recheck_tick: next_denied_recheck_tick(
                            ctx.tick_counter,
                            denial_count,
                            pid_raw.cast_unsigned(),
                        ),
                        last_seen_tick: ctx.tick_counter,
                    },
                );
            }
            None
        }
        MacosProcProbe::Sample { raw, rusage } => {
            let pid = Pid::new(raw.pid)?;
            let ident = (raw.pid, raw.start_tvsec, raw.start_tvusec);
            let same_ident = prior.ident == Some(ident);
            let uuid_opt = rusage.map(|ru| ru.uuid);
            let proc_name = raw.name_cow();

            let (mut meta, refreshed_meta) = match prior.meta {
                Some(m)
                    if same_ident
                        && m.name.as_ref() == proc_name.as_ref()
                        && m.uuid == uuid_opt
                        && m.cwd_denied == raw.task_denied =>
                {
                    (m, false)
                }
                _ => (
                    ops.read_fresh_meta(pid_raw, proc_name.as_ref(), uuid_opt, raw.task_denied),
                    true,
                ),
            };

            if raw.task_denied && ctx.euid != 0 {
                return Some(cache_denied_bsd_only(
                    ctx,
                    pid_raw,
                    pid,
                    raw,
                    meta,
                    prior.denial_count,
                ));
            }

            let mut prev_cpu = if same_ident { prior.prev_cpu } else { None };
            let mut prev_io = if same_ident { prior.prev_io } else { None };
            let (cpu_pct, d_cpu_positive) =
                update_cpu_metric(&mut prev_cpu, raw.cpu_time_raw, ctx.now, ctx.timebase);
            let io_bytes_per_sec = update_io_metric(&mut prev_io, raw.io_bytes_total, ctx.now);
            runq.exact = runq.exact.saturating_add(raw.runnable_threads);

            let (mut cwd_dirty, mut next_cwd_refresh_tick) = if refreshed_meta || !same_ident {
                (
                    false,
                    ctx.tick_counter.saturating_add(ACTIVE_CWD_REFRESH_TICKS),
                )
            } else {
                (prior.cwd_dirty, prior.next_cwd_refresh_tick)
            };
            if !refreshed_meta {
                refresh_cwd_if_dirty(
                    ops,
                    pid_raw,
                    &mut meta,
                    &mut cwd_dirty,
                    &mut next_cwd_refresh_tick,
                    d_cpu_positive,
                    ctx.tick_counter,
                );
            }

            let sample = ProcessSample {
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
            };
            let entry = build_cold_cache_entry(
                &raw,
                rusage,
                prev_cpu,
                prev_io,
                meta,
                (cwd_dirty, next_cwd_refresh_tick),
                ctx.tick_counter,
            );
            ctx.proc_cache.insert(pid_raw, entry);
            Some(sample)
        }
    }
}

fn collect_macos_processes_with<O: MacosProcOps>(
    ctx: &mut MacosProcCtx<'_>,
    raw_pids: &[i32],
    ops: &mut O,
) -> (Vec<ProcessSample>, u32) {
    ctx.seen_pids.clear();
    let mut samples = Vec::with_capacity(raw_pids.len());
    let mut runq = RunQueueAccum::default();

    for &pid_raw in raw_pids {
        if pid_raw <= 0 {
            continue;
        }
        let prior = match try_cached_step(ctx, pid_raw, &mut runq, ops) {
            Some(CachedStepOutcome::AlreadySeen) => continue,
            Some(CachedStepOutcome::Handled(sample)) => {
                if let Some(s) = sample {
                    samples.push(s);
                }
                continue;
            }
            Some(CachedStepOutcome::NeedsCold) => {
                ctx.seen_pids.insert(pid_raw);
                ctx.proc_cache
                    .remove(&pid_raw)
                    .map_or_else(PriorProcState::default, PriorProcState::from_cached)
            }
            None => {
                if !ctx.seen_pids.insert(pid_raw) {
                    continue;
                }
                PriorProcState::default()
            }
        };

        let probe = ops.read_cold(pid_raw, ctx.euid);
        if let Some(sample) = apply_cold_probe(ctx, pid_raw, prior, probe, &mut runq, ops) {
            samples.push(sample);
        }
    }

    let tick_counter = ctx.tick_counter;
    ctx.proc_cache
        .retain(|_, entry| entry.last_seen_tick() == tick_counter);
    (samples, runq.total())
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

fn read_fresh_meta(
    pid_i32: i32,
    proc_name: &str,
    uuid_opt: Option<[u8; 16]>,
    task_denied: bool,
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

    CachedMacosProcMeta {
        name,
        cmdline,
        cwd,
        session_tag,
        uuid: uuid_opt,
        cwd_denied: task_denied,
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
        proc_cache: HashMap<i32, CachedMacosPid>,
        seen_pids: HashSet<i32>,
    }

    impl TestProcState {
        fn ctx(
            &mut self,
            tick_counter: u64,
            now: Instant,
            timebase: (u32, u32),
        ) -> MacosProcCtx<'_> {
            self.ctx_with(501, false, tick_counter, now, timebase)
        }

        fn ctx_with(
            &mut self,
            euid: u32,
            host_cpu_busy: bool,
            tick_counter: u64,
            now: Instant,
            timebase: (u32, u32),
        ) -> MacosProcCtx<'_> {
            MacosProcCtx {
                proc_cache: &mut self.proc_cache,
                seen_pids: &mut self.seen_pids,
                euid,
                timebase,
                tick_counter,
                host_cpu_busy,
                now,
            }
        }
    }

    struct FakeOps<FR, FQ, FB, FC, FD> {
        read_rusage: FR,
        read_runnable: FQ,
        read_bsd: FB,
        read_cold: FC,
        read_cwd: FD,
        meta_calls: u32,
    }

    impl<FR, FQ, FB, FC, FD> MacosProcOps for FakeOps<FR, FQ, FB, FC, FD>
    where
        FR: FnMut(i32) -> Option<MacosProcRusage>,
        FQ: FnMut(i32) -> Option<u32>,
        FB: FnMut(i32) -> Option<MacosProcBsdLite>,
        FC: FnMut(i32, u32) -> MacosProcProbe,
        FD: FnMut(i32) -> Option<String>,
    {
        fn read_rusage(&mut self, pid: i32) -> Option<MacosProcRusage> {
            (self.read_rusage)(pid)
        }

        fn read_runnable_threads(&mut self, pid: i32) -> Option<u32> {
            (self.read_runnable)(pid)
        }

        fn read_bsd_refresh(&mut self, pid: i32) -> Option<MacosProcBsdLite> {
            (self.read_bsd)(pid)
        }

        fn read_cold(&mut self, pid: i32, euid: u32) -> MacosProcProbe {
            (self.read_cold)(pid, euid)
        }

        fn read_cwd(&mut self, pid: i32) -> Option<String> {
            (self.read_cwd)(pid)
        }

        fn read_fresh_meta(
            &mut self,
            _pid: i32,
            proc_name: &str,
            uuid_opt: Option<[u8; 16]>,
            task_denied: bool,
        ) -> CachedMacosProcMeta {
            self.meta_calls = self.meta_calls.saturating_add(1);
            CachedMacosProcMeta {
                name: Arc::from(proc_name),
                cmdline: Arc::from(format!("{proc_name} --run")),
                cwd: if task_denied {
                    None
                } else {
                    Some(Arc::from("/work"))
                },
                session_tag: None,
                uuid: uuid_opt,
                cwd_denied: task_denied,
            }
        }
    }

    fn make_rusage(
        start_abstime: u64,
        exit_abstime: u64,
        uuid: [u8; 16],
        cpu_time_raw: u64,
        rss_bytes: u64,
        io_bytes_total: u64,
    ) -> MacosProcRusage {
        MacosProcRusage {
            start_abstime,
            exit_abstime,
            uuid,
            cpu_time_raw,
            rss_bytes,
            io_bytes_total,
        }
    }

    fn run_tick(
        st: &mut TestProcState,
        tick: u64,
        now: Instant,
        timebase: (u32, u32),
        pids: &[i32],
        ops: &mut impl MacosProcOps,
    ) -> (Vec<ProcessSample>, u32) {
        let mut ctx = st.ctx(tick, now, timebase);
        collect_macos_processes_with(&mut ctx, pids, ops)
    }

    #[test]
    fn duplicate_keys_and_transient_cpu_none_never_poison() {
        let mut st = TestProcState::default();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        let mut ops0 = FakeOps {
            read_rusage: |_| None,
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |_, _| MacosProcProbe::Sample {
                raw: MacosProcRaw::with_test_data(4242, "worker", Some(500_000_000)),
                rusage: None,
            },
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (samples0, _) = run_tick(&mut st, 1, t0, (1, 1), &[4242, 4242], &mut ops0);
        assert_eq!(samples0.len(), 1);
        assert_eq!(samples0.first().map(|s| s.cpu_pct), Some(NonNegF32::ZERO));

        let mut ops1 = FakeOps {
            read_rusage: |_| None,
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |_, _| MacosProcProbe::Sample {
                raw: MacosProcRaw::with_test_data(4242, "worker", None),
                rusage: None,
            },
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (samples1, _) = run_tick(&mut st, 2, t1, (1, 1), &[4242], &mut ops1);
        assert_eq!(samples1.first().map(|s| s.cpu_pct), Some(NonNegF32::ZERO));
        // Transient `cpu_time_raw == None` leaves `prev_cpu` untouched at 500_000_000 ns.
        let preserved = match st.proc_cache.get(&4242) {
            Some(CachedMacosPid::ColdOnly(c)) => c.prev_cpu.map(|(v, _)| v),
            _ => None,
        };
        assert_eq!(preserved, Some(500_000_000));
    }

    #[test]
    fn duplicate_pids_do_not_double_count_run_queue_or_emit_duplicate_pid() {
        let mut st = TestProcState::default();
        let now = Instant::now();
        let mut calls = 0_u32;
        let mut ops = FakeOps {
            read_rusage: |_| None,
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |pid, _| {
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
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };

        let (samples, run_queue_len) = run_tick(
            &mut st,
            1,
            now,
            (1, 1),
            &[4242, 4242, 4243, 0, -1],
            &mut ops,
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

        let mut cold_calls = 0_u32;
        let mut rusage_calls = 0_u32;
        let mut bsd_calls = 0_u32;
        let mut runq_calls = 0_u32;
        {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |pid, _| {
                    cold_calls += 1;
                    let mut raw = MacosProcRaw::with_test_data(pid as u32, "worker", Some(0));
                    raw.io_bytes_total = Some(1_000);
                    raw.runnable_threads = 2;
                    MacosProcProbe::Sample {
                        raw,
                        rusage: Some(make_rusage(999, 0, uuid, 0, 4_096, 1_000)),
                    }
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, rq) = run_tick(&mut st, 1, t0, (125, 3), &[100], &mut ops);
            assert_eq!((cold_calls, samples.len(), rq), (1, 1, 2));
        }

        // Tick 2 hits `proc_cache` warm path with zero cold probes and calls `read_runnable_threads` because CPU >= 5%.
        let mut ops = FakeOps {
            read_rusage: |_| {
                rusage_calls += 1;
                Some(make_rusage(999, 0, uuid, 24_000_000, 8_192, 5_000))
            },
            read_runnable: |_| {
                runq_calls += 1;
                Some(2)
            },
            read_bsd: |_| {
                bsd_calls += 1;
                None
            },
            read_cold: |_, _| {
                cold_calls += 1;
                MacosProcProbe::Gone
            },
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (samples, rq) = run_tick(&mut st, 2, t1, (125, 3), &[100], &mut ops);
        assert_eq!(
            (rusage_calls, runq_calls, bsd_calls, cold_calls),
            (1, 1, 0, 1)
        );
        assert_eq!(samples.len(), 1);
        let s = samples.first().expect("warm sample");
        assert!((s.cpu_pct.value() - 100.0).abs() < 0.2);
        assert_eq!(s.rss.as_u64(), 8_192);
        assert_eq!(s.io_bytes_per_sec, 4_000);
        assert_eq!(rq, 2);
    }

    fn seed_warm_pid_200(st: &mut TestProcState, t0: Instant, tick: u64, uuid: [u8; 16]) {
        let mut ops = FakeOps {
            read_rusage: |_| None,
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |_, _| MacosProcProbe::Sample {
                raw: MacosProcRaw::with_test_data(200, "app", Some(10)),
                rusage: Some(make_rusage(100, 0, uuid, 10, 1024, 0)),
            },
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let _ = run_tick(st, tick, t0, (125, 3), &[200], &mut ops);
    }

    fn cold_probe_warm_mismatch(
        st: &mut TestProcState,
        tick: u64,
        now: Instant,
        warm_ru: MacosProcRusage,
        cold_probe: &MacosProcProbe,
    ) -> (Vec<ProcessSample>, u32, u32) {
        let mut cold_hits = 0_u32;
        let mut ops = FakeOps {
            read_rusage: |_| Some(warm_ru),
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |_, _| {
                cold_hits += 1;
                cold_probe.clone()
            },
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (samples, _) = run_tick(st, tick, now, (125, 3), &[200], &mut ops);
        let meta_calls = ops.meta_calls;
        (samples, cold_hits, meta_calls)
    }

    #[test]
    fn pid_reuse_exec_uuid_change_and_exit_evict_warm_ident() {
        let mut st = TestProcState::default();
        let uuid_a = [1_u8; 16];
        let uuid_b = [2_u8; 16];
        let t0 = Instant::now();

        // Case 1: PID reuse (`start_abstime` mismatch).
        seed_warm_pid_200(&mut st, t0, 1, uuid_a);
        let mut reused = MacosProcRaw::with_test_data(200, "app", Some(20));
        reused.start_tvsec = 2000;
        let (_, cold_hits, meta_hits) = cold_probe_warm_mismatch(
            &mut st,
            2,
            t0 + Duration::from_secs(1),
            make_rusage(999, 0, uuid_a, 20, 2048, 0),
            &MacosProcProbe::Sample {
                raw: reused,
                rusage: Some(make_rusage(999, 0, uuid_b, 20, 2048, 0)),
            },
        );
        assert_eq!((cold_hits, meta_hits), (1, 1));
        assert!(matches!(
            st.proc_cache.get(&200),
            Some(CachedMacosPid::Warm(w)) if w.start_abstime == 999
        ));

        // Case 2: in-place `exec()` preserves CPU/IO deltas while refreshing metadata.
        seed_warm_pid_200(&mut st, t0, 3, uuid_a);
        let (samples, cold_exec, meta_exec) = cold_probe_warm_mismatch(
            &mut st,
            4,
            t0 + Duration::from_secs(1),
            make_rusage(100, 0, uuid_b, 24_000_010, 2048, 0),
            &MacosProcProbe::Sample {
                raw: MacosProcRaw::with_test_data(200, "app", Some(24_000_010)),
                rusage: Some(make_rusage(100, 0, uuid_b, 24_000_010, 2048, 0)),
            },
        );
        assert_eq!((cold_exec, meta_exec), (1, 1));
        assert!((samples.first().expect("exec sample").cpu_pct.value() - 100.0).abs() < 0.2);
        assert!(matches!(
            st.proc_cache.get(&200),
            Some(CachedMacosPid::Warm(w)) if w.uuid == uuid_b
        ));

        // Case 3: Exited process (`exit_abstime != 0`).
        seed_warm_pid_200(&mut st, t0, 5, uuid_a);
        let (samples, cold_exit, _) = cold_probe_warm_mismatch(
            &mut st,
            6,
            t0 + Duration::from_secs(3),
            make_rusage(100, 500, uuid_a, 30, 0, 0),
            &MacosProcProbe::Gone,
        );
        assert_eq!((samples.len(), cold_exit), (0, 1));
        assert!(!st.proc_cache.contains_key(&200));
    }

    fn seed_denied_300_301(st: &mut TestProcState, t0: Instant) {
        let mut unexpected_rusage = 0_u32;
        let mut unexpected_bsd = 0_u32;
        let mut cold_300 = 0_u32;
        let mut cold_301 = 0_u32;
        let mut ops = FakeOps {
            read_rusage: |_| {
                unexpected_rusage += 1;
                None
            },
            read_runnable: |_| None,
            read_bsd: |_| {
                unexpected_bsd += 1;
                None
            },
            read_cold: |pid, _| match pid {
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
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (samples, _) = run_tick(st, 1, t0, (125, 3), &[300, 301], &mut ops);
        assert_eq!(
            (
                samples.len(),
                unexpected_rusage,
                unexpected_bsd,
                cold_300,
                cold_301
            ),
            (1, 0, 0, 1, 1)
        );
    }

    fn assert_denied_300_301_initial_and_cached(st: &mut TestProcState, t0: Instant) {
        assert!(matches!(
            st.proc_cache.get(&300),
            Some(CachedMacosPid::DeniedUnreadable {
                denial_count: 1,
                next_recheck_tick: 3,
                ..
            })
        ));
        assert!(matches!(
            st.proc_cache.get(&301),
            Some(CachedMacosPid::DeniedBsdOnly {
                denial_count: 1,
                next_recheck_tick: 3,
                ..
            })
        ));

        let mut unexpected_cold = 0_u32;
        let mut ops = FakeOps {
            read_rusage: |_| None,
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |_, _| {
                unexpected_cold += 1;
                MacosProcProbe::Gone
            },
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (samples, _) = run_tick(
            st,
            2,
            t0 + Duration::from_secs(1),
            (125, 3),
            &[300, 301],
            &mut ops,
        );
        assert_eq!((samples.len(), unexpected_cold), (1, 0));
    }

    #[test]
    fn denied_pids_recheck_quickly_then_escalate_and_promote_when_readable() {
        let mut st = TestProcState::default();
        let uuid = [3_u8; 16];
        let t0 = Instant::now();
        seed_denied_300_301(&mut st, t0);
        assert_denied_300_301_initial_and_cached(&mut st, t0);

        // Tick 3: 300 escalates to 30-tick staggered window; 301 becomes readable and promotes to Warm.
        let mut cold_300 = 1_u32;
        let mut cold_301 = 1_u32;
        let meta_calls = {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |pid, _| match pid {
                    300 => {
                        cold_300 += 1;
                        MacosProcProbe::DeniedUnreadable
                    }
                    301 => {
                        cold_301 += 1;
                        let mut raw = MacosProcRaw::with_test_data(301, "daemon", Some(100));
                        raw.rss_bytes = 4_096;
                        MacosProcProbe::Sample {
                            raw,
                            rusage: Some(make_rusage(88, 0, uuid, 100, 4_096, 0)),
                        }
                    }
                    _ => MacosProcProbe::Gone,
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, _) = run_tick(
                &mut st,
                3,
                t0 + Duration::from_secs(2),
                (125, 3),
                &[300, 301],
                &mut ops,
            );
            let s = samples.first().expect("promoted daemon");
            assert_eq!((s.cwd.as_deref(), s.rss.as_u64()), (Some("/work"), 4_096));
            ops.meta_calls
        };
        assert_eq!((cold_300, cold_301, meta_calls), (2, 2, 1));
        let expected_escalated = staggered_tick(3, DENIED_RECHECK_TICKS, 300);
        assert!(matches!(
            st.proc_cache.get(&300),
            Some(CachedMacosPid::DeniedUnreadable {
                denial_count: 2,
                next_recheck_tick,
                ..
            }) if *next_recheck_tick == expected_escalated
        ));
        assert!(matches!(
            st.proc_cache.get(&301),
            Some(CachedMacosPid::Warm(_))
        ));

        // Disappearing PID 301 is evicted immediately when absent from raw_pids.
        {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |pid, _| {
                    if pid == 300 {
                        cold_300 += 1;
                    }
                    MacosProcProbe::DeniedUnreadable
                },
                read_cwd: |_| None,
                meta_calls: 0,
            };
            let _ = run_tick(
                &mut st,
                expected_escalated,
                t0 + Duration::from_secs(60),
                (125, 3),
                &[300],
                &mut ops,
            );
        }
        assert_eq!(cold_300, 3);
        assert!(!st.proc_cache.contains_key(&301));
    }

    #[test]
    fn root_euid_never_caches_denials_and_reprobes_every_tick() {
        let mut st = TestProcState::default();
        let t0 = Instant::now();
        let mut cold_300 = 0_u32;
        let mut cold_301 = 0_u32;
        for tick in [1_u64, 2_u64] {
            let mut ctx = st.ctx_with(0, false, tick, t0 + Duration::from_secs(tick - 1), (125, 3));
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |pid, euid| {
                    assert_eq!(euid, 0);
                    match pid {
                        300 => {
                            cold_300 += 1;
                            MacosProcProbe::DeniedUnreadable
                        }
                        301 => {
                            cold_301 += 1;
                            let mut raw = MacosProcRaw::with_test_data(301, "sys", None);
                            raw.task_denied = true;
                            MacosProcProbe::Sample { raw, rusage: None }
                        }
                        _ => MacosProcProbe::Gone,
                    }
                },
                read_cwd: |_| None,
                meta_calls: 0,
            };
            let (samples, _) = collect_macos_processes_with(&mut ctx, &[300, 301], &mut ops);
            assert_eq!(samples.len(), 1);
            assert!(!st.proc_cache.contains_key(&300));
            assert!(matches!(
                st.proc_cache.get(&301),
                Some(CachedMacosPid::ColdOnly(_))
            ));
        }
        assert_eq!((cold_300, cold_301), (2, 2));
    }

    #[test]
    fn staggered_bsd_refresh_updates_ppid_and_evicts_zombie() {
        let mut st = TestProcState::default();
        let uuid = [9_u8; 16];
        let t0 = Instant::now();

        {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Sample {
                    raw: MacosProcRaw::with_test_data(400, "child", Some(10)),
                    rusage: Some(make_rusage(55, 0, uuid, 10, 4096, 0)),
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let _ = run_tick(&mut st, 1, t0, (125, 3), &[400], &mut ops);
        }

        let due = staggered_tick(1, WARM_BSD_REFRESH_TICKS, 400);
        let (name_buf, name_len) =
            MacosProcRaw::with_test_data(400, "child", Some(20)).name_bytes();
        let mut cold_on_warm = 0_u32;
        {
            let mut ops = FakeOps {
                read_rusage: |_| Some(make_rusage(55, 0, uuid, 20, 4096, 0)),
                read_runnable: |_| None,
                read_bsd: |_| {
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
                read_cold: |_, _| {
                    cold_on_warm += 1;
                    MacosProcProbe::Gone
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, _) = run_tick(
                &mut st,
                due,
                t0 + Duration::from_secs(40),
                (125, 3),
                &[400],
                &mut ops,
            );
            assert_eq!(samples.first().map(|s| s.ppid), Some(1));
        }
        assert_eq!(cold_on_warm, 0);

        // Next refresh observes zombie and evicts warm ident via cold probe.
        let mut cold_after_zombie = 0_u32;
        {
            let mut ops = FakeOps {
                read_rusage: |_| Some(make_rusage(55, 0, uuid, 20, 4096, 0)),
                read_runnable: |_| None,
                read_bsd: |_| {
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
                read_cold: |_, _| {
                    cold_after_zombie += 1;
                    MacosProcProbe::Gone
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, _) = run_tick(
                &mut st,
                due + WARM_BSD_REFRESH_TICKS,
                t0 + Duration::from_secs(70),
                (125, 3),
                &[400],
                &mut ops,
            );
            assert_eq!(samples.len(), 0);
        }
        assert_eq!(cold_after_zombie, 1);
        assert!(!st.proc_cache.contains_key(&400));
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

        // Tick 5 (+4s < 4.85s): thermals still cached.
        let p4 = plan_power_and_thermals(
            t0 + Duration::from_secs(4),
            Some(t0),
            Some(t0 + Duration::from_secs(3)),
            IoReportPowerState::ActiveCpu,
        );
        assert!(!p4.refresh_thermals);
        assert!(!p4.need_smc_power);

        // Tick 6 (+5s >= 4.85s): thermals refresh again.
        let p5 = plan_power_and_thermals(
            t0 + Duration::from_secs(5),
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

    #[test]
    fn idle_to_busy_burst_conserves_cpu_and_io_integrals_every_tick() {
        let mut st = TestProcState::default();
        let uuid = [5_u8; 16];
        let pid = 502_i32;
        let t0 = Instant::now();
        let mut rusage_calls = 0_u32;

        // Tick 1 cold seed.
        {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| {
                    let mut raw = MacosProcRaw::with_test_data(502, "burst_svc", Some(100));
                    raw.rss_bytes = 8_192;
                    raw.io_bytes_total = Some(2_000);
                    MacosProcProbe::Sample {
                        raw,
                        rusage: Some(make_rusage(77, 0, uuid, 100, 8_192, 2_000)),
                    }
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, _) = run_tick(&mut st, 1, t0, (125, 3), &[pid], &mut ops);
            assert_eq!(samples.len(), 1);
        }

        // Ticks 2-3 dormant: polled every tick (zero idle staggering).
        for tick in [2_u64, 3_u64] {
            let mut ops = FakeOps {
                read_rusage: |_| {
                    rusage_calls += 1;
                    Some(make_rusage(77, 0, uuid, 100, 8_192, 2_000))
                },
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Gone,
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, _) = run_tick(
                &mut st,
                tick,
                t0 + Duration::from_secs(tick - 1),
                (125, 3),
                &[pid],
                &mut ops,
            );
            let s = samples.first().expect("idle sample");
            assert_eq!(s.cpu_pct, NonNegF32::ZERO);
            assert_eq!(s.io_bytes_per_sec, 0);
        }
        assert_eq!(rusage_calls, 2);

        // Ticks 4-6 busy burst: 1.0 core-s (24_000_000 ticks at 125/3 ns) and +3_000 B I/O per tick.
        let mut cpu_sum = 0.0_f64;
        for step in 1_u64..=3 {
            let tick = 3 + step;
            let cpu_raw = 100 + step * 24_000_000;
            let io_raw = 2_000 + step * 3_000;
            let mut ops = FakeOps {
                read_rusage: |_| {
                    rusage_calls += 1;
                    Some(make_rusage(77, 0, uuid, cpu_raw, 16_384, io_raw))
                },
                read_runnable: |_| Some(1),
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Gone,
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (samples, rq) = run_tick(
                &mut st,
                tick,
                t0 + Duration::from_secs(tick - 1),
                (125, 3),
                &[pid],
                &mut ops,
            );
            let s = samples.first().expect("burst sample");
            assert!((s.cpu_pct.value() - 100.0).abs() < 0.2);
            assert_eq!((s.io_bytes_per_sec, s.rss.as_u64(), rq), (3_000, 16_384, 1));
            cpu_sum += f64::from(s.cpu_pct.value());
        }
        assert_eq!(rusage_calls, 5);
        assert!((cpu_sum / 3.0 - 100.0).abs() < 0.2);

        // Tick 7 disappearance evicts proc_cache cleanly.
        let mut ops = FakeOps {
            read_rusage: |_| None,
            read_runnable: |_| None,
            read_bsd: |_| None,
            read_cold: |_, _| MacosProcProbe::Gone,
            read_cwd: |_| None,
            meta_calls: 0,
        };
        let (samples, _) = run_tick(
            &mut st,
            7,
            t0 + Duration::from_secs(6),
            (125, 3),
            &[],
            &mut ops,
        );
        assert_eq!(samples.len(), 0);
        assert!(!st.proc_cache.contains_key(&pid));
    }

    #[test]
    fn run_queue_escalates_for_busy_pids_and_busy_hosts() {
        let mut st = TestProcState::default();
        let uuid = [11_u8; 16];
        let t0 = Instant::now();

        // Seed PID 600.
        {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Sample {
                    raw: MacosProcRaw::with_test_data(600, "light", Some(0)),
                    rusage: Some(make_rusage(12, 0, uuid, 0, 4_096, 0)),
                },
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let _ = run_tick(&mut st, 1, t0, (125, 3), &[600], &mut ops);
        }

        // Light CPU (1% < 5%) on quiet host skips read_runnable_threads and contributes fractionally.
        let mut runq_calls = 0_u32;
        {
            let mut ops = FakeOps {
                read_rusage: |_| Some(make_rusage(12, 0, uuid, 240_000, 4_096, 0)),
                read_runnable: |_| {
                    runq_calls += 1;
                    Some(3)
                },
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Gone,
                read_cwd: |_| Some(String::from("/work")),
                meta_calls: 0,
            };
            let (_, rq) = run_tick(
                &mut st,
                2,
                t0 + Duration::from_secs(1),
                (125, 3),
                &[600],
                &mut ops,
            );
            assert_eq!((runq_calls, rq), (0, 0));
        }

        // Same 1% delta under host_cpu_busy = true escalates to read_runnable_threads.
        let mut ctx = st.ctx_with(501, true, 3, t0 + Duration::from_secs(2), (125, 3));
        let mut ops = FakeOps {
            read_rusage: |_| Some(make_rusage(12, 0, uuid, 480_000, 4_096, 0)),
            read_runnable: |_| {
                runq_calls += 1;
                Some(3)
            },
            read_bsd: |_| None,
            read_cold: |_, _| MacosProcProbe::Gone,
            read_cwd: |_| Some(String::from("/work")),
            meta_calls: 0,
        };
        let (_, rq) = collect_macos_processes_with(&mut ctx, &[600], &mut ops);
        assert_eq!((runq_calls, rq), (1, 3));
    }

    #[test]
    fn cwd_dirty_skips_dormant_reads_and_refreshes_on_wake() {
        let mut st = TestProcState::default();
        let uuid = [13_u8; 16];
        let t0 = Instant::now();
        let mut cwd_calls = 0_u32;

        {
            let mut ops = FakeOps {
                read_rusage: |_| None,
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Sample {
                    raw: MacosProcRaw::with_test_data(700, "shell", Some(100)),
                    rusage: Some(make_rusage(44, 0, uuid, 100, 4_096, 0)),
                },
                read_cwd: |_| {
                    cwd_calls += 1;
                    Some(String::from("/next"))
                },
                meta_calls: 0,
            };
            let _ = run_tick(&mut st, 1, t0, (125, 3), &[700], &mut ops);
        }

        // Dormant past ACTIVE_CWD_REFRESH_TICKS (tick 6 >= 1 + 5): read_cwd must stay 0.
        for tick in 2_u64..=7 {
            let mut ops = FakeOps {
                read_rusage: |_| Some(make_rusage(44, 0, uuid, 100, 4_096, 0)),
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Gone,
                read_cwd: |_| {
                    cwd_calls += 1;
                    Some(String::from("/next"))
                },
                meta_calls: 0,
            };
            let _ = run_tick(
                &mut st,
                tick,
                t0 + Duration::from_secs(tick - 1),
                (125, 3),
                &[700],
                &mut ops,
            );
        }
        assert_eq!(cwd_calls, 0);

        // First wake tick (d_cpu > 0) refreshes CWD immediately; next active tick waits 5 ticks.
        for (tick, cpu_raw, expected_calls, expected_cwd) in [
            (8_u64, 200_u64, 1_u32, "/next"),
            (9_u64, 300_u64, 1_u32, "/next"),
            (13_u64, 400_u64, 2_u32, "/after"),
        ] {
            let mut ops = FakeOps {
                read_rusage: |_| Some(make_rusage(44, 0, uuid, cpu_raw, 4_096, 0)),
                read_runnable: |_| None,
                read_bsd: |_| None,
                read_cold: |_, _| MacosProcProbe::Gone,
                read_cwd: |_| {
                    cwd_calls += 1;
                    Some(String::from(expected_cwd))
                },
                meta_calls: 0,
            };
            let (samples, _) = run_tick(
                &mut st,
                tick,
                t0 + Duration::from_secs(tick - 1),
                (125, 3),
                &[700],
                &mut ops,
            );
            assert_eq!(cwd_calls, expected_calls);
            assert_eq!(
                samples.first().and_then(|s| s.cwd.as_deref()),
                Some(expected_cwd)
            );
        }
    }
}
