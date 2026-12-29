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
    MacosGpuRaw, MacosProcRaw, SmcSampler,
};
use crate::parsers::{
    CpuStatRaw, CpuTicks, NetIfaceRaw, compute_macos_memory_breakdown,
    compute_macos_memory_pressure, macos_storage_busy_pct, resolve_macos_cpu_power_w,
    usable_ioreport_cpu_power_w,
};

#[derive(Debug, Clone)]
struct CachedMacosProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    cwd: Option<Arc<str>>,
    session_tag: Option<Arc<str>>,
    cwd_denied: bool,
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
    page_size_resolved: bool,
    ioreport: LazyProbe<IoReportSampler>,
    hid_temps: LazyProbe<HidTempSampler>,
    smc: LazyProbe<SmcSampler>,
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
    prev_proc_cpu: HashMap<ProcKey, (u64, Instant)>,
    prev_proc_io: HashMap<ProcKey, (u64, Instant)>,
    proc_meta: HashMap<ProcKey, CachedMacosProcMeta>,
    denied_pids: HashSet<i32>,
    procargs_scratch: Vec<u8>,
    last_cpu_power_outcome: crate::MacosPowerOutcome,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<MacosCollector>();
};

impl MacosCollector {
    fn collect_network(&mut self, start: Instant) -> NetworkMetrics {
        let net_raw = macos_sys::read_net_ifaces();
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
            prev_proc_cpu: HashMap::with_capacity(256),
            prev_proc_io: HashMap::with_capacity(256),
            proc_meta: HashMap::with_capacity(256),
            denied_pids: HashSet::with_capacity(256),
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
        let power_raw = self
            .ioreport
            .get_mut_or_init(IoReportSampler::try_new)
            .map_or_default(|sampler| sampler.sample_watts(now));

        let mut temps = macos_sys::MacosTempsRaw::default();
        let mut smc_cpu_power = None;
        let fan_rpm = if let Some(smc) = self.smc.get_mut_or_init(SmcSampler::try_new) {
            temps.cpu_celsius = smc.read_cpu_temp_c();
            if let Some((avg_gpu, max_gpu)) = smc.read_gpu_temp_c() {
                temps.gpu_celsius = Some(avg_gpu);
                temps.gpu_junction = Some(max_gpu);
            }
            if !power_raw.priming
                && usable_ioreport_cpu_power_w(power_raw.cpu_w, power_raw.cpu_alive).is_none()
            {
                smc_cpu_power = smc.read_cpu_power_w();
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

        let raw_gpus = macos_sys::read_gpu_accelerators();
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

        let network = self.collect_network(start);

        let mut proc_ctx = MacosProcCtx {
            prev_cpu: &mut self.prev_proc_cpu,
            prev_io: &mut self.prev_proc_io,
            meta_cache: &mut self.proc_meta,
            denied_pids: &mut self.denied_pids,
            procargs_scratch: &mut self.procargs_scratch,
            euid: self.euid,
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

struct MacosProcCtx<'a> {
    prev_cpu: &'a mut HashMap<ProcKey, (u64, Instant)>,
    prev_io: &'a mut HashMap<ProcKey, (u64, Instant)>,
    meta_cache: &'a mut HashMap<ProcKey, CachedMacosProcMeta>,
    denied_pids: &'a mut HashSet<i32>,
    procargs_scratch: &'a mut Vec<u8>,
    euid: u32,
    timebase: (u32, u32),
    tick_counter: u64,
    now: Instant,
}

fn collect_macos_processes(ctx: &mut MacosProcCtx<'_>) -> (Vec<ProcessSample>, u32) {
    let raw_pids = macos_sys::list_all_pids();
    collect_macos_processes_with(ctx, &raw_pids, macos_sys::read_proc_sample)
}

fn collect_macos_processes_with<F>(
    ctx: &mut MacosProcCtx<'_>,
    raw_pids: &[i32],
    mut read_proc: F,
) -> (Vec<ProcessSample>, u32)
where
    F: FnMut(i32, bool, u32) -> Option<MacosProcRaw>,
{
    let mut seen_pids = HashSet::with_capacity(raw_pids.len());
    let mut live_keys = HashSet::with_capacity(raw_pids.len());
    let mut next_denied = HashSet::with_capacity(ctx.denied_pids.len().max(64));
    let mut samples = Vec::with_capacity(raw_pids.len());
    let mut run_queue_len = 0_u32;

    for &pid_raw in raw_pids {
        if pid_raw <= 0 || !seen_pids.insert(pid_raw) {
            continue;
        }
        let skip_privileged = ctx.denied_pids.contains(&pid_raw);
        let Some(raw) = read_proc(pid_raw, skip_privileged, ctx.euid) else {
            continue;
        };
        if raw.task_denied {
            let _ = next_denied.insert(pid_raw);
        }
        if let Some(sample) = build_proc_sample(ctx, pid_raw, &raw, &mut live_keys) {
            run_queue_len = run_queue_len.saturating_add(raw.runnable_threads);
            samples.push(sample);
        }
    }

    *ctx.denied_pids = next_denied;
    ctx.prev_cpu.retain(|k, _| live_keys.contains(k));
    ctx.prev_io.retain(|k, _| live_keys.contains(k));
    ctx.meta_cache.retain(|k, _| live_keys.contains(k));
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
    live_keys: &mut HashSet<ProcKey>,
) -> Option<ProcessSample> {
    let pid = Pid::new(raw.pid)?;
    let key: ProcKey = (raw.pid, raw.start_tvsec, raw.start_tvusec);
    if !live_keys.insert(key) {
        return None;
    }

    let cpu_pct = match raw.cpu_time_raw {
        Some(cur_raw) => match ctx.prev_cpu.insert(key, (cur_raw, ctx.now)) {
            Some((prev_raw, prev_at)) => {
                compute_mach_cpu_pct(prev_raw, cur_raw, prev_at, ctx.now, ctx.timebase)
            }
            None => NonNegF32::ZERO,
        },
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

    let proc_name = raw.name_cow();
    let meta = get_or_refresh_meta(
        ctx.meta_cache,
        key,
        pid_i32,
        proc_name.as_ref(),
        raw.task_denied,
        ctx.tick_counter,
        ctx.procargs_scratch,
    );

    Some(ProcessSample {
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
    })
}

fn get_or_refresh_meta<'a>(
    cache: &'a mut HashMap<ProcKey, CachedMacosProcMeta>,
    key: ProcKey,
    pid_i32: i32,
    proc_name: &str,
    task_denied: bool,
    tick_counter: u64,
    procargs_scratch: &mut Vec<u8>,
) -> &'a mut CachedMacosProcMeta {
    match cache.entry(key) {
        Entry::Occupied(occupied) => {
            let entry = occupied.into_mut();
            if entry.name.as_ref() != proc_name {
                *entry = read_fresh_meta(
                    pid_i32,
                    proc_name,
                    task_denied,
                    tick_counter,
                    procargs_scratch,
                );
                return entry;
            }
            if !entry.cwd_denied
                && tick_counter.saturating_sub(entry.last_refresh_tick) >= 2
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
            task_denied,
            tick_counter,
            procargs_scratch,
        )),
    }
}

fn read_fresh_meta(
    pid_i32: i32,
    proc_name: &str,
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

    #[test]
    fn duplicate_keys_and_transient_cpu_none_never_poison() {
        let mut prev_cpu = HashMap::new();
        let mut prev_io = HashMap::new();
        let mut meta_cache = HashMap::new();
        let mut denied_pids = HashSet::new();
        let mut scratch = Vec::new();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        let existing = CachedMacosProcMeta {
            name: Arc::from("worker"),
            cmdline: Arc::from("worker --run"),
            cwd: None,
            session_tag: None,
            cwd_denied: true,
            last_refresh_tick: 1,
        };
        let key = (4242_u32, 1000_u64, 0_u64);
        meta_cache.insert(key, existing);

        let mut ctx0 = MacosProcCtx {
            prev_cpu: &mut prev_cpu,
            prev_io: &mut prev_io,
            meta_cache: &mut meta_cache,
            denied_pids: &mut denied_pids,
            procargs_scratch: &mut scratch,
            euid: 501,
            timebase: (1, 1),
            tick_counter: 1,
            now: t0,
        };
        let mut live0 = HashSet::new();
        let raw_ok = MacosProcRaw::with_test_data(4242, "worker", Some(500_000_000));
        let s0 = build_proc_sample(&mut ctx0, 4242, &raw_ok, &mut live0).expect("first sample");
        assert_eq!(s0.cpu_pct, NonNegF32::ZERO);
        // Duplicate PID in the same tick buffer is skipped cleanly.
        assert!(build_proc_sample(&mut ctx0, 4242, &raw_ok, &mut live0).is_none());

        let mut ctx1 = MacosProcCtx {
            prev_cpu: &mut prev_cpu,
            prev_io: &mut prev_io,
            meta_cache: &mut meta_cache,
            denied_pids: &mut denied_pids,
            procargs_scratch: &mut scratch,
            euid: 501,
            timebase: (1, 1),
            tick_counter: 2,
            now: t1,
        };
        let mut live1 = HashSet::new();
        let raw_err = MacosProcRaw::with_test_data(4242, "worker", None);
        let s_err =
            build_proc_sample(&mut ctx1, 4242, &raw_err, &mut live1).expect("transient none");
        assert_eq!(s_err.cpu_pct, NonNegF32::ZERO);
        // Transient `cpu_time_raw == None` leaves `prev_cpu` untouched at 500_000_000 ns.
        assert_eq!(prev_cpu.get(&key).map(|&(v, _)| v), Some(500_000_000));
    }

    #[test]
    fn duplicate_pids_do_not_double_count_run_queue_or_emit_duplicate_pid() {
        let mut prev_cpu = HashMap::new();
        let mut prev_io = HashMap::new();
        let mut meta_cache = HashMap::new();
        let mut denied_pids = HashSet::new();
        let mut scratch = Vec::new();
        let now = Instant::now();

        for tvsec in [1000_u64, 2000_u64] {
            meta_cache.insert(
                (4242_u32, tvsec, 0_u64),
                CachedMacosProcMeta {
                    name: Arc::from("worker"),
                    cmdline: Arc::from("worker --run"),
                    cwd: None,
                    session_tag: None,
                    cwd_denied: true,
                    last_refresh_tick: 1,
                },
            );
        }

        let mut ctx = MacosProcCtx {
            prev_cpu: &mut prev_cpu,
            prev_io: &mut prev_io,
            meta_cache: &mut meta_cache,
            denied_pids: &mut denied_pids,
            procargs_scratch: &mut scratch,
            euid: 501,
            timebase: (1, 1),
            tick_counter: 1,
            now,
        };

        let mut calls = 0_u32;
        let (samples, run_queue_len) =
            collect_macos_processes_with(&mut ctx, &[4242, 4242, 4243, 0, -1], |pid, _, _| {
                calls = calls.saturating_add(1);
                if pid == 4243 {
                    let mut rejected = MacosProcRaw::with_test_data(0, "invalid", Some(100));
                    rejected.runnable_threads = 5;
                    return Some(rejected);
                }
                let mut raw =
                    MacosProcRaw::with_test_data(u32::try_from(pid).ok()?, "worker", Some(100));
                raw.start_tvsec = u64::from(calls) * 1000;
                raw.runnable_threads = 3;
                Some(raw)
            });

        assert_eq!(calls, 2);
        assert_eq!(samples.len(), 1);
        assert_eq!(run_queue_len, 3);
    }
}
