//! Pure, platform-independent parsers for Linux and macOS host telemetry.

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

/// Tracks whether macOS `IOReport` `CPU Energy` is actively ticking or frozen at zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MacosCpuEnergyState {
    seen_nonzero: bool,
    consecutive_zeros: u8,
}

impl MacosCpuEnergyState {
    /// Updates liveness state with one `IOReport` `CPU Energy` sample in watts.
    pub fn record_sample(&mut self, cpu_w: Option<f32>) {
        if cpu_w.is_some_and(|w| w.is_finite() && w > 0.0) {
            self.seen_nonzero = true;
            self.consecutive_zeros = 0;
        } else if cpu_w.is_some_and(|w| w.is_finite() && w >= 0.0) {
            self.consecutive_zeros = self.consecutive_zeros.saturating_add(1);
        }
    }

    /// Returns `true` when `CPU Energy` has produced positive watts and has not frozen for 3+ consecutive ticks.
    #[must_use]
    pub const fn is_alive(self) -> bool {
        self.seen_nonzero && self.consecutive_zeros < 3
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
                            name,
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
