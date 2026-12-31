//! Windows native telemetry collector (`Win32`, `NT`, `PDH`, `IP Helper`, `DXGI`, `NVML`, `PresentMon` v2).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::types::{
    Bytes, Celsius, CpuMetrics, FrameMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, NonNegF32, Percent, Pid, ProcessSample, StorageMetrics, SystemSnapshot, Watts,
};
use nvml_wrapper::bitmasks::device::ThrottleReasons;
use nvml_wrapper::enum_wrappers::device::{DriverModel, TemperatureSensor};
use nvml_wrapper::enums::device::UsedGpuMemory;

use crate::parsers::{
    WindowsCpuSample, WindowsDxgiAdapterInfo, WindowsNvmlGpuInfo, compute_windows_cpu_deltas,
    compute_windows_memory_breakdown, is_windows_shell_or_system_overlay_exe, merge_windows_gpus,
    merge_windows_process_vram,
};
use crate::windows_sys::{
    self, CmdlineQuality, PdhSampler, PinnedNvml, PresentMonPollOutcome, PresentMonSampler,
    WindowsNetIfaceRaw, WindowsPdhSample, WindowsProcMetaOutcome, WindowsProcSnapshotRaw,
};
pub use crate::windows_sys::{
    ConsoleShutdownGuard, install_console_shutdown_handler, prevent_stdio_handle_inheritance,
};

const NVIDIA_PCI_VENDOR_ID: u32 = 0x10DE;
const PDH_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const PDH_MAX_CONSECUTIVE_FAILURES: u8 = 3;
const DXGI_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const DXGI_UNSEEN_LUID_COOLDOWN: Duration = Duration::from_secs(5);
const META_COMPLETE_REFRESH_TICKS: u64 = 30;
const META_INCOMPLETE_RETRY_TICKS: u64 = 10;
const DENIED_META_RETRY_TICKS: u64 = 30;

type ProcKey = (u32, u64);

#[derive(Debug, Clone)]
struct ResolvedProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    cwd: Option<Arc<str>>,
    session_tag: Option<Arc<str>>,
}

#[derive(Debug, Clone)]
struct CachedWindowsProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    cmdline_quality: CmdlineQuality,
    cwd: Option<Arc<str>>,
    cwd_confirmed: bool,
    session_tag: Option<Arc<str>>,
    env_confirmed: bool,
    last_refresh_tick: u64,
}

impl CachedWindowsProcMeta {
    const fn is_complete(&self) -> bool {
        matches!(self.cmdline_quality, CmdlineQuality::ExactArgs)
            && self.cwd_confirmed
            && self.env_confirmed
    }
}

#[derive(Debug, Clone, Copy)]
struct PrevProcCounters {
    cpu_100ns: u64,
    io_bytes: u64,
    sampled_at: Instant,
}

#[derive(Debug)]
struct PdhState {
    sampler: Option<PdhSampler>,
    next_retry: Option<Instant>,
    consecutive_failures: u8,
}

impl PdhState {
    const fn new() -> Self {
        Self {
            sampler: None,
            next_retry: None,
            consecutive_failures: 0,
        }
    }

    fn sample(&mut self, now: Instant) -> WindowsPdhSample {
        if self.sampler.is_none() && self.next_retry.is_none_or(|t| now >= t) {
            if let Some(pdh) = PdhSampler::try_new() {
                self.sampler = Some(pdh);
                self.next_retry = None;
                self.consecutive_failures = 0;
            } else {
                self.next_retry = Some(now + PDH_RETRY_INTERVAL);
            }
        }
        let Some(pdh) = self.sampler.as_mut() else {
            return WindowsPdhSample::default();
        };
        if let Some(sample) = pdh.sample() {
            self.consecutive_failures = 0;
            sample
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            if self.consecutive_failures >= PDH_MAX_CONSECUTIVE_FAILURES {
                self.sampler = None;
                self.consecutive_failures = 0;
                self.next_retry = Some(now + PDH_RETRY_INTERVAL);
            }
            WindowsPdhSample::default()
        }
    }
}

#[derive(Debug)]
struct PresentMonState {
    sampler: Option<PresentMonSampler>,
    quarantined_exited: Option<Arc<AtomicBool>>,
    next_retry: Option<Instant>,
    backoff_step: u32,
    last_outcome: crate::PresentMonOutcome,
}

impl PresentMonState {
    const fn new() -> Self {
        Self {
            sampler: None,
            quarantined_exited: None,
            next_retry: None,
            backoff_step: 0,
            last_outcome: crate::PresentMonOutcome::IdleNoTarget,
        }
    }

