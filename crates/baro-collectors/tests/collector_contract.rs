use std::collections::HashMap;

use baro_collectors::parsers::{
    CpuTicks, MacosCpuEnergyState, MacosEnergyChannel, MacosSmcPowerDomain, MacosTempKind,
    WindowsCpuSample, WindowsDxgiAdapterInfo, WindowsNvmlGpuInfo, aggregate_windows_disk_busy,
    aggregate_windows_gpu_engine_busy, classify_macos_energy_channel, classify_macos_temp_sensor,
    compute_macos_memory_breakdown, compute_macos_memory_pressure, compute_windows_cpu_deltas,
    compute_windows_memory_breakdown, decode_smc_value, expand_windows_trusted_service_path,
    format_windows_os_name, ioreport_energy_to_watts, is_supported_smc_data_type,
    is_virtual_iface_name, is_virtual_windows_iface, is_windows_shell_or_system_overlay_exe,
    macos_iflist2_abi, macos_storage_busy_pct, merge_windows_gpus, merge_windows_process_vram,
    normalize_windows_cwd, pack_windows_luid, parse_cgroup_cpu_stat, parse_cgroup_io_stat,
    parse_cgroup_memory_events, parse_cgroup_u64, parse_diskstats, parse_drm_fdinfo,
    parse_environ_session_tag, parse_iokit_user_client_creator, parse_kern_procargs2,
    parse_macos_iflist2, parse_meminfo, parse_net_dev, parse_proc_io, parse_proc_pid_stat,
    parse_proc_stat, parse_psi, parse_uptime_secs, parse_vmstat,
    parse_windows_pdh_gpu_adapter_mem_instance, parse_windows_pdh_gpu_engine_instance,
    parse_windows_pdh_gpu_mem_instance, parse_windows_service_image_dir,
    parse_windows_utf16_environ_session_tag, resolve_macos_cpu_power_w,
    resolve_windows_frame_metrics, select_windows_presentmon_chain, windows_cpu_ticks_from_100ns,
};
use baro_core::collector::Collector;
use baro_core::lens::evaluate;
use baro_core::sim::SimCollector;
use baro_core::types::{HealthState, Lens, Percent};
use proptest::prelude::*;

fn assert_snapshot_contract(snap: &baro_core::types::SystemSnapshot) {
    assert_ne!(snap.host.id.as_str(), "");
    assert!(snap.memory.total.as_u64() > 0);
    assert!(snap.memory.available.as_u64() <= snap.memory.total.as_u64());
    assert!((0.0..=100.0).contains(&snap.cpu.total_pct.value()));
    assert!((0.0..=100.0).contains(&snap.memory.used_pct.value()));
    assert!((0.0..=100.0).contains(&snap.memory.pressure_pct.value()));
    for gpu in &snap.gpus {
        assert!((0.0..=100.0).contains(&gpu.busy_pct.value()));
    }
}

#[test]
fn sim_collector_satisfies_contract() {
    let mut sim = SimCollector::new(99);
    let first = sim.collect().expect("sim collect 1");
    let second = sim.collect().expect("sim collect 2");
    assert_snapshot_contract(&first);
    assert_snapshot_contract(&second);
    assert!(second.timestamp_ms > first.timestamp_ms);
    assert_eq!(evaluate(&first, Lens::Auto).health, HealthState::Healthy);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_collector_satisfies_contract_and_latency_budget_on_real_host() {
    let mut collector = baro_collectors::NativeCollector::new();
    // Warm metadata caches on tick 1, then verify warm ticks stay fast and exclude kernel threads.
    let first = collector.collect().expect("first linux snapshot");
    std::thread::sleep(std::time::Duration::from_millis(60));
    let second = collector.collect().expect("second linux snapshot");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let third = collector.collect().expect("third linux snapshot");

    assert_snapshot_contract(&first);
    assert_snapshot_contract(&second);
    assert_snapshot_contract(&third);
    assert!(second.timestamp_ms >= first.timestamp_ms);
    assert!(!third.processes.is_empty(), "expected live OS processes");
    assert!(
        third
            .processes
            .iter()
            .all(|p| p.pid.get() != 2 && p.ppid != 2),
        "kernel threads must be excluded"
    );
    assert!(
        third.collector_duration_us < 100_000,
        "warm collector took {} us (expected < 100 ms in debug)",
        third.collector_duration_us
    );
    assert!(third.memory.swap_in_pages_per_sec.is_some());
    assert!(third.memory.swap_out_pages_per_sec.is_some());
    assert!(third.memory.major_faults_per_sec.is_some());
    if std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        assert!(!third.cgroups.is_empty(), "expected live cgroup v2 samples");
    }
    if std::fs::read_to_string("/proc/diskstats")
        .is_ok_and(|s| s.lines().any(|l| l.split_whitespace().count() >= 14))
    {
        assert!(third.storage.queue_depth.is_some());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_collector_satisfies_contract_and_latency_budget_on_real_host() {
    let mut collector = baro_collectors::NativeCollector::new();
    let first = collector.collect().expect("first macos snapshot");
    std::thread::sleep(std::time::Duration::from_millis(60));
    let second = collector.collect().expect("second macos snapshot");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let third = collector.collect().expect("third macos snapshot");

    assert_snapshot_contract(&first);
    assert_snapshot_contract(&second);
    assert_snapshot_contract(&third);
    assert!(second.timestamp_ms >= first.timestamp_ms);
    assert!(third.host.os_name.starts_with("macOS"));
    assert_ne!(
        third.cpu.per_core_pct.len(),
        0,
        "expected per-core CPU readings"
    );
    assert!(third.memory.compressed.is_some());
    assert!(third.memory.pageouts_per_sec.is_some());
    assert!(!third.processes.is_empty(), "expected live macOS processes");

    let self_pid = std::process::id();
    let unique_pids: std::collections::HashSet<u32> =
        third.processes.iter().map(|p| p.pid.get()).collect();
    assert_eq!(
        unique_pids.len(),
        third.processes.len(),
        "duplicate PID entries detected in live snapshot"
    );
    assert!(
        third.processes.iter().all(|p| p.pid.get() > 0),
        "all reported PIDs must be positive"
    );
    let self_proc = third
        .processes
        .iter()
        .find(|p| p.pid.get() == self_pid)
        .expect("expected current test process PID in live snapshot");
    assert!(
        self_proc.rss.as_u64() > 0,
        "expected non-zero RSS for self PID"
    );
    assert!(
        !self_proc.cmdline.is_empty(),
        "expected non-empty cmdline for self PID"
    );
    assert!(
        self_proc.cwd.is_some(),
        "expected resolved working directory for self PID"
    );
    assert!(
        third.collector_duration_us < 100_000,
        "warm collector took {} us (expected < 100 ms in debug)",
        third.collector_duration_us
    );
    assert!(third.memory.swap_in_pages_per_sec.is_none());
    assert!(third.memory.swap_out_pages_per_sec.is_none());
    assert!(third.memory.major_faults_per_sec.is_none());
    assert!(third.memory.oom_kills_delta.is_none());
    assert!(third.storage.queue_depth.is_none());
    assert_eq!(third.cgroups, [] as [baro_core::types::CgroupSample; 0]);
}

#[cfg(target_os = "windows")]
struct WinTestDirGuard(std::path::PathBuf);

#[cfg(target_os = "windows")]
impl Drop for WinTestDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(target_os = "windows")]
// REASON(2026-12-17): Integration test holds a single Windows child process handle for remote cmdline/PEB verification.
#[allow(clippy::disallowed_types)]
struct WinTestChildGuard {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
}

#[cfg(target_os = "windows")]
impl Drop for WinTestChildGuard {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(target_os = "windows")]
// REASON(2026-12-17): Integration test spawns a single Windows cmd.exe child with `/D` (no AutoRun) and a bounded readiness handshake to verify remote cmdline and 64-bit PEB reading.
#[allow(clippy::disallowed_types)]
fn spawn_ready_windows_child(
    child_dir: &std::path::Path,
) -> std::io::Result<(u32, WinTestChildGuard, String)> {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    use std::time::Duration;

    let mut child_cmd = std::process::Command::new("cmd.exe")
        .args(["/D", "/E:ON", "/Q", "/C", "echo READY & set /p _baro_wait="])
        .current_dir(child_dir)
        .env("BARO_WORKLOAD", "win-peb-check")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let child_pid = child_cmd.id();
    let stdin = child_cmd.stdin.take();
    let stdout = child_cmd
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing piped child stdout"))?;
    let guard = WinTestChildGuard {
        child: child_cmd,
        stdin,
    };

    let (tx, rx) = mpsc::channel();
    let _reader = std::thread::spawn(move || {
        let mut line = String::new();
        let res = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = tx.send(res);
    });
    let ready_line = rx.recv_timeout(Duration::from_secs(5)).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "child READY handshake timed out",
        )
    })??;
    Ok((child_pid, guard, ready_line))
}

#[cfg(target_os = "windows")]
fn is_windows_drive_rooted(path: &std::path::Path) -> bool {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(b'\\' | b'/'))
}

#[cfg(target_os = "windows")]
fn create_windows_test_child_dir() -> std::io::Result<(std::path::PathBuf, bool)> {
    let dir_name = format!("baro-win-peb-{}", std::process::id());
    let candidates: Vec<std::path::PathBuf> = [
        Some(std::env::temp_dir()),
        std::env::current_dir().ok(),
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf)),
    ]
    .into_iter()
    .flatten()
    .collect();

    // `cmd.exe` falls back to `%SystemRoot%` on UNC CWDs: try writable drive-rooted candidates first,
    // then fall back to any writable candidate (e.g. writable UNC `TEMP`) only after `create_dir_all` succeeds.
    let mut last_err = None;
    for require_drive_root in [true, false] {
        for base in &candidates {
            let is_drive = is_windows_drive_rooted(base);
            if require_drive_root && !is_drive {
                continue;
            }
            let dir = base.join(&dir_name);
            match std::fs::create_dir_all(&dir) {
                Ok(()) => return Ok((dir, is_drive)),
                Err(err) => last_err = Some(err),
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("no writable test directory candidate")))
}

