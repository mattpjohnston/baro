//! Pure, platform-independent parsers for Linux, macOS, and Windows host telemetry.

use std::collections::HashMap;
use std::hash::BuildHasher;

use baro_core::types::{
    Bytes, Celsius, FrameMetrics, GpuMetrics, Millis, NonNegF32, Percent, PsiMetric, Watts,
};

/// Raw cumulative CPU tick counts parsed from procfs stat lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuTicks {
    pub active: u64,
    pub total: u64,
}

impl CpuTicks {
    /// Computes percentage utilization between `self` (previous) and `current`.
    #[must_use]
    pub fn delta_percent(self, current: Self) -> Percent {
        let delta_total = current.total.saturating_sub(self.total);
        let delta_active = current.active.saturating_sub(self.active);
        Percent::from_ratio(delta_active, delta_total)
    }
}

/// Parsed aggregate CPU, per-core CPU, and run-queue state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CpuStatRaw {
    pub aggregate: CpuTicks,
    pub per_core: Vec<CpuTicks>,
    pub run_queue_len: u32,
}

/// Parsed memory counters in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemInfoRaw {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub active_anon_bytes: u64,
    pub cache_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

/// Per-device block storage cumulative counters from `diskstats`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiskDeviceRaw {
    pub major: u32,
    pub minor: u32,
    pub name: String,
    pub reads_completed: u64,
    pub read_time_ms: u64,
    pub writes_completed: u64,
    pub write_time_ms: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub io_ticks_ms: u64,
    /// Kernel field 11 (`weighted_io_time_ms`, 0-indexed column 13) when present.
    pub weighted_io_time_ms: Option<u64>,
}

/// Cumulative counters parsed from Linux `/proc/vmstat` (never fabricates zero for absent keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VmStatRaw {
    pub pswpin: Option<u64>,
    pub pswpout: Option<u64>,
    pub pgmajfault: Option<u64>,
    pub oom_kill: Option<u64>,
}

/// Parsed counters from a Linux cgroup v2 `cpu.stat` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CgroupCpuStatRaw {
    pub usage_usec: u64,
    pub throttled_usec: Option<u64>,
}

/// Parsed event counters from a Linux cgroup v2 `memory.events` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CgroupMemEventsRaw {
    pub high: u64,
    pub max: u64,
    pub oom_kill: u64,
}

/// Summed read/write byte counters from a Linux cgroup v2 `io.stat` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CgroupIoStatRaw {
    pub read_bytes: u64,
    pub write_bytes: u64,
}

/// Parses Linux `/proc/vmstat` without substituting zero for missing counters.
#[must_use]
pub fn parse_vmstat(content: &str) -> VmStatRaw {
    let mut out = VmStatRaw::default();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "pswpin" => out.pswpin = Some(val),
            "pswpout" => out.pswpout = Some(val),
            "pgmajfault" => out.pgmajfault = Some(val),
            "oom_kill" => out.oom_kill = Some(val),
            _ => {}
        }
    }
    out
}

/// Parses Linux cgroup v2 `cpu.stat`, requiring `usage_usec`.
#[must_use]
pub fn parse_cgroup_cpu_stat(content: &str) -> Option<CgroupCpuStatRaw> {
    let mut usage_usec = None;
    let mut throttled_usec = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "usage_usec" => usage_usec = Some(val),
            "throttled_usec" => throttled_usec = Some(val),
            _ => {}
        }
    }
    usage_usec.map(|usage_usec| CgroupCpuStatRaw {
        usage_usec,
        throttled_usec,
    })
}

/// Parses Linux cgroup v2 `memory.events` (`high`, `max`, `oom_kill`).
#[must_use]
pub fn parse_cgroup_memory_events(content: &str) -> CgroupMemEventsRaw {
    let mut out = CgroupMemEventsRaw::default();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "high" => out.high = val,
            "max" => out.max = val,
            "oom_kill" => out.oom_kill = val,
            _ => {}
        }
    }
    out
}

/// Sums `rbytes=` and `wbytes=` across all block devices listed in cgroup v2 `io.stat`.
#[must_use]
pub fn parse_cgroup_io_stat(content: &str) -> CgroupIoStatRaw {
    parse_cgroup_io_stat_filtered(content, None)
}

/// Sums `rbytes=` and `wbytes=` in cgroup v2 `io.stat`, optionally restricting to whole
/// physical block devices `(major, minor)` so zram/dm/loop traffic is not double-counted.
#[must_use]
pub fn parse_cgroup_io_stat_filtered(
    content: &str,
    allowed_devs: Option<&[(u32, u32)]>,
) -> CgroupIoStatRaw {
    let mut out = CgroupIoStatRaw::default();
    let filter = allowed_devs.filter(|devs| !devs.is_empty());
    for line in content.lines() {
        let mut tokens = line.split_whitespace();
        let Some(dev_token) = tokens.next() else {
            continue;
        };
        if let Some(devs) = filter {
            let Some((maj_s, min_s)) = dev_token.split_once(':') else {
                continue;
            };
            let (Ok(maj), Ok(min)) = (maj_s.parse::<u32>(), min_s.parse::<u32>()) else {
                continue;
            };
            if !devs.contains(&(maj, min)) {
                continue;
            }
        }
        for token in tokens {
            if let Some(raw) = token.strip_prefix("rbytes=")
                && let Ok(val) = raw.parse::<u64>()
            {
                out.read_bytes = out.read_bytes.saturating_add(val);
            } else if let Some(raw) = token.strip_prefix("wbytes=")
                && let Ok(val) = raw.parse::<u64>()
            {
                out.write_bytes = out.write_bytes.saturating_add(val);
            }
        }
    }
    out
}

/// Parses a single-integer cgroup v2 file such as `memory.current` or `memory.peak`,
/// returning `None` for `"max"` or malformed content.
#[must_use]
pub fn parse_cgroup_u64(content: &str) -> Option<u64> {
    let token = content.trim();
    if token.is_empty() || token == "max" {
        return None;
    }
    token.parse::<u64>().ok()
}

/// Per-interface cumulative network counters from `net/dev`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetIfaceRaw {
    pub name: String,
    pub kind: baro_core::network::InterfaceKind,
    pub recv_packets: Option<u64>,
    pub send_packets: Option<u64>,
    pub recv_bytes: u64,
    pub recv_errs: u64,
    pub recv_drops: u64,
    pub send_bytes: u64,
    pub send_errs: u64,
    pub send_drops: u64,
}

/// Parsed fields from a single DRM `fdinfo` descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DrmFdInfo {
    pub has_driver: bool,
    pub pdev: Option<String>,
    pub client_id: Option<String>,
    pub vram_bytes: u64,
    pub engine_ns: u64,
}

impl DrmFdInfo {
    /// Returns `true` when `fdinfo` exposed at least one DRM driver telemetry key.
    #[must_use]
    pub const fn has_drm_fields(&self) -> bool {
        self.has_driver
            || self.client_id.is_some()
            || self.pdev.is_some()
            || self.vram_bytes > 0
            || self.engine_ns > 0
    }
}

/// Borrowed zero-allocation view of per-process procfs `stat` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcPidStatRef<'a> {
    pub pid: u32,
    pub comm: &'a str,
    pub state: char,
    pub ppid: u32,
    pub flags: u64,
    pub utime: u64,
    pub stime: u64,
    pub starttime: u64,
    pub vsize: u64,
    pub rss_pages: u64,
}

/// Parsed fields from a single per-process procfs `stat` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcPidStatRaw {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    pub flags: u64,
    pub utime: u64,
    pub stime: u64,
    pub starttime: u64,
    pub vsize: u64,
    pub rss_pages: u64,
}

/// Parses a kernel PSI file (supporting blank lines and `full`-only streams like `irq`).
#[must_use]
pub fn parse_psi(content: &str) -> Option<PsiMetric> {
    let mut saw_any = false;
    let mut some_10 = None;
    let mut some_60 = None;
    let mut some_300 = None;
    let mut full_10 = Percent::ZERO;
    let mut full_60 = Percent::ZERO;
    let mut full_300 = Percent::ZERO;

    for line in content.lines() {
        let mut words = line.split_whitespace();
        let Some(kind) = words.next() else {
            continue;
        };
        if kind != "some" && kind != "full" {
            continue;
        }
        for token in words {
            if let Some(raw) = token.strip_prefix("avg10=")
                && let Ok(parsed) = raw.parse::<f32>()
            {
                let pct = Percent::new(parsed);
                if kind == "some" {
                    some_10 = Some(pct);
                } else {
                    full_10 = pct;
                }
                saw_any = true;
            } else if let Some(raw) = token.strip_prefix("avg60=")
                && let Ok(parsed) = raw.parse::<f32>()
            {
                let pct = Percent::new(parsed);
                if kind == "some" {
                    some_60 = Some(pct);
                } else {
                    full_60 = pct;
                }
                saw_any = true;
            } else if let Some(raw) = token.strip_prefix("avg300=")
                && let Ok(parsed) = raw.parse::<f32>()
            {
                let pct = Percent::new(parsed);
                if kind == "some" {
                    some_300 = Some(pct);
                } else {
                    full_300 = pct;
                }
                saw_any = true;
            }
        }
    }

    saw_any.then_some(PsiMetric {
        some_avg10: some_10,
        some_avg60: some_60,
        some_avg300: some_300,
        full_avg10: full_10,
        full_avg60: full_60,
        full_avg300: full_300,
    })
}