    fn schedule_retry(&mut self, now: Instant) {
        let secs = match self.backoff_step {
            0 => 5,
            1 => 15,
            2 => 30,
            _ => 60,
        };
        self.backoff_step = self.backoff_step.saturating_add(1).min(3);
        self.next_retry = Some(now + Duration::from_secs(secs));
    }

    fn clear_target(&mut self) {
        if let Some(pm) = self.sampler.as_mut() {
            pm.clear_target();
        }
        if self.last_outcome != crate::PresentMonOutcome::Unavailable
            && self.last_outcome != crate::PresentMonOutcome::SessionBroken
        {
            self.last_outcome = crate::PresentMonOutcome::IdleNoTarget;
        }
    }

    fn sample_target(
        &mut self,
        now: Instant,
        pid: u32,
        creation_100ns: u64,
        exe_name: &str,
    ) -> Option<FrameMetrics> {
        if let Some(ref exited) = self.quarantined_exited {
            if !exited.load(Ordering::Acquire) {
                // Keep a hung native worker quarantined until it exits so retries never accumulate
                // threads, preserving whether the failure was initial unavailability or a broken session.
                return None;
            }
            self.quarantined_exited = None;
        }

        if self.sampler.is_none() {
            if self.next_retry.is_some_and(|t| now < t) {
                return None;
            }
            if let Some(pm) = PresentMonSampler::try_spawn() {
                self.sampler = Some(pm);
                self.next_retry = None;
            } else {
                self.last_outcome = crate::PresentMonOutcome::Unavailable;
                self.schedule_retry(now);
                return None;
            }
        }

        let outcome = self.sampler.as_mut()?.sample(pid, creation_100ns, exe_name);
        match outcome {
            PresentMonPollOutcome::Sample(fm) => {
                self.backoff_step = 0;
                self.last_outcome = crate::PresentMonOutcome::ActiveSample;
                Some(fm)
            }
            PresentMonPollOutcome::NoData => {
                self.last_outcome = crate::PresentMonOutcome::RunningNoData;
                None
            }
            PresentMonPollOutcome::Unavailable(exited) => {
                self.sampler = None;
                self.last_outcome = crate::PresentMonOutcome::Unavailable;
                if !exited.load(Ordering::Acquire) {
                    self.quarantined_exited = Some(exited);
                }
                self.schedule_retry(now);
                None
            }
            PresentMonPollOutcome::SessionBroken(exited) => {
                self.sampler = None;
                self.last_outcome = crate::PresentMonOutcome::SessionBroken;
                if !exited.load(Ordering::Acquire) {
                    self.quarantined_exited = Some(exited);
                }
                self.schedule_retry(now);
                None
            }
        }
    }
}

/// Native Windows [`Collector`] backed by Win32/NT, PDH, IP Helper, DXGI, NVML, and `PresentMon` v2.
pub struct WindowsCollector {
    host: HostInfo,
    nvml: Option<PinnedNvml>,
    pdh: PdhState,
    presentmon: PresentMonState,
    dxgi_adapters: Vec<WindowsDxgiAdapterInfo>,
    dxgi_next_refresh: Option<Instant>,
    dxgi_unseen_retry_at: Option<Instant>,
    last_pdh_ft_100ns: u64,
    last_nvml_ft_100ns: u64,
    prev_cpu: Option<WindowsCpuSample>,
    prev_net: HashMap<u64, WindowsNetIfaceRaw>,
    prev_net_at: Option<Instant>,
    network_tracker: baro_core::network::NetworkTracker,
    prev_procs: HashMap<ProcKey, PrevProcCounters>,
    proc_meta: HashMap<ProcKey, CachedWindowsProcMeta>,
    denied_meta: HashMap<ProcKey, u64>,
    proc_scratch: Vec<u64>,
    tick_seq: u64,
}