#[cfg(target_os = "windows")]
#[test]
fn windows_collector_satisfies_contract_and_reads_remote_child_peb_on_real_host() {
    let (child_dir, drive_rooted_cwd) =
        create_windows_test_child_dir().expect("create writable windows test child dir");
    // Declared first so `_dir_guard` drops AFTER `_child_guard` kills and waits for the child.
    let _dir_guard = WinTestDirGuard(child_dir.clone());
    let (child_pid, _child_guard, ready_line) =
        spawn_ready_windows_child(&child_dir).expect("spawn ready windows child");
    assert!(
        ready_line.trim().starts_with("READY"),
        "expected READY handshake from child cmd.exe, got {ready_line:?}"
    );

    let mut collector = baro_collectors::NativeCollector::new();
    let first = collector.collect().expect("first windows snapshot");
    std::thread::sleep(std::time::Duration::from_millis(60));
    let second = collector.collect().expect("second windows snapshot");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let third = collector.collect().expect("third windows snapshot");

    assert_snapshot_contract(&first);
    assert_snapshot_contract(&second);
    assert_snapshot_contract(&third);
    assert!(second.timestamp_ms >= first.timestamp_ms);
    assert!(third.host.os_name.starts_with("Windows"));
    assert!(third.host.logical_cores >= 1);
    let expected_cores = std::thread::available_parallelism().map_or(1, usize::from);
    if !third.cpu.per_core_pct.is_empty() {
        assert!(third.cpu.per_core_pct.len() >= expected_cores);
    }
    assert!(
        !third.processes.is_empty(),
        "expected live Windows processes"
    );

    let self_pid = std::process::id();
    let unique_pids: std::collections::HashSet<u32> =
        third.processes.iter().map(|p| p.pid.get()).collect();
    assert_eq!(unique_pids.len(), third.processes.len());
    assert!(third.processes.iter().all(|p| p.pid.get() > 4));
    let self_proc = third
        .processes
        .iter()
        .find(|p| p.pid.get() == self_pid)
        .expect("expected current test process PID in live snapshot");
    assert!(self_proc.rss.as_u64() > 0);
    assert!(!self_proc.cmdline.is_empty());
    assert!(self_proc.cwd.is_some());

    let child_proc = third
        .processes
        .iter()
        .find(|p| p.pid.get() == child_pid)
        .expect("expected spawned child PID in live snapshot");
    assert!(
        child_proc
            .cmdline
            .to_ascii_lowercase()
            .contains("_baro_wait"),
        "expected remote child cmdline to include _baro_wait arg, got {:?}",
        child_proc.cmdline
    );
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(
            child_proc.session_tag.as_deref(),
            Some("baro:win-peb-check"),
            "expected remote PEB UTF-16 BARO_WORKLOAD tag"
        );
        if drive_rooted_cwd {
            assert!(
                child_proc
                    .cwd
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains("baro-win-peb-")),
                "expected remote PEB CWD matching child dir, got {:?}",
                child_proc.cwd
            );
        } else {
            assert!(
                child_proc.cwd.is_some(),
                "expected remote PEB CWD to be readable even when host TEMP is UNC"
            );
        }
    }
    assert!(
        third.collector_duration_us < 100_000,
        "warm collector took {} us (expected < 100 ms in debug)",
        third.collector_duration_us
    );
    assert!(third.memory.swap_in_pages_per_sec.is_none());
    assert!(third.memory.swap_out_pages_per_sec.is_none());
    assert!(third.memory.major_faults_per_sec.is_none());
    assert!(third.memory.oom_kills_delta.is_none());
    assert!(third.storage.queue_depth.is_none());
    assert_eq!(third.cgroups, [] as [baro_core::types::CgroupSample; 0]);
}

#[test]
fn parsers_handle_real_linux_fixtures_and_edge_cases() {
    let psi = parse_psi(
        "\nsome avg10=10.84 avg60=37.37 avg300=44.25 total=5790772063\n\
         \n\
         full avg10=1.25 avg60=0.40 avg300=0.10 total=100\n",
    )
    .expect("psi parses with blank lines");
    assert!((psi.some_avg10.expect("some10").value() - 10.84).abs() < 0.01);
    assert!((psi.full_avg10.value() - 1.25).abs() < 0.01);

    let irq_psi = parse_psi("full avg10=1.05 avg60=0.52 avg300=0.16 total=1133\n")
        .expect("full-only irq psi parses");
    assert!(irq_psi.some_avg10.is_none());
    assert!((irq_psi.full_avg10.value() - 1.05).abs() < 0.01);

    let mem = parse_meminfo(
        "MemTotal:       32766848 kB\n\
         MemFree:          463760 kB\n\
         Buffers:             548 kB\n\
         Cached:          7292580 kB\n\
         Shmem:            292580 kB\n\
         AnonPages:       8070564 kB\n\
         SwapTotal:       8388604 kB\n\
         SwapFree:        8000000 kB\n",
    )
    .expect("meminfo parses without MemAvailable");
    assert_eq!(mem.total_bytes, 32_766_848 * 1024);
    assert_eq!(mem.cache_bytes, (548 + (7_292_580 - 292_580)) * 1024);

    let stat = parse_proc_stat(
        "cpu  100 0 50 850 0 0 0 0 0 0\n\
         cpu0 50 0 25 425 0 0 0 0 0 0\n\
         procs_running 4\n",
    )
    .expect("stat parses");
    assert_eq!(stat.per_core.len(), 1);
    assert_eq!(stat.run_queue_len, 4);

    assert!(parse_psi("full\n").is_none());
    assert!(parse_meminfo("MemTotal: 0 kB\nMemFree: 0 kB\n").is_none());

    let pid_stat = parse_proc_pid_stat(
        "4242 (Web Content (isolated)) D 100 100 100 0 -1 4194304 10 0 0 0 120 35 0 0 20 0 1 0 98765 4096 512",
    )
    .expect("pid stat handles spaces, parens, state, flags, starttime, vsize, rss");
    assert_eq!(pid_stat.pid, 4242);
    assert_eq!(pid_stat.comm, "Web Content (isolated)");
    assert_eq!(pid_stat.state, 'D');
    assert_eq!(pid_stat.ppid, 100);
    assert_eq!(pid_stat.flags, 4_194_304);
    assert_eq!(pid_stat.starttime, 98765);
    assert_eq!(pid_stat.vsize, 4096);
    assert_eq!(pid_stat.rss_pages, 512);

    let disks = parse_diskstats(
        "   8       0 sda 10 0 200 50 10 0 400 80 0 60 130 0 0 0 0 0 0\n\
            8       1 sda1 10 0 200 50 10 0 400 80 0 60 130 0 0 0 0 0 0\n\
          259       0 nvme0n1 1 0 10 2 1 0 20 4 0 5 6 0 0 0 0 0 0\n\
          259       1 nvme0c0n1 1 0 10 2 1 0 20 4 0 5 6 0 0 0 0 0 0\n\
          259       2 nvme0n1p1 1 0 10 2 1 0 20 4 0 5 6 0 0 0 0 0 0\n",
    );
    assert_eq!(disks.len(), 2);
    assert_eq!(disks.first().expect("sda").read_time_ms, 50);
    assert_eq!(disks.get(1).expect("nvme0n1").write_time_ms, 4);

    let ifaces = parse_net_dev(
        "    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n\
          docker0: 500 5 0 100 0 0 0 0 200 2 0 10 0 0 0 0\n\
          wlo1: 1000 10 0 2 0 0 0 0 500 5 0 3 0 0 0 0\n",
    );
    assert_eq!(ifaces.len(), 2);
    assert!(is_virtual_iface_name("docker0"));
    assert!(!is_virtual_iface_name("wlo1"));

    let fdinfo = parse_drm_fdinfo(
        "drm-pdev:\t0000:28:00.0\n\
         drm-client-id:\t42\n\
         drm-resident-vram:\t2048 KiB\n\
         drm-memory-vram:\t4096 KiB\n\
         drm-engine-gfx:\t1200 ns\n",
    );
    assert!(fdinfo.has_drm_fields());
    assert_eq!(fdinfo.client_id.as_deref(), Some("42"));
    assert_eq!(fdinfo.vram_bytes, 2048 * 1024);
    assert_eq!(fdinfo.engine_ns, 1200);
    assert!(parse_drm_fdinfo("drm-driver:\tamdgpu\n").has_drm_fields());
    assert!(!parse_drm_fdinfo("pos:\t0\nflags:\t02000002\n").has_drm_fields());

    assert_eq!(
        parse_proc_io("rchar: 10\nread_bytes: 4096\nwrite_bytes: 8192\n"),
        Some((4096, 8192))
    );

    assert_eq!(
        parse_environ_session_tag(b"REX_BLOCK=blk-1\0TMUX_PANE=%3\0BARO_WORKLOAD=ml-run\0"),
        Some(String::from("baro:ml-run"))
    );
    assert_eq!(
        parse_environ_session_tag(b"ZELLIJ_SESSION_NAME=dev\0ZELLIJ_PANE_ID=7\0"),
        Some(String::from("zellij:dev:7"))
    );
    assert_eq!(
        parse_environ_session_tag(b"REX_BLOCK=blk-1\0"),
        Some(String::from("rex:blk-1"))
    );
    assert_eq!(parse_uptime_secs("12345.67 99999.00\n"), Some(12345));
}

