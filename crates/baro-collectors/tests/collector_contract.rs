use baro_collectors::parsers::{
    is_virtual_iface_name, parse_diskstats, parse_drm_fdinfo, parse_environ_session_tag,
    parse_meminfo, parse_net_dev, parse_proc_io, parse_proc_pid_stat, parse_proc_stat, parse_psi,
    parse_uptime_secs,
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
    }
}
