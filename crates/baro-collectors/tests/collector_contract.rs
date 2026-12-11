use baro_collectors::parsers::{
    MacosCpuEnergyState, MacosEnergyChannel, MacosSmcPowerDomain, MacosTempKind,
    classify_macos_energy_channel, classify_macos_temp_sensor, compute_macos_memory_breakdown,
    compute_macos_memory_pressure, decode_smc_value, ioreport_energy_to_watts,
    is_supported_smc_data_type, is_virtual_iface_name, macos_iflist2_abi, macos_storage_busy_pct,
    parse_diskstats, parse_drm_fdinfo, parse_environ_session_tag, parse_iokit_user_client_creator,
    parse_kern_procargs2, parse_macos_iflist2, parse_meminfo, parse_net_dev, parse_proc_io,
    parse_proc_pid_stat, parse_proc_stat, parse_psi, parse_uptime_secs, resolve_macos_cpu_power_w,
};
use baro_core::collector::Collector;
use baro_core::lens::evaluate;
use baro_core::sim::SimCollector;
use baro_core::types::{HealthState, Lens};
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

    assert!(is_supported_smc_data_type(*b"flt "));
    assert!(is_supported_smc_data_type(*b"sp78"));
    assert!(!is_supported_smc_data_type(*b"hex_"));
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
}