#[test]
fn macos_parsers_handle_real_fixtures_and_invariants() {
    // Virtual vs physical interface filtering on macOS.
    assert!(is_virtual_iface_name("lo0"));
    assert!(is_virtual_iface_name("utun3"));
    assert!(is_virtual_iface_name("awdl0"));
    assert!(is_virtual_iface_name("bridge0"));
    assert!(is_virtual_iface_name("anpi1"));
    assert!(is_virtual_iface_name("vmnet0"));
    assert!(is_virtual_iface_name("vmenet0"));
    assert!(!is_virtual_iface_name("en0"));
    assert!(!is_virtual_iface_name("en12"));

    // KERN_PROCARGS2 with NUL padding, empty middle argument, and session env vars.
    let mut procargs = Vec::new();
    procargs.extend_from_slice(&3_i32.to_ne_bytes());
    procargs.extend_from_slice(b"/opt/homebrew/bin/claude\0\0\0\0");
    procargs.extend_from_slice(b"claude\0\0--model\0");
    procargs.extend_from_slice(b"TERM=xterm-256color\0REX_BLOCK=blk-9\0TMUX_PANE=%2\0");
    let parsed_args = parse_kern_procargs2(&procargs).expect("kern.procargs2 parses");
    assert_eq!(parsed_args.exec_path, "/opt/homebrew/bin/claude");
    assert_eq!(parsed_args.cmdline, "claude --model");
    assert_eq!(parsed_args.session_tag.as_deref(), Some("tmux:%2"));

    // KERN_PROCARGS2 handles argc == 0 while still preserving envp session tags.
    let mut zero_argc = Vec::new();
    zero_argc.extend_from_slice(&0_i32.to_ne_bytes());
    zero_argc.extend_from_slice(b"/usr/libexec/helper\0\0BARO_WORKLOAD=agent-0\0");
    let parsed_zero = parse_kern_procargs2(&zero_argc).expect("argc 0 parses");
    assert_eq!(parsed_zero.cmdline, "/usr/libexec/helper");
    assert_eq!(parsed_zero.session_tag.as_deref(), Some("baro:agent-0"));

    // KERN_PROCARGS2 with argc > 4096 skips excess argv before scanning envp.
    let mut huge_argc = Vec::new();
    huge_argc.extend_from_slice(&4100_i32.to_ne_bytes());
    huge_argc.extend_from_slice(b"/usr/bin/python3\0\0");
    for idx in 0..4100_u32 {
        if idx == 4099 {
            huge_argc.extend_from_slice(b"BARO_WORKLOAD=spoofed\0");
        } else {
            huge_argc.extend_from_slice(b"x\0");
        }
    }
    huge_argc.extend_from_slice(b"REX_BLOCK=real-block\0");
    let parsed_huge = parse_kern_procargs2(&huge_argc).expect("huge argc parses");
    assert_eq!(parsed_huge.session_tag.as_deref(), Some("rex:real-block"));

    let mut invalid_argc = Vec::new();
    invalid_argc.extend_from_slice(&(-1_i32).to_ne_bytes());
    invalid_argc.extend_from_slice(b"/bin/sh\0sh\0");
    assert!(parse_kern_procargs2(&invalid_argc).is_none());
}

#[test]
fn macos_sensors_and_memory_handle_real_fixtures_and_invariants() {
    // IOAccelerator user client creator parsing.
    assert_eq!(
        parse_iokit_user_client_creator("pid 4219, MetalBenchmark"),
        Some(4219)
    );
    assert_eq!(parse_iokit_user_client_creator("pid 0, kernel"), None);
    assert_eq!(parse_iokit_user_client_creator("invalid"), None);

    // IOReport energy delta conversion across units.
    let mj_watts = ioreport_energy_to_watts(12_500, "mJ", 0.5).expect("mJ watts");
    assert!((mj_watts - 25.0).abs() < 0.01);
    let uj_watts = ioreport_energy_to_watts(4_000_000, "uJ", 1.0).expect("uJ watts");
    assert!((uj_watts - 4.0).abs() < 0.01);
    let nj_watts = ioreport_energy_to_watts(5_000_000_000, "nJ", 2.0).expect("nJ watts");
    assert!((nj_watts - 2.5).abs() < 0.01);
    assert!(ioreport_energy_to_watts(-5, "mJ", 1.0).is_none());
    assert!(ioreport_energy_to_watts(100, "mJ", 0.0).is_none());
    assert!(ioreport_energy_to_watts(100, "ticks", 1.0).is_none());

    // IOHID temperature sensor classification.
    assert_eq!(
        classify_macos_temp_sensor("PMU tdie1"),
        Some(MacosTempKind::Cpu)
    );
    assert_eq!(
        classify_macos_temp_sensor("pACC MTR Temp Sensor4"),
        Some(MacosTempKind::Cpu)
    );
    assert_eq!(
        classify_macos_temp_sensor("GPU MTR Temp Sensor1"),
        Some(MacosTempKind::Gpu)
    );
    assert_eq!(classify_macos_temp_sensor("NAND CH0 temp"), None);
    assert_eq!(classify_macos_temp_sensor("gas gauge battery"), None);

    // AppleSMC payload decoding.
    let flt_val = decode_smc_value(*b"flt ", &1842.5_f32.to_le_bytes()).expect("flt decode");
    assert!((flt_val - 1842.5).abs() < 0.01);
    let fpe2_val = decode_smc_value(*b"fpe2", &0x1400_u16.to_be_bytes()).expect("fpe2 decode");
    assert!((fpe2_val - 1280.0).abs() < 0.01);
    let sp78_val = decode_smc_value(*b"sp78", &0x3A80_i16.to_be_bytes()).expect("sp78 decode");
    assert!((sp78_val - 58.5).abs() < 0.01);
    assert!(decode_smc_value(*b"flt ", &[1, 2]).is_none());

    // macOS memory breakdown & pressure calibration.
    let gib = 1_073_741_824_u64;
    let total = 32 * gib;
    let page = 16_384_u64;
    let mem = compute_macos_memory_breakdown(
        total,
        page,
        (10 * gib) / page,
        gib / page,
        (4 * gib) / page,
        (2 * gib) / page,
        (6 * gib) / page,
    );
    assert_eq!(mem.active_anon_bytes, 9 * gib);
    assert_eq!(mem.wired_bytes, 4 * gib);
    assert_eq!(mem.compressed_bytes, 2 * gib);
    assert_eq!(mem.cache_bytes, 7 * gib);
    assert_eq!(mem.used_bytes, 15 * gib);
    assert_eq!(mem.available_bytes, 17 * gib);
    assert!(mem.available_bytes <= total);

    assert!(compute_macos_memory_pressure(Some(80), Some(1), 20 * gib, total).value() < 65.0);
    // Regression M5: healthy `memorystatus_level = 30` with unavailable `vm_pressure_level` stays < 65%.
    assert!(compute_macos_memory_pressure(Some(30), None, 20 * gib, total).value() < 65.0);
    let fb_warn = compute_macos_memory_pressure(Some(18), None, 4 * gib, total).value();
    assert!((65.0..82.0).contains(&fb_warn));
    let fb_crit = compute_macos_memory_pressure(Some(5), None, gib, total).value();
    assert!(fb_crit >= 82.0);
    let warn_p = compute_macos_memory_pressure(Some(25), Some(2), 4 * gib, total).value();
    assert!((65.0..82.0).contains(&warn_p));
    let crit_p = compute_macos_memory_pressure(Some(10), Some(4), gib, total).value();
    assert!(crit_p >= 82.0);

    // Storage queue depth mapping avoids saturating busy_pct too early while rising monotonically.
    assert_eq!(
        macos_storage_busy_pct(0, 1.0),
        baro_core::types::Percent::ZERO
    );
    let light = macos_storage_busy_pct(200_000_000, 1.0).value();
    let queued = macos_storage_busy_pct(4_000_000_000, 1.0).value();
    assert!(light > 10.0 && light < 30.0);
    assert!(queued > 95.0 && queued <= 100.0);
}

struct FakeIfaceMsg<'a> {
    name: &'a str,
    flags: i32,
    ibytes: u64,
    obytes: u64,
    ierrors: u64,
    oerrors: u64,
    iqdrops: u64,
    snd_drops: i32,
}

fn write_test_bytes(dst: &mut [u8], off: usize, src: &[u8]) {
    if let Some(slot) = dst.get_mut(off..off + src.len()) {
        slot.copy_from_slice(src);
    }
}

fn push_ifinfo2(out: &mut Vec<u8>, iface: &FakeIfaceMsg<'_>) {
    use macos_iflist2_abi::{
        AF_LINK, IF_MSGHDR2_SIZE, IFI_IBYTES_OFF, IFI_IERRORS_OFF, IFI_IQDROPS_OFF, IFI_OBYTES_OFF,
        IFI_OERRORS_OFF, IFM_FLAGS_OFF, IFM_SND_DROPS_OFF, IFM_TYPE_OFF, RTM_IFINFO2, SDL_DATA_OFF,
        SDL_FAMILY_OFF, SDL_NLEN_OFF,
    };
    let total_len = IF_MSGHDR2_SIZE + SDL_DATA_OFF + iface.name.len() + 4;
    let mut msg = vec![0_u8; total_len];
    write_test_bytes(&mut msg, 0, &(total_len as u16).to_ne_bytes());
    write_test_bytes(&mut msg, IFM_TYPE_OFF, &[RTM_IFINFO2]);
    write_test_bytes(&mut msg, IFM_FLAGS_OFF, &iface.flags.to_ne_bytes());
    write_test_bytes(&mut msg, IFM_SND_DROPS_OFF, &iface.snd_drops.to_ne_bytes());
    write_test_bytes(
        &mut msg,
        macos_iflist2_abi::IFI_IPACKETS_OFF,
        &123_u64.to_ne_bytes(),
    );
    write_test_bytes(
        &mut msg,
        macos_iflist2_abi::IFI_OPACKETS_OFF,
        &456_u64.to_ne_bytes(),
    );
    write_test_bytes(&mut msg, macos_iflist2_abi::IFI_TYPE_OFF, &[6]);
    write_test_bytes(&mut msg, IFI_IERRORS_OFF, &iface.ierrors.to_ne_bytes());
    write_test_bytes(&mut msg, IFI_OERRORS_OFF, &iface.oerrors.to_ne_bytes());
    write_test_bytes(&mut msg, IFI_IBYTES_OFF, &iface.ibytes.to_ne_bytes());
    write_test_bytes(&mut msg, IFI_OBYTES_OFF, &iface.obytes.to_ne_bytes());
    write_test_bytes(&mut msg, IFI_IQDROPS_OFF, &iface.iqdrops.to_ne_bytes());
    write_test_bytes(&mut msg, IF_MSGHDR2_SIZE + SDL_FAMILY_OFF, &[AF_LINK]);
    write_test_bytes(
        &mut msg,
        IF_MSGHDR2_SIZE + SDL_NLEN_OFF,
        &[iface.name.len() as u8],
    );
    write_test_bytes(
        &mut msg,
        IF_MSGHDR2_SIZE + SDL_DATA_OFF,
        iface.name.as_bytes(),
    );
    out.extend_from_slice(&msg);
}