impl std::fmt::Debug for WindowsCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsCollector")
            .field("host", &self.host)
            .field("has_nvml", &self.nvml.is_some())
            .field("has_pdh", &self.pdh.sampler.is_some())
            .field("has_presentmon", &self.presentmon.sampler.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for WindowsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsCollector {
    /// Initializes host metadata and optional trusted NVML binding; PDH and `PresentMon` initialize lazily on first tick.
    #[must_use]
    pub fn new() -> Self {
        let host = read_host_info();
        let nvml = windows_sys::open_trusted_nvml();

        Self {
            host,
            nvml,
            pdh: PdhState::new(),
            presentmon: PresentMonState::new(),
            dxgi_adapters: Vec::new(),
            dxgi_next_refresh: None,
            dxgi_unseen_retry_at: None,
            last_pdh_ft_100ns: 0,
            last_nvml_ft_100ns: 0,
            prev_cpu: None,
            prev_net: HashMap::new(),
            prev_net_at: None,
            network_tracker: baro_core::network::NetworkTracker::default(),
            prev_procs: HashMap::new(),
            proc_meta: HashMap::new(),
            denied_meta: HashMap::new(),
            proc_scratch: Vec::new(),
            tick_seq: 0,
        }
    }

    fn refresh_dxgi_if_needed(&mut self, now: Instant, pdh: &WindowsPdhSample) {
        let unseen_luid = pdh
            .gpu_busy_by_luid
            .keys()
            .chain(pdh.gpu_adapter_vram_by_luid.keys())
            .any(|luid| !self.dxgi_adapters.iter().any(|a| a.luid == *luid));
        let stale = self.dxgi_next_refresh.is_none_or(|t| now >= t);
        let unseen_allowed = unseen_luid && self.dxgi_unseen_retry_at.is_none_or(|t| now >= t);

        if stale || unseen_allowed {
            if let Some(adapters) = windows_sys::read_dxgi_adapters() {
                self.dxgi_adapters = adapters;
            }
            // Advance retry deadline on both success and failure so a failing DXGI driver is never hammered every tick.
            self.dxgi_next_refresh = Some(now + DXGI_REFRESH_INTERVAL);
            if unseen_luid {
                self.dxgi_unseen_retry_at = Some(now + DXGI_UNSEEN_LUID_COOLDOWN);
            } else {
                self.dxgi_unseen_retry_at = None;
            }
        }
    }

    fn read_nvml_snapshot(
        &mut self,
        now: Instant,
        pdh: &WindowsPdhSample,
    ) -> (u64, Vec<WindowsNvmlGpuInfo>, Vec<HashMap<u32, u64>>) {
        self.refresh_dxgi_if_needed(now, pdh);
        let nvml_pre_ft = windows_sys::current_filetime_100ns();
        let (nvml_infos, nvml_procs_raw) = self
            .nvml
            .as_ref()
            .map_or_else(|| (Vec::new(), Vec::new()), |n| read_nvml_devices(n.get()));
        (nvml_pre_ft, nvml_infos, nvml_procs_raw)
    }

    fn merge_gpus_and_vram(
        &mut self,
        pdh: &WindowsPdhSample,
        nvml_pre_ft: u64,
        post_proc_ft: u64,
        nvml_infos: &[WindowsNvmlGpuInfo],
        nvml_procs_raw: Vec<HashMap<u32, u64>>,
        creation_by_pid: &HashMap<u32, u64>,
    ) -> (Vec<GpuMetrics>, HashMap<u32, u64>) {
        let (gpus, verified_luids) = merge_windows_gpus(
            &self.dxgi_adapters,
            nvml_infos,
            &pdh.gpu_busy_by_luid,
            &pdh.gpu_adapter_vram_by_luid,
        );

        // Require `ct > 0` (rejecting the zero decode sentinel) and either:
        // 1. Clock-jump-immune continuity: `(pid, ct)` was already observed alive before collection
        //    in `self.prev_procs` and is still alive in `creation_by_pid`, OR
        // 2. Strictly older creation (`ct < cutoff`) when wall clock stayed monotonic across collection.
        let pdh_clock_ok = pdh.collected_ft_100ns > 0
            && post_proc_ft >= pdh.collected_ft_100ns
            && pdh.collected_ft_100ns >= self.last_pdh_ft_100ns;
        let nvml_clock_ok = nvml_pre_ft > 0
            && post_proc_ft >= nvml_pre_ft
            && nvml_pre_ft >= self.last_nvml_ft_100ns;
        if pdh.collected_ft_100ns > 0 {
            self.last_pdh_ft_100ns = pdh.collected_ft_100ns;
        }
        if nvml_pre_ft > 0 {
            self.last_nvml_ft_100ns = nvml_pre_ft;
        }

        let is_valid_gen = |pid: u32, cutoff: u64, clock_ok: bool| -> bool {
            creation_by_pid.get(&pid).is_some_and(|&ct| {
                ct > 0 && (self.prev_procs.contains_key(&(pid, ct)) || (clock_ok && ct < cutoff))
            })
        };

        let filtered_pdh: HashMap<(u32, u64), u64> = pdh
            .gpu_vram_by_pid_luid
            .iter()
            .filter(|&(&(pid, _), _)| is_valid_gen(pid, pdh.collected_ft_100ns, pdh_clock_ok))
            .map(|(&k, &v)| (k, v))
            .collect();

        let filtered_nvml: Vec<(Option<u64>, HashMap<u32, u64>)> = verified_luids
            .into_iter()
            .zip(nvml_procs_raw)
            .map(|(luid, procs)| {
                let valid: HashMap<u32, u64> = procs
                    .into_iter()
                    .filter(|&(pid, _)| is_valid_gen(pid, nvml_pre_ft, nvml_clock_ok))
                    .collect();
                (luid, valid)
            })
            .collect();

        let proc_vram = merge_windows_process_vram(&filtered_pdh, &filtered_nvml);
        (gpus, proc_vram)
    }

    fn collect_frame_metrics(
        &mut self,
        now: Instant,
        raw_procs: &[WindowsProcSnapshotRaw],
    ) -> Option<FrameMetrics> {
        let Some((fg_pid, fg_creation)) = windows_sys::foreground_window_pid_and_creation() else {
            self.presentmon.clear_target();
            return None;
        };
        let Some(target) = raw_procs
            .iter()
            .find(|p| p.pid == fg_pid && p.creation_100ns == fg_creation)
        else {
            self.presentmon.clear_target();
            return None;
        };
        if is_windows_shell_or_system_overlay_exe(&target.exe_name) {
            self.presentmon.clear_target();
            return None;
        }
        self.presentmon
            .sample_target(now, fg_pid, fg_creation, &target.exe_name)
    }

    fn collect_network(&mut self) -> NetworkMetrics {
        let Some(ifaces) = windows_sys::read_net_ifaces() else {
            // Preserve raw counter baseline; an evidence gap must break confirmation.
            self.network_tracker = baro_core::network::NetworkTracker::default();
            return NetworkMetrics {
                recv_bytes_per_sec: 0,
                send_bytes_per_sec: 0,
                drops_per_sec: 0,
                errs_per_sec: 0,
                evidence: None,
            };
        };
        let sampled_at = Instant::now();
        let dt_secs = self.prev_net_at.map_or(0.0, |prev| {
            sampled_at.saturating_duration_since(prev).as_secs_f64()
        });

        let mut recv_delta = 0_u64;
        let mut send_delta = 0_u64;
        let mut drops_delta = 0_u64;
        let mut errs_delta = 0_u64;
        let mut seen = HashSet::with_capacity(ifaces.len());
        let mut intervals = Vec::new();

        for iface in ifaces {
            seen.insert(iface.luid);
            if dt_secs > 0.001
                && let Some(prev) = self.prev_net.get(&iface.luid)
            {
                intervals.extend(crate::network::intervals(&iface.counters, &prev.counters));
                recv_delta = recv_delta.saturating_add(
                    iface
                        .counters
                        .recv_bytes
                        .saturating_sub(prev.counters.recv_bytes),
                );
                send_delta = send_delta.saturating_add(
                    iface
                        .counters
                        .send_bytes
                        .saturating_sub(prev.counters.send_bytes),
                );
                let cur_drops = iface
                    .counters
                    .recv_drops
                    .saturating_add(iface.counters.send_drops);
                let prev_drops = prev
                    .counters
                    .recv_drops
                    .saturating_add(prev.counters.send_drops);
                drops_delta = drops_delta.saturating_add(cur_drops.saturating_sub(prev_drops));
                let cur_errs = iface
                    .counters
                    .recv_errs
                    .saturating_add(iface.counters.send_errs);
                let prev_errs = prev
                    .counters
                    .recv_errs
                    .saturating_add(prev.counters.send_errs);
                errs_delta = errs_delta.saturating_add(cur_errs.saturating_sub(prev_errs));
            }
            self.prev_net.insert(iface.luid, iface);
        }
        self.prev_net.retain(|luid, _| seen.contains(luid));
        self.prev_net_at = Some(sampled_at);

        if dt_secs <= 0.001 {
            return NetworkMetrics {
                recv_bytes_per_sec: 0,
                send_bytes_per_sec: 0,
                drops_per_sec: 0,
                errs_per_sec: 0,
                evidence: None,
            };
        }
        let evidence = self
            .network_tracker
            .observe(intervals, (dt_secs * 1000.0) as u64);
        NetworkMetrics {
            recv_bytes_per_sec: scale_rate_u64(recv_delta, dt_secs),
            send_bytes_per_sec: scale_rate_u64(send_delta, dt_secs),
            drops_per_sec: scale_rate_preserve_nonzero(drops_delta, dt_secs),
            errs_per_sec: scale_rate_preserve_nonzero(errs_delta, dt_secs),
            evidence,
        }
    }

    fn collect_processes(
        &mut self,
        raw_procs: &[WindowsProcSnapshotRaw],
        proc_sampled_at: Instant,
        creation_by_pid: &HashMap<u32, u64>,
        proc_vram: &HashMap<u32, u64>,
    ) -> Vec<ProcessSample> {
        let mut live_keys = HashSet::with_capacity(raw_procs.len());
        let mut samples = Vec::with_capacity(raw_procs.len());

        for entry in raw_procs {
            let key: ProcKey = (entry.pid, entry.creation_100ns);
            live_keys.insert(key);

            let Some(pid) = Pid::new(entry.pid) else {
                continue;
            };
            // Reject parent PID if a newer process reused the parent's PID after this child started.
            let parent_pid = if entry.ppid > 4
                && creation_by_pid
                    .get(&entry.ppid)
                    .is_some_and(|&parent_create| {
                        parent_create > 0
                            && entry.creation_100ns > 0
                            && parent_create > entry.creation_100ns
                    }) {
                0
            } else {
                entry.ppid
            };

            let (cpu_pct, io_bytes_per_sec) = match self.prev_procs.get(&key) {
                Some(prev) => {
                    let dt = proc_sampled_at
                        .saturating_duration_since(prev.sampled_at)
                        .as_secs_f64();
                    if dt > 0.001 {
                        let d_cpu_100ns = entry.cpu_100ns.saturating_sub(prev.cpu_100ns);
                        let cpu_secs = (d_cpu_100ns as f64) * 1e-7;
                        let pct = ((cpu_secs / dt) * 100.0).max(0.0);
                        let d_io = entry.io_total_bytes.saturating_sub(prev.io_bytes);
                        (NonNegF32::new(pct as f32), scale_rate_u64(d_io, dt))
                    } else {
                        (NonNegF32::ZERO, 0)
                    }
                }
                None => (NonNegF32::ZERO, 0),
            };
            self.prev_procs.insert(
                key,
                PrevProcCounters {
                    cpu_100ns: entry.cpu_100ns,
                    io_bytes: entry.io_total_bytes,
                    sampled_at: proc_sampled_at,
                },
            );

            let meta = self.resolve_proc_meta(entry, key);
            let vram_bytes = proc_vram.get(&entry.pid).copied().unwrap_or(0);

            samples.push(ProcessSample {
                pid,
                ppid: parent_pid,
                name: meta.name,
                cmdline: meta.cmdline,
                cwd: meta.cwd,
                session_tag: meta.session_tag,
                cpu_pct,
                rss: Bytes(entry.rss_bytes),
                vram: Bytes(vram_bytes),
                io_bytes_per_sec,
            });
        }

        self.prev_procs.retain(|k, _| live_keys.contains(k));
        self.proc_meta.retain(|k, _| live_keys.contains(k));
        self.denied_meta.retain(|k, _| live_keys.contains(k));
        samples
    }

    fn resolve_proc_meta(
        &mut self,
        entry: &WindowsProcSnapshotRaw,
        key: ProcKey,
    ) -> ResolvedProcMeta {
        let tick = self.tick_seq;
        let denied_active = self
            .denied_meta
            .get(&key)
            .is_some_and(|&until_tick| tick < until_tick);

        if let Entry::Occupied(mut occ) = self.proc_meta.entry(key) {
            let interval = if occ.get().is_complete() {
                META_COMPLETE_REFRESH_TICKS
            } else {
                META_INCOMPLETE_RETRY_TICKS
            };
            let stagger_slot = u64::from(entry.pid) % interval;
            let age = tick.saturating_sub(occ.get().last_refresh_tick);
            let due = !denied_active && age >= interval && (tick % interval == stagger_slot);
            if due {
                match windows_sys::read_process_meta(
                    entry.pid,
                    entry.creation_100ns,
                    &entry.exe_name,
                ) {
                    WindowsProcMetaOutcome::Ok(fresh) => {
                        let meta = occ.get_mut();
                        // Never downgrade a verified higher-fidelity command line or confirmed env/CWD on fallback reads.
                        if fresh.cmdline_quality >= meta.cmdline_quality {
                            meta.cmdline = Arc::from(fresh.cmdline);
                            meta.cmdline_quality = fresh.cmdline_quality;
                        }
                        if fresh.cwd_read_ok {
                            meta.cwd = fresh.cwd.map(Arc::from);
                            meta.cwd_confirmed = true;
                        }
                        if fresh.env_read_ok {
                            meta.session_tag = fresh.session_tag.map(Arc::from);
                            meta.env_confirmed = true;
                        } else if !meta.env_confirmed
                            && meta.session_tag.is_none()
                            && fresh.session_tag.is_some()
                        {
                            meta.session_tag = fresh.session_tag.map(Arc::from);
                        }
                        meta.last_refresh_tick = tick;
                        self.denied_meta.remove(&key);
                    }
                    WindowsProcMetaOutcome::AccessDenied => {
                        occ.get_mut().last_refresh_tick = tick;
                        self.denied_meta
                            .insert(key, tick.saturating_add(DENIED_META_RETRY_TICKS));
                    }
                    WindowsProcMetaOutcome::StaleGeneration => {
                        occ.get_mut().last_refresh_tick = tick;
                    }
                }
            }
            let m = occ.get();
            return ResolvedProcMeta {
                name: Arc::clone(&m.name),
                cmdline: Arc::clone(&m.cmdline),
                cwd: m.cwd.clone(),
                session_tag: m.session_tag.clone(),
            };
        }

        let name: Arc<str> = Arc::from(entry.exe_name.as_str());
        if denied_active {
            return fallback_proc_meta(name);
        }

        match windows_sys::read_process_meta(entry.pid, entry.creation_100ns, &entry.exe_name) {
            WindowsProcMetaOutcome::Ok(raw) => {
                let cached = CachedWindowsProcMeta {
                    name: Arc::clone(&name),
                    cmdline: Arc::from(raw.cmdline),
                    cmdline_quality: raw.cmdline_quality,
                    cwd: raw.cwd.map(Arc::from),
                    cwd_confirmed: raw.cwd_read_ok,
                    session_tag: raw.session_tag.map(Arc::from),
                    env_confirmed: raw.env_read_ok,
                    last_refresh_tick: tick,
                };
                let out = ResolvedProcMeta {
                    name: Arc::clone(&cached.name),
                    cmdline: Arc::clone(&cached.cmdline),
                    cwd: cached.cwd.clone(),
                    session_tag: cached.session_tag.clone(),
                };
                self.proc_meta.insert(key, cached);
                out
            }
            WindowsProcMetaOutcome::AccessDenied => {
                self.denied_meta
                    .insert(key, tick.saturating_add(DENIED_META_RETRY_TICKS));
                fallback_proc_meta(name)
            }
            WindowsProcMetaOutcome::StaleGeneration => fallback_proc_meta(name),
        }
    }
}

fn fallback_proc_meta(name: Arc<str>) -> ResolvedProcMeta {
    ResolvedProcMeta {
        cmdline: Arc::clone(&name),
        name,
        cwd: None,
        session_tag: None,
    }
}

impl Collector for WindowsCollector {
    fn diagnostic_hints(
        &self,
    ) -> Vec<(
        baro_core::diagnostics::MetricId,
        baro_core::diagnostics::MetricDiagnosticStatus,
        String,
    )> {
        crate::presentmon_diagnostic_hint(self.presentmon.last_outcome)
            .map(|(status, detail)| {
                (
                    baro_core::diagnostics::MetricId::FramePacing,
                    status,
                    String::from(detail),
                )
            })
            .into_iter()
            .collect()
    }

    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let start = Instant::now();
        self.tick_seq = self.tick_seq.saturating_add(1);

        let timestamp_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);

        // 1. PDH scalar + host CPU fallback + per-disk idle + WDDM GPU wildcard sample.
        let pdh = self.pdh.sample(start);

        // 2. CPU aggregate + multi-group per-core ticks (using host-wide PDH fallback if multi-group NT fails).
        let cpu_raw = windows_sys::read_cpu_ticks();
        let (total_pct, per_core_pct) =
            compute_windows_cpu_deltas(self.prev_cpu.as_ref(), &cpu_raw, pdh.host_cpu_pct);
        self.prev_cpu = Some(cpu_raw);

        // 3. Memory + real pagefile usage (`EnumPageFilesW`).
        let memory = build_windows_memory_metrics(&pdh)?;

        let cpu = CpuMetrics {
            total_pct,
            per_core_pct,
            temp_c: None,
            power_w: None,
            psi: None,
            irq_psi: None,
            run_queue_len: pdh.run_queue_len,
        };

        // 4. Storage metrics (per-disk max busy + aggregate throughput/transfer latency).
        let storage = StorageMetrics {
            read_bytes_per_sec: pdh.disk_read_bps,
            write_bytes_per_sec: pdh.disk_write_bps,
            busy_pct: pdh.disk_busy_pct,
            await_ms: Millis::new(pdh.disk_await_ms),
            psi: None,
            queue_depth: None,
        };

        // 5. Network metrics keyed by stable `NET_LUID` with baseline preservation across failures.
        let network = self.collect_network();

        // 6. Read NVML BEFORE process inventory (`t_pdh < t_nvml < t_procs`) for strict PID-reuse cutoffs.
        let (nvml_pre_ft, nvml_infos, nvml_procs_raw) = self.read_nvml_snapshot(start, &pdh);

        // 7. Single-syscall atomic process inventory (`SystemProcessInformation`); fail tick on corruption so baselines survive.
        let raw_procs =
            windows_sys::snapshot_processes(&mut self.proc_scratch).ok_or_else(|| {
                CollectError::Io(
                    "NtQuerySystemInformation(SystemProcessInformation) failed".to_owned(),
                )
            })?;
        let proc_sampled_at = Instant::now();
        let post_proc_ft = windows_sys::current_filetime_100ns();
        let mut creation_by_pid: HashMap<u32, u64> = HashMap::with_capacity(raw_procs.len());
        for p in &raw_procs {
            creation_by_pid.insert(p.pid, p.creation_100ns);
        }

        // 8. Merge GPUs + generation-verified multi-GPU process VRAM.
        let (gpus, proc_vram) = self.merge_gpus_and_vram(
            &pdh,
            nvml_pre_ft,
            post_proc_ft,
            &nvml_infos,
            nvml_procs_raw,
            &creation_by_pid,
        );

        // 9. Per-process deltas + generation-verified staggered metadata.
        let processes =
            self.collect_processes(&raw_procs, proc_sampled_at, &creation_by_pid, &proc_vram);

        // 10. Non-blocking foreground PresentMon v2 frame pacing verified by `(pid, creation_100ns)`.
        let frame = self.collect_frame_metrics(start, &raw_procs);

        let collector_duration_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let mut host = self.host.clone();
        host.uptime_secs = windows_sys::uptime_secs();

        Ok(SystemSnapshot {
            timestamp_ms,
            host,
            cpu,
            memory,
            gpus,
            storage,
            network,
            frame,
            processes,
            compacted_omitted_procs: 0,
            collector_duration_us,
            cgroups: Vec::new(),
        })
    }
}

