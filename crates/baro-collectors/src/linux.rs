//! Linux procfs/sysfs/drm/hwmon/nvml live telemetry collector.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::{CollectError, Collector};
use baro_core::diagnostics::{MetricDiagnosticStatus, MetricId};
use baro_core::network::InterfaceKind;
use baro_core::types::{
    Bytes, Celsius, CpuMetrics, GpuMetrics, HostId, HostInfo, MemoryMetrics, Millis,
    NetworkMetrics, NonNegF32, Percent, Pid, ProcessSample, PsiMetric, StorageMetrics,
    SystemSnapshot, Watts,
};

use crate::parsers::{
    CpuStatRaw, DiskDeviceRaw, MemInfoRaw, NetIfaceRaw, VmStatRaw, is_virtual_iface_name,
    parse_diskstats, parse_drm_fdinfo, parse_environ_session_tag, parse_meminfo, parse_net_dev,
    parse_proc_io, parse_proc_pid_stat_ref, parse_proc_stat, parse_psi, parse_uptime_secs,
    parse_vmstat,
};

#[derive(Debug, Clone)]
struct DrmCardInfo {
    card_num: u32,
    busy_path: PathBuf,
    vram_used_path: PathBuf,
    vram_total: u64,
    edge_temp_path: Option<PathBuf>,
    junction_temp_path: Option<PathBuf>,
    power_path: Option<PathBuf>,
    fan_rpm_path: Option<PathBuf>,
    name: String,
}

const DRM_VRAM_GROWTH_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const DRM_VRAM_RESCAN_COOLDOWN_TICKS: u64 = 10;
const IDLE_IO_STAGGER_TICKS: u64 = 12;
const ACTIVE_CWD_REFRESH_TICKS: u64 = 15;
const IDLE_CWD_REFRESH_TICKS: u64 = 30;
const DENIED_RETRY_TICKS: u64 = 60;
const DEV_DRI_RECHECK_TICKS: u64 = 30;
const IFACE_KIND_REVALIDATE_TICKS: u64 = 60;
const FD_RESERVE_HEADROOM: usize = 256;
const DEFAULT_NOFILE_SOFT_LIMIT: usize = 1024;
const MAX_FIXED_FD_CAP: usize = 64;
const MAX_PROC_STAT_FD_CAP: usize = 1024;
const MAX_PROC_IO_FD_CAP: usize = 384;
const MAX_CGROUP_FD_CAP: usize = 384;
const FIXED_FD_REVALIDATE_TICKS: u64 = 60;
const PF_KTHREAD: u64 = 0x0020_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FdBudget {
    fixed: usize,
    stat: usize,
    io: usize,
    cgroup: usize,
}

impl FdBudget {
    fn from_soft_limit(soft_limit: usize) -> Self {
        let usable = soft_limit
            .saturating_sub(FD_RESERVE_HEADROOM)
            .min(soft_limit / 2);
        if usable < 64 {
            return Self {
                fixed: 0,
                stat: 0,
                io: 0,
                cgroup: 0,
            };
        }
        let fixed = (usable / 8).clamp(16, MAX_FIXED_FD_CAP).min(usable);
        let proc_budget = usable.saturating_sub(fixed);
        let cgroup = (proc_budget / 4).min(MAX_CGROUP_FD_CAP);
        let remaining = proc_budget.saturating_sub(cgroup);
        let stat = (remaining.saturating_mul(3) / 4).min(MAX_PROC_STAT_FD_CAP);
        let io = remaining.saturating_sub(stat).min(MAX_PROC_IO_FD_CAP);
        Self {
            fixed,
            stat,
            io,
            cgroup,
        }
    }
}

fn parse_nofile_soft_limit(text: &str) -> Option<usize> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("Max open files") else {
            continue;
        };
        if !rest.bytes().next().is_some_and(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let token = rest.split_whitespace().next()?;
        return if token == "unlimited" {
            Some(usize::MAX)
        } else {
            token.parse::<usize>().ok()
        };
    }
    None
}

fn detect_nofile_soft_limit() -> usize {
    fs::read_to_string("/proc/self/limits")
        .ok()
        .as_deref()
        .and_then(parse_nofile_soft_limit)
        .unwrap_or(DEFAULT_NOFILE_SOFT_LIMIT)
}

pub(super) fn is_fd_exhausted(err: &std::io::Error) -> bool {
    // Linux errno values: EMFILE = 24 (per-process FD table), ENFILE = 23 (system-wide FD table).
    matches!(err.raw_os_error(), Some(24 | 23))
}

const fn is_kthread_stat(pid: u32, parent_pid: u32, flags: u64) -> bool {
    pid == 2 || parent_pid == 2 || (flags & PF_KTHREAD) != 0
}

#[derive(Debug)]
struct CachedFixedFd {
    file: File,
    opened_tick: u64,
}

#[derive(Debug)]
struct CachedStatFd {
    file: File,
    starttime: u64,
}

#[derive(Debug)]
struct CachedIoFd {
    file: File,
    last_used_tick: u64,
}

#[derive(Clone, Copy)]
struct StatScalars {
    pid: u32,
    state: char,
    ppid: u32,
    flags: u64,
    utime: u64,
    stime: u64,
    starttime: u64,
    vsize: u64,
    rss_pages: u64,
}

impl StatScalars {
    fn from_ref_and_save_comm(
        parsed: crate::parsers::ProcPidStatRef<'_>,
        comm_buf: &mut String,
    ) -> Self {
        comm_buf.clear();
        comm_buf.push_str(parsed.comm);
        Self {
            pid: parsed.pid,
            state: parsed.state,
            ppid: parsed.ppid,
            flags: parsed.flags,
            utime: parsed.utime,
            stime: parsed.stime,
            starttime: parsed.starttime,
            vsize: parsed.vsize,
            rss_pages: parsed.rss_pages,
        }
    }

    fn into_ref(self, comm: &str) -> crate::parsers::ProcPidStatRef<'_> {
        crate::parsers::ProcPidStatRef {
            pid: self.pid,
            comm,
            state: self.state,
            ppid: self.ppid,
            flags: self.flags,
            utime: self.utime,
            stime: self.stime,
            starttime: self.starttime,
            vsize: self.vsize,
            rss_pages: self.rss_pages,
        }
    }
}

fn parse_stat_into_scratch(scratch: &mut ScratchBuffers) -> Option<StatScalars> {
    let parsed = parse_proc_pid_stat_ref(&scratch.text)?;
    Some(StatScalars::from_ref_and_save_comm(
        parsed,
        &mut scratch.comm,
    ))
}

#[derive(Debug)]
struct LinuxFdCache {
    fixed_fds: HashMap<PathBuf, CachedFixedFd>,
    stat_fds: HashMap<u32, CachedStatFd>,
    io_fds: HashMap<(u32, u64), CachedIoFd>,
    budget: FdBudget,
    tick: u64,
    shed_epoch: u64,
    #[cfg(test)]
    emfile_countdown: Option<u32>,
}

impl LinuxFdCache {
    fn new(budget: FdBudget) -> Self {
        Self {
            fixed_fds: HashMap::with_capacity(budget.fixed.min(32)),
            stat_fds: HashMap::with_capacity(budget.stat.min(512)),
            io_fds: HashMap::with_capacity(budget.io.min(256)),
            budget,
            tick: 0,
            shed_epoch: 0,
            #[cfg(test)]
            emfile_countdown: None,
        }
    }

    fn set_tick(&mut self, tick: u64) {
        self.tick = tick;
    }

    fn is_empty(&self) -> bool {
        self.fixed_fds.is_empty() && self.stat_fds.is_empty() && self.io_fds.is_empty()
    }

    fn clear_all(&mut self) {
        self.io_fds.clear();
        self.stat_fds.clear();
        self.fixed_fds.clear();
    }

    fn cap_budget(&mut self, soft_limit: usize) {
        let detected = FdBudget::from_soft_limit(soft_limit);
        self.budget.fixed = (self.budget.fixed / 2).min(detected.fixed);
        self.budget.stat = (self.budget.stat / 2).min(detected.stat);
        self.budget.io = (self.budget.io / 2).min(detected.io);
        self.budget.cgroup = (self.budget.cgroup / 2).min(detected.cgroup);
        self.shed_epoch = self.shed_epoch.saturating_add(1);
    }

    #[cfg(test)]
    fn shed_with_soft_limit(&mut self, soft_limit: usize) {
        self.clear_all();
        self.cap_budget(soft_limit);
    }

    fn shed_on_exhaustion_with(&mut self, detect_limit: impl FnOnce() -> usize) {
        // Clear cached FDs BEFORE reading `/proc/self/limits` so that probe cannot hit EMFILE.
        self.clear_all();
        let soft_limit = detect_limit();
        self.cap_budget(soft_limit);
    }

    fn shed_on_exhaustion(&mut self) {
        self.shed_on_exhaustion_with(detect_nofile_soft_limit);
    }

    #[cfg(test)]
    fn take_injected_emfile(&mut self) -> bool {
        match self.emfile_countdown {
            Some(0) => {
                self.emfile_countdown = None;
                true
            }
            Some(n) => {
                self.emfile_countdown = Some(n - 1);
                false
            }
            None => false,
        }
    }

    fn retry_with_shed<T>(
        &mut self,
        mut op: impl FnMut() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        #[cfg(test)]
        let first = if self.take_injected_emfile() {
            Err(std::io::Error::from_raw_os_error(24))
        } else {
            op()
        };
        #[cfg(not(test))]
        let first = op();
        match first {
            Ok(val) => Ok(val),
            Err(err) if is_fd_exhausted(&err) && !self.is_empty() => {
                self.shed_on_exhaustion();
                op()
            }
            Err(err) => Err(err),
        }
    }

    fn open_with_shed(&mut self, path: &Path) -> std::io::Result<File> {
        self.retry_with_shed(|| File::open(path))
    }

    fn read_dir_with_shed(&mut self, path: &Path) -> std::io::Result<fs::ReadDir> {
        self.retry_with_shed(|| fs::read_dir(path))
    }

