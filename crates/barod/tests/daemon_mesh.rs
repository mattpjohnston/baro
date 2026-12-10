use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::hosts::Endpoint;
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};
use barod::client::{
    MultiHostManager, PeerSpec, PeerUpdate, connect_ordered, fetch_backfill_snapshots,
    fetch_latest_snapshot, load_host_registry, probe_endpoints, save_host_registry,
};
use barod::server::{DaemonConfig, DaemonServer};

static TEST_SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
fn unique_sock_path(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{prefix}_{nanos}_{seq}.sock"))
}

fn spawn_sim_tcp_server(
    scenario: SimScenario,
    seed: u64,
    host_label: &str,
    preseed_len: usize,
) -> Result<
    (
        DaemonServer,
        std::net::SocketAddr,
        std::thread::JoinHandle<()>,
    ),
    Box<dyn std::error::Error>,
> {
    let mut sim = SimCollector::with_scenario(seed, scenario);
    let mut preseed = sim.preseed_history(preseed_len);
    let label = HostId::new(host_label)?;
    for s in &mut preseed {
        s.host.id = label.clone();
    }

    let collector = SimCollector::with_scenario(seed + 100, scenario);
    let cap = NonZeroUsize::MIN.saturating_add(199);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 60,
            history_capacity: cap,
            preseed,
        },
    )?;
    let (addr, handle) = server.serve_tcp("127.0.0.1:0")?;
    Ok((server, addr, handle))
}

#[test]
fn daemon_probe_failover_and_zero_gap_backfill_work_end_to_end() {
    let (server, addr, accept_handle) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 5, "ml-box", 8).expect("spawn server");

    // Ordered endpoint list falls back past missing unix socket to live TCP socket.
    let ordered = vec![
        Endpoint::Unix(PathBuf::from(
            "/tmp/barod_missing_failover_test_999999.sock",
        )),
        Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: addr.port(),
        },
    ];
    let (_stream, transport) = connect_ordered(&ordered).expect("ordered connect");
    assert_eq!(transport, "tcp");

    let probe = probe_endpoints(&ordered).expect("probe endpoints");
    assert_eq!(probe.transport, "tcp");
    assert!(probe.history_len >= 8);
    assert_eq!(probe.history_capacity, 200);

    let first_batch = fetch_backfill_snapshots(&ordered, None).expect("initial backfill");
    assert!(first_batch.len() >= 8);
    let latest_seen = first_batch.last().expect("latest").timestamp_ms;

    // Wait for daemon collector to push additional ticks while client is disconnected.
    std::thread::sleep(Duration::from_millis(200));

    let missed = fetch_backfill_snapshots(&ordered, Some(latest_seen)).expect("delta backfill");
    assert!(!missed.is_empty(), "expected missed frames after reconnect");
    for pair in missed.windows(2) {
        let [a, b] = pair else { continue };
        assert!(a.timestamp_ms < b.timestamp_ms);
    }
    assert!(
        missed.first().expect("m0").timestamp_ms > latest_seen,
        "backfill must not duplicate last_seen"
    );

    let one = fetch_latest_snapshot(&ordered).expect("fetch latest");
    assert!(one.timestamp_ms >= missed.last().expect("m_last").timestamp_ms);

    server.shutdown();
    let _ = accept_handle.join();
}

