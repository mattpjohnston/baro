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

/// Cumulative block storage counters across physical whole-disk devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskTotalsRaw {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub io_ticks_ms: u64,
}

/// Cumulative network counters across non-loopback interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetTotalsRaw {
    pub recv_bytes: u64,
    pub send_bytes: u64,
    pub drop_count: u64,
}

/// Parsed fields from a single per-process procfs `stat` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcPidStatRaw {
    pub pid: u32,
    pub comm: String,
    pub ppid: u32,
    pub utime: u64,
    pub stime: u64,
}

/// Parses a kernel PSI file (`some avg10=...` and optional `full avg10=...`).
#[must_use]
pub fn parse_psi(content: &str) -> Option<PsiMetric> {
    let mut some_avg10 = None;
    let mut full_avg10 = Percent::ZERO;

    for line in content.lines() {
        let mut words = line.split_whitespace();
        let kind = words.next()?;
        for token in words {
            if let Some(raw_val) = token.strip_prefix("avg10=")
                && let Ok(parsed) = raw_val.parse::<f32>()
            {
                let pct = Percent::new(parsed);
                if kind == "some" {
                    some_avg10 = Some(pct);
                } else if kind == "full" {
                    full_avg10 = pct;
                }
            }
        }
    }

    some_avg10.map(|some| PsiMetric {
        some_avg10: some,
        full_avg10,
    })
}

/// Parses `/proc/meminfo` (KiB lines) into normalized byte quantities.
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
            "SReclaimable" => sreclaimable_kib = val,
            "SwapTotal" => swap_total_kib = val,
            "SwapFree" => swap_free_kib = val,
            _ => {}
        }
    }

    let total = total_kib?;
    let available = avail_kib.unwrap_or(free_kib + buffers_kib + cached_kib);
    let anon = anon_pages_kib.unwrap_or(active_anon_kib.saturating_add(inactive_anon_kib));
    let cache = buffers_kib
        .saturating_add(cached_kib)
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
        } else if tag.starts_with("cpu") && tag[3..].bytes().all(|b| b.is_ascii_digit()) {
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

/// Parses whole-disk read/write bytes and active I/O milliseconds from `diskstats`.
#[must_use]
pub fn parse_diskstats(content: &str) -> DiskTotalsRaw {
    let mut totals = DiskTotalsRaw::default();

    for line in content.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 13 {
            continue;
        }
        let dev_name = cols[2];
        if !is_whole_block_device(dev_name) {
            continue;
        }

        let sectors_read = cols[5].parse::<u64>().unwrap_or(0);
        let sectors_written = cols[9].parse::<u64>().unwrap_or(0);
        let io_ticks_ms = cols[12].parse::<u64>().unwrap_or(0);

        totals.read_bytes = totals
            .read_bytes
            .saturating_add(sectors_read.saturating_mul(512));
        totals.write_bytes = totals
            .write_bytes
            .saturating_add(sectors_written.saturating_mul(512));
        totals.io_ticks_ms = totals.io_ticks_ms.saturating_add(io_ticks_ms);
    }

    totals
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
    if (name.starts_with("nvme") || name.starts_with("mmcblk"))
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

/// Parses non-loopback network RX/TX bytes and dropped packets from `net/dev`.
#[must_use]
pub fn parse_net_dev(content: &str) -> NetTotalsRaw {
    let mut totals = NetTotalsRaw::default();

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

        let rx_bytes = cols[0].parse::<u64>().unwrap_or(0);
        let rx_drop = cols[3].parse::<u64>().unwrap_or(0);
        let tx_bytes = cols[8].parse::<u64>().unwrap_or(0);
        let tx_drop = cols[11].parse::<u64>().unwrap_or(0);

        totals.recv_bytes = totals.recv_bytes.saturating_add(rx_bytes);
        totals.send_bytes = totals.send_bytes.saturating_add(tx_bytes);
        totals.drop_count = totals
            .drop_count
            .saturating_add(rx_drop)
            .saturating_add(tx_drop);
    }

    totals
}

/// Extracts `drm-memory-vram` usage in bytes from a Linux DRM `fdinfo` file.
#[must_use]
pub fn parse_drm_fdinfo(content: &str) -> u64 {
    let mut vram_bytes = 0_u64;

    for line in content.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        if key.trim() != "drm-memory-vram" {
            continue;
        }
        let mut parts = val.split_whitespace();
        let Some(num_str) = parts.next() else {
            continue;
        };
        let Ok(num) = num_str.parse::<u64>() else {
            continue;
        };
        let unit = parts.next().unwrap_or("B");
        let mult = match unit {
            "KiB" | "kB" => 1024,
            "MiB" | "MB" => 1024 * 1024,
            "GiB" | "GB" => 1024 * 1024 * 1024,
            _ => 1,
        };
        vram_bytes = vram_bytes.saturating_add(num.saturating_mul(mult));
    }

    vram_bytes
}

/// Parses a single `/proc/<pid>/stat` line safely even when `comm` contains spaces or `)`.
#[must_use]
pub fn parse_proc_pid_stat(content: &str) -> Option<ProcPidStatRaw> {
    let open_paren = content.find('(')?;
    let close_paren = content.rfind(')')?;
    if close_paren <= open_paren {
        return None;
    }

    let proc_id = content[..open_paren].trim().parse::<u32>().ok()?;
    let comm = content[open_paren + 1..close_paren].to_string();
    let tail: Vec<&str> = content[close_paren + 1..].split_whitespace().collect();
    if tail.len() < 13 {
        return None;
    }

    let parent_pid = tail[1].parse::<u32>().ok()?;
    let utime = tail[11].parse::<u64>().ok()?;
    let stime = tail[12].parse::<u64>().ok()?;

    Some(ProcPidStatRaw {
        pid: proc_id,
        comm,
        ppid: parent_pid,
        utime,
        stime,
    })
}

/// Parses `VmRSS` in bytes from `/proc/<pid>/status`.
#[must_use]
pub fn parse_proc_status_rss_bytes(content: &str) -> u64 {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(kib_str) = rest.split_whitespace().next()
            && let Ok(kib) = kib_str.parse::<u64>()
        {
            return kib.saturating_mul(1024);
        }
    }
    0
}

/// Extracts `REX_BLOCK` from NUL-delimited process environment bytes.
#[must_use]
pub fn parse_environ_rex_block(bytes: &[u8]) -> Option<String> {
    for chunk in bytes.split(|b| *b == 0) {
        if let Some(val) = chunk.strip_prefix(b"REX_BLOCK=") {
            let text = String::from_utf8_lossy(val).trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}