fn push_rtm_newaddr(out: &mut Vec<u8>, len: u16) {
    let mut msg = vec![0_u8; usize::from(len)];
    write_test_bytes(&mut msg, 0, &len.to_ne_bytes());
    write_test_bytes(&mut msg, 3, &[0x0c]);
    out.extend_from_slice(&msg);
}

#[test]
fn macos_iflist2_parser_skips_rtm_newaddr_and_virtual_nics() {
    use macos_iflist2_abi::IFF_LOOPBACK;

    let mut stream = Vec::new();
    push_ifinfo2(
        &mut stream,
        &FakeIfaceMsg {
            name: "lo0",
            flags: IFF_LOOPBACK,
            ibytes: 999,
            obytes: 999,
            ierrors: 0,
            oerrors: 0,
            iqdrops: 0,
            snd_drops: 0,
        },
    );
    push_rtm_newaddr(&mut stream, 68);
    push_rtm_newaddr(&mut stream, 84);
    push_ifinfo2(
        &mut stream,
        &FakeIfaceMsg {
            name: "en0",
            flags: 0,
            ibytes: 5_000_000_000,
            obytes: 2_500_000_000,
            ierrors: 2,
            oerrors: 1,
            iqdrops: 7,
            snd_drops: 3,
        },
    );
    push_rtm_newaddr(&mut stream, 52);
    push_ifinfo2(
        &mut stream,
        &FakeIfaceMsg {
            name: "vmnet0",
            flags: 0,
            ibytes: 8888,
            obytes: 8888,
            ierrors: 0,
            oerrors: 0,
            iqdrops: 0,
            snd_drops: 0,
        },
    );
    push_ifinfo2(
        &mut stream,
        &FakeIfaceMsg {
            name: "en1",
            flags: 0,
            ibytes: 1024,
            obytes: 2048,
            ierrors: 0,
            oerrors: 0,
            iqdrops: 0,
            snd_drops: 0,
        },
    );

    let parsed = parse_macos_iflist2(&stream);
    assert_eq!(parsed.len(), 2);
    let en0 = parsed.first().expect("en0");
    assert_eq!(en0.name, "en0");
    assert_eq!(en0.recv_bytes, 5_000_000_000);
    assert_eq!(en0.recv_packets, Some(123));
    assert_eq!(en0.send_packets, Some(456));
    assert_eq!(en0.kind, baro_core::network::InterfaceKind::Physical);
    assert_eq!(en0.send_bytes, 2_500_000_000);
    assert_eq!(en0.recv_errs, 2);
    assert_eq!(en0.send_errs, 1);
    assert_eq!(en0.recv_drops, 7);
    assert_eq!(en0.send_drops, 3);
    assert_eq!(parsed.get(1).expect("en1").name, "en1");
}

#[test]
fn macos_energy_channel_classification_handles_single_and_multidie_names() {
    for cpu_name in [
        "CPU Energy",
        "Die 0 CPU Energy",
        "DIE_0_CPU Energy",
        "DIE_1_CPU Energy",
    ] {
        assert_eq!(
            classify_macos_energy_channel(cpu_name),
            Some(MacosEnergyChannel::Cpu),
            "expected CPU classification for {cpu_name}"
        );
    }

    for gpu_name in ["GPU Energy", "Die 1 GPU Energy", "DIE_1_GPU Energy"] {
        assert_eq!(
            classify_macos_energy_channel(gpu_name),
            Some(MacosEnergyChannel::GpuPrimary),
            "expected primary GPU classification for {gpu_name}"
        );
    }

    for fallback_name in ["GPU", "GPU0"] {
        assert_eq!(
            classify_macos_energy_channel(fallback_name),
            Some(MacosEnergyChannel::GpuFallback),
            "expected fallback GPU classification for {fallback_name}"
        );
    }

    for non_energy in [
        "ANE Energy",
        "DRAM Energy",
        "ECPU0",
        "GPU SRAM",
        "FakeCPU Energy",
        "",
    ] {
        assert_eq!(
            classify_macos_energy_channel(non_energy),
            None,
            "unexpected classification for {non_energy}"
        );
    }
}

#[test]
fn macos_cpu_power_resolution_falls_back_when_ioreport_is_frozen_zero() {
    let live = resolve_macos_cpu_power_w(
        Some(8.5),
        true,
        Some(2.0),
        Some((12.0, MacosSmcPowerDomain::PackageSoc)),
    );
    assert!(live.is_some_and(|w| (w - 8.5).abs() < 1e-5));

    let brief_zero_when_alive = resolve_macos_cpu_power_w(
        Some(0.0),
        true,
        Some(3.0),
        Some((12.0, MacosSmcPowerDomain::PackageSoc)),
    );
    assert!(brief_zero_when_alive.is_some_and(|w| w.abs() < 1e-5));

    let neg_zero_normalized = resolve_macos_cpu_power_w(
        Some(-0.0),
        true,
        None,
        Some((12.0, MacosSmcPowerDomain::CpuOnly)),
    );
    assert!(neg_zero_normalized.is_some_and(|w| w.abs() < 1e-5 && !w.is_sign_negative()));

    let neg_rejected_to_cpu_only = resolve_macos_cpu_power_w(
        Some(-1.5),
        true,
        Some(4.0),
        Some((6.5, MacosSmcPowerDomain::CpuOnly)),
    );
    assert!(neg_rejected_to_cpu_only.is_some_and(|w| (w - 6.5).abs() < 1e-5));

    let package_soc_subtracts_gpu = resolve_macos_cpu_power_w(
        Some(0.0),
        false,
        Some(25.0),
        Some((28.0, MacosSmcPowerDomain::PackageSoc)),
    );
    assert!(package_soc_subtracts_gpu.is_some_and(|w| (w - 3.0).abs() < 1e-5));

    let package_soc_clamps_to_pos_zero = resolve_macos_cpu_power_w(
        Some(0.0),
        false,
        Some(30.0),
        Some((28.0, MacosSmcPowerDomain::PackageSoc)),
    );
    assert!(
        package_soc_clamps_to_pos_zero.is_some_and(|w| w.abs() < 1e-5 && !w.is_sign_negative())
    );

    let package_soc_ignores_bad_gpu = resolve_macos_cpu_power_w(
        None,
        true,
        Some(-2.0),
        Some((4.2, MacosSmcPowerDomain::PackageSoc)),
    );
    assert!(package_soc_ignores_bad_gpu.is_some_and(|w| (w - 4.2).abs() < 1e-5));

    assert!(
        resolve_macos_cpu_power_w(
            Some(f32::NAN),
            true,
            None,
            Some((4.2, MacosSmcPowerDomain::CpuOnly)),
        )
        .is_some_and(|w| (w - 4.2).abs() < 1e-5)
    );
    assert!(resolve_macos_cpu_power_w(Some(0.0), false, Some(1.0), None).is_none());
    assert!(
        resolve_macos_cpu_power_w(
            None,
            false,
            None,
            Some((f32::INFINITY, MacosSmcPowerDomain::CpuOnly)),
        )
        .is_none()
    );
    assert!(
        resolve_macos_cpu_power_w(None, false, None, Some((0.0, MacosSmcPowerDomain::CpuOnly)),)
            .is_none()
    );
}

#[test]
fn macos_cpu_energy_state_recovers_after_three_consecutive_zeros() {
    let mut state = MacosCpuEnergyState::default();
    assert!(!state.is_alive());

    // Permanently frozen zeros and non-finite +inf never latch alive.
    state.record_sample(Some(0.0));
    state.record_sample(Some(f32::INFINITY));
    assert!(!state.is_alive());

    // Live positive reading latches alive; brief 1-2 idle zeros stay alive.
    state.record_sample(Some(5.2));
    assert!(state.is_alive());
    state.record_sample(Some(0.0));
    assert!(state.is_alive());
    state.record_sample(Some(-0.0));
    assert!(state.is_alive());

    // 3rd consecutive zero drops alive so SMC fallback resumes cleanly.
    state.record_sample(Some(0.0));
    assert!(!state.is_alive());

    // Subsequent positive reading recovers immediately.
    state.record_sample(Some(2.1));
    assert!(state.is_alive());

    // Alternating missing/invalid/zero samples also trigger freeze recovery on the 3rd non-positive tick.
    state.record_sample(None);
    assert!(state.is_alive());
    state.record_sample(Some(0.0));
    assert!(state.is_alive());
    state.record_sample(Some(-1.0));
    assert!(!state.is_alive());

    // Any subsequent positive reading re-enables IOReport CPU energy immediately.
    state.record_sample(Some(3.4));
    assert!(state.is_alive());

    // At a ~3s IOReport cadence, one ~2.85s zero window immediately triggers SMC fallback.
    state.record_sample_with_dt_ms(Some(4.0), 2_850);
    assert!(state.is_alive());
    state.record_sample_with_dt_ms(Some(0.0), 2_850);
    assert!(!state.is_alive());
    state.record_sample_with_dt_ms(Some(1.8), 2_850);
    assert!(state.is_alive());

    assert!(is_supported_smc_data_type(*b"flt "));
    assert!(is_supported_smc_data_type(*b"sp78"));
    assert!(!is_supported_smc_data_type(*b"hex_"));
}