/// Parses procfs memory lines (KiB) into normalized byte quantities.
#[must_use]
pub fn parse_meminfo(content: &str) -> Option<MemInfoRaw> {
    let mut total_kib: Option<u64> = None;
    let mut free_kib: u64 = 0;
    let mut avail_kib: Option<u64> = None;
    let mut anon_pages_kib: Option<u64> = None;
    let mut active_anon_kib: u64 = 0;
    let mut inactive_anon_kib: u64 = 0;
    let mut buffers_kib: u64 = 0;
    let mut cached_kib: u64 = 0;
    let mut shmem_kib: u64 = 0;
    let mut sreclaimable_kib: u64 = 0;
    let mut swap_total_kib: u64 = 0;
    let mut swap_free_kib: u64 = 0;

    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(num_str) = rest.split_whitespace().next() else {
            continue;
        };
        let Ok(val) = num_str.parse::<u64>() else {
            continue;
        };

        match key {
            "MemTotal" => total_kib = Some(val),
            "MemFree" => free_kib = val,
            "MemAvailable" => avail_kib = Some(val),
            "AnonPages" => anon_pages_kib = Some(val),
            "Active(anon)" => active_anon_kib = val,
            "Inactive(anon)" => inactive_anon_kib = val,
            "Buffers" => buffers_kib = val,
            "Cached" => cached_kib = val,
            "Shmem" => shmem_kib = val,
            "SReclaimable" => sreclaimable_kib = val,
            "SwapTotal" => swap_total_kib = val,
            "SwapFree" => swap_free_kib = val,
            _ => {}
        }
    }

    let total = total_kib.filter(|&t| t > 0)?;
    let reclaimable_cached = cached_kib.saturating_sub(shmem_kib);
    let available = avail_kib.unwrap_or_else(|| {
        free_kib
            .saturating_add(buffers_kib)
            .saturating_add(reclaimable_cached)
    });
    let anon = anon_pages_kib.unwrap_or_else(|| active_anon_kib.saturating_add(inactive_anon_kib));
    let cache = buffers_kib
        .saturating_add(reclaimable_cached)
        .saturating_add(sreclaimable_kib);

    Some(MemInfoRaw {
        total_bytes: total.saturating_mul(1024),
        available_bytes: available.min(total).saturating_mul(1024),
        active_anon_bytes: anon.saturating_mul(1024),
        cache_bytes: cache.saturating_mul(1024),
        swap_total_bytes: swap_total_kib.saturating_mul(1024),
        swap_free_bytes: swap_free_kib.min(swap_total_kib).saturating_mul(1024),
    })
}

/// Parses aggregate and per-core CPU tick counters plus `procs_running`.
#[must_use]
pub fn parse_proc_stat(content: &str) -> Option<CpuStatRaw> {
    let mut aggregate = None;
    let mut per_core = Vec::new();
    let mut run_queue_len = 0_u32;

    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };

        if tag == "cpu" {
            aggregate = parse_cpu_tick_columns(parts);
        } else if let Some(rest) = tag.strip_prefix("cpu")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            if let Some(ticks) = parse_cpu_tick_columns(parts) {
                per_core.push(ticks);
            }
        } else if tag == "procs_running"
            && let Some(raw_q) = parts.next()
            && let Ok(q) = raw_q.parse::<u32>()
        {
            run_queue_len = q;
        }
    }

    aggregate.map(|agg| CpuStatRaw {
        aggregate: agg,
        per_core,
        run_queue_len,
    })
}

fn parse_cpu_tick_columns<'a>(mut cols: impl Iterator<Item = &'a str>) -> Option<CpuTicks> {
    let user: u64 = cols.next()?.parse().ok()?;
    let nice: u64 = cols.next()?.parse().ok()?;
    let system: u64 = cols.next()?.parse().ok()?;
    let idle: u64 = cols.next()?.parse().ok()?;
    let iowait: u64 = cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let irq: u64 = cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let softirq: u64 = cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let steal: u64 = cols.next().and_then(|s| s.parse().ok()).unwrap_or(0);

    let active = user
        .saturating_add(nice)
        .saturating_add(system)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    let total = active.saturating_add(idle).saturating_add(iowait);

    Some(CpuTicks { active, total })
}

/// Parses the leading uptime seconds value from procfs uptime text.
#[must_use]
pub fn parse_uptime_secs(content: &str) -> Option<u64> {
    let first = content.split_whitespace().next()?;
    let secs = first.parse::<f64>().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(secs as u64)
    } else {
        None
    }
}

/// Parses per-device block storage statistics while excluding partitions and `NVMe` multipath controllers.
#[must_use]
pub fn parse_diskstats(content: &str) -> Vec<DiskDeviceRaw> {
    let mut devices = Vec::new();

    for line in content.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(&dev_name) = cols.get(2) else {
            continue;
        };
        if cols.len() < 13 || !is_whole_block_device(dev_name) {
            continue;
        }

        let parse_col = |idx: usize| -> u64 {
            cols.get(idx)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        };

        devices.push(DiskDeviceRaw {
            major: cols
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0),
            minor: cols.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0),
            name: dev_name.to_string(),
            reads_completed: parse_col(3),
            read_bytes: parse_col(5).saturating_mul(512),
            read_time_ms: parse_col(6),
            writes_completed: parse_col(7),
            write_bytes: parse_col(9).saturating_mul(512),
            write_time_ms: parse_col(10),
            io_ticks_ms: parse_col(12),
            weighted_io_time_ms: cols.get(13).and_then(|s| s.parse::<u64>().ok()),
        });
    }

    devices
}

fn is_whole_block_device(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("dm-")
        || name.starts_with("md")
        || name.starts_with("sr")
    {
        return false;
    }
    if let Some(after_nvme) = name.strip_prefix("nvme") {
        // Filter multipath controller entries like `nvme0c0n1` (`c` before `n`).
        if after_nvme.contains('c') {
            return false;
        }
        if let Some((_, tail)) = name.rsplit_once('p')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        return true;
    }
    if name.starts_with("mmcblk")
        && let Some((_, tail)) = name.rsplit_once('p')
    {
        return tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit());
    }
    !(name.starts_with("sd")
        || name.starts_with("vd")
        || name.starts_with("hd")
        || name.starts_with("xvd"))
        || !name.bytes().last().is_some_and(|b| b.is_ascii_digit())
}

/// Identifies common virtual, container-bridge, and tunnel network interfaces across Linux and macOS.
#[must_use]
pub fn is_virtual_iface_name(name: &str) -> bool {
    name == "lo"
        || name == "lo0"
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("vnet")
        || name.starts_with("tailscale")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wg")
        || name.starts_with("utun")
        || name.starts_with("awdl")
        || name.starts_with("llw")
        || name.starts_with("bridge")
        || name.starts_with("gif")
        || name.starts_with("stf")
        || name.starts_with("anpi")
        || name.starts_with("ap")
        || name.starts_with("vhci")
        || name.starts_with("feth")
        || name.starts_with("XHC")
        || name.starts_with("ipsec")
        || name.starts_with("vmnet")
        || name.starts_with("vmenet")
        || name.starts_with("pktap")
}

/// Parses per-interface network counters from `net/dev`.
#[must_use]
pub fn parse_net_dev(content: &str) -> Vec<NetIfaceRaw> {
    let mut ifaces = Vec::new();

    for line in content.lines() {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 12 {
            continue;
        }

        let values: Option<Vec<u64>> = [0, 1, 2, 3, 8, 9, 10, 11]
            .iter()
            .map(|idx| cols.get(*idx).and_then(|value| value.parse().ok()))
            .collect();
        let Some(values) = values else { continue };
        if let [
            recv_bytes,
            recv_packets,
            recv_errs,
            recv_drops,
            send_bytes,
            send_packets,
            send_errs,
            send_drops,
        ] = values.as_slice()
        {
            ifaces.push(NetIfaceRaw {
                name: iface.to_string(),
                kind: baro_core::network::InterfaceKind::Unknown,
                recv_packets: Some(*recv_packets),
                send_packets: Some(*send_packets),
                recv_bytes: *recv_bytes,
                recv_errs: *recv_errs,
                recv_drops: *recv_drops,
                send_bytes: *send_bytes,
                send_errs: *send_errs,
                send_drops: *send_drops,
            });
        }
    }

    ifaces
}

/// Parses a single Linux DRM `fdinfo` descriptor including `drm-pdev`, `drm-client-id`, VRAM, and engines.
#[must_use]
pub fn parse_drm_fdinfo(content: &str) -> DrmFdInfo {
    let mut info = DrmFdInfo::default();
    let mut resident_vram = None;
    let mut memory_vram = 0_u64;

    for line in content.lines() {
        let Some((key_raw, val_raw)) = line.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim();

        match key {
            "drm-driver" if !val.is_empty() => info.has_driver = true,
            "drm-pdev" if !val.is_empty() => info.pdev = Some(val.to_string()),
            "drm-client-id" if !val.is_empty() => info.client_id = Some(val.to_string()),
            "drm-resident-vram" => {
                resident_vram = Some(parse_sized_bytes(val));
            }
            "drm-memory-vram" => {
                memory_vram = parse_sized_bytes(val);
            }
            _ if key.starts_with("drm-engine-") => {
                let ns = val
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                info.engine_ns = info.engine_ns.saturating_add(ns);
            }
            _ => {}
        }
    }

    info.vram_bytes = resident_vram.unwrap_or(memory_vram);
    info
}

fn parse_sized_bytes(val: &str) -> u64 {
    let mut parts = val.split_whitespace();
    let Some(num) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return 0;
    };
    let mult = match parts.next().unwrap_or("B") {
        "KiB" | "kB" => 1024,
        "MiB" | "MB" => 1024 * 1024,
        "GiB" | "GB" => 1024 * 1024 * 1024,
        _ => 1,
    };
    num.saturating_mul(mult)
}