fn read_host_info() -> HostInfo {
    let raw_host = windows_sys::read_hostname().unwrap_or_else(|| String::from("windows"));
    let clean_id: String = raw_host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let id_str = if clean_id.is_empty() {
        "windows"
    } else {
        clean_id.as_str()
    };
    let id = HostId::new(id_str).unwrap_or_else(|_| HostId::localhost());
    let cpu_brand = windows_sys::read_cpu_brand().unwrap_or_else(|| String::from("Windows CPU"));
    let cores = windows_sys::logical_core_count();

    HostInfo {
        id,
        os_name: windows_sys::read_os_name(),
        hardware_summary: format!("{cpu_brand} ({cores}T)"),
        uptime_secs: windows_sys::uptime_secs(),
        logical_cores: cores,
    }
}

fn read_nvml_devices(
    nvml: &nvml_wrapper::Nvml,
) -> (Vec<WindowsNvmlGpuInfo>, Vec<HashMap<u32, u64>>) {
    let Ok(count) = nvml.device_count() else {
        return (Vec::new(), Vec::new());
    };
    let fault_mask = ThrottleReasons::HW_SLOWDOWN
        | ThrottleReasons::SW_THERMAL_SLOWDOWN
        | ThrottleReasons::HW_THERMAL_SLOWDOWN
        | ThrottleReasons::HW_POWER_BRAKE_SLOWDOWN;

    let mut infos = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    let mut proc_maps = Vec::with_capacity(usize::try_from(count).unwrap_or(0));

    for idx in 0..count {
        let Ok(dev) = nvml.device_by_index(idx) else {
            continue;
        };
        let name = dev.name().unwrap_or_else(|_| format!("NVIDIA GPU {idx}"));
        let (vendor_id, device_id, subsys_id) = match dev.pci_info() {
            Ok(pci) => (
                pci.pci_device_id & 0xFFFF,
                pci.pci_device_id >> 16,
                pci.pci_sub_system_id,
            ),
            Err(_) => (NVIDIA_PCI_VENDOR_ID, 0, None),
        };
        let driver_model = dev.driver_model().ok().map(|m| m.current);
        let is_tcc = driver_model == Some(DriverModel::WDM);
        let is_wddm = driver_model == Some(DriverModel::WDDM);

        let busy_pct = dev
            .utilization_rates()
            .ok()
            .map(|u| Percent::new(u.gpu as f32));
        let (vram_used_bytes, vram_total_bytes) = match dev.memory_info() {
            Ok(m) => (Some(m.used), Some(m.total)),
            Err(_) => (None, None),
        };
        let power_w = dev
            .power_usage()
            .ok()
            .map(|mw| Watts::new(mw as f32 / 1_000.0));
        let temp_c = dev
            .temperature(TemperatureSensor::Gpu)
            .ok()
            .and_then(|c| Celsius::new(c as f32));
        let fan_rpm = dev.fan_speed_rpm(0).ok();
        let throttled = dev
            .current_throttle_reasons()
            .is_ok_and(|reasons| reasons.intersects(fault_mask));

        let mut dev_procs: HashMap<u32, u64> = HashMap::new();
        if !is_wddm {
            for procs in [
                dev.running_compute_processes(),
                dev.running_graphics_processes(),
            ]
            .into_iter()
            .flatten()
            {
                for p in procs {
                    let bytes = match p.used_gpu_memory {
                        UsedGpuMemory::Used(b) => b,
                        UsedGpuMemory::Unavailable => 0,
                    };
                    if bytes > 0 {
                        let entry = dev_procs.entry(p.pid).or_insert(0);
                        if bytes > *entry {
                            *entry = bytes;
                        }
                    }
                }
            }
        }

        infos.push(WindowsNvmlGpuInfo {
            name,
            vendor_id,
            device_id,
            subsys_id,
            is_tcc,
            busy_pct,
            vram_used_bytes,
            vram_total_bytes,
            power_w,
            temp_c,
            fan_rpm,
            throttled,
        });
        proc_maps.push(dev_procs);
    }
    (infos, proc_maps)
}