#[test]
fn windows_os_and_cpu_parsers_handle_fixtures() {
    // Windows Server vs Client OS labeling (L5).
    assert_eq!(
        format_windows_os_name(10, 0, 26_100, 1),
        "Windows 11 (26100)"
    );
    assert_eq!(
        format_windows_os_name(10, 0, 26_100, 3),
        "Windows Server 2025 (26100)"
    );
    assert_eq!(
        format_windows_os_name(10, 0, 25_398, 3),
        "Windows Server 23H2 (25398)"
    );
    assert_eq!(
        format_windows_os_name(10, 0, 20_348, 3),
        "Windows Server 2022 (20348)"
    );
    assert_eq!(
        format_windows_os_name(10, 0, 27_500, 3),
        "Windows Server (27500)"
    );
    assert_eq!(
        format_windows_os_name(10, 0, 19_045, 1),
        "Windows 10 (19045)"
    );

    // Windows KernelTime includes IdleTime; delta calculation must subtract idle first.
    let t0 = windows_cpu_ticks_from_100ns(1_000, 1_100, 100);
    let t1 = windows_cpu_ticks_from_100ns(1_800, 2_000, 200);
    assert_eq!(t0.active, 200);
    assert_eq!(t0.total, 1_200);
    assert!((t0.delta_percent(t1).value() - 20.0).abs() < 0.05);
    let sat = windows_cpu_ticks_from_100ns(500, 200, 100);
    assert_eq!(sat.active, 100);
    assert_eq!(sat.total, 600);

    // Multi-group (>64 core) per-core deltas and clean resets across fallback / topology transitions (H3, M3).
    let prev_96 = WindowsCpuSample::PerCore {
        aggregate: CpuTicks {
            active: 960,
            total: 9_600,
        },
        per_core: vec![
            CpuTicks {
                active: 10,
                total: 100
            };
            96
        ],
    };
    let cur_96 = WindowsCpuSample::PerCore {
        aggregate: CpuTicks {
            active: 2_880,
            total: 19_200,
        },
        per_core: vec![
            CpuTicks {
                active: 30,
                total: 200
            };
            96
        ],
    };
    let (tot_96, per_96) = compute_windows_cpu_deltas(Some(&prev_96), &cur_96, None);
    assert!((tot_96.value() - 20.0).abs() < 0.1);
    assert_eq!(per_96.len(), 96);
    assert!((per_96.get(95).expect("group 2 core").value() - 20.0).abs() < 0.1);

    let agg_only = WindowsCpuSample::AggregateOnly {
        aggregate: CpuTicks {
            active: 5_000,
            total: 25_000,
        },
    };
    let (fb_tot, fb_cores) = compute_windows_cpu_deltas(Some(&cur_96), &agg_only, None);
    assert_eq!(fb_tot, Percent::ZERO);
    assert_eq!(fb_cores, Vec::new());
    let (back_tot, back_cores) = compute_windows_cpu_deltas(Some(&agg_only), &cur_96, None);
    assert_eq!(back_tot, Percent::ZERO);
    assert_eq!(back_cores.len(), 96);
    assert!(back_cores.iter().all(|p| *p == Percent::ZERO));

    let (unavail_tot, unavail_cores) = compute_windows_cpu_deltas(
        Some(&cur_96),
        &WindowsCpuSample::Unavailable,
        Some(Percent::new(42.5)),
    );
    assert!((unavail_tot.value() - 42.5).abs() < 0.05);
    assert_eq!(unavail_cores, Vec::new());
}

#[test]
fn windows_memory_breakdown_handles_fixtures() {
    // Memory breakdown: honest resident usage, real pagefile swap, separate commit pressure (M5, L4).
    let gib = 1_073_741_824_u64;
    let healthy = compute_windows_memory_breakdown(
        32 * gib,
        18 * gib,
        Some(16 * gib),
        Some(40 * gib),
        8 * gib,
        gib,
    );
    assert_eq!(healthy.available_bytes, 18 * gib);
    // Windows does not expose a Linux active_anon vs file-cache split; leave both 0 so snapshots never mislabel used RAM.
    assert_eq!(healthy.active_anon_bytes, 0);
    assert_eq!(healthy.cache_bytes, 0);
    assert_eq!(healthy.swap_total_bytes, 8 * gib);
    assert_eq!(healthy.swap_used_bytes, gib);
    assert!((healthy.used_pct.value() - 43.75).abs() < 0.1);
    assert!(healthy.pressure_pct.value() < 35.0);

    let commit_exhausted = compute_windows_memory_breakdown(
        32 * gib,
        12 * gib,
        Some(39 * gib),
        Some(40 * gib),
        8 * gib,
        0,
    );
    assert_eq!(commit_exhausted.swap_used_bytes, 0);
    assert!(commit_exhausted.pressure_pct.value() >= 85.0);

    let tight_no_commit = compute_windows_memory_breakdown(32 * gib, 2 * gib, None, None, 0, 0);
    assert!(tight_no_commit.pressure_pct.value() >= 75.0);
}

#[test]
fn windows_nic_and_disk_parsers_handle_fixtures() {
    // Hardware vs virtual NIC filtering uses flags/type/description (never suppressed by user-edited alias; L1).
    assert!(!is_virtual_windows_iface(
        6,
        true,
        false,
        "Intel(R) Ethernet Controller I225-V"
    ));
    assert!(!is_virtual_windows_iface(
        71,
        true,
        false,
        "Intel(R) Wi-Fi 6E AX210 160MHz"
    ));
    assert!(is_virtual_windows_iface(
        24,
        true,
        false,
        "Software Loopback"
    ));
    assert!(is_virtual_windows_iface(
        131,
        true,
        false,
        "Microsoft Tunnel"
    ));
    assert!(is_virtual_windows_iface(
        6,
        true,
        true,
        "QoS Packet Scheduler"
    ));
    assert!(is_virtual_windows_iface(6, false, false, "Realtek PCIe"));
    assert!(is_virtual_windows_iface(
        6,
        true,
        false,
        "Hyper-V Virtual Ethernet Adapter"
    ));
    assert!(is_virtual_windows_iface(
        6,
        true,
        false,
        "Wintun Userspace Tunnel"
    ));
    assert!(is_virtual_windows_iface(
        6,
        true,
        false,
        "VMware Virtual Ethernet Adapter"
    ));

    // Per-disk max busy must not dilute one saturated drive among idle drives or read `_Total` (M7).
    let disk_busy = aggregate_windows_disk_busy(&[
        ("_Total", 75.0),
        ("0 C:", 99.0),
        ("1 D:", 5.0),
        ("2 E:", 100.0),
        ("3 F:", f64::NAN),
    ]);
    assert!((disk_busy.value() - 95.0).abs() < 0.05);
    assert_eq!(
        aggregate_windows_disk_busy(&[("_Total", 0.0)]),
        Percent::ZERO
    );
}

#[test]
fn windows_basic_render_driver_is_not_an_idle_hardware_gpu() {
    let primary = WindowsDxgiAdapterInfo {
        name: "Microsoft Basic Render Driver".into(),
        vendor_id: 0x1414,
        device_id: 0x008c,
        subsys_id: 0,
        luid: 0x6499,
        vram_total_bytes: 0,
    };
    let engine = parse_windows_pdh_gpu_engine_instance(
        "pid_1788_luid_0x00000000_0x00006544_phys_0_eng_3_engtype_3D",
    )
    .expect("Windows 11 software engine");
    let mut busy = aggregate_windows_gpu_engine_busy(&[(engine, 5.777)]);
    let (only_fallback, _) =
        merge_windows_gpus(std::slice::from_ref(&primary), &[], &busy, &HashMap::new());
    assert_eq!(only_fallback, []);

    let integrated = WindowsDxgiAdapterInfo {
        name: "Integrated GPU".into(),
        vendor_id: 0x8086,
        device_id: 0x9a49,
        subsys_id: 0,
        luid: 0x1234,
        vram_total_bytes: 0,
    };
    busy.insert(integrated.luid, Percent::ZERO);
    let (gpus, _) = merge_windows_gpus(&[primary, integrated], &[], &busy, &HashMap::new());
    assert_eq!(gpus.len(), 1);
    let gpu = gpus.first().expect("integrated GPU");
    assert_eq!(gpu.index, 0);
    assert_eq!(gpu.name, "Integrated GPU");
    assert_eq!(gpu.busy_pct, Percent::ZERO);
}

#[test]
fn windows_pdh_gpu_and_nvml_merge_handle_multi_gpu_fixtures() {
    let luid_nv0 = pack_windows_luid(0, 0x0001_0001);
    let luid_igpu = pack_windows_luid(-1, 0x0000_abcd);

    // PDH GPU Engine / Adapter Memory / Process Memory parsing.
    let eng_3d_a = parse_windows_pdh_gpu_engine_instance(
        "pid_4242_luid_0x00000000_0x00010001_phys_0_eng_0_engtype_3D",
    )
    .expect("valid GPU engine instance");
    let eng_3d_b = parse_windows_pdh_gpu_engine_instance(
        "pid_9001_luid_0x00000000_0x00010001_phys_0_eng_0_engtype_3D",
    )
    .expect("second pid on same 3D engine");
    let eng_copy = parse_windows_pdh_gpu_engine_instance(
        "pid_4242_luid_0x00000000_0x00010001_phys_0_eng_1_engtype_Copy",
    )
    .expect("separate copy engine");
    let eng_igpu = parse_windows_pdh_gpu_engine_instance(
        "pid_555_luid_0xffffffff_0x0000abcd_phys_0_eng_0_engtype_Compute_0",
    )
    .expect("negative high-part LUID instance");
    assert_eq!(eng_igpu.luid, luid_igpu);
    assert_eq!(
        parse_windows_pdh_gpu_adapter_mem_instance("luid_0x00000000_0x00010001_phys_0"),
        Some(luid_nv0)
    );
    assert_eq!(
        parse_windows_pdh_gpu_mem_instance("pid_4242_luid_0x00000000_0x00010001_phys_0"),
        Some((4242, luid_nv0))
    );
    assert!(parse_windows_pdh_gpu_engine_instance("not_a_gpu_instance").is_none());

    let pdh_busy = aggregate_windows_gpu_engine_busy(&[
        (eng_3d_a.clone(), 35.0),
        (eng_3d_b, 25.0),
        (eng_copy, 40.0),
        (eng_3d_a, f64::NAN),
        (eng_igpu.clone(), 125.0),
        (eng_igpu, -10.0),
    ]);
    assert!((pdh_busy.get(&luid_nv0).expect("nv0").value() - 60.0).abs() < 0.05);
    assert!((pdh_busy.get(&luid_igpu).expect("igpu").value() - 100.0).abs() < 0.05);
}