/// Parses a single process `stat` line cleanly in one pass with zero heap allocations.
#[must_use]
pub fn parse_proc_pid_stat_ref(content: &str) -> Option<ProcPidStatRef<'_>> {
    let open_paren = content.find('(')?;
    let close_paren = content.rfind(')')?;
    if close_paren <= open_paren {
        return None;
    }

    let proc_id = content.get(..open_paren)?.trim().parse::<u32>().ok()?;
    let comm = content.get(open_paren + 1..close_paren)?;
    let tail_str = content.get(close_paren + 1..)?;

    let mut state: Option<char> = None;
    let mut parent_pid: Option<u32> = None;
    let mut flags: u64 = 0;
    let mut utime: Option<u64> = None;
    let mut stime: Option<u64> = None;
    let mut starttime: u64 = 0;
    let mut vsize: u64 = 0;
    let mut rss_pages: u64 = 0;

    for (idx, tok) in tail_str.split_whitespace().enumerate() {
        match idx {
            0 => state = tok.chars().next(),
            1 => parent_pid = tok.parse::<u32>().ok(),
            6 => flags = tok.parse::<u64>().unwrap_or(0),
            11 => utime = tok.parse::<u64>().ok(),
            12 => stime = tok.parse::<u64>().ok(),
            19 => starttime = tok.parse::<u64>().unwrap_or(0),
            20 => vsize = tok.parse::<u64>().unwrap_or(0),
            21 => {
                rss_pages = tok.parse::<u64>().unwrap_or(0);
                break;
            }
            _ => {}
        }
    }

    Some(ProcPidStatRef {
        pid: proc_id,
        comm,
        state: state?,
        ppid: parent_pid?,
        flags,
        utime: utime?,
        stime: stime?,
        starttime,
        vsize,
        rss_pages,
    })
}

/// Parses a single process `stat` line into an owned [`ProcPidStatRaw`].
#[must_use]
pub fn parse_proc_pid_stat(content: &str) -> Option<ProcPidStatRaw> {
    let r = parse_proc_pid_stat_ref(content)?;
    Some(ProcPidStatRaw {
        pid: r.pid,
        comm: r.comm.to_string(),
        state: r.state,
        ppid: r.ppid,
        flags: r.flags,
        utime: r.utime,
        stime: r.stime,
        starttime: r.starttime,
        vsize: r.vsize,
        rss_pages: r.rss_pages,
    })
}

/// Parses process cumulative `read_bytes` and `write_bytes` from procfs `io`.
#[must_use]
pub fn parse_proc_io(content: &str) -> Option<(u64, u64)> {
    let mut read_bytes = None;
    let mut write_bytes = None;

    for line in content.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let trimmed = val.trim();
        match key {
            "read_bytes" => read_bytes = trimmed.parse::<u64>().ok(),
            "write_bytes" => write_bytes = trimmed.parse::<u64>().ok(),
            _ => {}
        }
    }

    Some((read_bytes?, write_bytes?))
}

/// Extracts generic terminal/multiplexer workload tag from NUL-delimited process environment bytes.
#[must_use]
pub fn parse_environ_session_tag(bytes: &[u8]) -> Option<String> {
    let mut baro_tag = None;
    let mut tmux_tag = None;
    let mut zellij_session = None;
    let mut zellij_pane = None;
    let mut rex_tag = None;

    for chunk in bytes.split(|b| *b == 0) {
        if let Some(val) = chunk.strip_prefix(b"BARO_WORKLOAD=") {
            baro_tag = non_empty_lossy(val).map(|v| format!("baro:{v}"));
        } else if let Some(val) = chunk.strip_prefix(b"TMUX_PANE=") {
            tmux_tag = non_empty_lossy(val).map(|v| format!("tmux:{v}"));
        } else if let Some(val) = chunk.strip_prefix(b"ZELLIJ_SESSION_NAME=") {
            zellij_session = non_empty_lossy(val);
        } else if let Some(val) = chunk.strip_prefix(b"ZELLIJ_PANE_ID=") {
            zellij_pane = non_empty_lossy(val);
        } else if let Some(val) = chunk.strip_prefix(b"REX_BLOCK=") {
            rex_tag = non_empty_lossy(val).map(|v| format!("rex:{v}"));
        }
    }

    let zellij_tag = match (zellij_session, zellij_pane) {
        (Some(sess), Some(pane)) => Some(format!("zellij:{sess}:{pane}")),
        (Some(sess), None) => Some(format!("zellij:{sess}")),
        (None, Some(pane)) => Some(format!("zellij:pane:{pane}")),
        (None, None) => None,
    };

    baro_tag.or(tmux_tag).or(zellij_tag).or(rex_tag)
}