    fn read_uncached_small_str<'a>(
        &mut self,
        path: &Path,
        scratch: &'a mut ScratchBuffers,
    ) -> std::io::Result<&'a str> {
        let file = self.open_with_shed(path)?;
        scratch.fill_small_str_at_zero(&file)?;
        Ok(scratch.text())
    }

    fn read_uncached_to_bytes<'a>(
        &mut self,
        path: &Path,
        scratch: &'a mut ScratchBuffers,
    ) -> std::io::Result<&'a [u8]> {
        let mut file = self.open_with_shed(path)?;
        scratch.read_file_to_bytes(&mut file)
    }

    fn read_fixed_with<'a>(
        &mut self,
        path: &Path,
        scratch: &'a mut ScratchBuffers,
        reader: impl Fn(&mut ScratchBuffers, &File) -> std::io::Result<()>,
    ) -> std::io::Result<&'a str> {
        let hit = if let Some(entry) = self.fixed_fds.get(path) {
            self.tick.saturating_sub(entry.opened_tick) < FIXED_FD_REVALIDATE_TICKS
                && reader(scratch, &entry.file).is_ok()
        } else {
            false
        };
        if hit {
            return Ok(scratch.text());
        }
        let _ = self.fixed_fds.remove(path);
        let file = self.open_with_shed(path)?;
        reader(scratch, &file)?;
        if self.fixed_fds.len() < self.budget.fixed {
            let _ = self.fixed_fds.insert(
                path.to_path_buf(),
                CachedFixedFd {
                    file,
                    opened_tick: self.tick,
                },
            );
        }
        Ok(scratch.text())
    }

    fn read_fixed_small_str<'a>(
        &mut self,
        path: &Path,
        scratch: &'a mut ScratchBuffers,
    ) -> std::io::Result<&'a str> {
        self.read_fixed_with(path, scratch, ScratchBuffers::fill_small_str_at_zero)
    }

    fn read_fixed_to_string<'a>(
        &mut self,
        path: &Path,
        scratch: &'a mut ScratchBuffers,
    ) -> std::io::Result<&'a str> {
        self.read_fixed_with(path, scratch, ScratchBuffers::fill_to_string_at_zero)
    }

    fn read_proc_stat<'a>(
        &mut self,
        pid_raw: u32,
        stat_path: &Path,
        scratch: &'a mut ScratchBuffers,
    ) -> Option<crate::parsers::ProcPidStatRef<'a>> {
        let hit_scalars = if let Some(cached) = self.stat_fds.get(&pid_raw) {
            scratch
                .fill_small_str_at_zero(&cached.file)
                .ok()
                .and_then(|()| parse_stat_into_scratch(scratch))
                .filter(|parsed| parsed.pid == pid_raw && parsed.starttime == cached.starttime)
        } else {
            None
        };
        if let Some(scalars) = hit_scalars {
            return Some(scalars.into_ref(&scratch.comm));
        }
        if let Some(old) = self.stat_fds.remove(&pid_raw) {
            // Exited or reused PIDs pin dead inodes; drop any io FD from the prior instance too.
            let _ = self.io_fds.remove(&(pid_raw, old.starttime));
        }

        let file = self.open_with_shed(stat_path).ok()?;
        scratch.fill_small_str_at_zero(&file).ok()?;
        let scalars = parse_stat_into_scratch(scratch)?;
        let is_kthread = is_kthread_stat(scalars.pid, scalars.ppid, scalars.flags);
        // Pin live PIDs instead of LRU-evicting during sequential /proc scans.
        if !is_kthread
            && scalars.vsize > 0
            && scalars.pid == pid_raw
            && self.stat_fds.len() < self.budget.stat
        {
            let _ = self.stat_fds.insert(
                pid_raw,
                CachedStatFd {
                    file,
                    starttime: scalars.starttime,
                },
            );
        }
        Some(scalars.into_ref(&scratch.comm))
    }

    fn read_proc_io<'a>(
        &mut self,
        key: (u32, u64),
        io_path: &Path,
        is_active: bool,
        tick_counter: u64,
        scratch: &'a mut ScratchBuffers,
    ) -> std::io::Result<&'a str> {
        let hit = if let Some(cached) = self.io_fds.get_mut(&key) {
            if scratch.fill_small_str_at_zero(&cached.file).is_ok() {
                cached.last_used_tick = tick_counter;
                true
            } else {
                false
            }
        } else {
            false
        };
        if hit {
            return Ok(scratch.text());
        }
        let _ = self.io_fds.remove(&key);
        let file = self.open_with_shed(io_path)?;
        scratch.fill_small_str_at_zero(&file)?;
        if self.budget.io > 0 {
            if self.io_fds.len() < self.budget.io {
                let _ = self.io_fds.insert(
                    key,
                    CachedIoFd {
                        file,
                        last_used_tick: tick_counter,
                    },
                );
            } else if is_active {
                let evict_key = self
                    .io_fds
                    .iter()
                    .filter(|(_, entry)| tick_counter.saturating_sub(entry.last_used_tick) >= 2)
                    .min_by_key(|(_, entry)| entry.last_used_tick)
                    .map(|(k, _)| *k);
                if let Some(old_key) = evict_key {
                    let _ = self.io_fds.remove(&old_key);
                    let _ = self.io_fds.insert(
                        key,
                        CachedIoFd {
                            file,
                            last_used_tick: tick_counter,
                        },
                    );
                }
            }
        }
        Ok(scratch.text())
    }

    fn retain_live(&mut self, live_keys: &HashSet<(u32, u64)>) {
        self.stat_fds
            .retain(|pid, entry| live_keys.contains(&(*pid, entry.starttime)));
        self.io_fds.retain(|key, _| live_keys.contains(key));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachedIfaceKind {
    kind: Option<InterfaceKind>,
    checked_tick: u64,
}

#[derive(Debug, Clone, Default)]
struct DrmVramGrowthTracker {
    baseline: Option<u64>,
    last_scan_tick: Option<u64>,
    pending_rescan: bool,
    active_epoch: u64,
    in_flight_epoch: Option<u64>,
}

impl DrmVramGrowthTracker {
    fn reset(&mut self) {
        self.baseline = None;
        self.pending_rescan = false;
        self.in_flight_epoch = None;
    }

    /// Observes current DRM VRAM usage and returns the active rescan epoch when a pending
    /// growth event is eligible to scan active processes. Does not advance the baseline until
    /// `finish_tick` confirms no eligible active process was deferred by FD-age gating.
    fn begin_tick(&mut self, drm_vram_used: u64, tick_counter: u64) -> Option<u64> {
        let Some(base) = self.baseline else {
            self.baseline = Some(drm_vram_used);
            return None;
        };
        if drm_vram_used < base {
            self.baseline = Some(drm_vram_used);
            if self.in_flight_epoch.is_none() {
                self.pending_rescan = false;
            }
            return self.in_flight_epoch;
        }
        if drm_vram_used.saturating_sub(base) >= DRM_VRAM_GROWTH_THRESHOLD_BYTES {
            self.pending_rescan = true;
        }
        if let Some(epoch) = self.in_flight_epoch {
            return Some(epoch);
        }
        let cooldown_ready = self
            .last_scan_tick
            .is_none_or(|last| tick_counter.saturating_sub(last) >= DRM_VRAM_RESCAN_COOLDOWN_TICKS);
        if self.pending_rescan && cooldown_ready {
            self.active_epoch = self.active_epoch.saturating_add(1);
            self.in_flight_epoch = Some(self.active_epoch);
            Some(self.active_epoch)
        } else {
            None
        }
    }

    fn finish_tick(&mut self, drm_vram_used: u64, tick_counter: u64, deferred_by_age: bool) {
        if self.in_flight_epoch.is_some() && !deferred_by_age {
            self.baseline = Some(drm_vram_used);
            self.last_scan_tick = Some(tick_counter);
            self.pending_rescan = false;
            self.in_flight_epoch = None;
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ProcDeniedFlags(u8);

impl ProcDeniedFlags {
    const IO: u8 = 1 << 0;
    const FD: u8 = 1 << 1;
    const CWD: u8 = 1 << 2;

    const fn is_io(self) -> bool {
        (self.0 & Self::IO) != 0
    }

    const fn is_fd(self) -> bool {
        (self.0 & Self::FD) != 0
    }

    const fn is_cwd(self) -> bool {
        (self.0 & Self::CWD) != 0
    }

    const fn set_io(&mut self, denied: bool) {
        if denied {
            self.0 |= Self::IO;
        } else {
            self.0 &= !Self::IO;
        }
    }

    const fn set_fd(&mut self, denied: bool) {
        if denied {
            self.0 |= Self::FD;
        } else {
            self.0 &= !Self::FD;
        }
    }

    const fn set_cwd(&mut self, denied: bool) {
        if denied {
            self.0 |= Self::CWD;
        } else {
            self.0 &= !Self::CWD;
        }
    }
}

#[derive(Debug, Clone)]
struct CachedProcMeta {
    name: Arc<str>,
    cmdline: Arc<str>,
    session_tag: Option<Arc<str>>,
    cwd: Option<Arc<str>>,
    dri_fds: Vec<OsString>,
    denied: ProcDeniedFlags,
    last_io_bps: u64,
    first_seen_tick: u64,
    last_refresh_tick: u64,
    last_fd_scan_tick: u64,
    last_vram_growth_epoch: u64,
    pending_vram_growth: bool,
}

pub(super) struct ScratchBuffers {
    text: String,
    comm: String,
    bytes: Vec<u8>,
    small_buf: [u8; 8192],
}

impl std::fmt::Debug for ScratchBuffers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScratchBuffers").finish_non_exhaustive()
    }
}

fn read_at_retry(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    loop {
        match file.read_at(buf, offset) {
            Ok(count) => return Ok(count),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

fn set_text_from_bytes(text: &mut String, bytes: &[u8]) {
    text.clear();
    match std::str::from_utf8(bytes) {
        Ok(valid) => text.push_str(valid),
        Err(_) => text.push_str(&String::from_utf8_lossy(bytes)),
    }
}

impl ScratchBuffers {
    pub(super) fn new() -> Self {
        Self {
            text: String::with_capacity(8192),
            comm: String::with_capacity(32),
            bytes: Vec::with_capacity(8192),
            small_buf: [0; 8192],
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// Single-`pread64` fast path for small procfs/sysfs records (`< 8 KiB`), continuing by offset to EOF.
    pub(super) fn fill_small_str_at_zero(&mut self, file: &File) -> std::io::Result<()> {
        self.text.clear();
        let n = read_at_retry(file, &mut self.small_buf, 0)?;
        if n < self.small_buf.len() {
            if let Some(slice) = self.small_buf.get(..n) {
                set_text_from_bytes(&mut self.text, slice);
            }
            return Ok(());
        }
        // `pread64` never advances `f_pos`, so overflow reads must track `offset` explicitly.
        self.bytes.clear();
        self.bytes.extend_from_slice(&self.small_buf);
        let mut offset = n as u64;
        loop {
            let more = read_at_retry(file, &mut self.small_buf, offset)?;
            if more == 0 {
                break;
            }
            if let Some(slice) = self.small_buf.get(..more) {
                self.bytes.extend_from_slice(slice);
            }
            offset = offset.saturating_add(more as u64);
        }
        set_text_from_bytes(&mut self.text, &self.bytes);
        Ok(())
    }

    /// Reads a multi-line procfs `seq_file` from offset 0 until EOF (`seq_read_iter` may short-read).
    fn fill_to_string_at_zero(&mut self, file: &File) -> std::io::Result<()> {
        self.text.clear();
        self.bytes.clear();
        let mut offset = 0_u64;
        loop {
            let n = read_at_retry(file, &mut self.small_buf, offset)?;
            if n == 0 {
                break;
            }
            if let Some(slice) = self.small_buf.get(..n) {
                self.bytes.extend_from_slice(slice);
            }
            offset = offset.saturating_add(n as u64);
        }
        set_text_from_bytes(&mut self.text, &self.bytes);
        Ok(())
    }

    fn read_file_to_bytes(&mut self, file: &mut File) -> std::io::Result<&[u8]> {
        self.bytes.clear();
        let _ = file.read_to_end(&mut self.bytes)?;
        Ok(&self.bytes)
    }
}

/// Collects live Linux CPU, PSI, memory, AMD/NVIDIA GPU, hwmon, storage, network, and process metrics.
pub struct LinuxCollector {
    prev_cpu: Option<CpuStatRaw>,
    prev_total_ticks: Option<u64>,
    prev_disks: Option<(HashMap<String, DiskDeviceRaw>, Instant)>,
    prev_vmstat: Option<(VmStatRaw, Instant)>,
    prev_net: Option<(HashMap<String, NetIfaceRaw>, Instant)>,
    network_tracker: baro_core::network::NetworkTracker,
    prev_rapl: Option<(u64, Instant)>,
    prev_proc_ticks: HashMap<(u32, u64), u64>,
    prev_proc_io: HashMap<(u32, u64), (u64, Instant)>,
    proc_meta: HashMap<(u32, u64), CachedProcMeta>,
    known_kthreads: HashSet<u32>,
    physical_ifaces: HashMap<String, CachedIfaceKind>,
    tick_counter: u64,
    drm_vram_growth: DrmVramGrowthTracker,
    has_dev_dri: bool,
    last_dev_dri_check_tick: u64,
    page_size_bytes: u64,
    cpu_temp_path: Option<PathBuf>,
    rapl_energy_path: Option<PathBuf>,
    drm_cards: Vec<DrmCardInfo>,
    nvml: Option<nvml_wrapper::Nvml>,
    host_info_cache: Option<(HostId, String, String)>,
    counter_outcomes: LinuxCounterOutcomes,
    fd_cache: LinuxFdCache,
    cgroup_collector: crate::linux_cgroup::CgroupV2Collector,
    last_shed_epoch: u64,
    scratch: ScratchBuffers,
}

#[derive(Debug, Default, Clone, Copy)]
struct LinuxCounterOutcomes {
    cpu_psi: Option<crate::LinuxProbeOutcome>,
    irq_psi: Option<crate::LinuxProbeOutcome>,
    mem_psi: Option<crate::LinuxProbeOutcome>,
    io_psi: Option<crate::LinuxProbeOutcome>,
    cpu_power: Option<crate::LinuxProbeOutcome>,
}

impl LinuxCounterOutcomes {
    fn diagnostic_hints(self) -> Vec<(MetricId, MetricDiagnosticStatus, String)> {
        [
            (MetricId::CpuPressure, self.cpu_psi),
            (MetricId::IrqPressure, self.irq_psi),
            (MetricId::MemoryPressure, self.mem_psi),
            (MetricId::StoragePressure, self.io_psi),
            (MetricId::CpuPower, self.cpu_power),
        ]
        .into_iter()
        .filter_map(|(metric, outcome)| {
            let (status, detail) = crate::classify_linux_probe(outcome?);
            Some((metric, status, String::from(detail)))
        })
        .collect()
    }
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

struct SystemPsi {
    cpu: Option<PsiMetric>,
    cpu_err: Option<crate::LinuxProbeOutcome>,
    irq: Option<PsiMetric>,
    irq_err: Option<crate::LinuxProbeOutcome>,
    memory: Option<PsiMetric>,
    memory_err: Option<crate::LinuxProbeOutcome>,
    io: Option<PsiMetric>,
    io_err: Option<crate::LinuxProbeOutcome>,
}

fn read_system_psi(fd_cache: &mut LinuxFdCache, scratch: &mut ScratchBuffers) -> SystemPsi {
    let (cpu, cpu_err) = read_psi_file(fd_cache, scratch, Path::new("/proc/pressure/cpu"));
    let (irq, irq_err) = read_psi_file(fd_cache, scratch, Path::new("/proc/pressure/irq"));
    let (memory, memory_err) = read_psi_file(fd_cache, scratch, Path::new("/proc/pressure/memory"));
    let (io, io_err) = read_psi_file(fd_cache, scratch, Path::new("/proc/pressure/io"));
    SystemPsi {
        cpu,
        cpu_err,
        irq,
        irq_err,
        memory,
        memory_err,
        io,
        io_err,
    }
}

impl LinuxCollector {
    fn collect_network(&mut self, start: Instant) -> NetworkMetrics {
        let net_ifaces = self
            .fd_cache
            .read_fixed_to_string(Path::new("/proc/net/dev"), &mut self.scratch)
            .map_or_default(parse_net_dev);
        let (mut network, next_net) = compute_net_deltas(
            self.prev_net.as_ref(),
            &net_ifaces,
            &mut self.physical_ifaces,
            self.tick_counter,
            start,
        );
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

    /// Initializes a Linux procfs/sysfs/drm collector with cached static sensor paths.
    #[must_use]
    pub fn new() -> Self {
        let drm_cards = discover_drm_cards();
        let has_dev_dri = !drm_cards.is_empty() || Path::new("/dev/dri").exists();
        let nvml = nvml_wrapper::Nvml::init().ok();
        let cpu_temp_path = discover_cpu_temp_path();
        let rapl_energy_path = discover_rapl_path();
        let page_size_bytes = detect_page_size();
        let budget = FdBudget::from_soft_limit(detect_nofile_soft_limit());
        let fd_cache = LinuxFdCache::new(budget);
        let cgroup_collector = crate::linux_cgroup::CgroupV2Collector::new(budget.cgroup);

        Self {
            prev_cpu: None,
            prev_total_ticks: None,
            prev_disks: None,
            prev_vmstat: None,
            prev_net: None,
            network_tracker: baro_core::network::NetworkTracker::default(),
            prev_rapl: None,
            prev_proc_ticks: HashMap::new(),
            prev_proc_io: HashMap::new(),
            proc_meta: HashMap::new(),
            known_kthreads: HashSet::with_capacity(384),
            physical_ifaces: HashMap::new(),
            tick_counter: 0,
            drm_vram_growth: DrmVramGrowthTracker::default(),
            has_dev_dri,
            last_dev_dri_check_tick: 0,
            page_size_bytes,
            cpu_temp_path,
            rapl_energy_path,
            drm_cards,
            nvml,
            host_info_cache: None,
            counter_outcomes: LinuxCounterOutcomes::default(),
            fd_cache,
            cgroup_collector,
            last_shed_epoch: 0,
            scratch: ScratchBuffers::new(),
        }
    }

    fn host_identity(&mut self, first_gpu_name: Option<&str>) -> (HostId, String, String) {
        if let Some(cached) = &self.host_info_cache {
            return cached.clone();
        }
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .and_then(|s| HostId::new(s).ok())
            .unwrap_or_else(HostId::localhost);

        let cpu_model = read_cpu_model_name().unwrap_or_else(|| String::from("Linux x86_64"));
        let hw_summary = if let Some(first_gpu) = first_gpu_name {
            format!("{cpu_model} / {first_gpu}")
        } else {
            cpu_model
        };
        let triple = (hostname, String::from("Linux"), hw_summary);
        self.host_info_cache = Some(triple.clone());
        triple
    }

    fn read_cpu_power(&mut self, now: Instant) -> Option<Watts> {
        let Some(path) = self.rapl_energy_path.as_ref() else {
            self.counter_outcomes.cpu_power = None;
            return None;
        };
        let text = match self.fd_cache.read_fixed_small_str(path, &mut self.scratch) {
            Ok(text) => {
                self.counter_outcomes.cpu_power = None;
                text
            }
            Err(err) => {
                self.counter_outcomes.cpu_power = Some(crate::classify_io_error_kind(err.kind()));
                return None;
            }
        };
        let energy_uj = text.trim().parse::<u64>().ok()?;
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

impl LinuxCollector {
    fn collect_vmstat_rates(&mut self, start: Instant) -> VmStatRates {
        let vmstat_raw = self
            .fd_cache
            .read_fixed_to_string(Path::new("/proc/vmstat"), &mut self.scratch)
            .ok()
            .map(parse_vmstat);
        let rates = compute_vmstat_rates(
            self.prev_vmstat.as_ref(),
            vmstat_raw,
            self.page_size_bytes,
            start,
        );
        if let Some(raw) = vmstat_raw {
            self.prev_vmstat = Some((raw, start));
        }
        rates
    }

    fn collect_process_list(
        &mut self,
        gpu_collect: &GpuCollectResult,
        total_cpu_delta: Option<u64>,
        cpu_cores: usize,
        start: Instant,
    ) -> Vec<ProcessSample> {
        let (processes, vram_growth_deferred) = collect_processes(&mut ProcessCollectCtx {
            prev_ticks: &mut self.prev_proc_ticks,
            prev_io: &mut self.prev_proc_io,
            meta_cache: &mut self.proc_meta,
            known_kthreads: &mut self.known_kthreads,
            nvml_proc_vram: &gpu_collect.nvml_proc_vram,
            fd_cache: &mut self.fd_cache,
            scratch: &mut self.scratch,
            total_cpu_delta,
            cpu_cores,
            page_size_bytes: self.page_size_bytes,
            tick_counter: self.tick_counter,
            drm_vram_growth_epoch: gpu_collect.drm_vram_growth_epoch,
            can_have_dri: gpu_collect.can_have_dri,
            now: start,
        });
        if let Some(vram_used) = gpu_collect.drm_vram_used {
            self.drm_vram_growth
                .finish_tick(vram_used, self.tick_counter, vram_growth_deferred);
        }
        processes
    }
}

fn collect_allowed_io_devs(
    disk_devices: &[DiskDeviceRaw],
    prev_disks: Option<&(HashMap<String, DiskDeviceRaw>, Instant)>,
) -> Vec<(u32, u32)> {
    if disk_devices.is_empty() {
        prev_disks.map_or_default(|(map, _)| map.values().map(|d| (d.major, d.minor)).collect())
    } else {
        disk_devices.iter().map(|d| (d.major, d.minor)).collect()
    }
}

impl Collector for LinuxCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let start = Instant::now();
        self.tick_counter = self.tick_counter.saturating_add(1);
        self.fd_cache.set_tick(self.tick_counter);
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        let stat_text = self
            .fd_cache
            .read_fixed_to_string(Path::new("/proc/stat"), &mut self.scratch)
            .map_err(|e| CollectError::Io(e.to_string()))?;
        let cpu_raw = parse_proc_stat(stat_text)
            .ok_or_else(|| CollectError::Parse(String::from("missing aggregate cpu line")))?;

        let mem_text = self
            .fd_cache
            .read_fixed_to_string(Path::new("/proc/meminfo"), &mut self.scratch)
            .map_err(|e| CollectError::Io(e.to_string()))?;
        let mem_raw = parse_meminfo(mem_text)
            .ok_or_else(|| CollectError::Parse(String::from("missing MemTotal in meminfo")))?;

        let uptime_secs = self
            .fd_cache
            .read_fixed_small_str(Path::new("/proc/uptime"), &mut self.scratch)
            .ok()
            .and_then(parse_uptime_secs)
            .unwrap_or(0);

        let (total_pct, per_core_pct) = compute_cpu_deltas(self.prev_cpu.as_ref(), &cpu_raw);
        let total_cpu_delta = self
            .prev_total_ticks
            .map(|prev| cpu_raw.aggregate.total.saturating_sub(prev));
        let cpu_cores = cpu_raw.per_core.len().max(1);

        let psi = read_system_psi(&mut self.fd_cache, &mut self.scratch);
        self.counter_outcomes.cpu_psi = psi.cpu_err;
        self.counter_outcomes.irq_psi = psi.irq_err;
        self.counter_outcomes.mem_psi = psi.memory_err;
        self.counter_outcomes.io_psi = psi.io_err;

        let disk_devices = self
            .fd_cache
            .read_fixed_to_string(Path::new("/proc/diskstats"), &mut self.scratch)
            .map_or_default(parse_diskstats);
        let (storage, next_disks) =
            compute_disk_deltas(self.prev_disks.as_ref(), &disk_devices, psi.io, start);

        let network = self.collect_network(start);

        let vmstat_rates = self.collect_vmstat_rates(start);
        let memory = build_memory_metrics(mem_raw, psi.memory, vmstat_rates);
        let gpu_collect = self.collect_gpus();

        let cpu_temp_c = self
            .cpu_temp_path
            .as_ref()
            .and_then(|p| read_hwmon_temp_millic(&mut self.fd_cache, &mut self.scratch, p));
        let cpu_power_w = self.read_cpu_power(start);

        let processes = self.collect_process_list(&gpu_collect, total_cpu_delta, cpu_cores, start);
        if self.fd_cache.shed_epoch != self.last_shed_epoch {
            self.last_shed_epoch = self.fd_cache.shed_epoch;
            self.cgroup_collector.shed_fds(self.fd_cache.budget.cgroup);
        }
        let allowed_io_devs = collect_allowed_io_devs(&disk_devices, self.prev_disks.as_ref());
        let cgroups = self.cgroup_collector.collect(
            self.tick_counter,
            vmstat_rates.oom_kills_delta.unwrap_or(0),
            (!allowed_io_devs.is_empty()).then_some(allowed_io_devs.as_slice()),
            start,
            &mut self.scratch,
        );

        self.prev_total_ticks = Some(cpu_raw.aggregate.total);
        self.prev_cpu = Some(cpu_raw.clone());
        self.prev_disks = Some((next_disks, start));

        let gpus = gpu_collect.gpus;

        let (host_id, os_name, hardware_summary) =
            self.host_identity(gpus.first().map(|g| g.name.as_str()));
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
                temp_c: cpu_temp_c,
                power_w: cpu_power_w,
                psi: psi.cpu,
                irq_psi: psi.irq,
                run_queue_len: cpu_raw.run_queue_len,
            },
            memory,
            gpus,
            storage,
            network,
            frame: None,
            processes,
            collector_duration_us: elapsed_us,
            compacted_omitted_procs: 0,
            cgroups,
        })
    }

    fn diagnostic_hints(&self) -> Vec<(MetricId, MetricDiagnosticStatus, String)> {
        self.counter_outcomes.diagnostic_hints()
    }
}

struct GpuCollectResult {
    gpus: Vec<GpuMetrics>,
    nvml_proc_vram: HashMap<u32, u64>,
    drm_vram_used: Option<u64>,
    drm_vram_growth_epoch: Option<u64>,
    can_have_dri: bool,
}

impl LinuxCollector {
    fn collect_gpus(&mut self) -> GpuCollectResult {
        let can_have_dri = refresh_drm_discovery(
            &mut self.has_dev_dri,
            &mut self.drm_cards,
            &mut self.last_dev_dri_check_tick,
            self.tick_counter,
            || Path::new("/dev/dri").exists(),
            discover_drm_cards,
        );

        let mut gpus = read_amd_gpus(&self.drm_cards, &mut self.fd_cache, &mut self.scratch);
        let (drm_vram_used, drm_vram_growth_epoch) = if self.drm_cards.is_empty() {
            self.drm_vram_growth.reset();
            (None, None)
        } else {
            let vram_used = gpus
                .iter()
                .fold(0_u64, |acc, g| acc.saturating_add(g.vram_used.as_u64()));
            let epoch = self
                .drm_vram_growth
                .begin_tick(vram_used, self.tick_counter);
            (Some(vram_used), epoch)
        };

        let nvml_proc_vram = self
            .nvml
            .as_ref()
            .map_or_else(HashMap::new, |nvml| append_nvml_gpus(nvml, &mut gpus));
        GpuCollectResult {
            gpus,
            nvml_proc_vram,
            drm_vram_used,
            drm_vram_growth_epoch,
            can_have_dri,
        }
    }
}

fn refresh_drm_discovery<T>(
    has_dev_dri: &mut bool,
    drm_cards: &mut Vec<T>,
    last_check_tick: &mut u64,
    tick_counter: u64,
    probe_dev_dri: impl FnOnce() -> bool,
    discover_cards: impl FnOnce() -> Vec<T>,
) -> bool {
    if *has_dev_dri && !drm_cards.is_empty() {
        return true;
    }
    if tick_counter.saturating_sub(*last_check_tick) >= DEV_DRI_RECHECK_TICKS {
        *last_check_tick = tick_counter;
        if !*has_dev_dri {
            *has_dev_dri = probe_dev_dri();
        }
        if drm_cards.is_empty() {
            *drm_cards = discover_cards();
            if !drm_cards.is_empty() {
                *has_dev_dri = true;
            }
        }
    }
    *has_dev_dri
}

fn read_psi_file(
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
    path: &Path,
) -> (Option<PsiMetric>, Option<crate::LinuxProbeOutcome>) {
    match fd_cache.read_fixed_small_str(path, scratch) {
        Ok(text) => (parse_psi(text), None),
        Err(err) => (None, Some(crate::classify_io_error_kind(err.kind()))),
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct VmStatRates {
    pageouts_per_sec: Option<u64>,
    swap_in_pages_per_sec: Option<u64>,
    swap_out_pages_per_sec: Option<u64>,
    major_faults_per_sec: Option<u64>,
    oom_kills_delta: Option<u64>,
}

fn rate_from_opt(prev: Option<u64>, cur: Option<u64>, dt: f64) -> Option<u64> {
    let c = cur?;
    let Some(p) = prev else {
        return Some(0);
    };
    if dt <= 0.001 {
        return Some(0);
    }
    Some((c.saturating_sub(p) as f64 / dt).round() as u64)
}

fn compute_vmstat_rates(
    prev: Option<&(VmStatRaw, Instant)>,
    cur: Option<VmStatRaw>,
    page_size_bytes: u64,
    now: Instant,
) -> VmStatRates {
    let Some(c) = cur else {
        return VmStatRates::default();
    };
    let (p, dt) = prev.map_or((None, 0.0), |(prev_raw, prev_at)| {
        (Some(prev_raw), now.duration_since(*prev_at).as_secs_f64())
    });
    let swap_in_pages_per_sec = rate_from_opt(p.and_then(|v| v.pswpin), c.pswpin, dt);
    let swap_out_pages_per_sec = rate_from_opt(p.and_then(|v| v.pswpout), c.pswpout, dt);
    let major_faults_per_sec = rate_from_opt(p.and_then(|v| v.pgmajfault), c.pgmajfault, dt);
    let pageouts_per_sec = match (p.and_then(|v| v.pswpout), c.pswpout) {
        (Some(prev_pages), Some(cur_pages)) if dt > 0.001 => Some(
            (cur_pages
                .saturating_sub(prev_pages)
                .saturating_mul(page_size_bytes) as f64
                / dt) as u64,
        ),
        (_, Some(_)) => Some(0),
        _ => None,
    };
    let oom_kills_delta = match (p.and_then(|v| v.oom_kill), c.oom_kill) {
        (Some(prev_oom), Some(cur_oom)) => Some(cur_oom.saturating_sub(prev_oom)),
        (_, Some(_)) => Some(0),
        _ => None,
    };
    VmStatRates {
        pageouts_per_sec,
        swap_in_pages_per_sec,
        swap_out_pages_per_sec,
        major_faults_per_sec,
        oom_kills_delta,
    }
}

fn build_memory_metrics(
    mem_raw: MemInfoRaw,
    mem_psi: Option<PsiMetric>,
    vmstat: VmStatRates,
) -> MemoryMetrics {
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
        pageouts_per_sec: vmstat.pageouts_per_sec,
        pressure_pct,
        psi: mem_psi,
        swap_in_pages_per_sec: vmstat.swap_in_pages_per_sec,
        swap_out_pages_per_sec: vmstat.swap_out_pages_per_sec,
        major_faults_per_sec: vmstat.major_faults_per_sec,
        oom_kills_delta: vmstat.oom_kills_delta,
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

    let any_weighted = devices.iter().any(|d| d.weighted_io_time_ms.is_some());
    let Some((prev_map, prev_at)) = prev else {
        return (
            StorageMetrics {
                read_bytes_per_sec: 0,
                write_bytes_per_sec: 0,
                busy_pct: Percent::ZERO,
                await_ms: Millis::ZERO,
                psi,
                queue_depth: any_weighted.then_some(NonNegF32::ZERO),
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
                queue_depth: any_weighted.then_some(NonNegF32::ZERO),
            },
            next_map,
        );
    }

    let mut d_read_bytes = 0_u64;
    let mut d_write_bytes = 0_u64;
    let mut d_ios = 0_u64;
    let mut d_io_time_ms = 0_u64;
    let mut max_busy_pct = 0.0_f32;
    let mut max_queue_depth: Option<f32> = None;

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
        if let (Some(cur_w), Some(prev_w)) = (cur.weighted_io_time_ms, p.weighted_io_time_ms) {
            let d_weighted = cur_w.saturating_sub(prev_w) as f64;
            let qd = (d_weighted / (dt * 1000.0)) as f32;
            max_queue_depth = Some(max_queue_depth.map_or(qd, |prev_q| prev_q.max(qd)));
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
            queue_depth: max_queue_depth
                .or(any_weighted.then_some(0.0))
                .map(NonNegF32::new),
        },
        next_map,
    )
}

fn classify_physical_iface(name: &str) -> Option<InterfaceKind> {
    if is_virtual_iface_name(name) {
        return None;
    }
    let iface_dir = Path::new("/sys/class/net").join(name);
    if !iface_dir.join("device").exists() {
        return None;
    }
    if iface_dir.join("wireless").exists() {
        Some(InterfaceKind::Wireless)
    } else {
        Some(InterfaceKind::Physical)
    }
}

fn compute_net_deltas(
    prev: Option<&(HashMap<String, NetIfaceRaw>, Instant)>,
    ifaces: &[NetIfaceRaw],
    physical_cache: &mut HashMap<String, CachedIfaceKind>,
    tick_counter: u64,
    now: Instant,
) -> (NetworkMetrics, HashMap<String, NetIfaceRaw>) {
    compute_net_deltas_with(
        prev,
        ifaces,
        physical_cache,
        tick_counter,
        now,
        classify_physical_iface,
    )
}

fn compute_net_deltas_with(
    prev: Option<&(HashMap<String, NetIfaceRaw>, Instant)>,
    ifaces: &[NetIfaceRaw],
    physical_cache: &mut HashMap<String, CachedIfaceKind>,
    tick_counter: u64,
    now: Instant,
    mut classify: impl FnMut(&str) -> Option<InterfaceKind>,
) -> (NetworkMetrics, HashMap<String, NetIfaceRaw>) {
    let mut next_map = HashMap::with_capacity(ifaces.len());
    for iface in ifaces {
        if is_virtual_iface_name(&iface.name) {
            continue;
        }
        let cached_kind = match physical_cache.get(&iface.name).copied() {
            Some(entry)
                if tick_counter.saturating_sub(entry.checked_tick)
                    < IFACE_KIND_REVALIDATE_TICKS =>
            {
                entry.kind
            }
            _ => {
                let kind = classify(&iface.name);
                let _ = physical_cache.insert(
                    iface.name.clone(),
                    CachedIfaceKind {
                        kind,
                        checked_tick: tick_counter,
                    },
                );
                kind
            }
        };
        if let Some(kind) = cached_kind {
            let mut iface = iface.clone();
            iface.kind = kind;
            next_map.insert(iface.name.clone(), iface);
        }
    }
    physical_cache.retain(|name, _| ifaces.iter().any(|iface| iface.name == *name));
    // Container fallback: when no sysfs `device` NICs exist, keep non-virtual/non-loopback links.
    if next_map.is_empty() {
        for iface in ifaces {
            if !is_virtual_iface_name(&iface.name) {
                next_map.insert(iface.name.clone(), iface.clone());
            }
        }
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

fn read_hwmon_temp_millic(
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
    path: &Path,
) -> Option<Celsius> {
    let raw = fd_cache.read_fixed_small_str(path, scratch).ok()?;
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
        let busy_path = dev_dir.join("gpu_busy_percent");
        if !busy_path.exists() {
            continue;
        }
        let hwmon_dir = fs::read_dir(dev_dir.join("hwmon"))
            .ok()
            .and_then(|mut it| it.find_map(Result::ok))
            .map(|e| e.path());
        let (edge_temp_path, junction_temp_path, power_path, fan_rpm_path) = hwmon_dir
            .as_deref()
            .map_or((None, None, None, None), discover_hwmon_sensor_paths);
        let gpu_name = read_gpu_name(&dev_dir);
        let vram_total = fs::read_to_string(dev_dir.join("mem_info_vram_total"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        cards.push(DrmCardInfo {
            card_num,
            busy_path,
            vram_used_path: dev_dir.join("mem_info_vram_used"),
            vram_total,
            edge_temp_path,
            junction_temp_path,
            power_path,
            fan_rpm_path,
            name: gpu_name,
        });
    }

    cards.sort_by_key(|c| c.card_num);
    cards
}

fn discover_hwmon_sensor_paths(
    hwmon_dir: &Path,
) -> (
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
) {
    let mut edge = None;
    let mut junction = None;

    for idx in 1..=6 {
        let label_path = hwmon_dir.join(format!("temp{idx}_label"));
        let input_path = hwmon_dir.join(format!("temp{idx}_input"));
        if !input_path.exists() {
            continue;
        }
        if let Ok(label) = fs::read_to_string(&label_path) {
            match label.trim() {
                "edge" => edge = Some(input_path),
                "junction" => junction = Some(input_path),
                _ if idx == 1 && edge.is_none() => edge = Some(input_path),
                _ => {}
            }
        } else if idx == 1 && edge.is_none() {
            edge = Some(input_path);
        }
    }

    let power_avg = hwmon_dir.join("power1_average");
    let power_in = hwmon_dir.join("power1_input");
    let power_path = if power_avg.exists() {
        Some(power_avg)
    } else if power_in.exists() {
        Some(power_in)
    } else {
        None
    };

    let fan_in = hwmon_dir.join("fan1_input");
    let fan_rpm_path = fan_in.exists().then_some(fan_in);

    (edge, junction, power_path, fan_rpm_path)
}

fn read_amd_gpus(
    cards: &[DrmCardInfo],
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
) -> Vec<GpuMetrics> {
    let mut gpus = Vec::with_capacity(cards.len());

    for (seq_idx, card) in cards.iter().enumerate() {
        let busy_pct = fd_cache
            .read_fixed_small_str(&card.busy_path, scratch)
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map_or(Percent::ZERO, Percent::new);

        let vram_used = fd_cache
            .read_fixed_small_str(&card.vram_used_path, scratch)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let vram_total = card.vram_total;

        let temp_c = card
            .edge_temp_path
            .as_deref()
            .and_then(|p| read_hwmon_temp_millic(fd_cache, scratch, p));
        let junction_temp_c = card
            .junction_temp_path
            .as_deref()
            .and_then(|p| read_hwmon_temp_millic(fd_cache, scratch, p));
        let power_w = card
            .power_path
            .as_deref()
            .and_then(|p| fd_cache.read_fixed_small_str(p, scratch).ok())
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map(|uw| Watts::new(uw / 1_000_000.0));
        let fan_rpm = card
            .fan_rpm_path
            .as_deref()
            .and_then(|p| fd_cache.read_fixed_small_str(p, scratch).ok())
            .and_then(|s| s.trim().parse::<u32>().ok());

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

fn append_nvml_gpus(nvml: &nvml_wrapper::Nvml, gpus: &mut Vec<GpuMetrics>) -> HashMap<u32, u64> {
    use nvml_wrapper::bitmasks::device::ThrottleReasons;
    use nvml_wrapper::enums::device::UsedGpuMemory;

    let mut proc_vram: HashMap<u32, u64> = HashMap::new();
    let Ok(count) = nvml.device_count() else {
        return proc_vram;
    };
    let base_idx = gpus.len() as u32;
    let fault_mask = ThrottleReasons::HW_SLOWDOWN
        | ThrottleReasons::SW_THERMAL_SLOWDOWN
        | ThrottleReasons::HW_THERMAL_SLOWDOWN
        | ThrottleReasons::HW_POWER_BRAKE_SLOWDOWN;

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
        let fan_rpm = dev.fan_speed_rpm(0).ok();
        let throttled = dev
            .current_throttle_reasons()
            .is_ok_and(|r| r.intersects(fault_mask));

        let mut per_gpu_procs: HashMap<u32, u64> = HashMap::new();
        for p in dev
            .running_compute_processes()
            .into_iter()
            .flatten()
            .chain(dev.running_graphics_processes().into_iter().flatten())
        {
            if let UsedGpuMemory::Used(bytes) = p.used_gpu_memory {
                let slot = per_gpu_procs.entry(p.pid).or_insert(0);
                if bytes > *slot {
                    *slot = bytes;
                }
            }
        }
        for (pid, bytes) in per_gpu_procs {
            let slot = proc_vram.entry(pid).or_insert(0);
            *slot = slot.saturating_add(bytes);
        }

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

    proc_vram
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

struct ProcessCollectCtx<'a> {
    prev_ticks: &'a mut HashMap<(u32, u64), u64>,
    prev_io: &'a mut HashMap<(u32, u64), (u64, Instant)>,
    meta_cache: &'a mut HashMap<(u32, u64), CachedProcMeta>,
    known_kthreads: &'a mut HashSet<u32>,
    nvml_proc_vram: &'a HashMap<u32, u64>,
    fd_cache: &'a mut LinuxFdCache,
    scratch: &'a mut ScratchBuffers,
    total_cpu_delta: Option<u64>,
    cpu_cores: usize,
    page_size_bytes: u64,
    tick_counter: u64,
    drm_vram_growth_epoch: Option<u64>,
    can_have_dri: bool,
    now: Instant,
}

struct ProcTickState {
    live_keys: HashSet<(u32, u64)>,
    seen_kthreads: HashSet<u32>,
    vram_growth_deferred: bool,
}

fn collect_processes(ctx: &mut ProcessCollectCtx<'_>) -> (Vec<ProcessSample>, bool) {
    let Ok(entries) = ctx.fd_cache.read_dir_with_shed(Path::new("/proc")) else {
        return (Vec::new(), false);
    };

    let mut samples = Vec::with_capacity(256);
    let mut out = ProcTickState {
        live_keys: HashSet::with_capacity(256),
        seen_kthreads: HashSet::with_capacity(ctx.known_kthreads.len().max(256)),
        vram_growth_deferred: false,
    };
    let mut proc_dir = PathBuf::from("/proc");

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

        if ctx.known_kthreads.contains(&pid_raw)
            && (ctx.tick_counter.saturating_add(u64::from(pid_raw))) % 30 != 0
        {
            let _ = out.seen_kthreads.insert(pid_raw);
            continue;
        }

        proc_dir.push(pid_str);
        if let Some(sample) = collect_single_process(ctx, &mut proc_dir, pid, pid_raw, &mut out) {
            samples.push(sample);
        }
        let _ = proc_dir.pop();
    }

    ctx.prev_ticks.retain(|k, _| out.live_keys.contains(k));
    ctx.prev_io.retain(|k, _| out.live_keys.contains(k));
    ctx.meta_cache.retain(|k, _| out.live_keys.contains(k));
    ctx.known_kthreads.retain(|k| out.seen_kthreads.contains(k));
    ctx.fd_cache.retain_live(&out.live_keys);
    (samples, out.vram_growth_deferred)
}

fn collect_single_process(
    ctx: &mut ProcessCollectCtx<'_>,
    proc_dir: &mut PathBuf,
    pid: Pid,
    pid_raw: u32,
    out: &mut ProcTickState,
) -> Option<ProcessSample> {
    proc_dir.push("stat");
    let stat_opt = ctx.fd_cache.read_proc_stat(pid_raw, proc_dir, ctx.scratch);
    let _ = proc_dir.pop();
    let stat = stat_opt?;

    let is_kthread = is_kthread_stat(stat.pid, stat.ppid, stat.flags);
    if is_kthread {
        let _ = ctx.known_kthreads.insert(pid_raw);
        let _ = out.seen_kthreads.insert(pid_raw);
        return None;
    }
    let _ = ctx.known_kthreads.remove(&pid_raw);
    if stat.vsize == 0 {
        return None;
    }

    let parent_pid = stat.ppid;
    let stat_state = stat.state;
    let starttime = stat.starttime;
    let proc_tick_sum = stat.utime.saturating_add(stat.stime);
    let rss = stat.rss_pages.saturating_mul(ctx.page_size_bytes);
    let key = (pid_raw, starttime);
    let fresh_name: Option<Arc<str>> = match ctx.meta_cache.get(&key) {
        Some(existing) if existing.name.as_ref() == stat.comm => None,
        _ => Some(Arc::from(stat.comm)),
    };

    let _ = out.live_keys.insert(key);
    let prev_ticks_opt = ctx.prev_ticks.insert(key, proc_tick_sum);
    let d_proc = prev_ticks_opt.map_or(0, |prev| proc_tick_sum.saturating_sub(prev));
    let is_active_or_new = d_proc > 0 || prev_ticks_opt.is_none();

    let cpu_pct = match (prev_ticks_opt, ctx.total_cpu_delta) {
        (Some(_), Some(total_dt)) if total_dt > 0 => {
            NonNegF32::new(((d_proc as f32) / (total_dt as f32)) * (ctx.cpu_cores as f32) * 100.0)
        }
        _ => NonNegF32::ZERO,
    };

    let (meta, vram_deferred) = get_or_refresh_meta(
        ctx.meta_cache,
        key,
        proc_dir,
        fresh_name,
        MetaRefreshCtx {
            tick_counter: ctx.tick_counter,
            is_active_or_new,
            drm_vram_growth_epoch: ctx.drm_vram_growth_epoch,
            can_have_dri: ctx.can_have_dri,
        },
        ctx.fd_cache,
        ctx.scratch,
    );
    out.vram_growth_deferred |= vram_deferred;
    let mut io_sample = ProcIoSample {
        prev_io: ctx.prev_io,
        fd_cache: ctx.fd_cache,
        scratch: ctx.scratch,
        now: ctx.now,
        tick_counter: ctx.tick_counter,
    };
    let io_bps = sample_proc_io(
        &mut io_sample,
        proc_dir,
        key,
        meta,
        is_active_or_new,
        stat_state,
    );

    let (mut vram, stale_fds) =
        read_proc_drm_vram(proc_dir, &mut meta.dri_fds, ctx.fd_cache, ctx.scratch);
    if stale_fds && ctx.can_have_dri && !meta.denied.is_fd() {
        let (rescanned, denied) = scan_dri_fds(proc_dir, ctx.fd_cache, ctx.scratch);
        meta.dri_fds = rescanned;
        meta.denied.set_fd(denied);
        meta.last_fd_scan_tick = ctx.tick_counter;
        let (refreshed_vram, _) =
            read_proc_drm_vram(proc_dir, &mut meta.dri_fds, ctx.fd_cache, ctx.scratch);
        vram = refreshed_vram;
    }
    if let Some(&nvml_vram) = ctx.nvml_proc_vram.get(&pid_raw) {
        vram = vram.saturating_add(nvml_vram);
    }

    Some(ProcessSample {
        pid,
        ppid: parent_pid,
        name: Arc::clone(&meta.name),
        cmdline: Arc::clone(&meta.cmdline),
        cwd: meta.cwd.clone(),
        session_tag: meta.session_tag.clone(),
        cpu_pct,
        rss: Bytes(rss),
        vram: Bytes(vram),
        io_bytes_per_sec: io_bps,
    })
}

struct ProcIoSample<'a> {
    prev_io: &'a mut HashMap<(u32, u64), (u64, Instant)>,
    fd_cache: &'a mut LinuxFdCache,
    scratch: &'a mut ScratchBuffers,
    now: Instant,
    tick_counter: u64,
}

fn sample_proc_io(
    io: &mut ProcIoSample<'_>,
    proc_dir: &mut PathBuf,
    key: (u32, u64),
    meta: &mut CachedProcMeta,
    is_active_or_new: bool,
    stat_state: char,
) -> u64 {
    if meta.denied.is_io() {
        return 0;
    }
    let is_active = is_active_or_new || meta.last_io_bps > 0 || stat_state == 'D';
    let staggered = (io.tick_counter.saturating_add(u64::from(key.0))) % IDLE_IO_STAGGER_TICKS == 0;
    if !is_active && !staggered {
        return 0;
    }
    match collect_proc_io_rate(io, proc_dir, key, is_active) {
        Ok(rate) => {
            meta.last_io_bps = rate;
            rate
        }
        Err(perm_denied) => {
            if perm_denied {
                meta.denied.set_io(true);
            }
            meta.last_io_bps = 0;
            0
        }
    }
}

fn collect_proc_io_rate(
    io: &mut ProcIoSample<'_>,
    proc_dir: &mut PathBuf,
    key: (u32, u64),
    is_active: bool,
) -> Result<u64, bool> {
    proc_dir.push("io");
    let io_res = io
        .fd_cache
        .read_proc_io(key, proc_dir, is_active, io.tick_counter, io.scratch);
    let _ = proc_dir.pop();
    let io_text = match io_res {
        Ok(text) => text,
        Err(err) => return Err(err.kind() == std::io::ErrorKind::PermissionDenied),
    };
    let Some((read_b, write_b)) = parse_proc_io(io_text) else {
        return Ok(0);
    };
    let total_b = read_b.saturating_add(write_b);
    let prev_sample = io.prev_io.insert(key, (total_b, io.now));

    if let Some((prev_b, prev_at)) = prev_sample {
        let dt = io.now.duration_since(prev_at).as_secs_f64();
        if dt > 0.001 {
            return Ok((total_b.saturating_sub(prev_b) as f64 / dt) as u64);
        }
    }
    Ok(0)
}

#[derive(Clone, Copy)]
struct MetaRefreshCtx {
    tick_counter: u64,
    is_active_or_new: bool,
    drm_vram_growth_epoch: Option<u64>,
    can_have_dri: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriScanDecision {
    Scan,
    DeferVramGrowth,
    Skip,
}

fn decide_dri_fd_rescan(
    entry: &CachedProcMeta,
    pid_raw: u32,
    refresh: MetaRefreshCtx,
) -> DriScanDecision {
    if !refresh.can_have_dri {
        return DriScanDecision::Skip;
    }
    let fd_age = refresh.tick_counter.saturating_sub(entry.last_fd_scan_tick);
    let phase = refresh.tick_counter.saturating_add(u64::from(pid_raw));
    if entry.denied.is_fd() {
        return if fd_age >= DENIED_RETRY_TICKS && phase % DENIED_RETRY_TICKS == 0 {
            DriScanDecision::Scan
        } else {
            DriScanDecision::Skip
        };
    }
    let proc_age = refresh.tick_counter.saturating_sub(entry.first_seen_tick);
    let early_startup_scan = entry.dri_fds.is_empty()
        && refresh.is_active_or_new
        && ((proc_age == 1 && fd_age >= 1) || (proc_age == 3 && fd_age >= 2));
    let pending_vram_epoch = entry.dri_fds.is_empty()
        && (entry.pending_vram_growth
            || (refresh
                .drm_vram_growth_epoch
                .is_some_and(|epoch| entry.last_vram_growth_epoch < epoch)
                && refresh.is_active_or_new));
    let vram_growth_scan = pending_vram_epoch && fd_age >= 5;
    let fast_gpu_scan =
        entry.dri_fds.is_empty() && refresh.is_active_or_new && fd_age >= 15 && phase % 30 == 0;
    let slow_fd_scan = fd_age >= 60 && phase % 120 == 0;
    if early_startup_scan || vram_growth_scan || fast_gpu_scan || slow_fd_scan {
        DriScanDecision::Scan
    } else if pending_vram_epoch {
        DriScanDecision::DeferVramGrowth
    } else {
        DriScanDecision::Skip
    }
}

fn should_refresh_cwd(entry: &CachedProcMeta, pid_raw: u32, refresh: MetaRefreshCtx) -> bool {
    let cwd_age = refresh.tick_counter.saturating_sub(entry.last_refresh_tick);
    let phase = refresh.tick_counter.saturating_add(u64::from(pid_raw));
    if entry.denied.is_cwd() {
        return cwd_age >= DENIED_RETRY_TICKS && phase % DENIED_RETRY_TICKS == 0;
    }
    if refresh.is_active_or_new {
        cwd_age >= 5 && phase % ACTIVE_CWD_REFRESH_TICKS == 0
    } else {
        cwd_age >= 15 && phase % IDLE_CWD_REFRESH_TICKS == 0
    }
}

fn get_or_refresh_meta<'a>(
    cache: &'a mut HashMap<(u32, u64), CachedProcMeta>,
    key: (u32, u64),
    proc_dir: &mut PathBuf,
    fresh_name: Option<Arc<str>>,
    refresh: MetaRefreshCtx,
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
) -> (&'a mut CachedProcMeta, bool) {
    match cache.entry(key) {
        Entry::Occupied(occupied) => {
            let entry = occupied.into_mut();
            if let Some(name) = fresh_name {
                // Process `execve()` or `PR_SET_NAME` mutated image/env in place under the same `(pid, starttime)`.
                *entry = read_fresh_proc_meta(
                    proc_dir,
                    name,
                    refresh.tick_counter,
                    refresh.can_have_dri,
                    refresh.drm_vram_growth_epoch.unwrap_or(0),
                    fd_cache,
                    scratch,
                );
                return (entry, false);
            }
            let mut deferred = false;
            match decide_dri_fd_rescan(entry, key.0, refresh) {
                DriScanDecision::Scan => {
                    let (dri_fds, fd_denied) = scan_dri_fds(proc_dir, fd_cache, scratch);
                    entry.dri_fds = dri_fds;
                    entry.denied.set_fd(fd_denied);
                    entry.last_fd_scan_tick = refresh.tick_counter;
                    entry.pending_vram_growth = false;
                    if let Some(epoch) = refresh.drm_vram_growth_epoch {
                        entry.last_vram_growth_epoch = epoch;
                    }
                }
                DriScanDecision::DeferVramGrowth => {
                    entry.pending_vram_growth = true;
                    deferred = true;
                }
                DriScanDecision::Skip => {
                    if !entry.dri_fds.is_empty() {
                        entry.pending_vram_growth = false;
                    }
                }
            }
            if should_refresh_cwd(entry, key.0, refresh) {
                proc_dir.push("cwd");
                match fs::read_link(&*proc_dir) {
                    Ok(path) => {
                        entry.cwd = Some(Arc::from(path.to_string_lossy().as_ref()));
                        entry.denied.set_cwd(false);
                    }
                    Err(err) => {
                        entry
                            .denied
                            .set_cwd(err.kind() == std::io::ErrorKind::PermissionDenied);
                        entry.cwd = None;
                    }
                }
                let _ = proc_dir.pop();
                entry.last_refresh_tick = refresh.tick_counter;
            }
            (entry, deferred)
        }
        Entry::Vacant(vacant) => {
            let name = fresh_name.unwrap_or_else(|| Arc::from(""));
            (
                vacant.insert(read_fresh_proc_meta(
                    proc_dir,
                    name,
                    refresh.tick_counter,
                    refresh.can_have_dri,
                    refresh.drm_vram_growth_epoch.unwrap_or(0),
                    fd_cache,
                    scratch,
                )),
                false,
            )
        }
    }
}

fn read_fresh_proc_meta(
    proc_dir: &mut PathBuf,
    name: Arc<str>,
    tick_counter: u64,
    can_have_dri: bool,
    vram_growth_epoch: u64,
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
) -> CachedProcMeta {
    proc_dir.push("cmdline");
    let cmdline: Arc<str> = fd_cache
        .read_uncached_to_bytes(proc_dir, scratch)
        .map_or_else(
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
    let (cwd, cwd_denied) = match fs::read_link(&*proc_dir) {
        Ok(path) => (Some(Arc::from(path.to_string_lossy().as_ref())), false),
        Err(err) => (None, err.kind() == std::io::ErrorKind::PermissionDenied),
    };
    let _ = proc_dir.pop();

    proc_dir.push("environ");
    let session_tag = fd_cache
        .read_uncached_to_bytes(proc_dir, scratch)
        .ok()
        .and_then(parse_environ_session_tag)
        .map(Arc::from);
    let _ = proc_dir.pop();

    let (dri_fds, fd_denied) = if can_have_dri {
        scan_dri_fds(proc_dir, fd_cache, scratch)
    } else {
        (Vec::new(), false)
    };

    let mut denied = ProcDeniedFlags::default();
    denied.set_fd(fd_denied);
    denied.set_cwd(cwd_denied);
    CachedProcMeta {
        name,
        cmdline,
        session_tag,
        cwd,
        dri_fds,
        denied,
        last_io_bps: 0,
        first_seen_tick: tick_counter,
        last_refresh_tick: tick_counter,
        last_fd_scan_tick: tick_counter,
        last_vram_growth_epoch: vram_growth_epoch,
        pending_vram_growth: false,
    }
}

fn scan_dri_fds(
    proc_dir: &mut PathBuf,
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
) -> (Vec<OsString>, bool) {
    proc_dir.push("fd");
    let fd_dir = match fd_cache.read_dir_with_shed(&*proc_dir) {
        Ok(iter) => iter,
        Err(err) => {
            let _ = proc_dir.pop();
            return (
                Vec::new(),
                err.kind() == std::io::ErrorKind::PermissionDenied,
            );
        }
    };

    let mut candidates = Vec::new();
    for entry in fd_dir.flatten() {
        let fd_name = entry.file_name();
        proc_dir.push(&fd_name);
        let tgt_res = fs::read_link(&*proc_dir);
        let _ = proc_dir.pop();
        let Ok(target) = tgt_res else {
            continue;
        };
        if target.as_os_str().as_bytes().starts_with(b"/dev/dri/") {
            candidates.push(fd_name);
        }
    }
    let _ = proc_dir.pop();
    if candidates.is_empty() {
        return (candidates, false);
    }

    let mut supported = Vec::with_capacity(candidates.len());
    proc_dir.push("fdinfo");
    for fd_name in candidates {
        proc_dir.push(&fd_name);
        let read_res = fd_cache.read_uncached_small_str(proc_dir, scratch);
        let _ = proc_dir.pop();
        if let Ok(text) = read_res
            && parse_drm_fdinfo(text).has_drm_fields()
        {
            supported.push(fd_name);
        }
    }
    let _ = proc_dir.pop();
    (supported, false)
}

fn fd_still_points_to_dri(proc_dir: &mut PathBuf, fd_name: &OsString) -> bool {
    proc_dir.push("fd");
    proc_dir.push(fd_name);
    let still_dri = fs::read_link(&*proc_dir)
        .is_ok_and(|tgt| tgt.as_os_str().as_bytes().starts_with(b"/dev/dri/"));
    let _ = proc_dir.pop();
    let _ = proc_dir.pop();
    still_dri
}

fn read_proc_drm_vram(
    proc_dir: &mut PathBuf,
    dri_fds: &mut Vec<OsString>,
    fd_cache: &mut LinuxFdCache,
    scratch: &mut ScratchBuffers,
) -> (u64, bool) {
    if dri_fds.is_empty() {
        return (0, false);
    }

    let mut clients: HashMap<(String, String), u64> = HashMap::new();
    let mut stale_fds = false;
    let mut non_fdinfo_indices = Vec::new();
    proc_dir.push("fdinfo");
    for (idx, fd_name) in dri_fds.iter().enumerate() {
        proc_dir.push(fd_name);
        let read_res = fd_cache.read_uncached_small_str(proc_dir, scratch);
        let _ = proc_dir.pop();
        let Ok(text) = read_res else {
            stale_fds = true;
            continue;
        };
        let parsed = parse_drm_fdinfo(text);
        if !parsed.has_drm_fields() {
            non_fdinfo_indices.push(idx);
            continue;
        }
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

    for idx in non_fdinfo_indices.into_iter().rev() {
        let fd_name = dri_fds.swap_remove(idx);
        if !fd_still_points_to_dri(proc_dir, &fd_name) {
            stale_fds = true;
        }
    }

    (
        clients.into_values().fold(0_u64, u64::saturating_add),
        stale_fds,
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_unique_temp_dir(prefix: &str) -> TempDirGuard {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..1_000 {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = std::env::temp_dir().join(format!("{prefix}_{nanos}_{seq}"));
            let res = fs::create_dir(&candidate);
            match res {
                Ok(()) => return TempDirGuard(candidate),
                Err(ref err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => res.expect("create unique temp dir"),
            }
        }
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let fallback = std::env::temp_dir().join(format!("{prefix}_{nanos}_{seq}"));
        fs::create_dir(&fallback).expect("create unique temp dir fallback");
        TempDirGuard(fallback)
    }

    #[test]
    fn net_deltas_preserve_subsecond_drops_skip_virtual_and_prune_departed_nics() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(250);
        let mut cache = HashMap::new();
        let first = vec![
            NetIfaceRaw {
                name: String::from("eth0"),
                kind: baro_core::network::InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 1_000,
                recv_errs: 0,
                recv_drops: 0,
                send_bytes: 500,
                send_errs: 0,
                send_drops: 0,
            },
            NetIfaceRaw {
                name: String::from("veth1234"),
                kind: baro_core::network::InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 100,
                recv_errs: 0,
                recv_drops: 0,
                send_bytes: 100,
                send_errs: 0,
                send_drops: 0,
            },
            NetIfaceRaw {
                name: String::from("ephemeral0"),
                kind: baro_core::network::InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 10,
                recv_errs: 0,
                recv_drops: 0,
                send_bytes: 10,
                send_errs: 0,
                send_drops: 0,
            },
        ];

        let (_m0, prev_map) = compute_net_deltas(None, &first, &mut cache, 1, t0);
        assert!(!cache.contains_key("veth1234"));
        assert!(cache.contains_key("eth0"));
        assert!(cache.contains_key("ephemeral0"));

        let second = vec![
            NetIfaceRaw {
                name: String::from("eth0"),
                kind: baro_core::network::InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 2_000,
                recv_errs: 1,
                recv_drops: 2,
                send_bytes: 500,
                send_errs: 0,
                send_drops: 1,
            },
            NetIfaceRaw {
                name: String::from("veth1234"),
                kind: baro_core::network::InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 500,
                recv_errs: 99,
                recv_drops: 99,
                send_bytes: 500,
                send_errs: 0,
                send_drops: 0,
            },
        ];

        let (m1, prev_map2) = compute_net_deltas(Some(&(prev_map, t0)), &second, &mut cache, 2, t1);
        assert_eq!(m1.drops_per_sec, 12);
        assert_eq!(m1.errs_per_sec, 4);
        assert!(!cache.contains_key("ephemeral0"));
        assert!(!cache.contains_key("veth1234"));

        // Tiny warmup window (< 0.2s) clamps raw delta instead of amplifying 1 drop to 13/s.
        let t2 = t1 + Duration::from_millis(80);
        let third = vec![NetIfaceRaw {
            name: String::from("eth0"),
            kind: baro_core::network::InterfaceKind::Unknown,
            recv_packets: None,
            send_packets: None,
            recv_bytes: 2_100,
            recv_errs: 1,
            recv_drops: 3,
            send_bytes: 500,
            send_errs: 0,
            send_drops: 1,
        }];
        let (m2, _next) = compute_net_deltas(Some(&(prev_map2, t1)), &third, &mut cache, 3, t2);
        assert_eq!(m2.drops_per_sec, 1);
        assert_eq!(m2.errs_per_sec, 0);
    }

    #[test]
    fn non_fdinfo_drm_driver_does_not_loop_rescan_while_reused_fd_does() {
        let guard = make_unique_temp_dir("baro_dri_test");
        let base = &guard.0;

        fs::create_dir_all(base.join("fd")).expect("mkdir fd");
        fs::create_dir_all(base.join("fdinfo")).expect("mkdir fdinfo");
        symlink("/dev/dri/card0", base.join("fd/3")).expect("symlink card0");
        symlink("/dev/dri/renderD128", base.join("fd/4")).expect("symlink renderD128");
        fs::write(base.join("fdinfo/3"), "pos:\t0\nflags:\t02000002\n").expect("write fdinfo 3");
        fs::write(
            base.join("fdinfo/4"),
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:28:00.0\ndrm-client-id:\t9\ndrm-resident-vram:\t1024 MiB\n",
        )
        .expect("write fdinfo 4");

        let mut proc_dir = base.clone();
        let mut fd_cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();

        // scan_dri_fds filters out non-fdinfo fd 3 and keeps amdgpu fd 4.
        let (scanned, denied) = scan_dri_fds(&mut proc_dir, &mut fd_cache, &mut scratch);
        assert!(!denied);
        assert_eq!(scanned, vec![OsString::from("4")]);

        // Even if fd 3 is present in dri_fds while still pointing to /dev/dri/*,
        // read_proc_drm_vram drops it cleanly without flagging stale_fds = true.
        let mut dri_fds = vec![OsString::from("3"), OsString::from("4")];
        let (vram, stale) =
            read_proc_drm_vram(&mut proc_dir, &mut dri_fds, &mut fd_cache, &mut scratch);
        assert_eq!(vram, 1024 * 1024 * 1024);
        assert!(!stale);
        assert_eq!(dri_fds, vec![OsString::from("4")]);

        // If fd 4 is closed and reused for /dev/null (no drm-* keys), stale_fds = true triggers rescan.
        fs::remove_file(base.join("fd/4")).expect("unlink fd 4");
        symlink("/dev/null", base.join("fd/4")).expect("symlink null");
        fs::write(base.join("fdinfo/4"), "pos:\t0\nflags:\t02000002\n")
            .expect("overwrite fdinfo 4");
        let (vram2, stale2) =
            read_proc_drm_vram(&mut proc_dir, &mut dri_fds, &mut fd_cache, &mut scratch);
        assert_eq!(vram2, 0);
        assert!(stale2);
        assert_eq!(dri_fds, [] as [OsString; 0]);
    }

    #[test]
    fn active_d_state_process_is_not_staggered_to_zero_io() {
        let key = (42_u32, 999_u64);
        let guard = make_unique_temp_dir("baro_io_test");
        let base = &guard.0;
        fs::write(base.join("io"), "read_bytes: 1000\nwrite_bytes: 5000\n").expect("write io 1");

        let mut prev_io = HashMap::new();
        let mut fd_cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();
        let t0 = Instant::now();
        let mut meta = CachedProcMeta {
            name: Arc::from("dd"),
            cmdline: Arc::from("dd"),
            session_tag: None,
            cwd: None,
            dri_fds: Vec::new(),
            denied: ProcDeniedFlags::default(),
            last_io_bps: 0,
            first_seen_tick: 1,
            last_refresh_tick: 1,
            last_fd_scan_tick: 1,
            last_vram_growth_epoch: 0,
            pending_vram_growth: false,
        };
        let mut proc_dir = base.clone();
        let mut poll = |prev_io: &mut HashMap<(u32, u64), (u64, Instant)>,
                        meta: &mut CachedProcMeta,
                        tick: u64,
                        state: char| {
            sample_proc_io(
                &mut ProcIoSample {
                    prev_io,
                    fd_cache: &mut fd_cache,
                    scratch: &mut scratch,
                    now: t0 + Duration::from_secs(tick.saturating_sub(1)),
                    tick_counter: tick,
                },
                &mut proc_dir,
                key,
                meta,
                false,
                state,
            )
        };

        // Tick 1 (tick_counter=1, (1+42)%4 == 3): primes baseline on 'D' state despite !is_active_or_new.
        assert_eq!(poll(&mut prev_io, &mut meta, 1, 'D'), 0);
        assert!(prev_io.contains_key(&key));

        // Tick 2 (tick_counter=2 -> 1s dt): polled on 'D' state despite non-staggered parity.
        fs::write(base.join("io"), "read_bytes: 1000\nwrite_bytes: 1005000\n").expect("write io 2");
        assert_eq!(poll(&mut prev_io, &mut meta, 2, 'D'), 1_000_000);
        assert_eq!(meta.last_io_bps, 1_000_000);

        // Tick 3: after leaving 'D' to 'S' with 0 CPU ticks, last_io_bps > 0 keeps polling.
        fs::write(base.join("io"), "read_bytes: 1000\nwrite_bytes: 2005000\n").expect("write io 3");
        assert_eq!(poll(&mut prev_io, &mut meta, 3, 'S'), 1_000_000);

        // Tick 4: unchanged counters drop last_io_bps back to 0.
        assert_eq!(poll(&mut prev_io, &mut meta, 4, 'S'), 0);
        assert_eq!(meta.last_io_bps, 0);

        // Tick 5 (tick_counter=5, (5+42)%12 == 11): idle 'S' proc with last_io_bps == 0 skips read.
        fs::write(base.join("io"), "read_bytes: 1000\nwrite_bytes: 3005000\n").expect("write io 5");
        assert_eq!(poll(&mut prev_io, &mut meta, 5, 'S'), 0);
    }

    #[test]
    fn zombie_without_kthread_flag_is_excluded_without_caching_in_known_kthreads() {
        let guard = make_unique_temp_dir("baro_zombie_test");
        let base = &guard.0;
        let mut prev_ticks = HashMap::new();
        let mut prev_io = HashMap::new();
        let mut meta_cache = HashMap::new();
        let mut known_kthreads = HashSet::new();
        let nvml_proc_vram = HashMap::new();
        let mut fd_cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();
        let mut out = ProcTickState {
            live_keys: HashSet::new(),
            seen_kthreads: HashSet::new(),
            vram_growth_deferred: false,
        };

        // Userspace zombie ('Z', vsize=0, flags=0): excluded cleanly without kthread caching.
        fs::write(
            base.join("stat"),
            "500 (defunct_child) Z 1 500 500 0 -1 0 0 0 0 0 1 0 0 0 20 0 1 0 1234 0 0",
        )
        .expect("write zombie stat");
        let mut proc_dir = base.clone();
        let mut ctx = ProcessCollectCtx {
            prev_ticks: &mut prev_ticks,
            prev_io: &mut prev_io,
            meta_cache: &mut meta_cache,
            known_kthreads: &mut known_kthreads,
            nvml_proc_vram: &nvml_proc_vram,
            fd_cache: &mut fd_cache,
            scratch: &mut scratch,
            total_cpu_delta: Some(100),
            cpu_cores: 4,
            page_size_bytes: 4096,
            tick_counter: 1,
            drm_vram_growth_epoch: None,
            can_have_dri: true,
            now: Instant::now(),
        };
        let zombie = collect_single_process(
            &mut ctx,
            &mut proc_dir,
            Pid::new(500).expect("pid 500"),
            500,
            &mut out,
        );
        assert!(zombie.is_none());
        assert!(!ctx.known_kthreads.contains(&500));

        // Real kernel thread (PF_KTHREAD=0x0020_0000): excluded AND cached in known_kthreads.
        fs::write(
            base.join("stat"),
            "501 (kworker/0:0) I 2 0 0 0 -1 2097152 0 0 0 0 0 2 0 0 20 0 1 0 100 0 0",
        )
        .expect("write kthread stat");
        let kthread = collect_single_process(
            &mut ctx,
            &mut proc_dir,
            Pid::new(501).expect("pid 501"),
            501,
            &mut out,
        );
        assert!(kthread.is_none());
        assert!(ctx.known_kthreads.contains(&501));
        assert!(out.seen_kthreads.contains(&501));
    }

    #[test]
    fn late_opened_dri_fd_is_discovered_on_next_tick_and_on_vram_growth() {
        let guard = make_unique_temp_dir("baro_late_dri_test");
        let base = &guard.0;
        fs::create_dir_all(base.join("fd")).expect("mkdir fd");
        fs::create_dir_all(base.join("fdinfo")).expect("mkdir fdinfo");

        let mut proc_dir = base.clone();
        let mut fd_cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();
        let mut meta_cache = HashMap::new();
        let key1 = (42_u32, 100_u64);
        let ctx = |tick, epoch| MetaRefreshCtx {
            tick_counter: tick,
            is_active_or_new: true,
            drm_vram_growth_epoch: epoch,
            can_have_dri: true,
        };

        // Tick 1: process spawns without any DRM descriptors yet.
        let (m1, def1) = get_or_refresh_meta(
            &mut meta_cache,
            key1,
            &mut proc_dir,
            Some(Arc::from("ffmpeg")),
            ctx(1, None),
            &mut fd_cache,
            &mut scratch,
        );
        assert!(!def1);
        assert_eq!(m1.dri_fds, [] as [OsString; 0]);
        assert_eq!(m1.first_seen_tick, 1);

        // Process opens `/dev/dri/renderD128` after initial process creation.
        symlink("/dev/dri/renderD128", base.join("fd/4")).expect("symlink renderD128");
        fs::write(
            base.join("fdinfo/4"),
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:28:00.0\ndrm-client-id:\t42\ndrm-resident-vram:\t139888 KiB\n",
        )
        .expect("write fdinfo 4");

        // Tick 2: early startup scan discovers the late-opened DRM fd immediately.
        let (m2, def2) = get_or_refresh_meta(
            &mut meta_cache,
            key1,
            &mut proc_dir,
            None,
            ctx(2, None),
            &mut fd_cache,
            &mut scratch,
        );
        assert!(!def2);
        assert_eq!(m2.dri_fds, vec![OsString::from("4")]);
        let (vram1, stale1) =
            read_proc_drm_vram(&mut proc_dir, &mut m2.dri_fds, &mut fd_cache, &mut scratch);
        assert_eq!(vram1, 139_888 * 1024);
        assert!(!stale1);

        // Long-running active process ignores normal non-matching ticks, then rescans on VRAM growth.
        let key2 = (500_u32, 777_u64);
        let mut seeded = sample_meta(1);
        seeded.name = Arc::from("long_proc");
        seeded.cmdline = Arc::from("long_proc");
        seeded.last_refresh_tick = 90;
        seeded.last_fd_scan_tick = 90;
        let _ = meta_cache.insert(key2, seeded);
        let (m3, def3) = get_or_refresh_meta(
            &mut meta_cache,
            key2,
            &mut proc_dir,
            None,
            ctx(101, None),
            &mut fd_cache,
            &mut scratch,
        );
        assert!(!def3);
        assert_eq!(m3.dri_fds, [] as [OsString; 0]);

        let (m4, def4) = get_or_refresh_meta(
            &mut meta_cache,
            key2,
            &mut proc_dir,
            None,
            ctx(102, Some(1)),
            &mut fd_cache,
            &mut scratch,
        );
        assert!(!def4);
        assert_eq!(m4.dri_fds, vec![OsString::from("4")]);
        let (vram2, stale2) =
            read_proc_drm_vram(&mut proc_dir, &mut m4.dri_fds, &mut fd_cache, &mut scratch);
        assert_eq!(vram2, 139_888 * 1024);
        assert!(!stale2);
    }

    #[test]
    fn drm_vram_growth_retains_pending_epoch_across_fd_age_deferral_and_cooldown() {
        let mut tracker = DrmVramGrowthTracker::default();
        let mib = 1024 * 1024;

        // Tick 1 establishes baseline; tick 2 tiny jitter (< 4 MiB) does not trigger.
        assert_eq!(tracker.begin_tick(100 * mib, 1), None);
        assert_eq!(tracker.begin_tick(102 * mib, 2), None);

        // Tick 3: VRAM jumps +10 MiB, starting epoch 1, but a young active proc defers by FD age.
        let epoch1 = tracker.begin_tick(110 * mib, 3);
        assert_eq!(epoch1, Some(1));
        let mut young_proc = sample_meta(2);
        young_proc.last_fd_scan_tick = 2; // fd_age = 1 < 5
        assert_eq!(
            decide_dri_fd_rescan(
                &young_proc,
                5,
                MetaRefreshCtx {
                    tick_counter: 3,
                    is_active_or_new: true,
                    drm_vram_growth_epoch: epoch1,
                    can_have_dri: true,
                }
            ),
            DriScanDecision::Scan // early_startup_scan at proc_age=1
        );
        young_proc.last_fd_scan_tick = 3;
        young_proc.last_vram_growth_epoch = 0; // simulate a proc scanned right before spike (fd_age=1)
        assert_eq!(
            decide_dri_fd_rescan(
                &young_proc,
                5,
                MetaRefreshCtx {
                    tick_counter: 4,
                    is_active_or_new: true,
                    drm_vram_growth_epoch: epoch1,
                    can_have_dri: true,
                }
            ),
            DriScanDecision::DeferVramGrowth
        );
        tracker.finish_tick(110 * mib, 4, true);
        assert!(tracker.pending_rescan);
        assert_eq!(tracker.baseline, Some(100 * mib));
        assert_eq!(tracker.last_scan_tick, None);

        // Next tick (tick 8, fd_age = 5 >= 5): same epoch retries, scans, and commits baseline.
        assert_eq!(tracker.begin_tick(110 * mib, 8), epoch1);
        assert_eq!(
            decide_dri_fd_rescan(
                &young_proc,
                5,
                MetaRefreshCtx {
                    tick_counter: 8,
                    is_active_or_new: true,
                    drm_vram_growth_epoch: epoch1,
                    can_have_dri: true,
                }
            ),
            DriScanDecision::Scan
        );
        tracker.finish_tick(110 * mib, 8, false);
        assert_eq!(tracker.baseline, Some(110 * mib));
        assert_eq!(tracker.last_scan_tick, Some(8));

        // Inside cooldown (tick 14 < 8+10): growth is retained pending until tick 18.
        assert_eq!(tracker.begin_tick(130 * mib, 14), None);
        assert!(tracker.pending_rescan);
        assert_eq!(tracker.begin_tick(130 * mib, 18), Some(2));
        tracker.finish_tick(130 * mib, 18, false);

        // Drop lowers baseline cleanly and allows next growth after cooldown.
        assert_eq!(tracker.begin_tick(80 * mib, 19), None);
        assert_eq!(tracker.baseline, Some(80 * mib));
        assert_eq!(tracker.begin_tick(84 * mib, 28), Some(3));
    }

    #[test]
    fn drm_vram_growth_deferred_active_proc_rescans_after_becoming_idle() {
        let guard = make_unique_temp_dir("baro_vram_defer_idle");
        let base = &guard.0;
        fs::create_dir_all(base.join("fd")).expect("mkdir fd");
        fs::create_dir_all(base.join("fdinfo")).expect("mkdir fdinfo");
        symlink("/dev/dri/renderD128", base.join("fd/4")).expect("symlink renderD128");
        fs::write(
            base.join("fdinfo/4"),
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:28:00.0\ndrm-client-id:\t99\ndrm-resident-vram:\t64 MiB\n",
        )
        .expect("write fdinfo 4");
        let mut proc_dir = base.clone();
        let mut fd_cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();
        let mut cache = HashMap::new();
        let proc_key = (77_u32, 1000_u64);
        let mut seeded = sample_meta(1);
        seeded.last_fd_scan_tick = 3;
        let _ = cache.insert(proc_key, seeded);

        // Tick 4 (active, fd_age = 1 < 5): deferred and marks pending_vram_growth = true.
        let (e1, def1) = get_or_refresh_meta(
            &mut cache,
            proc_key,
            &mut proc_dir,
            None,
            MetaRefreshCtx {
                tick_counter: 4,
                is_active_or_new: true,
                drm_vram_growth_epoch: Some(1),
                can_have_dri: true,
            },
            &mut fd_cache,
            &mut scratch,
        );
        assert!(def1);
        assert!(e1.pending_vram_growth);
        assert_eq!(e1.dri_fds, Vec::<OsString>::new());

        // Tick 6 (now IDLE, fd_age = 3 < 5): stays deferred while pending_vram_growth holds.
        let (e2, def2) = get_or_refresh_meta(
            &mut cache,
            proc_key,
            &mut proc_dir,
            None,
            MetaRefreshCtx {
                tick_counter: 6,
                is_active_or_new: false,
                drm_vram_growth_epoch: Some(1),
                can_have_dri: true,
            },
            &mut fd_cache,
            &mut scratch,
        );
        assert!(def2);
        assert!(e2.pending_vram_growth);

        // Tick 8 (still IDLE, fd_age = 5 >= 5): rescans, discovers fd 4, and clears pending flag.
        let (e3, def3) = get_or_refresh_meta(
            &mut cache,
            proc_key,
            &mut proc_dir,
            None,
            MetaRefreshCtx {
                tick_counter: 8,
                is_active_or_new: false,
                drm_vram_growth_epoch: Some(1),
                can_have_dri: true,
            },
            &mut fd_cache,
            &mut scratch,
        );
        assert!(!def3);
        assert!(!e3.pending_vram_growth);
        assert_eq!(e3.last_vram_growth_epoch, 1);
        assert_eq!(e3.dri_fds, vec![OsString::from("4")]);
    }

    fn sample_meta(first_seen_tick: u64) -> CachedProcMeta {
        CachedProcMeta {
            name: Arc::from("worker"),
            cmdline: Arc::from("worker"),
            session_tag: None,
            cwd: None,
            dri_fds: Vec::new(),
            denied: ProcDeniedFlags::default(),
            last_io_bps: 0,
            first_seen_tick,
            last_refresh_tick: first_seen_tick,
            last_fd_scan_tick: first_seen_tick,
            last_vram_growth_epoch: 0,
            pending_vram_growth: false,
        }
    }

    #[test]
    fn dri_fd_rescan_respects_tightened_gating_and_periodic_denied_recovery() {
        let mut entry = sample_meta(10);
        let ctx = |tick, active, epoch, can_dri| MetaRefreshCtx {
            tick_counter: tick,
            is_active_or_new: active,
            drm_vram_growth_epoch: epoch,
            can_have_dri: can_dri,
        };

        // Tick 11 (proc_age=1): early startup scan fires once.
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(11, true, None, true)),
            DriScanDecision::Scan
        );
        entry.last_fd_scan_tick = 11;

        // Tick 12 (proc_age=2, fd_age=1): VRAM growth defers rather than scanning back-to-back.
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(12, true, Some(1), true)),
            DriScanDecision::DeferVramGrowth
        );

        // Tick 13 (proc_age=3, fd_age=2): second and final early startup probe fires.
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(13, true, None, true)),
            DriScanDecision::Scan
        );
        entry.last_fd_scan_tick = 13;

        // Without /dev/dri, rescans stay disabled.
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(115, true, Some(1), false)),
            DriScanDecision::Skip
        );

        // fd_denied skips before 60-tick staggered retry, then retries at (tick + 5) % 60 == 0.
        entry.denied.set_fd(true);
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(55, true, Some(1), true)),
            DriScanDecision::Skip
        );
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(115, true, Some(1), true)),
            DriScanDecision::Scan
        );
        entry.denied.set_fd(false);

        // Active fast_gpu_scan uses 30-tick cadence; slow_fd_scan uses 120-tick cadence.
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(35, true, None, true)),
            DriScanDecision::Skip
        );
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(55, true, None, true)),
            DriScanDecision::Scan
        );
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(55, false, None, true)),
            DriScanDecision::Skip
        );
        assert_eq!(
            decide_dri_fd_rescan(&entry, 5, ctx(115, false, None, true)),
            DriScanDecision::Scan
        );
    }

    #[test]
    fn cwd_refresh_respects_active_idle_cadences_and_periodic_denied_recovery() {
        let mut entry = sample_meta(10);
        let ctx = |tick, active| MetaRefreshCtx {
            tick_counter: tick,
            is_active_or_new: active,
            drm_vram_growth_epoch: None,
            can_have_dri: true,
        };

        // Active requires % 15 == 0 and cwd_age >= 5; idle requires % 30 == 0 and cwd_age >= 15.
        assert!(!should_refresh_cwd(&entry, 5, ctx(15, true)));
        assert!(should_refresh_cwd(&entry, 5, ctx(40, true)));
        assert!(!should_refresh_cwd(&entry, 5, ctx(40, false)));
        assert!(should_refresh_cwd(&entry, 5, ctx(55, false)));

        // cwd_denied skips before 60-tick staggered retry, then retries cleanly to allow recovery.
        entry.denied.set_cwd(true);
        assert!(!should_refresh_cwd(&entry, 5, ctx(55, true)));
        assert!(should_refresh_cwd(&entry, 5, ctx(115, false)));
    }

    #[test]
    fn drm_discovery_rechecks_periodically_for_hotplugged_dev_dri_and_late_sysfs_cards() {
        let mut has_dri = false;
        let mut cards: Vec<u32> = Vec::new();
        let mut last_check = 0;
        let mut dri_probes = 0_u32;
        let mut card_probes = 0_u32;

        // Before DEV_DRI_RECHECK_TICKS (30), neither probe runs.
        assert!(!refresh_drm_discovery(
            &mut has_dri,
            &mut cards,
            &mut last_check,
            29,
            || {
                dri_probes += 1;
                true
            },
            || {
                card_probes += 1;
                vec![0]
            },
        ));
        assert_eq!((dri_probes, card_probes), (0, 0));

        // Tick 30: /dev/dri appears, but sysfs DRM cards are not ready yet.
        assert!(refresh_drm_discovery(
            &mut has_dri,
            &mut cards,
            &mut last_check,
            30,
            || {
                dri_probes += 1;
                true
            },
            || {
                card_probes += 1;
                Vec::new()
            },
        ));
        assert_eq!((dri_probes, card_probes), (1, 1));
        assert!(has_dri);
        assert_eq!(cards, Vec::<u32>::new());

        // Tick 59: still inside 30-tick interval; no recheck yet.
        assert!(refresh_drm_discovery(
            &mut has_dri,
            &mut cards,
            &mut last_check,
            59,
            || {
                dri_probes += 1;
                true
            },
            || {
                card_probes += 1;
                vec![0]
            },
        ));
        assert_eq!((dri_probes, card_probes), (1, 1));

        // Tick 60: has_dev_dri is already true, yet empty cards still retries discover_cards().
        assert!(refresh_drm_discovery(
            &mut has_dri,
            &mut cards,
            &mut last_check,
            60,
            || {
                dri_probes += 1;
                true
            },
            || {
                card_probes += 1;
                vec![0]
            },
        ));
        assert_eq!((dri_probes, card_probes), (1, 2));
        assert_eq!(cards, vec![0]);

        // Tick 90: both has_dev_dri and cards are populated -> zero further probes.
        assert!(refresh_drm_discovery(
            &mut has_dri,
            &mut cards,
            &mut last_check,
            90,
            || {
                dri_probes += 1;
                false
            },
            || {
                card_probes += 1;
                Vec::new()
            },
        ));
        assert_eq!((dri_probes, card_probes), (1, 2));
    }

    #[test]
    fn net_deltas_cache_and_periodically_revalidate_interface_kinds() {
        let t0 = Instant::now();
        let mut cache = HashMap::new();
        let mut calls = 0_u32;
        let ifaces = vec![
            NetIfaceRaw {
                name: String::from("wlan0"),
                kind: InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 1_000,
                recv_errs: 0,
                recv_drops: 0,
                send_bytes: 500,
                send_errs: 0,
                send_drops: 0,
            },
            NetIfaceRaw {
                name: String::from("enp3s0"),
                kind: InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 2_000,
                recv_errs: 0,
                recv_drops: 0,
                send_bytes: 700,
                send_errs: 0,
                send_drops: 0,
            },
            NetIfaceRaw {
                name: String::from("dummy0"),
                kind: InterfaceKind::Unknown,
                recv_packets: None,
                send_packets: None,
                recv_bytes: 500,
                recv_errs: 0,
                recv_drops: 0,
                send_bytes: 500,
                send_errs: 0,
                send_drops: 0,
            },
        ];

        // Tick 1: classifies each non-virtual interface once.
        let (_m1, map1) = compute_net_deltas_with(None, &ifaces, &mut cache, 1, t0, |name| {
            calls += 1;
            match name {
                "wlan0" => Some(InterfaceKind::Wireless),
                "enp3s0" => Some(InterfaceKind::Physical),
                _ => None,
            }
        });
        assert_eq!(calls, 3);
        assert_eq!(
            map1.get("wlan0").map(|i| i.kind),
            Some(InterfaceKind::Wireless)
        );
        assert_eq!(
            map1.get("enp3s0").map(|i| i.kind),
            Some(InterfaceKind::Physical)
        );
        assert!(!map1.contains_key("dummy0"));

        // Tick 30 (< 60 ticks later): reuses cache with zero sysfs classifier calls.
        let (_m2, map2) = compute_net_deltas_with(
            Some(&(map1, t0)),
            &ifaces,
            &mut cache,
            30,
            t0 + Duration::from_secs(29),
            |_| {
                calls += 1;
                Some(InterfaceKind::Physical)
            },
        );
        assert_eq!(calls, 3);
        assert_eq!(
            map2.get("wlan0").map(|i| i.kind),
            Some(InterfaceKind::Wireless)
        );

        // Tick 61 (>= 60 ticks later): revalidates replaced NIC reusing the same name.
        let (_m3, map3) = compute_net_deltas_with(
            Some(&(map2, t0 + Duration::from_secs(29))),
            &ifaces,
            &mut cache,
            61,
            t0 + Duration::from_secs(60),
            |name| {
                calls += 1;
                match name {
                    "wlan0" => Some(InterfaceKind::Physical),
                    "enp3s0" => Some(InterfaceKind::Wireless),
                    _ => None,
                }
            },
        );
        assert_eq!(calls, 6);
        assert_eq!(
            map3.get("wlan0").map(|i| i.kind),
            Some(InterfaceKind::Physical)
        );
        assert_eq!(
            map3.get("enp3s0").map(|i| i.kind),
            Some(InterfaceKind::Wireless)
        );
    }

    fn write_in_place(path: &Path, content: &str) {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open existing file for in-place write");
        file.seek(SeekFrom::Start(0)).expect("seek start");
        file.write_all(content.as_bytes()).expect("write bytes");
        file.set_len(content.len() as u64).expect("truncate len");
    }

    fn format_fake_stat(
        pid: u32,
        comm: &str,
        parent_pid: u32,
        flags: u64,
        utime: u64,
        starttime: u64,
        vsize: u64,
    ) -> String {
        // Fields after `(comm)`: 0=state, 1=ppid, 6=flags, 11=utime, 12=stime, 19=starttime, 20=vsize, 21=rss.
        format!(
            "{pid} ({comm}) R {parent_pid} 1 1 0 -1 {flags} 0 0 0 0 {utime} 0 0 0 20 0 1 0 {starttime} {vsize} 1024\n"
        )
    }

    #[test]
    fn nofile_soft_limit_parser_and_budget_respect_headroom_and_bounds() {
        assert_eq!(
            parse_nofile_soft_limit(
                "Limit                     Soft Limit           Hard Limit           Units\n\
                 Max open files            524287               524288               files\n"
            ),
            Some(524_287)
        );
        assert_eq!(
            parse_nofile_soft_limit(
                "Max open files            1024                 4096                 files\n"
            ),
            Some(1024)
        );
        assert_eq!(
            parse_nofile_soft_limit(
                "Max open files            unlimited            unlimited            files\n"
            ),
            Some(usize::MAX)
        );
        assert_eq!(
            parse_nofile_soft_limit(
                "Max open files_extra      1024                 4096                 files\n"
            ),
            None
        );
        assert_eq!(parse_nofile_soft_limit(""), None);

        assert_eq!(
            FdBudget::from_soft_limit(256),
            FdBudget {
                fixed: 0,
                stat: 0,
                io: 0,
                cgroup: 0,
            }
        );
        assert_eq!(
            FdBudget::from_soft_limit(512),
            FdBudget {
                fixed: 32,
                stat: 126,
                io: 42,
                cgroup: 56,
            }
        );
        assert_eq!(
            FdBudget::from_soft_limit(1024),
            FdBudget {
                fixed: 64,
                stat: 252,
                io: 84,
                cgroup: 112,
            }
        );
        assert_eq!(
            FdBudget::from_soft_limit(4096),
            FdBudget {
                fixed: 64,
                stat: 1024,
                io: 384,
                cgroup: 384,
            }
        );
        assert_eq!(
            FdBudget::from_soft_limit(usize::MAX),
            FdBudget {
                fixed: 64,
                stat: 1024,
                io: 384,
                cgroup: 384,
            }
        );
    }

    #[test]
    fn pread_helpers_read_small_and_multi_chunk_files_without_offset_drift() {
        use std::fmt::Write as _;

        let guard = make_unique_temp_dir("baro_pread_chunks");
        let path = guard.0.join("big.txt");
        let mut payload = String::with_capacity(26_000);
        for idx in 0..400 {
            let _ = writeln!(
                payload,
                "line-{idx:04} 0123456789abcdef0123456789abcdef0123456789abcdef"
            );
        }
        payload.push_str("TAIL-MARKER\n");
        assert!(payload.len() > 20_000);
        fs::write(&path, &payload).expect("write big file");

        let file = File::open(&path).expect("open big file");
        let mut scratch = ScratchBuffers::new();
        for _ in 0..2 {
            scratch
                .fill_small_str_at_zero(&file)
                .expect("fill_small_str_at_zero");
            assert_eq!(scratch.text(), payload);
        }
        for _ in 0..2 {
            scratch
                .fill_to_string_at_zero(&file)
                .expect("fill_to_string_at_zero");
            assert_eq!(scratch.text(), payload);
        }

        let short = "updated-short-record\n";
        write_in_place(&path, short);
        scratch
            .fill_small_str_at_zero(&file)
            .expect("fill_small_str_at_zero after overwrite");
        assert_eq!(scratch.text(), short);
        scratch
            .fill_to_string_at_zero(&file)
            .expect("fill_to_string_at_zero after overwrite");
        assert_eq!(scratch.text(), short);
    }

    #[test]
    fn proc_fd_cache_reuses_fds_handles_pid_reuse_and_prunes_exited_entries() {
        let guard = make_unique_temp_dir("baro_proc_fd_cache");
        let stat_path = guard.0.join("stat");
        let io_path = guard.0.join("io");
        let kthread_path = guard.0.join("kthread_stat");
        let zombie_path = guard.0.join("zombie_stat");

        fs::write(
            &stat_path,
            format_fake_stat(42, "worker", 1, 0, 10, 100, 4096),
        )
        .expect("write stat");
        fs::write(&io_path, "read_bytes: 100\nwrite_bytes: 200\n").expect("write io");
        fs::write(
            &kthread_path,
            format_fake_stat(43, "kworker", 2, PF_KTHREAD, 0, 50, 0),
        )
        .expect("write kthread");
        fs::write(
            &zombie_path,
            format_fake_stat(44, "defunct", 1, 0, 0, 60, 0),
        )
        .expect("write zombie");

        let mut cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();

        // Tick 1 caches stat and io FDs for normal user process.
        let s1 = cache
            .read_proc_stat(42, &stat_path, &mut scratch)
            .expect("stat tick 1");
        assert_eq!((s1.pid, s1.starttime, s1.utime), (42, 100, 10));
        let io1 = cache
            .read_proc_io((42, 100), &io_path, true, 1, &mut scratch)
            .expect("io tick 1");
        assert!(io1.contains("read_bytes: 100"));
        assert_eq!((cache.stat_fds.len(), cache.io_fds.len()), (1, 1));

        // In-place updates are observed through the cached FDs without adding entries.
        write_in_place(
            &stat_path,
            &format_fake_stat(42, "worker", 1, 0, 25, 100, 4096),
        );
        write_in_place(&io_path, "read_bytes: 500\nwrite_bytes: 600\n");
        let s2 = cache
            .read_proc_stat(42, &stat_path, &mut scratch)
            .expect("stat tick 2");
        assert_eq!((s2.pid, s2.starttime, s2.utime), (42, 100, 25));
        let io2 = cache
            .read_proc_io((42, 100), &io_path, true, 2, &mut scratch)
            .expect("io tick 2");
        assert!(io2.contains("read_bytes: 500"));
        assert_eq!((cache.stat_fds.len(), cache.io_fds.len()), (1, 1));

        // In-place starttime change (simulating PID reuse) evicts old stat + io FDs and reopens.
        let reuse_path = guard.0.join("reuse_stat");
        fs::write(&reuse_path, format_fake_stat(77, "old", 1, 0, 1, 200, 4096))
            .expect("write reuse_stat");
        let _ = cache
            .read_proc_stat(77, &reuse_path, &mut scratch)
            .expect("cache pid 77");
        let _ = cache
            .read_proc_io((77, 200), &io_path, true, 3, &mut scratch)
            .expect("cache pid 77 io");
        assert!(cache.stat_fds.contains_key(&77));
        assert!(cache.io_fds.contains_key(&(77, 200)));

        write_in_place(
            &reuse_path,
            &format_fake_stat(77, "new", 1, 0, 3, 555, 8192),
        );
        let reused = cache
            .read_proc_stat(77, &reuse_path, &mut scratch)
            .expect("reopen pid 77");
        assert_eq!(
            (reused.comm, reused.starttime, reused.utime),
            ("new", 555, 3)
        );
        assert_eq!(cache.stat_fds.get(&77).map(|e| e.starttime), Some(555));
        assert!(!cache.io_fds.contains_key(&(77, 200)));

        // Kthreads and vsize == 0 zombies are never cached in stat_fds.
        let _ = cache
            .read_proc_stat(43, &kthread_path, &mut scratch)
            .expect("read kthread");
        let _ = cache
            .read_proc_stat(44, &zombie_path, &mut scratch)
            .expect("read zombie");
        assert!(!cache.stat_fds.contains_key(&43));
        assert!(!cache.stat_fds.contains_key(&44));

        // retain_live prunes exited PIDs from both maps.
        let live_keys = HashSet::from([(42, 100)]);
        cache.retain_live(&live_keys);
        assert!(cache.stat_fds.contains_key(&42));
        assert!(cache.io_fds.contains_key(&(42, 100)));
        assert!(!cache.stat_fds.contains_key(&77));
    }

    #[test]
    fn proc_fd_cache_enforces_caps_without_stat_thrashing_and_prefers_active_io() {
        let guard = make_unique_temp_dir("baro_fd_caps");
        let p1 = guard.0.join("s1");
        let p2 = guard.0.join("s2");
        let p3 = guard.0.join("s3");
        let io1 = guard.0.join("io1");
        let io2 = guard.0.join("io2");

        fs::write(&p1, format_fake_stat(101, "a", 1, 0, 1, 10, 4096)).expect("s1");
        fs::write(&p2, format_fake_stat(102, "b", 1, 0, 1, 20, 4096)).expect("s2");
        fs::write(&p3, format_fake_stat(103, "c", 1, 0, 1, 30, 4096)).expect("s3");
        fs::write(&io1, "read_bytes: 1\nwrite_bytes: 1\n").expect("io1");
        fs::write(&io2, "read_bytes: 2\nwrite_bytes: 2\n").expect("io2");

        let mut cache = LinuxFdCache::new(FdBudget {
            fixed: 16,
            stat: 2,
            io: 1,
            cgroup: 0,
        });
        let mut scratch = ScratchBuffers::new();

        // stat_fds pins first two live PIDs and never thrashes when scanning a third.
        for _ in 0..2 {
            assert!(cache.read_proc_stat(101, &p1, &mut scratch).is_some());
            assert!(cache.read_proc_stat(102, &p2, &mut scratch).is_some());
            assert!(cache.read_proc_stat(103, &p3, &mut scratch).is_some());
            assert_eq!(cache.stat_fds.len(), 2);
            assert!(cache.stat_fds.contains_key(&101));
            assert!(cache.stat_fds.contains_key(&102));
            assert!(!cache.stat_fds.contains_key(&103));
        }

        // io_fds cap 1 refuses to evict an active peer (age < 2) but reclaims a stale idle slot.
        let _ = cache
            .read_proc_io((101, 10), &io1, true, 1, &mut scratch)
            .expect("io1 tick 1");
        assert!(cache.io_fds.contains_key(&(101, 10)));

        let _ = cache
            .read_proc_io((102, 20), &io2, true, 2, &mut scratch)
            .expect("io2 tick 2");
        assert_eq!(cache.io_fds.len(), 1);
        assert!(cache.io_fds.contains_key(&(101, 10)));

        let _ = cache
            .read_proc_io((102, 20), &io2, true, 3, &mut scratch)
            .expect("io2 tick 3");
        assert_eq!(cache.io_fds.len(), 1);
        assert!(cache.io_fds.contains_key(&(102, 20)));

        // Exhaustion shedding halves budgets under high soft limit and snaps to zero under low limit.
        cache.shed_with_soft_limit(4096);
        assert!(cache.is_empty());
        assert_eq!(
            cache.budget,
            FdBudget {
                fixed: 8,
                stat: 1,
                io: 0,
                cgroup: 0,
            }
        );
        cache.shed_with_soft_limit(12);
        assert_eq!(
            cache.budget,
            FdBudget {
                fixed: 0,
                stat: 0,
                io: 0,
                cgroup: 0,
            }
        );
    }

    #[test]
    fn fixed_fd_cache_reopens_after_replacement_and_reads_live_proc_self() {
        let guard = make_unique_temp_dir("baro_fixed_fd");
        let fixed = guard.0.join("sensor");
        fs::write(&fixed, "42000\n").expect("write sensor");

        let mut cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();
        cache.set_tick(1);
        assert_eq!(
            cache
                .read_fixed_small_str(&fixed, &mut scratch)
                .expect("sensor tick 1"),
            "42000\n"
        );
        assert_eq!(cache.fixed_fds.len(), 1);

        write_in_place(&fixed, "43500\n");
        cache.set_tick(2);
        assert_eq!(
            cache
                .read_fixed_small_str(&fixed, &mut scratch)
                .expect("sensor tick 2"),
            "43500\n"
        );
        assert_eq!(cache.fixed_fds.len(), 1);

        // Replacing the inode leaves the old FD readable until revalidation expires at +60 ticks.
        fs::remove_file(&fixed).expect("remove old sensor");
        fs::write(&fixed, "49000\n").expect("write replacement sensor");
        cache.set_tick(1 + FIXED_FD_REVALIDATE_TICKS);
        assert_eq!(
            cache
                .read_fixed_small_str(&fixed, &mut scratch)
                .expect("sensor after inode replacement"),
            "49000\n"
        );
        assert_eq!(cache.fixed_fds.len(), 1);

        // Live LinuxCollector collects two consecutive ticks via cached pread64 FDs within budget.
        let mut collector = LinuxCollector::new();
        let self_stat = fs::read_to_string("/proc/self/stat").expect("read /proc/self/stat");
        let self_pid = parse_proc_pid_stat_ref(&self_stat)
            .expect("parse /proc/self/stat")
            .pid;
        let snap1 = collector.collect().expect("collect tick 1");
        let snap2 = collector.collect().expect("collect tick 2");
        assert!(snap1.processes.iter().any(|p| p.pid.get() == self_pid));
        assert!(snap2.processes.iter().any(|p| p.pid.get() == self_pid));
        if collector.fd_cache.budget.fixed > 0 {
            assert!(
                collector
                    .fd_cache
                    .fixed_fds
                    .contains_key(Path::new("/proc/stat"))
            );
            assert!(
                collector
                    .fd_cache
                    .fixed_fds
                    .contains_key(Path::new("/proc/meminfo"))
            );
            assert!(
                collector
                    .fd_cache
                    .fixed_fds
                    .contains_key(Path::new("/proc/diskstats"))
            );
            assert!(
                collector
                    .fd_cache
                    .fixed_fds
                    .contains_key(Path::new("/proc/net/dev"))
            );
            assert!(
                collector
                    .fd_cache
                    .fixed_fds
                    .contains_key(Path::new("/proc/uptime"))
            );
        }
        assert!(collector.fd_cache.fixed_fds.len() <= collector.fd_cache.budget.fixed);
        assert!(collector.fd_cache.stat_fds.len() <= collector.fd_cache.budget.stat);
        assert!(collector.fd_cache.io_fds.len() <= collector.fd_cache.budget.io);
    }

    fn path_is_open_in_self(target: &Path) -> bool {
        let canonical = fs::canonicalize(target).expect("canonicalize target");
        let entries = fs::read_dir("/proc/self/fd").expect("read /proc/self/fd");
        entries
            .map(|entry| entry.expect("read /proc/self/fd entry"))
            .any(|entry| fs::read_link(entry.path()).is_ok_and(|link| link == canonical))
    }

    fn warm_cache_with_sensor(sensor: &Path) -> (LinuxFdCache, ScratchBuffers) {
        let mut cache = LinuxFdCache::new(FdBudget::from_soft_limit(4096));
        let mut scratch = ScratchBuffers::new();
        assert!(cache.read_fixed_small_str(sensor, &mut scratch).is_ok());
        assert!(!cache.is_empty());
        (cache, scratch)
    }

    #[test]
    fn fd_cache_sheds_and_retries_all_paths_and_clears_before_limit_probe() {
        let guard = make_unique_temp_dir("baro_emfile_shed");
        let base = &guard.0;
        let sensor = base.join("sensor");
        fs::write(&sensor, "1\n").expect("write sensor");
        fs::create_dir_all(base.join("fd")).expect("mkdir fd");
        fs::create_dir_all(base.join("fdinfo")).expect("mkdir fdinfo");
        fs::write(base.join("cmdline"), b"python3\0train.py\0").expect("write cmdline");
        fs::write(base.join("environ"), b"BARO_WORKLOAD=exp-1\0").expect("write environ");
        symlink("/dev/dri/renderD128", base.join("fd/4")).expect("symlink dri");
        fs::write(
            base.join("fdinfo/4"),
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:28:00.0\ndrm-client-id:\t4\ndrm-resident-vram:\t64 MiB\n",
        )
        .expect("write fdinfo");

        // 1. Kernel FD table confirms cached FD is closed BEFORE limit detection runs.
        let (mut cache, _scratch) = warm_cache_with_sensor(&sensor);
        assert!(path_is_open_in_self(&sensor));
        let mut saw_closed_in_detector = false;
        cache.shed_on_exhaustion_with(|| {
            saw_closed_in_detector = !path_is_open_in_self(&sensor);
            12
        });
        assert!(saw_closed_in_detector);
        assert!(cache.is_empty());
        assert_eq!(cache.budget, FdBudget::from_soft_limit(12));

        // 2. Directory enumeration sheds and succeeds on EMFILE.
        let (mut cache, _scratch) = warm_cache_with_sensor(&sensor);
        cache.emfile_countdown = Some(0);
        assert!(cache.read_dir_with_shed(base).is_ok());
        assert!(cache.is_empty());

        // 3. cmdline (countdown 0) and environ (countdown 1) shed and preserve real metadata.
        for (countdown, check_session) in [(0, false), (1, true)] {
            let (mut cache, mut scratch) = warm_cache_with_sensor(&sensor);
            let mut proc_dir = base.clone();
            cache.emfile_countdown = Some(countdown);
            let meta = read_fresh_proc_meta(
                &mut proc_dir,
                Arc::from("py"),
                1,
                false,
                0,
                &mut cache,
                &mut scratch,
            );
            assert_eq!(meta.cmdline.as_ref(), "python3 train.py");
            if check_session {
                assert_eq!(meta.session_tag.as_deref(), Some("baro:exp-1"));
            }
            assert!(cache.is_empty());
        }

        // 4. DRI fd scan (countdown 0 = fd dir, 1 = fdinfo open) and VRAM read shed cleanly.
        let mut proc_dir = base.clone();
        let mut dri_fds = Vec::new();
        for countdown in [0, 1] {
            let (mut cache, mut scratch) = warm_cache_with_sensor(&sensor);
            cache.emfile_countdown = Some(countdown);
            let (scanned, denied) = scan_dri_fds(&mut proc_dir, &mut cache, &mut scratch);
            assert!(!denied);
            assert_eq!(scanned, vec![OsString::from("4")]);
            assert!(cache.is_empty());
            dri_fds = scanned;
        }

        let (mut cache, mut scratch) = warm_cache_with_sensor(&sensor);
        cache.emfile_countdown = Some(0);
        let (vram, stale) =
            read_proc_drm_vram(&mut proc_dir, &mut dri_fds, &mut cache, &mut scratch);
        assert_eq!(vram, 64 * 1024 * 1024);
        assert!(!stale);
        assert!(cache.is_empty());
    }
}