#[test]
fn multi_host_manager_streams_backfill_and_live_ticks_from_multiple_daemons() {
    let (s1, addr1, h1) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 1, "linux-ml", 10).expect("spawn s1");
    let (s2, addr2, h2) =
        spawn_sim_tcp_server(SimScenario::GamingStutter, 2, "win-gaming", 10).expect("spawn s2");

    let manager = MultiHostManager::start(vec![
        PeerSpec::Remote {
            label: HostId::new("linux-ml").expect("ml"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: addr1.port(),
            }],
        },
        PeerSpec::Remote {
            label: HostId::new("win-gaming").expect("win"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: addr2.port(),
            }],
        },
    ]);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_backfill = HashSet::new();
    let mut got_tick = HashSet::new();
    let mut seen_frames: Vec<(usize, SystemSnapshot)> = Vec::new();

    while Instant::now() < deadline && (got_backfill.len() < 2 || got_tick.len() < 2) {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Backfill {
                    host_idx, frames, ..
                } => {
                    assert!(frames.len() >= 10);
                    let _ = got_backfill.insert(host_idx);
                    if let Some(last) = frames.into_iter().last() {
                        seen_frames.push((host_idx, last));
                    }
                }
                PeerUpdate::Tick {
                    host_idx, snapshot, ..
                } => {
                    let _ = got_tick.insert(host_idx);
                    seen_frames.push((host_idx, *snapshot));
                }
                PeerUpdate::Status { .. } => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(got_backfill.len(), 2, "both peers delivered backfill");
    assert_eq!(got_tick.len(), 2, "both peers delivered live delta ticks");
    assert!(
        seen_frames
            .iter()
            .any(|(idx, s)| *idx == 1 && s.frame.is_some()),
        "gaming host ticks preserve FrameMetrics over delta wire"
    );

    drop(manager);
    s1.shutdown();
    s2.shutdown();
    let _ = h1.join();
    let _ = h2.join();
}

#[cfg(unix)]
#[test]
fn unix_socket_server_sets_private_permissions_and_registry_roundtrips_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    let sock_path = unique_sock_path("barod_unix_e2e");
    let (server, _tcp_addr, tcp_h) =
        spawn_sim_tcp_server(SimScenario::AgentsMemory, 9, "mac-agent", 5).expect("spawn unix");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    let mode = std::fs::metadata(&sock_path)
        .expect("sock meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let ep = Endpoint::Unix(sock_path.clone());
    let probe = probe_endpoints(std::slice::from_ref(&ep)).expect("unix probe");
    assert_eq!(probe.transport, "unix");
    assert!(probe.history_len >= 5);

    // Registry persistence round-trips atomically without corrupting file contents.
    let reg_path = sock_path.with_extension("hosts.json");
    let mut reg = load_host_registry(&reg_path).expect("empty registry");
    reg.upsert(baro_core::hosts::HostEntry {
        label: HostId::new("mac-agent").expect("id"),
        endpoints: vec![ep],
        icon: Some(String::from("cpu")),
    });
    save_host_registry(&reg_path, &reg).expect("save registry");
    let loaded = load_host_registry(&reg_path).expect("reload registry");
    assert_eq!(loaded, reg);
    let _ = std::fs::remove_file(&reg_path);

    server.shutdown();
    let _ = unix_h.join();
    let _ = tcp_h.join();
    assert!(!sock_path.exists());
}

#[test]
fn save_host_registry_overwrites_existing_file_cleanly() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let reg_path = std::env::temp_dir().join(format!("barod_overwrite_{nanos}_{seq}.json"));

    let mut reg = load_host_registry(&reg_path).expect("empty registry");
    reg.upsert(baro_core::hosts::HostEntry {
        label: HostId::new("box-a").expect("a"),
        endpoints: vec![Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 47621,
        }],
        icon: None,
    });
    save_host_registry(&reg_path, &reg).expect("first write");

    reg.upsert(baro_core::hosts::HostEntry {
        label: HostId::new("box-b").expect("b"),
        endpoints: vec![Endpoint::Ssh {
            target: String::from("ops@box-b"),
            port: None,
            remote_bin: None,
        }],
        icon: Some(String::from("gpu")),
    });
    save_host_registry(&reg_path, &reg).expect("overwrite write");

    let reloaded = load_host_registry(&reg_path).expect("reload overwritten");
    assert_eq!(reloaded, reg);
    let _ = std::fs::remove_file(&reg_path);
}