fn non_empty_lossy(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Parsed executable path, full argument list, and workload session tag from macOS `KERN_PROCARGS2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosProcArgs {
    pub exec_path: String,
    pub cmdline: String,
    pub session_tag: Option<String>,
}

/// Parses a raw macOS `KERN_PROCARGS2` buffer (`argc` + `exec_path` + padding + `argv` + `envp`).
#[must_use]
pub fn parse_kern_procargs2(bytes: &[u8]) -> Option<MacosProcArgs> {
    const MAX_COLLECTED_ARGS: usize = 4096;

    let argc_bytes: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    let argc = i32::from_ne_bytes(argc_bytes);
    if argc < 0 {
        return None;
    }
    let total_args = usize::try_from(argc).ok()?;

    let mut cursor = 4_usize;
    let exec_tail = bytes.get(cursor..)?;
    let exec_nul = exec_tail.iter().position(|&b| b == 0)?;
    let exec_path = String::from_utf8_lossy(exec_tail.get(..exec_nul)?).into_owned();
    if exec_path.is_empty() {
        return None;
    }
    cursor = cursor.saturating_add(exec_nul).saturating_add(1);

    // `KERN_PROCARGS2` aligns `argv[0]` (or `envp[0]` when `argc == 0`) past NUL padding after `exec_path`.
    while bytes.get(cursor) == Some(&0) {
        cursor = cursor.saturating_add(1);
    }

    let mut argv_tokens = Vec::with_capacity(total_args.min(32));
    for arg_idx in 0..total_args {
        let Some(rem) = bytes.get(cursor..) else {
            break;
        };
        let Some(rel_nul) = rem.iter().position(|&b| b == 0) else {
            if arg_idx < MAX_COLLECTED_ARGS && !rem.is_empty() {
                argv_tokens.push(String::from_utf8_lossy(rem).into_owned());
            }
            cursor = bytes.len();
            break;
        };
        if arg_idx < MAX_COLLECTED_ARGS
            && rel_nul > 0
            && let Some(arg_bytes) = rem.get(..rel_nul)
        {
            argv_tokens.push(String::from_utf8_lossy(arg_bytes).into_owned());
        }
        cursor = cursor.saturating_add(rel_nul).saturating_add(1);
    }

    let cmdline = if argv_tokens.is_empty() {
        exec_path.clone()
    } else {
        argv_tokens.join(" ")
    };
    let session_tag = bytes.get(cursor..).and_then(parse_environ_session_tag);

    Some(MacosProcArgs {
        exec_path,
        cmdline,
        session_tag,
    })
}

/// Extracts owning PID from an `IOAccelerator` `IOUserClientCreator` string (`"pid 1234, AppName"`).
#[must_use]
pub fn parse_iokit_user_client_creator(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("pid ")?;
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let pid = rest.get(..digits_len)?.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

/// Converts an `IOReport` energy counter delta + unit string (`nJ`, `uJ`, `mJ`, `J`) into watts.
#[must_use]
pub fn ioreport_energy_to_watts(delta_raw: i64, unit: &str, dt_secs: f64) -> Option<f32> {
    if delta_raw < 0 || !dt_secs.is_finite() || dt_secs <= 0.001 {
        return None;
    }
    let scale = match unit.trim() {
        "nJ" => 1e-9,
        "uJ" | "\u{00B5}J" | "\u{03BC}J" => 1e-6,
        "mJ" => 1e-3,
        "J" => 1.0,
        _ => return None,
    };
    let watts = (delta_raw as f64) * scale / dt_secs;
    (watts.is_finite() && watts >= 0.0).then_some(watts as f32)
}

/// Energy channel classification for macOS `IOReport` `Energy Model` telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosEnergyChannel {
    Cpu,
    GpuPrimary,
    GpuFallback,
}

/// Classifies an `IOReport` `Energy Model` channel name, supporting single-die and multi-die Ultra layouts.
#[must_use]
pub fn classify_macos_energy_channel(name: &str) -> Option<MacosEnergyChannel> {
    if name == "CPU Energy" || name.ends_with(" CPU Energy") || name.ends_with("_CPU Energy") {
        Some(MacosEnergyChannel::Cpu)
    } else if name == "GPU Energy" || name.ends_with(" GPU Energy") || name.ends_with("_GPU Energy")
    {
        Some(MacosEnergyChannel::GpuPrimary)
    } else if name == "GPU" || name == "GPU0" {
        Some(MacosEnergyChannel::GpuFallback)
    } else {
        None
    }
}

/// Thermal and power source domain for an `AppleSMC` wattage rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosSmcPowerDomain {
    CpuOnly,
    PackageSoc,
}

const MACOS_CPU_ENERGY_STALL_MS: u64 = 2_800;

/// Tracks whether macOS `IOReport` `CPU Energy` is actively ticking or stalled at zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MacosCpuEnergyState {
    seen_nonzero: bool,
    stalled_ms: u64,
}

impl MacosCpuEnergyState {
    /// Updates liveness state with one `IOReport` `CPU Energy` sample in watts assuming a 1 s interval.
    pub fn record_sample(&mut self, cpu_w: Option<f32>) {
        self.record_sample_with_dt_ms(cpu_w, 1_000);
    }

    /// Updates liveness state with one `IOReport` `CPU Energy` sample and its elapsed interval in milliseconds.
    pub fn record_sample_with_dt_ms(&mut self, cpu_w: Option<f32>, dt_ms: u64) {
        if cpu_w.is_some_and(|w| w.is_finite() && w > 0.0) {
            self.seen_nonzero = true;
            self.stalled_ms = 0;
        } else {
            self.stalled_ms = self.stalled_ms.saturating_add(dt_ms.max(1));
        }
    }

    /// Returns `true` when `CPU Energy` has produced positive watts and has stayed stalled for less than `2.8 s`.
    #[must_use]
    pub const fn is_alive(self) -> bool {
        self.seen_nonzero && self.stalled_ms < MACOS_CPU_ENERGY_STALL_MS
    }
}

/// Validates a single `IOReport` CPU wattage reading, rejecting negative and non-finite values and normalizing `-0.0`.
#[must_use]
pub fn usable_ioreport_cpu_power_w(
    ioreport_cpu_w: Option<f32>,
    ioreport_cpu_alive: bool,
) -> Option<f32> {
    let w = ioreport_cpu_w?;
    if w.is_finite() && w >= 0.0 && (w > 0.0 || ioreport_cpu_alive) {
        Some(if w <= 0.0 { 0.0 } else { w })
    } else {
        None
    }
}

/// Selects live macOS CPU power watts, subtracting live GPU watts when falling back to SoC-wide `AppleSMC` rails.
#[must_use]
pub fn resolve_macos_cpu_power_w(
    ioreport_cpu_w: Option<f32>,
    ioreport_cpu_alive: bool,
    gpu_power_w: Option<f32>,
    smc_power: Option<(f32, MacosSmcPowerDomain)>,
) -> Option<f32> {
    if let Some(w) = usable_ioreport_cpu_power_w(ioreport_cpu_w, ioreport_cpu_alive) {
        return Some(w);
    }
    let (smc_w, domain) = smc_power?;
    if !smc_w.is_finite() || smc_w <= 0.0 {
        return None;
    }
    match domain {
        MacosSmcPowerDomain::CpuOnly => Some(smc_w),
        MacosSmcPowerDomain::PackageSoc => {
            let gpu_sub = gpu_power_w
                .filter(|&g| g.is_finite() && g >= 0.0)
                .unwrap_or(0.0);
            let adjusted = (smc_w - gpu_sub).max(0.0);
            Some(if adjusted <= 0.0 { 0.0 } else { adjusted })
        }
    }
}

/// Thermal domain for a macOS `IOHID` temperature sensor name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosTempKind {
    Cpu,
    Gpu,
}

/// Classifies an `IOHID` `Product` sensor name into CPU or GPU die telemetry while ignoring peripherals.
#[must_use]
pub fn classify_macos_temp_sensor(name: &str) -> Option<MacosTempKind> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.contains("nand")
        || lower.contains("battery")
        || lower.contains("charger")
        || lower.contains("gas gauge")
        || lower.contains("airflow")
        || lower.contains("palm")
        || lower.contains("trackpad")
        || lower.contains("display")
        || lower.contains("wifi")
    {
        return None;
    }
    if lower.contains("gpu") {
        return Some(MacosTempKind::Gpu);
    }
    if lower.starts_with("pmu tdie")
        || lower.starts_with("pacc mtr temp sensor")
        || lower.starts_with("eacc mtr temp sensor")
        || lower.starts_with("soc mtr temp sensor")
        || lower.contains("cpu")
        || lower.contains("die")
    {
        return Some(MacosTempKind::Cpu);
    }
    None
}

/// Returns `true` when `decode_smc_value` supports the 4CC `AppleSMC` data type.
#[must_use]
pub const fn is_supported_smc_data_type(data_type: [u8; 4]) -> bool {
    matches!(&data_type, b"flt " | b"fpe2" | b"sp78" | b"ui8 " | b"ui16")
}

/// Decodes an `AppleSMC` typed payload (`flt `, `fpe2`, `sp78`, `ui8 `, `ui16`) into `f32`.
#[must_use]
pub fn decode_smc_value(data_type: [u8; 4], bytes: &[u8]) -> Option<f32> {
    match &data_type {
        b"flt " => {
            let raw: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
            let val = f32::from_le_bytes(raw);
            (val.is_finite() && val >= 0.0).then_some(val)
        }
        b"fpe2" => {
            let raw: [u8; 2] = bytes.get(..2)?.try_into().ok()?;
            Some(f32::from(u16::from_be_bytes(raw)) / 4.0)
        }
        b"sp78" => {
            let raw: [u8; 2] = bytes.get(..2)?.try_into().ok()?;
            Some(f32::from(i16::from_be_bytes(raw)) / 256.0)
        }
        b"ui8 " => {
            let b0 = bytes.first().copied()?;
            Some(f32::from(b0))
        }
        b"ui16" => {
            let raw: [u8; 2] = bytes.get(..2)?.try_into().ok()?;
            Some(f32::from(u16::from_be_bytes(raw)))
        }
        _ => None,
    }
}

/// Activity Monitor-aligned macOS memory breakdown in bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacosMemBreakdown {
    pub active_anon_bytes: u64,
    pub wired_bytes: u64,
    pub compressed_bytes: u64,
    pub cache_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: Percent,
}

/// Computes normalized macOS memory quantities from `vm_statistics64` counters and page size.
#[must_use]
pub fn compute_macos_memory_breakdown(
    total_bytes: u64,
    page_size: u64,
    internal_pages: u64,
    purgeable_pages: u64,
    wire_pages: u64,
    compressor_pages: u64,
    external_pages: u64,
) -> MacosMemBreakdown {
    let active_anon_bytes = internal_pages
        .saturating_sub(purgeable_pages)
        .saturating_mul(page_size);
    let wired_bytes = wire_pages.saturating_mul(page_size);
    let compressed_bytes = compressor_pages.saturating_mul(page_size);
    let cache_bytes = external_pages
        .saturating_add(purgeable_pages)
        .saturating_mul(page_size);
    let used_bytes = active_anon_bytes
        .saturating_add(wired_bytes)
        .saturating_add(compressed_bytes)
        .min(total_bytes);
    let available_bytes = total_bytes.saturating_sub(used_bytes);
    let used_pct = Percent::from_ratio(used_bytes, total_bytes);

    MacosMemBreakdown {
        active_anon_bytes,
        wired_bytes,
        compressed_bytes,
        cache_bytes,
        used_bytes,
        available_bytes,
        used_pct,
    }
}

/// Maps macOS kernel `memorystatus_level` and `vm_pressure_level` onto `lens.rs` pressure thresholds (`65%`/`82%`).
#[must_use]
pub fn compute_macos_memory_pressure(
    memorystatus_level: Option<i32>,
    vm_pressure_level: Option<i32>,
    available_bytes: u64,
    total_bytes: u64,
) -> Percent {
    let raw_from_status = memorystatus_level.map(|lvl| (100 - lvl.clamp(0, 100)) as f32);
    match vm_pressure_level {
        Some(4) => Percent::new(raw_from_status.unwrap_or(90.0).max(85.0)),
        Some(2) => Percent::new(raw_from_status.unwrap_or(72.0).clamp(65.0, 81.0)),
        Some(1) => Percent::new(raw_from_status.map_or(0.0, |r| (r * 0.60).min(60.0))),
        _ => {
            if let Some(lvl) = memorystatus_level {
                // `memorystatus_level` reports % free pages; levels > 22% remain healthy (`< 65%` in `lens.rs`).
                let clamped = lvl.clamp(0, 100);
                let scaled = if clamped <= 10 {
                    82.0 + ((10 - clamped) as f32 / 10.0) * 18.0
                } else if clamped <= 22 {
                    65.0 + ((22 - clamped) as f32 / 12.0) * 16.0
                } else {
                    ((100 - clamped) as f32 / 78.0) * 60.0
                };
                Percent::new(scaled)
            } else {
                let avail_pct = Percent::from_ratio(available_bytes, total_bytes).value();
                if avail_pct < 10.0 {
                    Percent::new(((10.0 - avail_pct) / 10.0) * 100.0)
                } else {
                    Percent::ZERO
                }
            }
        }
    }
}

/// Converts summed `IOBlockStorageDriver` per-request nanoseconds over `dt_secs` into bounded busy %.
#[must_use]
pub fn macos_storage_busy_pct(total_time_ns: u64, dt_secs: f64) -> Percent {
    if total_time_ns == 0 || !dt_secs.is_finite() || dt_secs <= 0.001 {
        return Percent::ZERO;
    }
    // `IOBlockStorageDriver` sums concurrent I/O service times rather than wall busy ticks; compress queue depth via `1 - e^(-q)`.
    let avg_queue_depth = (total_time_ns as f64) / (dt_secs * 1_000_000_000.0);
    let busy = 100.0 * (1.0 - (-avg_queue_depth).exp());
    if busy.is_finite() && busy > 0.0 {
        Percent::new(busy as f32)
    } else {
        Percent::ZERO
    }
}

/// Darwin `if_msghdr2` routing structure size and field offsets for `NET_RT_IFLIST2` parsing.
pub mod macos_iflist2_abi {
    pub const IF_MSGHDR2_SIZE: usize = 160;
    pub const RTM_IFINFO2: u8 = 0x12;
    pub const IFF_LOOPBACK: i32 = 0x8;
    pub const AF_LINK: u8 = 18;
    pub const IFM_TYPE_OFF: usize = 3;
    pub const IFM_FLAGS_OFF: usize = 8;
    pub const IFM_SND_DROPS_OFF: usize = 24;
    pub const IFM_DATA_OFF: usize = 32;
    pub const IFI_IPACKETS_OFF: usize = IFM_DATA_OFF + 24;
    pub const IFI_OPACKETS_OFF: usize = IFM_DATA_OFF + 40;
    pub const IFI_TYPE_OFF: usize = IFM_DATA_OFF;
    pub const IFI_IERRORS_OFF: usize = IFM_DATA_OFF + 32;
    pub const IFI_OERRORS_OFF: usize = IFM_DATA_OFF + 48;
    pub const IFI_IBYTES_OFF: usize = IFM_DATA_OFF + 64;
    pub const IFI_OBYTES_OFF: usize = IFM_DATA_OFF + 72;
    pub const IFI_IQDROPS_OFF: usize = IFM_DATA_OFF + 96;
    pub const SDL_FAMILY_OFF: usize = 1;
    pub const SDL_NLEN_OFF: usize = 5;
    pub const SDL_DATA_OFF: usize = 8;
}

/// Parses a XNU `sysctl(NET_RT_IFLIST2)` stream containing interleaved `RTM_IFINFO2` and `RTM_NEWADDR` records.
#[must_use]
pub fn parse_macos_iflist2(buf: &[u8]) -> Vec<NetIfaceRaw> {
    use macos_iflist2_abi::{
        AF_LINK, IF_MSGHDR2_SIZE, IFF_LOOPBACK, IFI_IBYTES_OFF, IFI_IERRORS_OFF, IFI_IQDROPS_OFF,
        IFI_OBYTES_OFF, IFI_OERRORS_OFF, IFM_FLAGS_OFF, IFM_SND_DROPS_OFF, IFM_TYPE_OFF,
        RTM_IFINFO2, SDL_DATA_OFF, SDL_FAMILY_OFF, SDL_NLEN_OFF,
    };

    let mut out = Vec::new();
    let mut pos = 0_usize;

    while let Some(prefix) = buf.get(pos..pos.saturating_add(4)) {
        let msglen = usize::from(u16::from_ne_bytes([
            prefix.first().copied().unwrap_or(0),
            prefix.get(1).copied().unwrap_or(0),
        ]));
        let msg_type = prefix.get(IFM_TYPE_OFF).copied().unwrap_or(0);
        if msglen < 4 || pos.saturating_add(msglen) > buf.len() {
            break;
        }

        if msg_type == RTM_IFINFO2
            && msglen >= IF_MSGHDR2_SIZE
            && let Some(msg) = buf.get(pos..pos.saturating_add(msglen))
        {
            let flags = read_i32_ne(msg, IFM_FLAGS_OFF).unwrap_or(0);
            let msg_tail = msg.get(IF_MSGHDR2_SIZE..).unwrap_or(&[]);
            if (flags & IFF_LOOPBACK) == 0 && msg_tail.len() >= SDL_DATA_OFF {
                let sdl_family = msg_tail.get(SDL_FAMILY_OFF).copied().unwrap_or(0);
                let sdl_nlen = usize::from(msg_tail.get(SDL_NLEN_OFF).copied().unwrap_or(0));
                if sdl_family == AF_LINK
                    && sdl_nlen > 0
                    && let Some(name_bytes) =
                        msg_tail.get(SDL_DATA_OFF..SDL_DATA_OFF.saturating_add(sdl_nlen))
                {
                    let name = String::from_utf8_lossy(name_bytes).into_owned();
                    if !name.is_empty() && !is_virtual_iface_name(&name) {
                        let snd_drops = read_i32_ne(msg, IFM_SND_DROPS_OFF).unwrap_or(0);
                        out.push(NetIfaceRaw {
                            kind: match msg.get(macos_iflist2_abi::IFI_TYPE_OFF) {
                                Some(6) if name.starts_with("en") => {
                                    baro_core::network::InterfaceKind::Physical
                                }
                                Some(71) => baro_core::network::InterfaceKind::Wireless,
                                _ => baro_core::network::InterfaceKind::Unknown,
                            },
                            name,
                            recv_packets: read_u64_ne(msg, macos_iflist2_abi::IFI_IPACKETS_OFF),
                            send_packets: read_u64_ne(msg, macos_iflist2_abi::IFI_OPACKETS_OFF),
                            recv_bytes: read_u64_ne(msg, IFI_IBYTES_OFF).unwrap_or(0),
                            recv_errs: read_u64_ne(msg, IFI_IERRORS_OFF).unwrap_or(0),
                            recv_drops: read_u64_ne(msg, IFI_IQDROPS_OFF).unwrap_or(0),
                            send_bytes: read_u64_ne(msg, IFI_OBYTES_OFF).unwrap_or(0),
                            send_errs: read_u64_ne(msg, IFI_OERRORS_OFF).unwrap_or(0),
                            send_drops: u64::try_from(snd_drops).unwrap_or(0),
                        });
                    }
                }
            }
        }

        pos = pos.saturating_add(msglen);
    }

    out
}

fn read_i32_ne(buf: &[u8], off: usize) -> Option<i32> {
    let raw: [u8; 4] = buf.get(off..off.saturating_add(4))?.try_into().ok()?;
    Some(i32::from_ne_bytes(raw))
}

fn read_u64_ne(buf: &[u8], off: usize) -> Option<u64> {
    let raw: [u8; 8] = buf.get(off..off.saturating_add(8))?.try_into().ok()?;
    Some(u64::from_ne_bytes(raw))
}

/// Formats a Windows OS display label distinguishing Workstation (`product_type == 1`) from Server builds.
#[must_use]
pub fn format_windows_os_name(major: u32, minor: u32, build: u32, product_type: u8) -> String {
    const VER_NT_WORKSTATION: u8 = 1;
    let label = if product_type == VER_NT_WORKSTATION {
        if major == 10 && build >= 22_000 {
            String::from("Windows 11")
        } else if major == 10 {
            String::from("Windows 10")
        } else {
            format!("Windows {major}.{minor}")
        }
    } else if major == 10 {
        match build {
            14_393 => String::from("Windows Server 2016"),
            17_763 => String::from("Windows Server 2019"),
            20_348 => String::from("Windows Server 2022"),
            25_398 => String::from("Windows Server 23H2"),
            26_100 => String::from("Windows Server 2025"),
            _ => String::from("Windows Server"),
        }
    } else {
        format!("Windows Server {major}.{minor}")
    };
    format!("{label} ({build})")
}

/// Converts Windows 100-ns `IdleTime`, `KernelTime` (which includes `IdleTime`), and `UserTime`
/// into normalized [`CpuTicks`] (`active` vs `total`).
#[must_use]
pub const fn windows_cpu_ticks_from_100ns(
    idle_100ns: u64,
    kernel_100ns: u64,
    user_100ns: u64,
) -> CpuTicks {
    let kernel_busy = kernel_100ns.saturating_sub(idle_100ns);
    let active = kernel_busy.saturating_add(user_100ns);
    let total = active.saturating_add(idle_100ns);
    CpuTicks { active, total }
}

/// Source-tagged Windows CPU tick snapshot separating full multi-group per-core readings,
/// single-group aggregate-only `GetSystemTimes` fallbacks, and unavailable multi-group states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsCpuSample {
    PerCore {
        aggregate: CpuTicks,
        per_core: Vec<CpuTicks>,
    },
    AggregateOnly {
        aggregate: CpuTicks,
    },
    Unavailable,
}

/// Computes Windows aggregate and per-core CPU utilization deltas, resetting cleanly
/// whenever the sampling source or logical-core topology changes.
///
/// When `cur` is [`WindowsCpuSample::Unavailable`] (e.g., multi-group NT query failure on >64-core
/// hosts where `GetSystemTimes` only covers group 0), falls back to host-wide PDH CPU% if available.
#[must_use]
pub fn compute_windows_cpu_deltas(
    prev: Option<&WindowsCpuSample>,
    cur: &WindowsCpuSample,
    pdh_host_cpu_pct: Option<Percent>,
) -> (Percent, Vec<Percent>) {
    match (prev, cur) {
        (
            Some(WindowsCpuSample::PerCore {
                aggregate: prev_agg,
                per_core: prev_cores,
            }),
            WindowsCpuSample::PerCore {
                aggregate: cur_agg,
                per_core: cur_cores,
            },
        ) if prev_cores.len() == cur_cores.len() => {
            let total = prev_agg.delta_percent(*cur_agg);
            let per_core = prev_cores
                .iter()
                .zip(cur_cores.iter())
                .map(|(p, c)| p.delta_percent(*c))
                .collect();
            (total, per_core)
        }
        (
            Some(WindowsCpuSample::AggregateOnly {
                aggregate: prev_agg,
            }),
            WindowsCpuSample::AggregateOnly { aggregate: cur_agg },
        ) => (prev_agg.delta_percent(*cur_agg), Vec::new()),
        (_, WindowsCpuSample::PerCore { per_core, .. }) => {
            (Percent::ZERO, vec![Percent::ZERO; per_core.len()])
        }
        (_, WindowsCpuSample::AggregateOnly { .. }) => (Percent::ZERO, Vec::new()),
        (_, WindowsCpuSample::Unavailable) => {
            (pdh_host_cpu_pct.unwrap_or(Percent::ZERO), Vec::new())
        }
    }
}

/// Computed Windows physical RAM, pagefile, and commit-driven memory pressure breakdown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowsMemBreakdown {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: Percent,
    pub active_anon_bytes: u64,
    pub cache_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub pressure_pct: Percent,
}

/// Derives normalized memory and commit-pressure metrics from Windows `GlobalMemoryStatusEx`,
/// `GetPerformanceInfo`, and `EnumPageFilesW` counters without conflating Standby pages with
/// isolated file cache or inventing swap occupancy from commit charge.
#[must_use]
pub fn compute_windows_memory_breakdown(
    total_phys_bytes: u64,
    avail_phys_bytes: u64,
    commit_total_bytes: Option<u64>,
    commit_limit_bytes: Option<u64>,
    pagefile_total_bytes: u64,
    pagefile_used_bytes: u64,
) -> WindowsMemBreakdown {
    let available_bytes = avail_phys_bytes.min(total_phys_bytes);
    let used_bytes = total_phys_bytes.saturating_sub(available_bytes);
    // Windows `GlobalMemoryStatusEx`/`GetPerformanceInfo` measures total resident used RAM
    // (`total - available`) without separating anonymous working sets from kernel/file pages,
    // and `SystemCache` conflates Standby pages with file cache; report both breakdown fields
    // as unavailable (`0`) while `total`, `available`, and `used_pct` carry exact physical usage.
    let active_anon_bytes = 0;
    let cache_bytes = 0;

    let swap_total_bytes = pagefile_total_bytes;
    let swap_used_bytes = pagefile_used_bytes.min(swap_total_bytes);

    let used_pct = Percent::from_ratio(used_bytes, total_phys_bytes);
    let commit_pressure = match (commit_total_bytes, commit_limit_bytes) {
        (Some(commit_total), Some(commit_limit)) if commit_limit > 0 => {
            let commit_pct = Percent::from_ratio(commit_total, commit_limit).value();
            if commit_pct >= 92.0 {
                75.0 + ((commit_pct - 92.0) / 8.0) * 25.0
            } else if commit_pct >= 75.0 {
                35.0 + ((commit_pct - 75.0) / 17.0) * 40.0
            } else {
                commit_pct * 0.45
            }
        }
        _ => 0.0,
    };
    let phys_tight_pressure = if used_pct.value() >= 90.0 {
        65.0 + ((used_pct.value() - 90.0) / 10.0) * 35.0
    } else if used_pct.value() >= 82.0 {
        30.0 + ((used_pct.value() - 82.0) / 8.0) * 35.0
    } else {
        0.0
    };
    let pressure_pct = Percent::new(commit_pressure.max(phys_tight_pressure));

    WindowsMemBreakdown {
        total_bytes: total_phys_bytes,
        available_bytes,
        used_pct,
        active_anon_bytes,
        cache_bytes,
        swap_total_bytes,
        swap_used_bytes,
        pressure_pct,
    }
}

/// Returns `true` for Windows loopback, tunnel, NDIS filter, or virtual/container NICs.
///
/// Classifies strictly from NDIS flags, interface type, and adapter driver `description`
/// so user-edited friendly aliases on real physical NICs are never suppressed.
#[must_use]
pub fn is_virtual_windows_iface(
    if_type: u32,
    is_hardware: bool,
    is_filter: bool,
    description: &str,
) -> bool {
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;

    if is_filter || !is_hardware || matches!(if_type, IF_TYPE_SOFTWARE_LOOPBACK | IF_TYPE_TUNNEL) {
        return true;
    }
    let desc_low = description.to_ascii_lowercase();
    for needle in [
        "loopback",
        "vethernet",
        "hyper-v",
        "wsl",
        "tailscale",
        "wireguard",
        "wintun",
        "zerotier",
        "tap-windows",
        "vmware",
        "virtualbox",
        "teredo",
        "isatap",
        "6to4",
        "wan miniport",
        "kernel debug",
        "bluetooth",
        "npcap",
        "virtual",
    ] {
        if desc_low.contains(needle) {
            return true;
        }
    }
    false
}

/// Parsed identity of one Windows PDH `\GPU Engine(*)` instance string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdhGpuEngineInstance {
    pub pid: u32,
    pub luid: u64,
    pub phys: u32,
    pub eng: u32,
    pub engtype: String,
}

/// Packs a Windows `LUID` (`high_part`, `low_part`) into a stable `u64` key.
#[must_use]
pub const fn pack_windows_luid(high: i32, low: u32) -> u64 {
    ((high.cast_unsigned() as u64) << 32) | (low as u64)
}

/// Parses a Windows PDH `\GPU Engine(*)` instance name such as
/// `pid_4242_luid_0x00000000_0x00012345_phys_0_eng_0_engtype_3D`.
#[must_use]
pub fn parse_windows_pdh_gpu_engine_instance(instance: &str) -> Option<PdhGpuEngineInstance> {
    let rest = instance.strip_prefix("pid_")?;
    let (pid_str, rest) = rest.split_once("_luid_")?;
    let pid: u32 = pid_str.parse().ok()?;
    let (luid_part, rest) = rest.split_once("_phys_")?;
    let luid = parse_pdh_luid_pair(luid_part)?;
    let (phys_str, rest) = rest.split_once("_eng_")?;
    let phys: u32 = phys_str.parse().ok()?;
    let (eng_str, engtype) = rest.split_once("_engtype_")?;
    let eng: u32 = eng_str.parse().ok()?;
    if engtype.is_empty() {
        return None;
    }
    Some(PdhGpuEngineInstance {
        pid,
        luid,
        phys,
        eng,
        engtype: engtype.to_owned(),
    })
}

/// Parses a Windows PDH `\GPU Adapter Memory(*)` instance name such as
/// `luid_0x00000000_0x00012345_phys_0` into a packed `u64` adapter LUID.
#[must_use]
pub fn parse_windows_pdh_gpu_adapter_mem_instance(instance: &str) -> Option<u64> {
    let rest = instance.strip_prefix("luid_")?;
    let luid_part = rest.split_once("_phys_").map_or(rest, |(lhs, _)| lhs);
    parse_pdh_luid_pair(luid_part)
}

/// Parses a Windows PDH `\GPU Process Memory(*)` instance name such as
/// `pid_4242_luid_0x00000000_0x00012345_phys_0` into `(pid, packed_luid)`.
#[must_use]
pub fn parse_windows_pdh_gpu_mem_instance(instance: &str) -> Option<(u32, u64)> {
    let rest = instance.strip_prefix("pid_")?;
    let (pid_str, rest) = rest.split_once("_luid_")?;
    let pid: u32 = pid_str.parse().ok()?;
    let luid_part = rest.split_once("_phys_").map_or(rest, |(lhs, _)| lhs);
    let luid = parse_pdh_luid_pair(luid_part)?;
    Some((pid, luid))
}

fn parse_pdh_luid_pair(s: &str) -> Option<u64> {
    let (high_s, low_s) = s.split_once('_')?;
    let high_hex = high_s
        .strip_prefix("0x")
        .or_else(|| high_s.strip_prefix("0X"))?;
    let low_hex = low_s
        .strip_prefix("0x")
        .or_else(|| low_s.strip_prefix("0X"))?;
    let high = u32::from_str_radix(high_hex, 16).ok()?;
    let low = u32::from_str_radix(low_hex, 16).ok()?;
    Some((u64::from(high) << 32) | u64::from(low))
}

/// Aggregates WDDM `\GPU Engine(*)\Utilization Percentage` readings per adapter LUID using the
/// Windows Task Manager formula (sum per physical engine across PIDs, then max across engines).
#[must_use]
pub fn aggregate_windows_gpu_engine_busy(
    samples: &[(PdhGpuEngineInstance, f64)],
) -> HashMap<u64, Percent> {
    let mut per_engine: HashMap<(u64, u32, u32, &str), f64> = HashMap::new();
    for (inst, val) in samples {
        if !val.is_finite() || *val < 0.0 {
            continue;
        }
        let key = (inst.luid, inst.phys, inst.eng, inst.engtype.as_str());
        let entry = per_engine.entry(key).or_insert(0.0);
        *entry += *val;
    }

    let mut per_luid_max: HashMap<u64, f64> = HashMap::new();
    for ((luid, _, _, _), sum) in per_engine {
        let clamped = sum.clamp(0.0, 100.0);
        let entry = per_luid_max.entry(luid).or_insert(0.0);
        if clamped > *entry {
            *entry = clamped;
        }
    }

    per_luid_max
        .into_iter()
        .map(|(luid, pct)| (luid, Percent::new(pct as f32)))
        .collect()
}

/// Computes worst-drive storage busy percentage from PDH `\PhysicalDisk(*)\% Idle Time` instances,
/// skipping `_Total` so one saturated disk is never diluted by idle drives.
#[must_use]
pub fn aggregate_windows_disk_busy(idle_samples: &[(&str, f64)]) -> Percent {
    let mut max_busy = 0.0_f64;
    for &(name, idle_pct) in idle_samples {
        if name.eq_ignore_ascii_case("_Total") || !idle_pct.is_finite() {
            continue;
        }
        let busy = (100.0 - idle_pct).clamp(0.0, 100.0);
        if busy > max_busy {
            max_busy = busy;
        }
    }
    Percent::new(max_busy as f32)
}

/// Static DXGI hardware adapter identity cached between topology refreshes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDxgiAdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub luid: u64,
    pub vram_total_bytes: u64,
}

/// Live NVML adapter reading paired with PCI identity and driver model for DXGI matching.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowsNvmlGpuInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: Option<u32>,
    pub is_tcc: bool,
    pub busy_pct: Option<Percent>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub power_w: Option<Watts>,
    pub temp_c: Option<Celsius>,
    pub fan_rpm: Option<u32>,
    pub throttled: bool,
}

struct NvmlDxgiMatch {
    /// Verified unambiguous DXGI adapter LUID per NVML device (`None` for TCC or ambiguous twin boards).
    verified_luid_by_nvml: Vec<Option<u64>>,
    /// Per DXGI adapter: `(nvml_index, luid_verified)` when paired with an NVML device.
    dxgi_to_nvml: Vec<Option<(usize, bool)>>,
    /// Whether an NVML device was already emitted via a paired DXGI slot.
    nvml_paired: Vec<bool>,
}

fn subsys_compatible(nv_subsys: Option<u32>, dxgi_subsys: u32) -> bool {
    match nv_subsys.filter(|&s| s != 0) {
        Some(nv_s) if dxgi_subsys != 0 => nv_s == dxgi_subsys,
        _ => true,
    }
}

fn match_nvml_to_dxgi(
    dxgi_adapters: &[WindowsDxgiAdapterInfo],
    nvml_devices: &[WindowsNvmlGpuInfo],
) -> NvmlDxgiMatch {
    let mut state = NvmlDxgiMatch {
        verified_luid_by_nvml: vec![None; nvml_devices.len()],
        dxgi_to_nvml: vec![None; dxgi_adapters.len()],
        nvml_paired: vec![false; nvml_devices.len()],
    };
    let mut claimed_dxgi = vec![false; dxgi_adapters.len()];

    certify_exact_nvml_luids(dxgi_adapters, nvml_devices, &mut claimed_dxgi, &mut state);
    pair_remaining_nvml_twins(dxgi_adapters, nvml_devices, &mut claimed_dxgi, &mut state);
    state
}

/// Pass 1: certify a DXGI LUID ONLY when non-TCC NVML and DXGI share an exact nonzero
/// `(vendor_id, device_id, subsys_id)` AND no other compatible candidate (including missing/zero-subsys
/// wildcards) exists on either side.
fn certify_exact_nvml_luids(
    dxgi_adapters: &[WindowsDxgiAdapterInfo],
    nvml_devices: &[WindowsNvmlGpuInfo],
    claimed_dxgi: &mut [bool],
    state: &mut NvmlDxgiMatch,
) {
    for (nv_idx, nv) in nvml_devices.iter().enumerate() {
        if nv.is_tcc
            || state.nvml_paired.get(nv_idx).copied().unwrap_or(true)
            || nv.vendor_id == 0
            || nv.device_id == 0
        {
            continue;
        }
        let Some(subsys) = nv.subsys_id.filter(|&s| s != 0) else {
            continue;
        };
        let compat_dxgi: Vec<usize> = dxgi_adapters
            .iter()
            .enumerate()
            .filter_map(|(di, da)| {
                (!claimed_dxgi.get(di).copied().unwrap_or(true)
                    && da.vendor_id == nv.vendor_id
                    && da.device_id == nv.device_id
                    && subsys_compatible(Some(subsys), da.subsys_id))
                .then_some(di)
            })
            .collect();
        if compat_dxgi.len() != 1 {
            continue;
        }
        let Some(&di) = compat_dxgi.first() else {
            continue;
        };
        let Some(da) = dxgi_adapters.get(di) else {
            continue;
        };
        if da.subsys_id != subsys {
            continue;
        }
        let compat_nv_count = nvml_devices
            .iter()
            .enumerate()
            .filter(|(i, d)| {
                !state.nvml_paired.get(*i).copied().unwrap_or(true)
                    && !d.is_tcc
                    && d.vendor_id == da.vendor_id
                    && d.device_id == da.device_id
                    && subsys_compatible(d.subsys_id, da.subsys_id)
            })
            .count();
        if compat_nv_count == 1 {
            if let Some(c) = claimed_dxgi.get_mut(di) {
                *c = true;
            }
            if let Some(p) = state.nvml_paired.get_mut(nv_idx) {
                *p = true;
            }
            if let Some(slot) = state.verified_luid_by_nvml.get_mut(nv_idx) {
                *slot = Some(da.luid);
            }
            if let Some(slot) = state.dxgi_to_nvml.get_mut(di) {
                *slot = Some((nv_idx, true));
            }
        }
    }
}

/// Pass 2: pair remaining non-TCC boards for display without certifying LUIDs — constrained exact
/// subsys matches first, then constrained-to-wildcard, then wildcard-to-any, always rejecting conflicts.
fn pair_remaining_nvml_twins(
    dxgi_adapters: &[WindowsDxgiAdapterInfo],
    nvml_devices: &[WindowsNvmlGpuInfo],
    claimed_dxgi: &mut [bool],
    state: &mut NvmlDxgiMatch,
) {
    for tier in 0..3_u8 {
        for (nv_idx, nv) in nvml_devices.iter().enumerate() {
            if nv.is_tcc
                || state.nvml_paired.get(nv_idx).copied().unwrap_or(true)
                || nv.vendor_id == 0
                || nv.device_id == 0
            {
                continue;
            }
            let nv_sub = nv.subsys_id.filter(|&s| s != 0);
            if (tier < 2 && nv_sub.is_none()) || (tier == 2 && nv_sub.is_some()) {
                continue;
            }
            let twin = dxgi_adapters.iter().enumerate().find_map(|(di, da)| {
                if claimed_dxgi.get(di).copied().unwrap_or(true)
                    || da.vendor_id != nv.vendor_id
                    || da.device_id != nv.device_id
                    || !subsys_compatible(nv.subsys_id, da.subsys_id)
                {
                    return None;
                }
                let ok_tier = match tier {
                    0 => nv_sub.is_some_and(|s| da.subsys_id == s),
                    1 => da.subsys_id == 0,
                    _ => true,
                };
                ok_tier.then_some(di)
            });
            if let Some(di) = twin {
                if let Some(c) = claimed_dxgi.get_mut(di) {
                    *c = true;
                }
                if let Some(p) = state.nvml_paired.get_mut(nv_idx) {
                    *p = true;
                }
                if let Some(slot) = state.dxgi_to_nvml.get_mut(di) {
                    *slot = Some((nv_idx, false));
                }
            }
        }
    }
}

/// Merges NVML device telemetry with DXGI hardware adapters and WDDM PDH adapter metrics.
///
/// Reserves unique exact PCI `(vendor_id, device_id, subsys_id)` matches first, excludes TCC
/// devices from DXGI matching, preserves unmatched adapters, and only applies LUID-keyed PDH
/// fallback/deduplication when the DXGI adapter identity is unambiguous. Never sums per-process
/// WDDM dedicated usage into adapter VRAM (shared cross-process surfaces would double-count).
/// Returns `(gpus, verified_dxgi_luids_by_nvml_index)`.
#[must_use]
pub fn merge_windows_gpus<S1: BuildHasher, S2: BuildHasher>(
    dxgi_adapters: &[WindowsDxgiAdapterInfo],
    nvml_devices: &[WindowsNvmlGpuInfo],
    pdh_busy_by_luid: &HashMap<u64, Percent, S1>,
    pdh_adapter_vram_by_luid: &HashMap<u64, u64, S2>,
) -> (Vec<GpuMetrics>, Vec<Option<u64>>) {
    let matched = match_nvml_to_dxgi(dxgi_adapters, nvml_devices);

    let mut gpus = Vec::with_capacity(dxgi_adapters.len().max(nvml_devices.len()));
    for (di, da) in dxgi_adapters.iter().enumerate() {
        // DXGI can expose the Microsoft Basic Render Driver as a primary display without the software flag.
        if (da.vendor_id, da.device_id) == (0x1414, 0x008c) {
            continue;
        }
        let pdh_busy = pdh_busy_by_luid
            .get(&da.luid)
            .copied()
            .unwrap_or(Percent::ZERO);
        let pdh_vram = pdh_adapter_vram_by_luid.get(&da.luid).copied().unwrap_or(0);
        let index = u32::try_from(gpus.len()).unwrap_or(u32::MAX);

        // Only enrich a DXGI adapter row with per-device NVML sensors when LUID identity is verified;
        // ambiguous twins keep their exact LUID-keyed DXGI + PDH telemetry without duplicate rows.
        if let Some((nv_idx, true)) = matched.dxgi_to_nvml.get(di).copied().flatten()
            && let Some(nv) = nvml_devices.get(nv_idx)
        {
            let vram_total = nv.vram_total_bytes.unwrap_or(da.vram_total_bytes);
            let vram_used_raw = nv.vram_used_bytes.unwrap_or(pdh_vram);
            let vram_used = if vram_total > 0 {
                vram_used_raw.min(vram_total)
            } else {
                vram_used_raw
            };
            let busy_pct = nv.busy_pct.unwrap_or(pdh_busy);
            gpus.push(GpuMetrics {
                index,
                name: nv.name.clone(),
                busy_pct,
                vram_used: Bytes(vram_used),
                vram_total: Bytes(vram_total),
                power_w: nv.power_w,
                temp_c: nv.temp_c,
                junction_temp_c: None,
                fan_rpm: nv.fan_rpm,
                throttled: nv.throttled,
            });
        } else {
            let vram_used = if da.vram_total_bytes > 0 {
                pdh_vram.min(da.vram_total_bytes)
            } else {
                pdh_vram
            };
            gpus.push(GpuMetrics {
                index,
                name: da.name.clone(),
                busy_pct: pdh_busy,
                vram_used: Bytes(vram_used),
                vram_total: Bytes(da.vram_total_bytes),
                power_w: None,
                temp_c: None,
                junction_temp_c: None,
                fan_rpm: None,
                throttled: false,
            });
        }
    }

    // Preserve headless/TCC NVML compute devices not paired with any DXGI adapter.
    for (nv_idx, nv) in nvml_devices.iter().enumerate() {
        if matched.nvml_paired.get(nv_idx).copied().unwrap_or(false) {
            continue;
        }
        let vram_total = nv.vram_total_bytes.unwrap_or(0);
        let vram_used_raw = nv.vram_used_bytes.unwrap_or(0);
        let vram_used = if vram_total > 0 {
            vram_used_raw.min(vram_total)
        } else {
            vram_used_raw
        };
        gpus.push(GpuMetrics {
            index: u32::try_from(gpus.len()).unwrap_or(u32::MAX),
            name: nv.name.clone(),
            busy_pct: nv.busy_pct.unwrap_or(Percent::ZERO),
            vram_used: Bytes(vram_used),
            vram_total: Bytes(vram_total),
            power_w: nv.power_w,
            temp_c: nv.temp_c,
            junction_temp_c: None,
            fan_rpm: nv.fan_rpm,
            throttled: nv.throttled,
        });
    }

    (gpus, matched.verified_luid_by_nvml)
}

/// Per-device NVML process VRAM report paired with its matched DXGI adapter LUID (if any).
pub type NvmlDeviceProcVram<S = std::collections::hash_map::RandomState> =
    (Option<u64>, HashMap<u32, u64, S>);

/// Merges per-process VRAM across WDDM PDH `(pid, luid)` counters and NVML per-device reports.
///
/// Overlapping PDH and NVML readings for the same adapter LUID are deduplicated via `max`,
/// then disjoint adapters are summed per PID so multi-GPU workloads are never undercounted.
#[must_use]
pub fn merge_windows_process_vram<S1: BuildHasher, S2: BuildHasher>(
    pdh_by_pid_luid: &HashMap<(u32, u64), u64, S1>,
    nvml_per_device: &[NvmlDeviceProcVram<S2>],
) -> HashMap<u32, u64> {
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum AdapterKey {
        Luid(u64),
        UnmatchedNvml(usize),
    }

    let mut by_pid_adapter: HashMap<(u32, AdapterKey), u64> = HashMap::new();
    for (&(pid, luid), &bytes) in pdh_by_pid_luid {
        if bytes > 0 {
            let entry = by_pid_adapter
                .entry((pid, AdapterKey::Luid(luid)))
                .or_insert(0);
            *entry = (*entry).max(bytes);
        }
    }
    for (dev_idx, (matched_luid, dev_procs)) in nvml_per_device.iter().enumerate() {
        let key = matched_luid.map_or(AdapterKey::UnmatchedNvml(dev_idx), AdapterKey::Luid);
        for (&pid, &bytes) in dev_procs {
            if bytes > 0 {
                let entry = by_pid_adapter.entry((pid, key)).or_insert(0);
                *entry = (*entry).max(bytes);
            }
        }
    }

    let mut totals: HashMap<u32, u64> = HashMap::new();
    for ((pid, _), bytes) in by_pid_adapter {
        let entry = totals.entry(pid).or_insert(0);
        *entry = entry.saturating_add(bytes);
    }
    totals
}

/// Extracts Baro workload session tags (`BARO_WORKLOAD`, `TMUX_PANE`, `ZELLIJ_SESSION_NAME`, `REX_BLOCK`)
/// from a Windows UTF-16LE NUL-delimited process environment block.
///
/// Only parses NUL-terminated entries so a truncated remote memory read never yields a partial tag.
#[must_use]
pub fn parse_windows_utf16_environ_session_tag(words: &[u16]) -> Option<String> {
    let mut baro_wl: Option<String> = None;
    let mut rex_block: Option<String> = None;
    let mut tmux_pane: Option<String> = None;
    let mut zellij_session: Option<String> = None;
    let mut zellij_pane: Option<String> = None;

    let mut pos = 0_usize;
    while let Some(rem) = words.get(pos..) {
        let Some(nul_rel) = rem.iter().position(|&w| w == 0) else {
            // Trailing unterminated slice from a capped read: never fabricate a truncated tag.
            break;
        };
        if nul_rel == 0 {
            // Empty entry marks the double-NUL end of a Windows environment block.
            break;
        }
        if let Some(chunk) = rem.get(..nul_rel) {
            let entry = String::from_utf16_lossy(chunk);
            if let Some((key, raw_val)) = entry.split_once('=') {
                let val = raw_val.trim();
                if !val.is_empty() {
                    if key.eq_ignore_ascii_case("BARO_WORKLOAD") {
                        baro_wl = Some(format!("baro:{val}"));
                    } else if key.eq_ignore_ascii_case("REX_BLOCK") {
                        rex_block = Some(format!("rex:{val}"));
                    } else if key.eq_ignore_ascii_case("TMUX_PANE") {
                        tmux_pane = Some(format!("tmux:{val}"));
                    } else if key.eq_ignore_ascii_case("ZELLIJ_SESSION_NAME") {
                        zellij_session = Some(val.to_owned());
                    } else if key.eq_ignore_ascii_case("ZELLIJ_PANE_ID") {
                        zellij_pane = Some(val.to_owned());
                    }
                }
            }
        }
        pos = pos.saturating_add(nul_rel).saturating_add(1);
    }

    let zellij_tag = match (zellij_session, zellij_pane) {
        (Some(sess), Some(pane)) => Some(format!("zellij:{sess}:{pane}")),
        (Some(sess), None) => Some(format!("zellij:{sess}")),
        (None, Some(pane)) => Some(format!("zellij:pane:{pane}")),
        (None, None) => None,
    };

    baro_wl.or(tmux_pane).or(zellij_tag).or(rex_block)
}

/// Normalizes a Windows current working directory string while preserving rooted drive (`C:\`)
/// and UNC share (`\\server\share\`) roots.
#[must_use]
pub fn normalize_windows_cwd(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let is_drive = bytes.len() >= 2
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':');
    let is_unc = trimmed.starts_with(r"\\");
    if !is_drive && !is_unc {
        return None;
    }
    if is_drive {
        let stripped = trimmed.trim_end_matches(['\\', '/']);
        if stripped.len() == 2 {
            // Preserve drive root `C:\` rather than collapsing to drive-relative `C:`.
            return Some(format!("{stripped}\\"));
        }
        return Some(stripped.to_owned());
    }
    // Preserve UNC share root `\\server\share\` while trimming trailing slashes on subdirectories.
    let without_prefix = trimmed.get(2..).unwrap_or("");
    let body = without_prefix.trim_end_matches(['\\', '/']);
    let slash_count = body.bytes().filter(|&b| b == b'\\' || b == b'/').count();
    if slash_count == 0 {
        return None;
    }
    if slash_count == 1 {
        Some(format!(r"\\{body}\"))
    } else {
        Some(format!(r"\\{body}"))
    }
}

/// Expands ONLY OS-known installation path tokens (`%ProgramFiles%`, `%ProgramFiles(x86)%`,
/// `%SystemRoot%`, `%WinDir%`) inside an unexpanded service `ImagePath` string, rejecting
/// unknown environment tokens so untrusted process env vars cannot redirect DLL resolution.
#[must_use]
pub fn expand_windows_trusted_service_path(
    raw: &str,
    program_files: Option<&str>,
    program_files_x86: Option<&str>,
    system_root: Option<&str>,
) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rem = raw;
    while let Some(open) = rem.find('%') {
        out.push_str(rem.get(..open)?);
        let after_open = rem.get(open.saturating_add(1)..)?;
        let close = after_open.find('%')?;
        let token = after_open.get(..close)?;
        let replacement = if token.eq_ignore_ascii_case("ProgramFiles") {
            program_files?
        } else if token.eq_ignore_ascii_case("ProgramFiles(x86)") {
            program_files_x86?
        } else if token.eq_ignore_ascii_case("SystemRoot") || token.eq_ignore_ascii_case("WinDir") {
            system_root?
        } else {
            return None;
        };
        out.push_str(replacement.trim_end_matches(['\\', '/']));
        rem = after_open.get(close.saturating_add(1)..)?;
    }
    out.push_str(rem);
    Some(out)
}

/// Extracts the parent directory from a Windows service `ImagePath` registry command line
/// (accepting only absolute drive-rooted paths).
#[must_use]
pub fn parse_windows_service_image_dir(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let exe_path = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split_once('"')?.0
    } else if let Some(idx) = trimmed.to_ascii_lowercase().find(".exe") {
        trimmed.get(..idx.saturating_add(4))?
    } else {
        trimmed.split_whitespace().next()?
    };
    let bytes = exe_path.as_bytes();
    let is_abs_drive = bytes.len() >= 3
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(b'\\' | b'/'));
    if !is_abs_drive {
        return None;
    }
    let split = exe_path.rfind(['\\', '/'])?;
    let dir = exe_path.get(..split)?;
    normalize_windows_cwd(dir)
}

/// Returns `true` for Windows shell/compositor/Baro executables excluded from foreground `PresentMon` tracking.
#[must_use]
pub fn is_windows_shell_or_system_overlay_exe(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "" | "explorer.exe"
            | "dwm.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "startmenuexperiencehost.exe"
            | "shellexperiencehost.exe"
            | "lockapp.exe"
            | "applicationframehost.exe"
            | "textinputhost.exe"
            | "baro-gui.exe"
            | "baro.exe"
            | "barod.exe"
    )
}

/// Validates and constructs [`FrameMetrics`] from `PresentMon` v2 dynamic query doubles.
///
/// Withholds incomplete samples rather than fabricating `0.0` GPU busy (which triggers false
/// CPU-side stall alarms) or relabeling average FPS as 1% low FPS.
#[must_use]
pub fn resolve_windows_frame_metrics(
    frametime_ms: f64,
    gpu_busy_ms: f64,
    one_pct_low_fps: f64,
    p99_frametime_ms: f64,
    target_name: &str,
) -> Option<FrameMetrics> {
    const MIN_FRAMETIME_MS: f64 = 0.01;
    const MAX_FRAMETIME_MS: f64 = 10_000.0;
    const MIN_FPS: f64 = 0.01;
    const MAX_FPS: f64 = 100_000.0;

    if !frametime_ms.is_finite() || !(MIN_FRAMETIME_MS..=MAX_FRAMETIME_MS).contains(&frametime_ms) {
        return None;
    }
    if !gpu_busy_ms.is_finite() || !(0.0..=MAX_FRAMETIME_MS).contains(&gpu_busy_ms) {
        return None;
    }
    let clean_one_pct = if one_pct_low_fps.is_finite() && one_pct_low_fps >= MIN_FPS {
        one_pct_low_fps.min(MAX_FPS)
    } else if p99_frametime_ms.is_finite()
        && (MIN_FRAMETIME_MS..=MAX_FRAMETIME_MS).contains(&p99_frametime_ms)
    {
        (1_000.0 / p99_frametime_ms).min(MAX_FPS)
    } else {
        return None;
    };
    let label = target_name.trim();
    if label.is_empty() {
        return None;
    }
    Some(FrameMetrics {
        frametime_ms: Millis::new(frametime_ms as f32),
        gpu_busy_ms: Millis::new(gpu_busy_ms as f32),
        one_pct_low_fps: NonNegF32::new(clean_one_pct as f32),
        target_name: label.to_owned(),
    })
}

/// Selects the active displayed swap chain from multi-chain `PresentMon` dynamic query results.
///
/// Order-independent and transitive: finds the global maximum `displayed_fps` first, keeps chains
/// within `0.5 FPS` of that fixed maximum (requiring `> 0 FPS` whenever any chain is displayed),
/// and picks the chain with the largest GPU work (tie-breaking by highest FPS then shortest frametime).
#[must_use]
pub fn select_windows_presentmon_chain(chains: &[(f64, FrameMetrics)]) -> Option<FrameMetrics> {
    let clean_fps = |v: f64| -> f64 { if v.is_finite() && v > 0.0 { v } else { 0.0 } };
    let max_disp = chains
        .iter()
        .map(|(d, _)| clean_fps(*d))
        .fold(0.0_f64, f64::max);

    let mut best: Option<(f64, &FrameMetrics)> = None;
    for (raw_disp, metrics) in chains {
        let disp = clean_fps(*raw_disp);
        if max_disp > 0.0 && (disp <= 0.0 || disp < max_disp - 0.5) {
            continue;
        }
        let replace = match best {
            None => true,
            Some((best_disp, best_m)) => {
                let g_cmp = metrics
                    .gpu_busy_ms
                    .value()
                    .total_cmp(&best_m.gpu_busy_ms.value());
                match g_cmp {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Equal => match disp.total_cmp(&best_disp) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Less => false,
                        std::cmp::Ordering::Equal => {
                            metrics.frametime_ms.value() < best_m.frametime_ms.value()
                        }
                    },
                }
            }
        };
        if replace {
            best = Some((disp, metrics));
        }
    }
    best.map(|(_, m)| m.clone())
}
