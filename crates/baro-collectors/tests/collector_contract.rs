use baro_collectors::parsers::{
    parse_diskstats, parse_drm_fdinfo, parse_environ_rex_block, parse_meminfo, parse_net_dev,
    parse_proc_pid_stat, parse_proc_stat, parse_proc_status_rss_bytes, parse_psi,
    parse_uptime_secs,
};
use baro_core::collector::Collector;
use baro_core::sim::SimCollector;
use proptest::prelude::*;

fn assert_snapshot_contract(snap: &baro_core::types::SystemSnapshot) {
    assert_ne!(snap.host.id.as_str(), "");
    assert!(snap.memory.total.as_u64() > 0);
    assert!(snap.memory.available.as_u64() <= snap.memory.total.as_u64());
    assert!((0.0..=100.0).contains(&snap.cpu.total_pct.value()));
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
}

#[cfg(target_os = "linux")]
#[test]
fn linux_collector_satisfies_contract_on_real_host() {
    let mut collector = baro_collectors::NativeCollector::new();
    let first = collector.collect().expect("first linux snapshot");
    std::thread::sleep(std::time::Duration::from_millis(80));
    let second = collector.collect().expect("second linux snapshot");

    assert_snapshot_contract(&first);
    assert_snapshot_contract(&second);
    assert!(second.timestamp_ms >= first.timestamp_ms);
    assert!(!second.processes.is_empty(), "expected live OS processes");
    // Collector should run well under 250ms even with fdinfo scanning.
    assert!(second.collector_duration_us < 250_000);
}

#[test]
fn parsers_handle_real_linux_fixtures() {
    let psi = parse_psi(
        "some avg10=10.84 avg60=37.37 avg300=44.25 total=5790772063\n\
         full avg10=1.25 avg60=0.40 avg300=0.10 total=100\n",
    )
    .expect("psi parses");
    assert!((psi.some_avg10.value() - 10.84).abs() < 0.01);
    assert!((psi.full_avg10.value() - 1.25).abs() < 0.01);

    let mem = parse_meminfo(
        "MemTotal:       32766848 kB\n\
         MemFree:          463760 kB\n\
         MemAvailable:    7317772 kB\n\
         Buffers:             548 kB\n\
         Cached:          7292580 kB\n\
         AnonPages:       8070564 kB\n\
         SwapTotal:       8388604 kB\n\
         SwapFree:        8000000 kB\n",
    )
    .expect("meminfo parses");
    assert_eq!(mem.total_bytes, 32_766_848 * 1024);
    assert_eq!(mem.available_bytes, 7_317_772 * 1024);

    let stat = parse_proc_stat(
        "cpu  100 0 50 850 0 0 0 0 0 0\n\
         cpu0 50 0 25 425 0 0 0 0 0 0\n\
         procs_running 4\n",
    )
    .expect("stat parses");
    assert_eq!(stat.per_core.len(), 1);
    assert_eq!(stat.run_queue_len, 4);

    let pid_stat = parse_proc_pid_stat(
        "4242 (Web Content (isolated)) S 100 100 100 0 -1 4194304 10 0 0 0 120 35 0 0 20 0 1 0 1000 0 0",
    )
    .expect("pid stat handles spaces and parens");
    assert_eq!(pid_stat.pid, 4242);
    assert_eq!(pid_stat.comm, "Web Content (isolated)");
    assert_eq!(pid_stat.ppid, 100);
    assert_eq!(pid_stat.utime, 120);
    assert_eq!(pid_stat.stime, 35);

    let disk = parse_diskstats(
        "   8       0 sda 10 0 200 5 10 0 400 8 0 13 13 0 0 0 0 0 0\n\
            8       1 sda1 10 0 200 5 10 0 400 8 0 13 13 0 0 0 0 0 0\n\
          259       0 nvme0n1 1 0 10 1 1 0 20 1 0 2 2 0 0 0 0 0 0\n\
          259       1 nvme0n1p1 1 0 10 1 1 0 20 1 0 2 2 0 0 0 0 0 0\n",
    );
    assert_eq!(disk.read_bytes, 210 * 512);
    assert_eq!(disk.write_bytes, 420 * 512);

    let net = parse_net_dev(
        "    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n\
          wlo1: 1000 10 0 2 0 0 0 0 500 5 0 3 0 0 0 0\n",
    );
    assert_eq!(net.recv_bytes, 1000);
    assert_eq!(net.send_bytes, 500);
    assert_eq!(net.drop_count, 5);

    assert_eq!(
        parse_drm_fdinfo("drm-memory-vram:\t1024 KiB\n"),
        1024 * 1024
    );
    assert_eq!(
        parse_proc_status_rss_bytes("Name:\tfoo\nVmRSS:\t2048 kB\n"),
        2048 * 1024
    );
    assert_eq!(
        parse_environ_rex_block(b"HOME=/home/matt\0REX_BLOCK=blk-123\0TERM=xterm\0"),
        Some(String::from("blk-123"))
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
        let _ = parse_proc_status_rss_bytes(&noise);
        let _ = parse_uptime_secs(&noise);
        let _ = parse_environ_rex_block(noise.as_bytes());
    }
}