fn build_windows_memory_metrics(pdh: &WindowsPdhSample) -> Result<MemoryMetrics, CollectError> {
    let mem_raw = windows_sys::read_memory_raw()
        .ok_or_else(|| CollectError::Io("GlobalMemoryStatusEx failed".to_owned()))?;
    let mem_b = compute_windows_memory_breakdown(
        mem_raw.total_phys,
        mem_raw.avail_phys,
        mem_raw.commit_total,
        mem_raw.commit_limit,
        mem_raw.pagefile_total,
        mem_raw.pagefile_used,
    );
    let pageouts_per_sec = pdh
        .pages_out_per_sec
        .map(|p| safe_nonneg_f64_to_u64(p.round()));
    Ok(MemoryMetrics {
        total: Bytes(mem_b.total_bytes),
        available: Bytes(mem_b.available_bytes),
        used_pct: mem_b.used_pct,
        active_anon: Bytes(mem_b.active_anon_bytes),
        cache: Bytes(mem_b.cache_bytes),
        swap_total: Bytes(mem_b.swap_total_bytes),
        swap_used: Bytes(mem_b.swap_used_bytes),
        compressed: None,
        pageouts_per_sec,
        pressure_pct: mem_b.pressure_pct,
        psi: None,
        swap_in_pages_per_sec: None,
        swap_out_pages_per_sec: None,
        major_faults_per_sec: None,
        oom_kills_delta: None,
    })
}

fn safe_nonneg_f64_to_u64(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= u64::MAX as f64 {
        u64::MAX
    } else {
        v as u64
    }
}

fn scale_rate_u64(delta: u64, dt_secs: f64) -> u64 {
    if delta == 0 || !dt_secs.is_finite() || dt_secs <= 0.0 {
        return 0;
    }
    let rate = (delta as f64) / dt_secs;
    if !rate.is_finite() || rate <= 0.0 {
        0
    } else if rate >= u64::MAX as f64 {
        u64::MAX
    } else {
        rate.round() as u64
    }
}

fn scale_rate_preserve_nonzero(delta: u64, dt_secs: f64) -> u64 {
    if delta == 0 || !dt_secs.is_finite() || dt_secs <= 0.0 {
        return 0;
    }
    scale_rate_u64(delta, dt_secs).max(1)
}