#[test]
fn windows_nvml_dxgi_and_process_vram_merge_handles_multi_gpu() {
    let luid_nv0 = pack_windows_luid(0, 0x0001_0001);
    let luid_nv1 = pack_windows_luid(0, 0x0001_0002);
    let luid_igpu = pack_windows_luid(-1, 0x0000_abcd);
    let pdh_busy = HashMap::from([
        (luid_nv0, Percent::new(60.0)),
        (luid_igpu, Percent::new(100.0)),
    ]);

    // H4 + M8: Two NVIDIA adapters where NVML only opens one (and its util fails -> PDH fallback),
    // plus an AMD/Intel iGPU with external VRAM allocation via PDH Adapter Memory, plus headless TCC NVML GPU.
    let gib = 1_073_741_824_u64;
    let dxgi = vec![
        WindowsDxgiAdapterInfo {
            name: String::from("RTX 4090 Primary"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: 0x1111,
            luid: luid_nv0,
            vram_total_bytes: 24 * gib,
        },
        WindowsDxgiAdapterInfo {
            name: String::from("RTX 4090 Secondary"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: 0x2222,
            luid: luid_nv1,
            vram_total_bytes: 24 * gib,
        },
        WindowsDxgiAdapterInfo {
            name: String::from("AMD Radeon RX 6800 XT"),
            vendor_id: 0x1002,
            device_id: 0x73BF,
            subsys_id: 0x3333,
            luid: luid_igpu,
            vram_total_bytes: 16 * gib,
        },
    ];
    let nvml = vec![
        WindowsNvmlGpuInfo {
            name: String::from("NVIDIA GeForce RTX 4090"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: Some(0x1111),
            is_tcc: false,
            busy_pct: None, // Force per-metric fallback to PDH 60%!
            vram_used_bytes: Some(10 * gib),
            vram_total_bytes: Some(24 * gib),
            power_w: None,
            temp_c: None,
            fan_rpm: Some(1450),
            throttled: false,
        },
        WindowsNvmlGpuInfo {
            name: String::from("NVIDIA RTX 4090 TCC"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: Some(0x2222), // Same PCI IDs as Secondary WDDM, but TCC must NEVER steal DXGI!
            is_tcc: true,
            busy_pct: Some(Percent::new(80.0)),
            vram_used_bytes: Some(18 * gib),
            vram_total_bytes: Some(24 * gib),
            power_w: None,
            temp_c: None,
            fan_rpm: None,
            throttled: false,
        },
    ];
    let pdh_adapter_vram = HashMap::from([(luid_nv1, 7 * gib), (luid_igpu, 12 * gib)]);
    let pdh_proc_vram = HashMap::from([((4242, luid_nv0), 4 * gib), ((4242, luid_nv1), 6 * gib)]);

    let (gpus, matched_luids) = merge_windows_gpus(&dxgi, &nvml, &pdh_busy, &pdh_adapter_vram);
    assert_eq!(gpus.len(), 4);
    assert_eq!(matched_luids, vec![Some(luid_nv0), None]);
    let g0 = gpus.first().expect("matched nv0");
    assert_eq!(g0.name, "NVIDIA GeForce RTX 4090");
    assert!((g0.busy_pct.value() - 60.0).abs() < 0.05);
    assert_eq!(g0.vram_used.as_u64(), 10 * gib);
    assert_eq!(g0.fan_rpm, Some(1450));
    let g1 = gpus.get(1).expect("unmatched second nvidia preserved");
    assert_eq!(g1.name, "RTX 4090 Secondary");
    assert_eq!(g1.vram_used.as_u64(), 7 * gib);
    let g2 = gpus.get(2).expect("amd adapter gets external PDH VRAM");
    assert_eq!(g2.vram_used.as_u64(), 12 * gib);
    assert!((g2.busy_pct.value() - 100.0).abs() < 0.05);
    let g3 = gpus.get(3).expect("headless TCC preserved");
    assert_eq!(g3.name, "NVIDIA RTX 4090 TCC");

    // Missing adapter PDH counter must stay 0 (never synthesize adapter VRAM by summing per-process shared usage).
    let (gpus_no_adapter_vram, _) = merge_windows_gpus(&dxgi, &[], &pdh_busy, &HashMap::new());
    assert!(
        gpus_no_adapter_vram
            .iter()
            .all(|g| g.vram_used.as_u64() == 0)
    );

    // Multi-GPU per-process VRAM deduplicates same-LUID PDH/NVML via max and SUMS disjoint adapters!
    let merged_proc = merge_windows_process_vram(
        &pdh_proc_vram,
        &[
            (Some(luid_nv0), HashMap::from([(4242, 5 * gib)])),
            (None, HashMap::from([(4242, 8 * gib)])),
        ],
    );
    assert_eq!(merged_proc.get(&4242).copied(), Some(19 * gib));
}

#[test]
fn windows_nvml_matcher_rejects_conflicts_and_pairs_constrained_before_wildcards() {
    let gib = 1_073_741_824_u64;
    let luid_a = pack_windows_luid(0, 1);
    let luid_b = pack_windows_luid(0, 2);
    let luid_c = pack_windows_luid(0, 3);
    let empty_busy: HashMap<u64, Percent> = HashMap::new();
    let empty_vram: HashMap<u64, u64> = HashMap::new();

    let mk_dxgi = |name: &str, subsys: u32, luid: u64| WindowsDxgiAdapterInfo {
        name: String::from(name),
        vendor_id: 0x10DE,
        device_id: 0x2684,
        subsys_id: subsys,
        luid,
        vram_total_bytes: 24 * gib,
    };
    let mk_nvml = |name: &str, subsys: Option<u32>| WindowsNvmlGpuInfo {
        name: String::from(name),
        vendor_id: 0x10DE,
        device_id: 0x2684,
        subsys_id: subsys,
        is_tcc: false,
        busy_pct: Some(Percent::new(25.0)),
        vram_used_bytes: Some(gib),
        vram_total_bytes: Some(24 * gib),
        power_w: None,
        temp_c: None,
        fan_rpm: None,
        throttled: false,
    };

    // 1. Conflicting nonzero subsys IDs must NEVER certify a LUID or merge boards.
    let (gpus_conflict, luids_conflict) = merge_windows_gpus(
        &[mk_dxgi("Board A", 0x1111, luid_a)],
        &[mk_nvml("NVML Board B", Some(0x2222))],
        &empty_busy,
        &empty_vram,
    );
    assert_eq!(gpus_conflict.len(), 2);
    assert_eq!(luids_conflict, vec![None]);

    // 2. DXGI `[A, A, B]` + NVML `[unknown, A, A]` must pair exact `A`s before wildcard -> 3 rows (not 4), no false LUIDs.
    let (gpus_mixed, luids_mixed) = merge_windows_gpus(
        &[
            mk_dxgi("DXGI A0", 0xAAAA, luid_a),
            mk_dxgi("DXGI A1", 0xAAAA, luid_b),
            mk_dxgi("DXGI B", 0xBBBB, luid_c),
        ],
        &[
            mk_nvml("NVML Unknown", None),
            mk_nvml("NVML A0", Some(0xAAAA)),
            mk_nvml("NVML A1", Some(0xAAAA)),
        ],
        &empty_busy,
        &empty_vram,
    );
    assert_eq!(gpus_mixed.len(), 3);
    assert_eq!(luids_mixed, vec![None, None, None]);

    // 3. DXGI `[A, B]` + NVML `[unknown, A]`: wildcard blocks LUID certification, so neither row
    //    receives unverified NVML enrichment while pairing still prevents duplicate rows -> 2 DXGI rows.
    let (gpus_wild, luids_wild) = merge_windows_gpus(
        &[
            mk_dxgi("Board A", 0xAAAA, luid_a),
            mk_dxgi("Board B", 0xBBBB, luid_b),
        ],
        &[
            mk_nvml("NVML Unknown", None),
            mk_nvml("NVML Exact A", Some(0xAAAA)),
        ],
        &empty_busy,
        &empty_vram,
    );
    assert_eq!(gpus_wild.len(), 2);
    assert_eq!(luids_wild, vec![None, None]);
    assert_eq!(gpus_wild.first().expect("a").name, "Board A");
    assert_eq!(gpus_wild.get(1).expect("b").name, "Board B");

    // 4. Distinct known nonzero subsys IDs certify both LUIDs unambiguously.
    let (gpus_exact, luids_exact) = merge_windows_gpus(
        &[
            mk_dxgi("Board A", 0xAAAA, luid_a),
            mk_dxgi("Board B", 0xBBBB, luid_b),
        ],
        &[
            mk_nvml("NVML B", Some(0xBBBB)),
            mk_nvml("NVML A", Some(0xAAAA)),
        ],
        &empty_busy,
        &empty_vram,
    );
    assert_eq!(gpus_exact.len(), 2);
    assert_eq!(luids_exact, vec![Some(luid_b), Some(luid_a)]);
}

#[test]
fn windows_nvml_matcher_keeps_identical_twins_luid_unverified() {
    let gib = 1_073_741_824_u64;
    let luid_a = pack_windows_luid(0, 1);
    let luid_b = pack_windows_luid(0, 2);

    // Identical twin WDDM boards are emitted once each (no duplicates) with unverified LUIDs (`None`)
    // so neither board ever steals the other's PDH busy or mis-deduplicates VRAM.
    let dxgi_twins = vec![
        WindowsDxgiAdapterInfo {
            name: String::from("Twin 0"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: 0xAAAA,
            luid: luid_a,
            vram_total_bytes: 24 * gib,
        },
        WindowsDxgiAdapterInfo {
            name: String::from("Twin 1"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: 0xAAAA,
            luid: luid_b,
            vram_total_bytes: 24 * gib,
        },
    ];
    let nvml_twins = vec![
        WindowsNvmlGpuInfo {
            name: String::from("NVML Twin 0"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: Some(0xAAAA),
            is_tcc: false,
            busy_pct: None,
            vram_used_bytes: Some(gib),
            vram_total_bytes: Some(24 * gib),
            power_w: None,
            temp_c: None,
            fan_rpm: None,
            throttled: false,
        },
        WindowsNvmlGpuInfo {
            name: String::from("NVML Twin 1"),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            subsys_id: Some(0xAAAA),
            is_tcc: false,
            busy_pct: Some(Percent::new(50.0)),
            vram_used_bytes: Some(2 * gib),
            vram_total_bytes: Some(24 * gib),
            power_w: None,
            temp_c: None,
            fan_rpm: None,
            throttled: false,
        },
    ];
    let twin_pdh_busy = HashMap::from([(luid_a, Percent::new(88.0)), (luid_b, Percent::new(12.0))]);
    let twin_pdh_vram = HashMap::from([(luid_a, 9 * gib), (luid_b, 3 * gib)]);
    let (gpus_twins, luids_twins) =
        merge_windows_gpus(&dxgi_twins, &nvml_twins, &twin_pdh_busy, &twin_pdh_vram);
    assert_eq!(gpus_twins.len(), 2);
    assert_eq!(luids_twins, vec![None, None]);
    let t0 = gpus_twins.first().expect("t0");
    let t1 = gpus_twins.get(1).expect("t1");
    assert_eq!(t0.name, "Twin 0");
    assert!((t0.busy_pct.value() - 88.0).abs() < 0.05);
    assert_eq!(t0.vram_used.as_u64(), 9 * gib);
    assert_eq!(t1.name, "Twin 1");
    assert!((t1.busy_pct.value() - 12.0).abs() < 0.05);
    assert_eq!(t1.vram_used.as_u64(), 3 * gib);
}

#[test]
fn windows_env_paths_and_presentmon_parsers_handle_fixtures() {
    let encode_env = |entries: &[&str]| -> Vec<u16> {
        let mut out = Vec::new();
        for e in entries {
            out.extend(e.encode_utf16());
            out.push(0);
        }
        out.push(0);
        out
    };
    let mut with_trailing = encode_env(&[
        "REX_BLOCK=blk-1",
        "ZELLIJ_SESSION_NAME=dev",
        "ZELLIJ_PANE_ID=7",
        "TMUX_PANE=%3",
    ]);
    with_trailing.extend("BARO_WORKLOAD=ignored".encode_utf16());
    with_trailing.push(0);
    assert_eq!(
        parse_windows_utf16_environ_session_tag(&with_trailing),
        Some(String::from("tmux:%3"))
    );
    assert_eq!(
        parse_windows_utf16_environ_session_tag(&encode_env(&[
            "tmux_pane=%1",
            "baro_workload=ml-train",
        ])),
        Some(String::from("baro:ml-train"))
    );
    // Unterminated final entry from a truncated ReadProcessMemory must be ignored (L2).
    let truncated: Vec<u16> = "BARO_WORKLOAD=partial_trun".encode_utf16().collect();
    assert_eq!(parse_windows_utf16_environ_session_tag(&truncated), None);

    // Rooted drive and UNC CWD preservation + service ImagePath parsing (H1, L2).
    assert_eq!(normalize_windows_cwd(r"C:\"), Some(String::from(r"C:\")));
    assert_eq!(
        normalize_windows_cwd(r"C:\Users\matt\"),
        Some(String::from(r"C:\Users\matt"))
    );
    assert_eq!(
        normalize_windows_cwd(r"\\fileserver\share\"),
        Some(String::from(r"\\fileserver\share\"))
    );
    assert_eq!(
        normalize_windows_cwd(r"\\fileserver\share\proj\"),
        Some(String::from(r"\\fileserver\share\proj"))
    );
    assert_eq!(
        parse_windows_service_image_dir(
            r#""C:\Program Files\Intel\PresentMon\PresentMonService.exe" --svc"#
        ),
        Some(String::from(r"C:\Program Files\Intel\PresentMon"))
    );
    assert_eq!(parse_windows_service_image_dir(r"relative\svc.exe"), None);
    // OS-known token expansion rejects untrusted environment tokens (H2).
    assert_eq!(
        expand_windows_trusted_service_path(
            r#""%ProgramFiles%\Intel\PresentMon\PresentMonService.exe" --svc"#,
            Some(r"C:\Program Files"),
            Some(r"C:\Program Files (x86)"),
            Some(r"C:\Windows"),
        )
        .as_deref()
        .and_then(parse_windows_service_image_dir),
        Some(String::from(r"C:\Program Files\Intel\PresentMon"))
    );
    assert_eq!(
        expand_windows_trusted_service_path(
            r"%SystemRoot%\System32\PresentMonService.exe",
            Some(r"C:\Program Files"),
            Some(r"C:\Program Files (x86)"),
            Some(r"C:\Windows"),
        )
        .as_deref()
        .and_then(parse_windows_service_image_dir),
        Some(String::from(r"C:\Windows\System32"))
    );
    assert!(
        expand_windows_trusted_service_path(
            r"%USERPROFILE%\evil\PresentMonService.exe",
            Some(r"C:\Program Files"),
            Some(r"C:\Program Files (x86)"),
            Some(r"C:\Windows"),
        )
        .is_none()
    );

    // Shell/overlay exclusions.
    assert!(is_windows_shell_or_system_overlay_exe("Explorer.EXE"));
    assert!(is_windows_shell_or_system_overlay_exe("baro-gui.exe"));
    assert!(!is_windows_shell_or_system_overlay_exe("Cyberpunk2077.exe"));
}

#[test]
fn windows_presentmon_parsers_handle_fixtures() {
    // Honest PresentMon metric resolution (M9): never fabricate 0.0 GPU busy or fake 1% low from avg FPS.
    let direct = resolve_windows_frame_metrics(8.33, 6.2, 95.5, 11.0, "  eldenring.exe  ")
        .expect("direct frame metrics");
    assert_eq!(direct.target_name, "eldenring.exe");
    assert!((direct.gpu_busy_ms.value() - 6.2).abs() < 0.01);

    let p99_fb =
        resolve_windows_frame_metrics(10.0, 22.5, 0.0, 20.0, "game.exe").expect("p99 fallback");
    assert!((p99_fb.gpu_busy_ms.value() - 22.5).abs() < 0.01);
    assert!((p99_fb.one_pct_low_fps.value() - 50.0).abs() < 0.05);

    // Invalid GPU busy or missing tail stats withhold the incomplete sample cleanly.
    assert!(resolve_windows_frame_metrics(16.0, f64::NAN, 60.0, 18.0, "game.exe").is_none());
    assert!(resolve_windows_frame_metrics(16.0, 8.0, 0.0, 0.0, "game.exe").is_none());
    assert!(resolve_windows_frame_metrics(0.0, 1.0, 60.0, 10.0, "game.exe").is_none());
    assert!(resolve_windows_frame_metrics(8.0, 4.0, 60.0, 10.0, "   ").is_none());

    // Multi-swapchain selection is order-independent and transitive relative to global max displayed FPS (L12).
    let hidden_heavy =
        resolve_windows_frame_metrics(15.0, 12.0, 60.0, 16.0, "game.exe").expect("hid");
    let slow_displayed =
        resolve_windows_frame_metrics(11.1, 2.0, 72.0, 14.0, "game.exe").expect("disp");
    let chosen =
        select_windows_presentmon_chain(&[(0.0, hidden_heavy), (0.2, slow_displayed.clone())])
            .expect("chosen");
    assert!((chosen.frametime_ms.value() - slow_displayed.frametime_ms.value()).abs() < 0.01);

    let chain_top = resolve_windows_frame_metrics(16.6, 4.0, 58.0, 17.0, "game.exe").expect("top");
    let chain_mid = resolve_windows_frame_metrics(16.7, 8.0, 57.0, 17.5, "game.exe").expect("mid");
    let chain_out = resolve_windows_frame_metrics(16.8, 12.0, 56.0, 18.0, "game.exe").expect("out");
    let forward = [
        (60.0, chain_top.clone()),
        (59.6, chain_mid.clone()),
        (59.2, chain_out.clone()),
    ];
    let reverse = [(59.2, chain_out), (59.6, chain_mid), (60.0, chain_top)];
    let win_fwd = select_windows_presentmon_chain(&forward).expect("fwd");
    let win_rev = select_windows_presentmon_chain(&reverse).expect("rev");
    assert!((win_fwd.gpu_busy_ms.value() - 8.0).abs() < 0.01);
    assert!((win_rev.gpu_busy_ms.value() - 8.0).abs() < 0.01);
}

proptest! {
    #[test]
    fn parsers_never_panic_on_arbitrary_text(noise in "\\PC{0,256}") {
        let _ = parse_psi(&noise);
        let _ = parse_meminfo(&noise);
        let _ = parse_proc_stat(&noise);
        let _ = parse_diskstats(&noise);
        let _ = parse_net_dev(&noise);
        let _ = parse_drm_fdinfo(&noise);
        let _ = parse_proc_pid_stat(&noise);
        let _ = parse_proc_io(&noise);
        let _ = parse_uptime_secs(&noise);
        let _ = parse_environ_session_tag(noise.as_bytes());
        let _ = parse_kern_procargs2(noise.as_bytes());
        let _ = parse_iokit_user_client_creator(&noise);
        let _ = ioreport_energy_to_watts(1000, &noise, 1.0);
        let _ = classify_macos_energy_channel(&noise);
        let _ = classify_macos_temp_sensor(&noise);
        let _ = decode_smc_value(*b"flt ", noise.as_bytes());
        let _ = parse_windows_pdh_gpu_engine_instance(&noise);
        let _ = parse_windows_pdh_gpu_adapter_mem_instance(&noise);
        let _ = parse_windows_pdh_gpu_mem_instance(&noise);
        let _ = is_windows_shell_or_system_overlay_exe(&noise);
        let _ = normalize_windows_cwd(&noise);
        let _ = parse_windows_service_image_dir(&noise);
    }

    #[test]
    fn raw_bytes_parsers_never_panic(
        data in proptest::collection::vec(any::<u8>(), 0..512),
        fourcc in any::<[u8; 4]>(),
    ) {
        let _ = parse_kern_procargs2(&data);
        let _ = parse_macos_iflist2(&data);
        let _ = decode_smc_value(fourcc, &data);
        for known in [*b"flt ", *b"fpe2", *b"sp78", *b"ui8 ", *b"ui16"] {
            let _ = decode_smc_value(known, &data);
        }
    }

    #[test]
    fn macos_memory_helpers_preserve_invariants(
        total_mb in 1_u64..1_048_576,
        internal_pages in 0_u64..1_000_000,
        purgeable_pages in 0_u64..1_000_000,
        wire_pages in 0_u64..1_000_000,
        compressor_pages in 0_u64..1_000_000,
        external_pages in 0_u64..1_000_000,
        memstatus in proptest::option::of(-50_i32..150),
        vm_press in proptest::option::of(0_i32..8),
    ) {
        let total = total_mb * 1024 * 1024;
        let b = compute_macos_memory_breakdown(
            total,
            16_384,
            internal_pages,
            purgeable_pages,
            wire_pages,
            compressor_pages,
            external_pages,
        );
        prop_assert!(b.available_bytes <= total);
        prop_assert!(b.used_bytes <= total);
        prop_assert!((0.0..=100.0).contains(&b.used_pct.value()));
        let p = compute_macos_memory_pressure(memstatus, vm_press, b.available_bytes, total);
        prop_assert!((0.0..=100.0).contains(&p.value()));
    }

    #[test]
    fn macos_cpu_power_resolution_never_emits_negative_or_non_finite(
        cpu_watts in proptest::option::of(any::<f32>()),
        cpu_alive in any::<bool>(),
        gfx_watts in proptest::option::of(any::<f32>()),
        smc in proptest::option::of((any::<f32>(), any::<bool>())),
    ) {
        let smc_mapped = smc.map(|(w, is_pkg)| {
            let domain = if is_pkg {
                MacosSmcPowerDomain::PackageSoc
            } else {
                MacosSmcPowerDomain::CpuOnly
            };
            (w, domain)
        });
        if let Some(out) = resolve_macos_cpu_power_w(cpu_watts, cpu_alive, gfx_watts, smc_mapped) {
            prop_assert!(out.is_finite());
            prop_assert!(out >= 0.0);
            prop_assert!(!out.is_sign_negative());
        }
    }

    #[test]
    fn windows_helpers_preserve_invariants(
        idle in any::<u64>(),
        kernel in any::<u64>(),
        user in any::<u64>(),
        total_mb in 1_u64..1_048_576,
        avail_mb in 0_u64..2_097_152,
        commit_total in proptest::option::of(0_u64..4_000_000_000_000),
        commit_limit in proptest::option::of(0_u64..4_000_000_000_000),
        pf_total in 0_u64..4_000_000_000_000,
        pf_used in 0_u64..4_000_000_000_000,
        utf16_env in proptest::collection::vec(any::<u16>(), 0..256),
        ft in any::<f64>(),
        gpu_busy in any::<f64>(),
        one_pct in any::<f64>(),
        p99 in any::<f64>(),
        target in "\\PC{0,32}",
    ) {
        let ticks = windows_cpu_ticks_from_100ns(idle, kernel, user);
        prop_assert!(ticks.active <= ticks.total);

        let total_phys = total_mb * 1024 * 1024;
        let avail_phys = avail_mb * 1024 * 1024;
        let mem = compute_windows_memory_breakdown(
            total_phys,
            avail_phys,
            commit_total,
            commit_limit,
            pf_total,
            pf_used,
        );
        prop_assert!(mem.available_bytes <= total_phys);
        prop_assert_eq!(mem.cache_bytes, 0);
        prop_assert_eq!(mem.active_anon_bytes, 0);
        prop_assert!(mem.swap_used_bytes <= mem.swap_total_bytes);
        prop_assert!((0.0..=100.0).contains(&mem.used_pct.value()));
        prop_assert!((0.0..=100.0).contains(&mem.pressure_pct.value()));

        let _ = parse_windows_utf16_environ_session_tag(&utf16_env);

        if let Some(fm) = resolve_windows_frame_metrics(ft, gpu_busy, one_pct, p99, &target) {
            prop_assert!(fm.frametime_ms.value().is_finite());
            prop_assert!(fm.frametime_ms.value() > 0.0 && fm.frametime_ms.value() <= 10_000.0);
            prop_assert!(fm.gpu_busy_ms.value().is_finite() && fm.gpu_busy_ms.value() >= 0.0);
            prop_assert!(
                fm.one_pct_low_fps.value().is_finite() && fm.one_pct_low_fps.value() > 0.0
            );
            prop_assert!(!fm.target_name.is_empty());
        }
    }
}

#[test]
fn network_parser_retains_packet_denominators_and_rejects_invalid_counters() {
    let ifaces = parse_net_dev("wlo1: 1000 10 0 2 0 0 0 0 500 5 0 3 0 0 0 0");
    let wifi = ifaces.first().expect("wlo1");
    assert_eq!(wifi.recv_packets, Some(10));
    assert_eq!(wifi.send_packets, Some(5));
    assert_eq!(
        parse_net_dev("eth0: 100 bogus 0 0 0 0 0 0 50 1 0 0"),
        Vec::new()
    );
}

#[test]
fn vmstat_diskstats_col13_and_cgroup_parsers_handle_fixtures_and_edges() {
    let vm = parse_vmstat("pswpin 100\npswpout 250\npgmajfault 40\noom_kill 3\n");
    assert_eq!(vm.pswpin, Some(100));
    assert_eq!(vm.pswpout, Some(250));
    assert_eq!(vm.pgmajfault, Some(40));
    assert_eq!(vm.oom_kill, Some(3));
    let missing = parse_vmstat("nr_free_pages 999\npswpin bogus\n");
    assert_eq!(missing.pswpin, None);
    assert_eq!(missing.pswpout, None);
    assert_eq!(missing.oom_kill, None);

    let ds_14 = parse_diskstats(
        "   8       0 sda 10 0 160 20 5 0 80 15 1 25 900 0 0 0\n\
           8       1 sda1 10 0 160 20 5 0 80 15 1 25 900 0 0 0\n",
    );
    assert_eq!(ds_14.len(), 1);
    assert_eq!(ds_14.first().expect("sda").weighted_io_time_ms, Some(900));
    let ds_12 = parse_diskstats("   8       0 sda 10 0 160 20 5 0 80 15 1\n");
    assert_eq!(ds_12.len(), 0);
    let ds_13_exact = parse_diskstats("   8       0 sda 10 0 160 20 5 0 80 15 1 25\n");
    assert_eq!(
        ds_13_exact.first().expect("sda13").weighted_io_time_ms,
        None
    );
    let ds_nonzero =
        parse_diskstats(" 259       0 nvme0n1 10 0 160 20 5 0 80 15 1 25 4200 0 0 0\n");
    assert_eq!(
        ds_nonzero.first().expect("nvme0n1").weighted_io_time_ms,
        Some(4200)
    );

    let cpu = parse_cgroup_cpu_stat("usage_usec 123456\nthrottled_usec 789\n").expect("cpu.stat");
    assert_eq!(cpu.usage_usec, 123_456);
    assert_eq!(cpu.throttled_usec, Some(789));
    assert!(parse_cgroup_cpu_stat("user_usec 10\n").is_none());

    let ev = parse_cgroup_memory_events("low 1\nhigh 5\nmax 2\noom 4\noom_kill 3\n");
    assert_eq!(ev.high, 5);
    assert_eq!(ev.max, 2);
    assert_eq!(ev.oom_kill, 3);

    let io = parse_cgroup_io_stat(
        "8:0 rbytes=100 wbytes=200 rios=1 wios=2\n251:0 rbytes=50 wbytes=25 dbytes=0\n",
    );
    assert_eq!(io.read_bytes, 150);
    assert_eq!(io.write_bytes, 225);

    // Filtered io.stat excludes zram/dm virtual devices while summing whole physical block devs.
    let io_filtered = baro_collectors::parsers::parse_cgroup_io_stat_filtered(
        "8:0 rbytes=100 wbytes=200 rios=1 wios=2\n\
         252:0 rbytes=999 wbytes=888 rios=9 wios=9\n\
         259:0 rbytes=40 wbytes=60 rios=2 wios=3\n\
         253:0 rbytes=777 wbytes=666 rios=4 wios=4\n",
        Some(&[(8, 0), (259, 0)]),
    );
    assert_eq!(io_filtered.read_bytes, 140);
    assert_eq!(io_filtered.write_bytes, 260);

    assert_eq!(parse_cgroup_u64("4096\n"), Some(4096));
    assert_eq!(parse_cgroup_u64("max\n"), None);
    assert_eq!(parse_cgroup_u64("bad"), None);
}

proptest! {
    #[test]
    fn vmstat_and_cgroup_parsers_never_panic_on_arbitrary_text(input in "\\PC{0,256}") {
        let _ = parse_vmstat(&input);
        let _ = parse_cgroup_cpu_stat(&input);
        let _ = parse_cgroup_memory_events(&input);
        let _ = parse_cgroup_io_stat(&input);
        let _ = parse_cgroup_u64(&input);
    }
}
