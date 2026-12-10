//! Pure, platform-independent parsers for Linux kernel procfs/sysfs/drm telemetry.

use baro_core::types::{Percent, PsiMetric};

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
    pub name: String,
    pub reads_completed: u64,
    pub read_time_ms: u64,
    pub writes_completed: u64,
    pub write_time_ms: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub io_ticks_ms: u64,
}

/// Per-interface cumulative network counters from `net/dev`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetIfaceRaw {
    pub name: String,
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
            name: dev_name.to_string(),
            reads_completed: parse_col(3),
            read_bytes: parse_col(5).saturating_mul(512),
            read_time_ms: parse_col(6),
            writes_completed: parse_col(7),
            write_bytes: parse_col(9).saturating_mul(512),
            write_time_ms: parse_col(10),
            io_ticks_ms: parse_col(12),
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

/// Identifies common virtual, container-bridge, and tunnel network interfaces.
#[must_use]
pub fn is_virtual_iface_name(name: &str) -> bool {
    name == "lo"
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("vnet")
        || name.starts_with("tailscale")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wg")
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

        let parse_col = |idx: usize| -> u64 {
            cols.get(idx)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        };

        ifaces.push(NetIfaceRaw {
            name: iface.to_string(),
            recv_bytes: parse_col(0),
            recv_errs: parse_col(2),
            recv_drops: parse_col(3),
            send_bytes: parse_col(8),
            send_errs: parse_col(10),
            send_drops: parse_col(11),
        });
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
