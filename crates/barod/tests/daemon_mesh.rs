use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baro_core::collector::Collector;
use baro_core::hosts::Endpoint;
use baro_core::protocol::{
    ClientRequest, MAX_BACKFILL_BATCH_BYTES, PROTOCOL_VERSION, ServerMessage, StreamFrame,
    read_frame_bounded, write_frame,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};
use barod::client::{
    ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate, connect_ordered,
    fetch_backfill_snapshots, fetch_latest_snapshot, load_host_registry, probe_endpoints,
    save_host_registry,
};
use barod::server::{DaemonConfig, DaemonServer};

static TEST_SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
fn unique_sock_path(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!("b_{tag}_{pid}_{seq}"))
        .join("b.sock")
}

#[test]
fn local_collection_switches_to_a_late_daemon_without_restarting_the_client()
-> Result<(), Box<dyn std::error::Error>> {
    check_late_daemon(false)
}

#[test]
fn local_collection_resumes_if_a_late_daemon_leaves_before_its_first_tick()
-> Result<(), Box<dyn std::error::Error>> {
    check_late_daemon(true)
}

fn check_late_daemon(disconnect_before_tick: bool) -> Result<(), Box<dyn std::error::Error>> {
    let address = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let manager = MultiHostManager::start(vec![PeerSpec::LocalDaemonOrFallback {
        label: HostId::localhost(),
        socket_path: PathBuf::new(),
        tcp_fallback: Some(format!("tcp://{address}")),
        autostart: false,
        tick_ms: 100,
    }]);
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut last_provenance = None;
    let last_sample = loop {
        let mut found = None;
        for update in manager.drain_updates() {
            match update {
                PeerUpdate::Provenance { source_kind, .. } => {
                    last_provenance = Some(source_kind);
                }
                PeerUpdate::Tick { snapshot, .. } => {
                    found = Some(snapshot.timestamp_ms);
                }
                _ => {}
            }
        }
        if let Some(ts) = found {
            break ts;
        }
        assert!(Instant::now() < deadline, "missing local telemetry");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        last_provenance,
        Some(baro_core::report::ReplaySourceKind::LocalCollector),
        "fallback collection must establish LocalCollector provenance"
    );

    let mut collector = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frame = collector.collect()?;
    frame.timestamp_ms = last_sample;
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            preseed: vec![frame],
            tick_ms: if disconnect_before_tick { 60_000 } else { 100 },
            ..DaemonConfig::default()
        },
    )?;
    let (_, listener) = server.serve_tcp(&address.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut backfilled = false;
    let mut live = false;
    while Instant::now() < deadline && !live {
        for update in manager.drain_updates() {
            match update {
                PeerUpdate::Provenance { source_kind, .. } => {
                    last_provenance = Some(source_kind);
                }
                PeerUpdate::Backfill { frames, .. } => {
                    assert!(
                        frames.is_empty(),
                        "replayed history from before the handover"
                    );
                    backfilled = true;
                    if disconnect_before_tick {
                        server.shutdown();
                    }
                }
                PeerUpdate::Tick { snapshot, .. } if backfilled => {
                    if disconnect_before_tick {
                        assert!(snapshot.timestamp_ms > last_sample);
                    } else {
                        assert_eq!(snapshot.host.id.as_str(), "linux-ml");
                    }
                    live = true;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(manager);
    server.shutdown();
    listener.join().map_err(|_| "listener thread panicked")?;
    assert!(backfilled, "client never subscribed to the daemon");
    assert!(live, "missing live telemetry after handover");
    if disconnect_before_tick {
        assert_eq!(
            last_provenance,
            Some(baro_core::report::ReplaySourceKind::LocalCollector),
            "aborted handover before first daemon tick must keep LocalCollector provenance"
        );
    } else {
        assert_eq!(
            last_provenance,
            Some(baro_core::report::ReplaySourceKind::LiveDaemon),
            "completed daemon handover must switch provenance to LiveDaemon"
        );
    }
    Ok(())
}

struct RelabeledSimCollector {
    inner: SimCollector,
    label: HostId,
}

impl Collector for RelabeledSimCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, baro_core::collector::CollectError> {
        let mut snap = self.inner.collect()?;
        snap.host.id = self.label.clone();
        Ok(snap)
    }

    fn needs_priming(&self) -> bool {
        self.inner.needs_priming()
    }
}

fn spawn_sim_tcp_server_with_batch(
    scenario: SimScenario,
    seed: u64,
    host_label: &str,
    preseed_len: usize,
    max_backfill_batch_bytes: usize,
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

    let collector = RelabeledSimCollector {
        inner: SimCollector::with_scenario(seed + 100, scenario),
        label,
    };
    let cap = NonZeroUsize::MIN.saturating_add(199);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 60,
            history_capacity: cap,
            preseed,
            max_backfill_batch_bytes,
            client_idle_timeout: Duration::from_secs(10),
            ..DaemonConfig::default()
        },
    )?;
    let (addr, handle) = server.serve_tcp("127.0.0.1:0")?;
    Ok((server, addr, handle))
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
    spawn_sim_tcp_server_with_batch(
        scenario,
        seed,
        host_label,
        preseed_len,
        MAX_BACKFILL_BATCH_BYTES,
    )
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
    assert_eq!(probe.tick_ms, 60);
    assert!(probe.history_len >= 8);
    assert_eq!(probe.history_capacity, 200);

    let first_batch = fetch_backfill_snapshots(&ordered, None).expect("initial backfill");
    assert!(first_batch.len() >= 8);
    let latest_seen = first_batch.last().expect("latest").timestamp_ms;
    let initial_count = server.snapshot_count();

    // Wait for at least two additional collector ticks so ordering checks are never vacuous.
    let tick_deadline = Instant::now() + Duration::from_secs(2);
    while server.snapshot_count() < initial_count + 2 {
        assert!(
            Instant::now() < tick_deadline,
            "expected >= 2 new frames while disconnected within 2s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let missed = fetch_backfill_snapshots(&ordered, Some(latest_seen)).expect("delta backfill");
    assert!(
        missed.len() >= 2,
        "expected >= 2 missed frames after reconnect, got {}",
        missed.len()
    );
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

    let deadline = Instant::now() + Duration::from_secs(8);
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
                PeerUpdate::Status { .. }
                | PeerUpdate::Provenance { .. }
                | PeerUpdate::StaleGap { .. } => {}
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

    let sock_path = unique_sock_path("u");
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
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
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

#[test]
fn chunked_backfill_clock_stepback_and_tcp_shutdown_rejection() {
    let (server, addr, accept_h) =
        spawn_sim_tcp_server_with_batch(SimScenario::MlDataloader, 11, "chunk-box", 20, 1024)
            .expect("spawn chunked");
    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: addr.port(),
    };

    // H2: All 20+ frames reassemble across multi-chunk Backfill batches.
    let all = fetch_backfill_snapshots(std::slice::from_ref(&ep), None).expect("chunked backfill");
    assert!(all.len() >= 20, "got {} frames", all.len());

    // M8: If client last_ts is ahead of server clock (step-back/restart), daemon still backfills.
    let future_ts = all.last().expect("last").timestamp_ms + 50_000;
    let recovered = fetch_backfill_snapshots(std::slice::from_ref(&ep), Some(future_ts))
        .expect("stepback backfill");
    assert!(recovered.len() >= 20);

    // H4: TCP listeners reject ClientRequest::Shutdown.
    let (mut stream, _) = connect_ordered(std::slice::from_ref(&ep)).expect("tcp connect");
    write_frame(&mut stream, &ClientRequest::Shutdown).expect("write shutdown");
    let resp = read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_secs(2), None)
        .expect("read shutdown error");
    assert!(matches!(resp, Some(ServerMessage::Error { .. })));

    let probe = probe_endpoints(&[ep]).expect("server still up after rejected tcp shutdown");
    assert!(probe.history_len >= 20);

    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn multi_host_manager_drop_unblocks_promptly_when_peer_blackholed() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blackhole");
    let addr = listener.local_addr().expect("addr");
    let stop_accept = Arc::new(AtomicBool::new(false));
    let accepted = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_accept);
    let thread_accepted = Arc::clone(&accepted);
    let accept_thread = std::thread::spawn(move || {
        // Hold accepted connection silently for >= 5s unless signaled to verify drop unblocks on its own.
        if let Ok((_sock, _peer)) = listener.accept() {
            thread_accepted.store(true, AtomicOrdering::Release);
            let start = Instant::now();
            while !thread_stop.load(AtomicOrdering::Acquire)
                && start.elapsed() < Duration::from_secs(6)
            {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    });

    // Even an oversized caller stream_read_timeout is capped so drop() still unblocks promptly.
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("blackhole").expect("id"),
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: addr.port(),
            }],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(30),
            stream_read_timeout: Duration::from_secs(30),
            ..ManagerConfig::default()
        },
    );

    let wait_start = Instant::now();
    while !accepted.load(AtomicOrdering::Acquire) && wait_start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        accepted.load(AtomicOrdering::Acquire),
        "manager did not connect to blackhole listener within 2s"
    );
    let drop_start = Instant::now();
    drop(manager);
    let drop_elapsed = drop_start.elapsed();
    stop_accept.store(true, AtomicOrdering::Release);
    assert!(
        drop_elapsed < Duration::from_secs(1),
        "drop took {drop_elapsed:?} against silent 6s peer"
    );
    let _ = accept_thread.join();
}

#[test]
fn multi_host_manager_fails_over_past_silent_blackhole_endpoint() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let blackhole = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blackhole");
    let bh_addr = blackhole.local_addr().expect("addr");
    let stop_bh = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_bh);
    let bh_thread = std::thread::spawn(move || {
        if let Ok((_sock, _peer)) = blackhole.accept() {
            while !thread_stop.load(AtomicOrdering::Acquire) {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    });

    assert_eq!(
        ManagerConfig::default().handshake_timeout,
        Duration::from_secs(3)
    );
    assert_eq!(
        ManagerConfig::default().stream_read_timeout,
        Duration::from_millis(250)
    );

    let (server, live_addr, accept_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 15, "failover-live", 6).expect("spawn");
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("failover-live").expect("id"),
            endpoints: vec![
                Endpoint::Tcp {
                    host: String::from("127.0.0.1"),
                    port: bh_addr.port(),
                },
                Endpoint::Tcp {
                    host: String::from("127.0.0.1"),
                    port: live_addr.port(),
                },
            ],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_millis(250),
            stream_read_timeout: Duration::from_millis(25),
            ..ManagerConfig::default()
        },
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_backfill = false;
    while Instant::now() < deadline && !got_backfill {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Backfill { frames, .. } = upd {
                assert!(frames.len() >= 6);
                got_backfill = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        got_backfill,
        "failed to fail over past silent blackhole endpoint"
    );

    drop(manager);
    stop_bh.store(true, AtomicOrdering::Release);
    server.shutdown();
    let _ = accept_h.join();
    let _ = bh_thread.join();
}

#[test]
fn idle_tcp_clients_expire_and_release_pool_cap() {
    assert_eq!(DaemonConfig::default().max_tcp_clients.get(), 64);
    assert_eq!(
        DaemonConfig::default().client_idle_timeout,
        Duration::from_secs(10)
    );

    // 1. Saturation check uses a generous idle timeout so all 8 connections open without racing expiry.
    let mut sim = SimCollector::with_scenario(21, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(3);
    let cap = NonZeroUsize::MIN.saturating_add(31);
    let test_cap = NonZeroUsize::MIN.saturating_add(7);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 1_000,
            history_capacity: cap,
            preseed,
            max_backfill_batch_bytes: MAX_BACKFILL_BATCH_BYTES,
            client_idle_timeout: Duration::from_secs(10),
            max_tcp_clients: test_cap,
            remote_config: None,
        },
    )
    .expect("spawn saturation cap server");
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");

    let mut idle_conns = Vec::with_capacity(test_cap.get());
    for _ in 0..test_cap.get() {
        idle_conns.push(std::net::TcpStream::connect(addr).expect("idle connect"));
    }

    // 9th TCP client is immediately rejected while all 8 configured slots are busy.
    let mut rejected = std::net::TcpStream::connect(addr).expect("9th connect");
    let _ = rejected.set_read_timeout(Some(Duration::from_secs(2)));
    let err_msg =
        read_frame_bounded::<_, ServerMessage>(&mut rejected, Duration::from_secs(2), None)
            .expect("read rejection error");
    assert!(matches!(err_msg, Some(ServerMessage::Error { .. })));
    drop(rejected);
    drop(idle_conns);
    server.shutdown();
    let _ = accept_h.join();

    // 2. Single-slot server (`NonZeroUsize::MIN == 1`) verifies active rejection AND prompt idle expiry.
    let mut min_sim = SimCollector::with_scenario(22, SimScenario::MlDataloader);
    let min_preseed = min_sim.preseed_history(3);
    let min_server = DaemonServer::spawn(
        min_sim,
        DaemonConfig {
            tick_ms: 1_000,
            history_capacity: cap,
            preseed: min_preseed,
            max_backfill_batch_bytes: MAX_BACKFILL_BATCH_BYTES,
            client_idle_timeout: Duration::from_millis(300),
            max_tcp_clients: NonZeroUsize::MIN,
            remote_config: None,
        },
    )
    .expect("spawn single-slot expiry server");
    let (min_addr, min_accept_h) = min_server.serve_tcp("127.0.0.1:0").expect("serve min tcp");
    let mut first = std::net::TcpStream::connect(min_addr).expect("first tcp connect");
    let _ = first.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = first.set_write_timeout(Some(Duration::from_secs(2)));
    write_frame(&mut first, &ClientRequest::Ping { nonce: 1 }).expect("write first ping");
    let first_pong =
        read_frame_bounded::<_, ServerMessage>(&mut first, Duration::from_secs(2), None)
            .expect("read first pong");
    assert!(matches!(
        first_pong,
        Some(ServerMessage::Pong { nonce: 1, .. })
    ));

    let mut second = std::net::TcpStream::connect(min_addr).expect("second tcp connect");
    let _ = second.set_read_timeout(Some(Duration::from_secs(2)));
    let second_msg =
        read_frame_bounded::<_, ServerMessage>(&mut second, Duration::from_secs(2), None)
            .expect("read second slot rejection");
    assert!(matches!(second_msg, Some(ServerMessage::Error { .. })));
    drop(second);

    // Keep `first` open silently and verify idle timeout releases the single slot cleanly.
    let deadline = Instant::now() + Duration::from_secs(3);
    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: min_addr.port(),
    };
    let probe = loop {
        if let Ok(p) = probe_endpoints(std::slice::from_ref(&ep))
            && p.history_len >= 3
        {
            break p;
        }
        assert!(
            Instant::now() < deadline,
            "idle TCP client did not expire and release single-slot cap within 3s"
        );
        std::thread::sleep(Duration::from_millis(30));
    };
    assert!(probe.history_len >= 3);

    drop(first);
    min_server.shutdown();
    let _ = min_accept_h.join();
}

#[test]
fn multi_host_manager_handles_extreme_wire_tick_ms_without_panic() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let mut tick_sim = SimCollector::with_scenario(9, SimScenario::MlDataloader);
    let tick_snap = tick_sim.collect().expect("collect tick snap");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind extreme tick peer");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let server_thread = std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None);
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: HostId::new("extreme-tick").expect("id"),
                    history_len: 0,
                    history_capacity: 10,
                    tick_ms: u64::MAX,
                },
            );
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: Vec::new(),
                    done: true,
                },
            );
            std::thread::sleep(Duration::from_millis(60));
            let _ = write_frame(
                &mut sock,
                &ServerMessage::Tick(StreamFrame::Full(Box::new(tick_snap))),
            );
            while !stop_thread.load(AtomicOrdering::Acquire) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });

    let manager = MultiHostManager::start(vec![PeerSpec::Remote {
        label: HostId::new("extreme").expect("id"),
        endpoints: vec![Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: addr.port(),
        }],
    }]);

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut got_backfill = false;
    let mut got_tick = false;
    while Instant::now() < deadline && (!got_backfill || !got_tick) {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Backfill { host_idx: 0, .. } => got_backfill = true,
                PeerUpdate::Tick { host_idx: 0, .. } => got_tick = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(got_backfill, "expected backfill after extreme wire tick_ms");
    assert!(
        got_tick,
        "expected stream_live_ticks to survive tick_ms = u64::MAX without panic"
    );

    let drop_start = Instant::now();
    drop(manager);
    stop.store(true, AtomicOrdering::Release);
    assert!(
        drop_start.elapsed() < Duration::from_secs(1),
        "drop stalled after extreme tick_ms"
    );
    let _ = server_thread.join();
}

#[test]
fn multi_host_manager_fails_over_past_mid_frame_stalled_handshake() {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind partial hello peer");
    let stall_addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let partial_sent = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let partial_sent_thread = Arc::clone(&partial_sent);
    let stall_thread = std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            if read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None)
                .ok()
                .flatten()
                .is_some_and(|req| is_subscribe_req(&req))
            {
                let delay_start = Instant::now();
                while !stop_thread.load(AtomicOrdering::Acquire)
                    && delay_start.elapsed() < Duration::from_millis(50)
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !stop_thread.load(AtomicOrdering::Acquire)
                    && sock.write_all(&[0_u8, 1_u8]).is_ok()
                    && sock.flush().is_ok()
                {
                    // Partial 2 bytes of the 4-byte length prefix, stalling mid-header forever.
                    partial_sent_thread.store(true, AtomicOrdering::Release);
                }
            }
            while !stop_thread.load(AtomicOrdering::Acquire) {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    });

    let (server, live_addr, accept_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 19, "failover-mid", 5).expect("spawn");
    let started = Instant::now();
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("failover-mid").expect("id"),
            endpoints: vec![
                Endpoint::Tcp {
                    host: String::from("127.0.0.1"),
                    port: stall_addr.port(),
                },
                Endpoint::Tcp {
                    host: String::from("127.0.0.1"),
                    port: live_addr.port(),
                },
            ],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_millis(350),
            stream_read_timeout: Duration::from_millis(30),
            ..ManagerConfig::default()
        },
    );

    let deadline = started + Duration::from_secs(3);
    let mut got_backfill = false;
    while Instant::now() < deadline && !got_backfill {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Backfill { frames, .. } = upd {
                assert!(frames.len() >= 5);
                got_backfill = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let elapsed = started.elapsed();
    assert!(
        partial_sent.load(AtomicOrdering::Acquire),
        "stalled peer failed to deliver partial header after Subscribe"
    );
    assert!(
        elapsed >= Duration::from_millis(280),
        "client failed over prematurely before handshake deadline ({elapsed:?})"
    );
    assert!(
        got_backfill,
        "mid-frame handshake stall failed to respect handshake budget (elapsed {elapsed:?})"
    );

    drop(manager);
    stop.store(true, AtomicOrdering::Release);
    server.shutdown();
    let _ = accept_h.join();
    let _ = stall_thread.join();
}

fn is_subscribe_req(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::Subscribe { .. }
            | ClientRequest::SubscribeSession { .. }
            | ClientRequest::SubscribeSessionCompressed { .. }
    )
}

#[test]
fn multi_host_manager_rejects_slow_trickle_hello_past_handshake_deadline() {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind slow hello peer");
    let slow_addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let trickle_started = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let trickle_started_thread = Arc::clone(&trickle_started);
    let slow_thread = std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            if read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None)
                .ok()
                .flatten()
                .is_some_and(|req| is_subscribe_req(&req))
            {
                let mut wire = Vec::new();
                let _ = write_frame(
                    &mut wire,
                    &ServerMessage::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        host_id: HostId::new("late-peer").expect("id"),
                        history_len: 0,
                        history_capacity: 10,
                        tick_ms: 1_000,
                    },
                );
                // Trickle 1 byte every 40ms (~1s total, each chunk well under the 200ms socket
                // read timeout so reads succeed without ETIMEDOUT while exceeding the 200ms deadline).
                for byte in wire {
                    if stop_thread.load(AtomicOrdering::Acquire) {
                        break;
                    }
                    if sock.write_all(&[byte]).is_err() || sock.flush().is_err() {
                        break;
                    }
                    trickle_started_thread.store(true, AtomicOrdering::Release);
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
            while !stop_thread.load(AtomicOrdering::Acquire) {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    });

    let (server, live_addr, accept_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 23, "fallback-ok", 5).expect("spawn");
    let started = Instant::now();
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("fallback-ok").expect("id"),
            endpoints: vec![
                Endpoint::Tcp {
                    host: String::from("127.0.0.1"),
                    port: slow_addr.port(),
                },
                Endpoint::Tcp {
                    host: String::from("127.0.0.1"),
                    port: live_addr.port(),
                },
            ],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_millis(200),
            stream_read_timeout: Duration::from_millis(200),
            ..ManagerConfig::default()
        },
    );

    let deadline = started + Duration::from_secs(3);
    let mut fallback_frames = None;
    while Instant::now() < deadline && fallback_frames.is_none() {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Backfill { frames, .. } = upd {
                fallback_frames = Some(frames);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let elapsed = started.elapsed();
    let frames = fallback_frames.expect("expected failover backfill after slow trickle Hello");
    assert!(
        trickle_started.load(AtomicOrdering::Acquire),
        "slow peer did not begin trickling Hello after Subscribe"
    );
    assert!(
        elapsed >= Duration::from_millis(160),
        "client failed over prematurely before handshake deadline ({elapsed:?})"
    );
    assert_eq!(
        frames.first().expect("frame 0").host.id.as_str(),
        "fallback-ok",
        "slow trickle Hello past handshake deadline must be rejected"
    );

    drop(manager);
    stop.store(true, AtomicOrdering::Release);
    server.shutdown();
    let _ = accept_h.join();
    let _ = slow_thread.join();
}

#[cfg(unix)]
#[test]
fn unix_socket_safety_symlinks_and_stop_local_daemon_guards() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    use barod::client::stop_local_daemon;
    use barod::server::pid_path_for_socket;

    let base_dir = unique_sock_path("g")
        .parent()
        .expect("sock parent")
        .to_path_buf();
    let sock_path = base_dir.join("barod.sock");
    std::fs::create_dir_all(&base_dir).expect("create parent");
    std::fs::set_permissions(&base_dir, std::fs::Permissions::from_mode(0o755)).expect("chmod 755");

    // H3: Refuse non-socket path without deleting it, and leave pre-existing parent mode untouched.
    std::fs::write(&sock_path, b"keep-me").expect("regular file");
    let mut sim = SimCollector::with_scenario(3, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(3);
    let test_cap = NonZeroUsize::MIN.saturating_add(7);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 1_000,
            history_capacity: NonZeroUsize::MIN.saturating_add(31),
            preseed,
            max_tcp_clients: test_cap,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn guard server");
    let (tcp_addr, tcp_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let err = server
        .serve_unix(&sock_path)
        .expect_err("must reject regular file");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&sock_path).expect("intact"), b"keep-me");
    let parent_mode = std::fs::metadata(&base_dir)
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o755);
    std::fs::remove_file(&sock_path).expect("rm regular file");

    // A stale PID file cannot authorize shutdown if the socket never acknowledges it.
    let pid_zero_sock = base_dir.join("pid_zero.sock");
    let pid_zero_file = pid_path_for_socket(&pid_zero_sock);
    std::fs::write(&pid_zero_file, "0\n").expect("write pid 0");
    let zero_listener = UnixListener::bind(&pid_zero_sock).expect("bind silent listener");
    let zero_accept = std::thread::spawn(move || {
        if let Ok((mut peer, _addr)) = zero_listener.accept() {
            // Drain the complete shutdown frame before closing so the client never hits a mid-write EPIPE.
            let _ = read_frame_bounded::<_, ClientRequest>(&mut peer, Duration::from_secs(2), None);
        }
    });
    let zero_err = stop_local_daemon(&pid_zero_sock).expect_err("pid 0 rejected");
    assert_eq!(
        zero_err.kind(),
        std::io::Error::new(std::io::ErrorKind::InvalidData, "").kind()
    );
    assert_eq!(
        std::fs::read_to_string(&pid_zero_file).expect("pid file remains"),
        "0\n"
    );
    let _ = zero_accept.join();
    let _ = std::fs::remove_file(&pid_zero_sock);
    let _ = std::fs::remove_file(&pid_zero_file);

    // M1: Serving through a symlinked parent directory (macOS `/tmp -> private/tmp`) succeeds cleanly.
    let link_parent = base_dir.join("sym_tmp");
    let real_parent = base_dir.join("real_tmp");
    std::fs::create_dir_all(&real_parent).expect("real parent");
    symlink(&real_parent, &link_parent).expect("create symlink parent");
    let sym_sock = link_parent.join("barod.sock");
    let unix_h = server
        .serve_unix(&sym_sock)
        .expect("serve via symlink parent");

    // H2: Saturate configured TCP slots and prove the overflow connection is rejected before confirming Unix stop works.
    let mut tcp_conns = Vec::with_capacity(test_cap.get());
    for _ in 0..test_cap.get() {
        tcp_conns.push(std::net::TcpStream::connect(tcp_addr).expect("saturate tcp"));
    }
    let mut tcp_overflow = std::net::TcpStream::connect(tcp_addr).expect("overflow tcp probe");
    let _ = tcp_overflow.set_read_timeout(Some(Duration::from_secs(2)));
    let sat_err =
        read_frame_bounded::<_, ServerMessage>(&mut tcp_overflow, Duration::from_secs(2), None)
            .expect("read tcp saturation error");
    assert!(
        matches!(sat_err, Some(ServerMessage::Error { .. })),
        "expected TCP pool saturation error before Unix stop, got {sat_err:?}"
    );
    drop(tcp_overflow);
    let stopped_pid =
        stop_local_daemon(&sym_sock).expect("unix stop succeeds despite TCP saturation");
    assert_eq!(stopped_pid, std::process::id());
    drop(tcp_conns);
    let _ = unix_h.join();
    let _ = tcp_h.join();
    assert!(!sym_sock.exists());
    assert!(!pid_path_for_socket(&sym_sock).exists());
    let _ = std::fs::remove_dir_all(&base_dir);
}

#[cfg(unix)]
#[test]
// REASON(2026-12-10): Integration test invokes compiled barod --stdio binary to verify LineWriter flushing and EOF handling.
#[allow(clippy::disallowed_types)]
fn stdio_proxy_flushes_small_frames_and_exits_cleanly_without_spawning() {
    use std::process::{Command, Stdio};

    let sock_path = unique_sock_path("sp");
    let (server, _tcp_addr, tcp_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 4, "stdio-box", 3).expect("spawn");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    // 1. Small binary Ping->Pong flushes immediately with stdin open; server exit exits proxy without deadlock.
    let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .arg("--socket")
        .arg(&sock_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod stdio");
    let mut child_in = child.stdin.take().expect("stdin");
    let mut child_out = child.stdout.take().expect("stdout");

    write_frame(&mut child_in, &ClientRequest::Ping { nonce: 777 }).expect("write ping");
    let pong = read_frame_bounded::<_, ServerMessage>(&mut child_out, Duration::from_secs(3), None)
        .expect("read pong");
    assert!(matches!(pong, Some(ServerMessage::Pong { nonce: 777, .. })));

    server.shutdown();
    let _ = unix_h.join();
    let _ = tcp_h.join();

    let deadline = Instant::now() + Duration::from_secs(3);
    let exited = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        exited.is_some(),
        "barod --stdio hung instead of exiting on daemon EOF"
    );
    drop(child_in);

    // 2. Client stdout BrokenPipe exits proxy cleanly without spawning a stray DaemonServer.
    let (broken_srv, _broken_tcp, broken_tcp_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 8, "stdio-box-2", 4).expect("spawn 2");
    let broken_unix_h = broken_srv.serve_unix(&sock_path).expect("serve unix 2");
    let mut broken_child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .arg("--socket")
        .arg(&sock_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod stdio 2");
    let mut c2_in = broken_child.stdin.take().expect("c2 stdin");
    let mut c2_out = broken_child.stdout.take().expect("c2 stdout");
    write_frame(&mut c2_in, &ClientRequest::Ping { nonce: 888 }).expect("write ping 2");
    let _ = read_frame_bounded::<_, ServerMessage>(&mut c2_out, Duration::from_secs(3), None)
        .expect("read pong 2");
    drop(c2_out);
    let broken_deadline = Instant::now() + Duration::from_secs(2);
    let broken_status = loop {
        let _ = write_frame(&mut c2_in, &ClientRequest::Ping { nonce: 889 });
        if let Some(status) = broken_child.try_wait().expect("try_wait broken child") {
            break Some(status);
        }
        if Instant::now() >= broken_deadline {
            let _ = broken_child.kill();
            let _ = broken_child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    let broken_status = broken_status.expect("barod --stdio did not exit promptly on BrokenPipe");
    assert!(
        broken_status.success(),
        "broken pipe should exit 0, got {broken_status}"
    );
    drop(c2_in);

    broken_srv.shutdown();
    let _ = broken_unix_h.join();
    let _ = broken_tcp_h.join();
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[cfg(unix)]
#[test]
// REASON(2026-12-10): Integration test invokes compiled barod --stdio binary to verify Shutdown RPC blocking.
#[allow(clippy::disallowed_types)]
fn stdio_proxy_blocks_remote_shutdown_request() {
    use std::process::{Command, Stdio};

    let sock_path = unique_sock_path("sb");
    let (server, _tcp_addr, tcp_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 12, "stdio-sec", 3).expect("spawn");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .arg("--socket")
        .arg(&sock_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod stdio");
    let mut child_in = child.stdin.take().expect("stdin");
    let mut child_out = child.stdout.take().expect("stdout");

    // L2: ClientRequest::Shutdown must be rejected by stdio proxy and never shut down warm daemon.
    write_frame(&mut child_in, &ClientRequest::Shutdown).expect("write shutdown");
    let err_msg =
        read_frame_bounded::<_, ServerMessage>(&mut child_out, Duration::from_secs(3), None)
            .expect("read shutdown rejection");
    assert!(matches!(err_msg, Some(ServerMessage::Error { .. })));

    // Subsequent Ping through the same proxy confirms stream and warm daemon remain healthy.
    write_frame(&mut child_in, &ClientRequest::Ping { nonce: 5150 }).expect("write ping");
    let pong = read_frame_bounded::<_, ServerMessage>(&mut child_out, Duration::from_secs(3), None)
        .expect("read pong");
    assert!(matches!(
        pong,
        Some(ServerMessage::Pong { nonce: 5150, .. })
    ));

    drop(child_in);
    let _ = child.wait();
    let probe = probe_endpoints(&[Endpoint::Unix(sock_path.clone())]).expect("daemon still live");
    assert!(probe.history_len >= 3);

    server.shutdown();
    let _ = unix_h.join();
    let _ = tcp_h.join();
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[cfg(unix)]
#[test]
// REASON(2026-12-10): Integration test invokes compiled barod --stdio binary to verify concurrent frame atomicity.
#[allow(clippy::disallowed_types)]
fn stdio_proxy_keeps_frames_atomic_during_concurrent_shutdown() {
    use std::process::{Command, Stdio};

    let sock_path = unique_sock_path("sa");
    let mut sim = SimCollector::with_scenario(14, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(12);
    let cap = NonZeroUsize::MIN.saturating_add(63);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 25,
            history_capacity: cap,
            preseed,
            max_backfill_batch_bytes: MAX_BACKFILL_BATCH_BYTES,
            client_idle_timeout: Duration::from_secs(10),
            ..DaemonConfig::default()
        },
    )
    .expect("spawn fast server");
    let (_tcp_addr, tcp_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .arg("--socket")
        .arg(&sock_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod stdio");
    let mut child_in = child.stdin.take().expect("stdin");
    let mut child_out = child.stdout.take().expect("stdout");

    write_frame(
        &mut child_in,
        &ClientRequest::Subscribe {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
    )
    .expect("write subscribe");

    let writer_h = std::thread::spawn(move || {
        for _ in 0..5 {
            write_frame(&mut child_in, &ClientRequest::Shutdown)
                .expect("write concurrent shutdown");
            std::thread::sleep(Duration::from_millis(10));
        }
        child_in
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_hello = false;
    let mut saw_backfill = false;
    let mut tick_count = 0_usize;
    let mut error_count = 0_usize;
    while Instant::now() < deadline
        && (!saw_hello || !saw_backfill || tick_count < 3 || error_count < 5)
    {
        let msg =
            read_frame_bounded::<_, ServerMessage>(&mut child_out, Duration::from_secs(2), None)
                .expect("concurrent stdio frame should decode cleanly");
        match msg {
            Some(ServerMessage::Hello { .. }) => saw_hello = true,
            Some(ServerMessage::Backfill { done: true, .. }) => saw_backfill = true,
            Some(ServerMessage::Tick(_)) => tick_count += 1,
            Some(ServerMessage::Error { .. }) => error_count += 1,
            Some(_) => {}
            None => break,
        }
    }
    let child_in = writer_h.join().expect("join shutdown writer");
    assert!(saw_hello, "missing Hello");
    assert!(saw_backfill, "missing Backfill");
    assert!(tick_count >= 3, "expected >=3 ticks, got {tick_count}");
    assert_eq!(error_count, 5, "expected 5 Shutdown rejections");

    drop(child_out);
    drop(child_in);
    let _ = child.wait();
    server.shutdown();
    let _ = unix_h.join();
    let _ = tcp_h.join();
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[cfg(unix)]
#[test]
// REASON(2026-12-10): Integration test invokes compiled barod --stdio binary to verify prompt BrokenPipe exit on Shutdown.
#[allow(clippy::disallowed_types)]
fn stdio_proxy_exits_promptly_when_shutdown_hits_broken_pipe() {
    use std::process::{Command, Stdio};

    let sock_path = unique_sock_path("bp");
    let (server, _tcp_addr, tcp_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 16, "stdio-bp", 3).expect("spawn");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    let mut idle_child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .arg("--socket")
        .arg(&sock_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn idle barod stdio");
    let mut idle_in = idle_child.stdin.take().expect("idle stdin");
    let mut idle_out = idle_child.stdout.take().expect("idle stdout");
    write_frame(&mut idle_in, &ClientRequest::Ping { nonce: 99 }).expect("ping idle proxy");
    let pong = read_frame_bounded::<_, ServerMessage>(&mut idle_out, Duration::from_secs(2), None)
        .expect("read pong");
    assert!(matches!(pong, Some(ServerMessage::Pong { nonce: 99, .. })));

    drop(idle_out);
    let exit_deadline = Instant::now() + Duration::from_secs(2);
    let exited = loop {
        let _ = write_frame(&mut idle_in, &ClientRequest::Shutdown);
        if let Some(status) = idle_child.try_wait().expect("try_wait idle child") {
            break Some(status);
        }
        if Instant::now() >= exit_deadline {
            let _ = idle_child.kill();
            let _ = idle_child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    let status =
        exited.expect("barod --stdio did not exit promptly after Shutdown write hit BrokenPipe");
    assert!(
        status.success(),
        "Shutdown BrokenPipe should exit 0, got {status}"
    );

    drop(idle_in);
    server.shutdown();
    let _ = unix_h.join();
    let _ = tcp_h.join();
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[test]
fn multi_host_manager_compacts_aged_backfill_frames_and_keeps_recent_full() {
    use std::sync::Arc;

    use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES};
    use baro_core::types::{Bytes, NonNegF32, Pid, ProcessSample};

    let mut sim = SimCollector::with_scenario(41, SimScenario::AgentsMemory);
    let mut preseed = sim.preseed_history(40);
    for snap in &mut preseed {
        snap.host.id = HostId::new("big-host").expect("host");
        for i in 0_u32..80 {
            snap.processes.push(ProcessSample {
                pid: Pid::new(5000 + i).expect("pid"),
                ppid: 1,
                name: Arc::from(format!("svc-{i:02}")),
                cmdline: Arc::from(format!("/usr/bin/svc-{i:02}")),
                cwd: None,
                session_tag: None,
                cpu_pct: NonNegF32::ZERO,
                rss: Bytes((4 + u64::from(i)) * 1024 * 1024),
                vram: Bytes(0),
                io_bytes_per_sec: 0,
            });
        }
    }
    let full_proc_count = preseed.first().expect("frame 0").processes.len();
    assert!(full_proc_count > 80);

    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 1_000,
            history_capacity: NonZeroUsize::MIN.saturating_add(63),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn server");
    let (addr, handle) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let ep = Endpoint::Tcp {
        host: addr.ip().to_string(),
        port: addr.port(),
    };
    let manager = MultiHostManager::start(vec![PeerSpec::Remote {
        label: HostId::new("big-host").expect("host"),
        endpoints: vec![ep],
    }]);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = None;
    while Instant::now() < deadline && received.is_none() {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Backfill { frames, .. } = upd {
                received = Some(frames);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let frames = received.expect("received backfill frames");
    assert_eq!(frames.len(), 40);
    let aged_count = frames.len() - AGED_FULL_RECENT_FRAMES;
    for (idx, frame) in frames.iter().enumerate() {
        if idx < aged_count {
            assert!(frame.processes.len() <= AGED_COMPACT_MAX_PROCESSES + 4);
            assert!(frame.compacted_omitted_procs > 0);
        } else {
            assert_eq!(frame.processes.len(), full_proc_count);
            assert_eq!(frame.compacted_omitted_procs, 0);
        }
    }

    drop(manager);
    server.shutdown();
    let _ = handle.join();
}

#[test]
fn request_latest_transfers_only_one_frame_from_multi_frame_daemon() {
    let (server, addr, accept_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 61, "latest-box", 50).expect("spawn");
    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: addr.port(),
    };

    // Raw protocol verification: RequestLatest yields Hello(history_len >= 50) + single Full frame.
    let (mut stream, _) = connect_ordered(std::slice::from_ref(&ep)).expect("connect");
    write_frame(
        &mut stream,
        &ClientRequest::RequestLatest {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .expect("write RequestLatest");
    let hello = read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_secs(2), None)
        .expect("read hello");
    assert!(
        matches!(
            hello,
            Some(ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                ref host_id,
                history_len,
                ..
            }) if host_id.as_str() == "latest-box" && history_len >= 50
        ),
        "expected Hello for latest-box with >= 50 frames, got {hello:?}"
    );

    let batch = read_frame_bounded::<_, ServerMessage>(&mut stream, Duration::from_secs(2), None)
        .expect("read backfill");
    let Some(ServerMessage::Backfill { frames, done }) = batch else {
        assert!(
            matches!(batch, Some(ServerMessage::Backfill { .. })),
            "expected single Backfill message, got {batch:?}"
        );
        return;
    };
    assert!(done);
    assert_eq!(
        frames.len(),
        1,
        "RequestLatest must send strictly 1 frame, got {}",
        frames.len()
    );
    let latest_ts = match frames.first() {
        Some(StreamFrame::Full(snap)) => snap.timestamp_ms,
        other => {
            assert!(
                matches!(other, Some(StreamFrame::Full(_))),
                "expected single Full frame, got {other:?}"
            );
            return;
        }
    };

    // High-level client API returns latest snapshot matching or newer than raw query,
    // including live-ticked frames emitted after startup.
    let fetched = fetch_latest_snapshot(std::slice::from_ref(&ep)).expect("fetch_latest_snapshot");
    assert_eq!(fetched.host.id.as_str(), "latest-box");
    assert!(fetched.timestamp_ms >= latest_ts);

    let deadline = Instant::now() + Duration::from_secs(2);
    let live_fetched = loop {
        let snap = fetch_latest_snapshot(std::slice::from_ref(&ep))
            .expect("fetch_latest_snapshot live tick");
        assert_eq!(snap.host.id.as_str(), "latest-box");
        if snap.timestamp_ms > latest_ts {
            break snap;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a live tick newer than {latest_ts}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(live_fetched.host.id.as_str(), "latest-box");

    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn fetch_latest_snapshot_empty_daemon_does_not_fall_back_to_full_backfill() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind empty peer");
    let addr = listener.local_addr().expect("addr");
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_count_srv = Arc::clone(&conn_count);

    let srv = std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let _ = conn_count_srv.fetch_add(1, Ordering::AcqRel);
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
            let ping =
                read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None)
                    .expect("read ping");
            let Some(ClientRequest::Ping { nonce }) = ping else {
                assert!(
                    matches!(ping, Some(ClientRequest::Ping { .. })),
                    "expected Ping before RequestLatest, got {ping:?}"
                );
                return;
            };
            write_frame(
                &mut sock,
                &ServerMessage::Pong {
                    nonce,
                    server_ts_ms: 1,
                },
            )
            .expect("write pong");
            let req =
                read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None)
                    .expect("read req");
            assert!(matches!(req, Some(ClientRequest::RequestLatest { .. })));
            write_frame(
                &mut sock,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: HostId::new("empty-host").expect("id"),
                    history_len: 0,
                    history_capacity: 64,
                    tick_ms: 1000,
                },
            )
            .expect("write hello");
            write_frame(
                &mut sock,
                &ServerMessage::Backfill {
                    frames: Vec::new(),
                    done: true,
                },
            )
            .expect("write empty backfill");
        }
    });

    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: addr.port(),
    };
    let err = fetch_latest_snapshot(&[ep]).expect_err("empty daemon must return error");
    assert!(
        err.to_string().contains("zero snapshots"),
        "unexpected error: {err}"
    );
    assert_eq!(conn_count.load(Ordering::Acquire), 1);
    srv.join().expect("empty server thread cleanly exited");
}

#[test]
fn fetch_latest_snapshot_falls_back_cleanly_for_legacy_daemons_closing_or_erroring() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let mut sim = SimCollector::with_scenario(73, SimScenario::AgentsMemory);
    let preseed = sim.preseed_history(5);
    let expected_ts = preseed.last().expect("last").timestamp_ms;

    // Test both legacy failure modes:
    // 1. Old daemon fails postcard decode of RequestLatest and closes connection (EOF).
    // 2. Old proxy/daemon rejects RequestLatest with ServerMessage::Error.
    for send_error_before_close in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind legacy peer");
        let addr = listener.local_addr().expect("addr");
        let frames_for_server = preseed.clone();
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_srv = Arc::clone(&req_count);

        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                let first_req =
                    read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None)
                        .expect("read first req");
                let n = req_count_srv.fetch_add(1, Ordering::AcqRel);
                match (n, first_req) {
                    (0, Some(ClientRequest::Ping { nonce })) => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 1,
                            },
                        );
                        let req = read_frame_bounded::<_, ClientRequest>(
                            &mut sock,
                            Duration::from_secs(2),
                            None,
                        )
                        .expect("read latest req");
                        assert!(matches!(req, Some(ClientRequest::RequestLatest { .. })));
                        if send_error_before_close {
                            let _ = write_frame(
                                &mut sock,
                                &ServerMessage::Error {
                                    message: String::from("unsupported request"),
                                },
                            );
                        }
                        // Drop socket to mimic older daemon closing after decode failure or rejection.
                    }
                    (
                        1,
                        Some(ClientRequest::RequestBackfill {
                            since_ts_ms: None, ..
                        }),
                    ) => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                host_id: HostId::new("legacy-host").expect("id"),
                                history_len: frames_for_server.len(),
                                history_capacity: 64,
                                tick_ms: 1000,
                            },
                        );
                        let wire_frames: Vec<StreamFrame> = frames_for_server
                            .iter()
                            .cloned()
                            .map(|s| StreamFrame::Full(Box::new(s)))
                            .collect();
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Backfill {
                                frames: wire_frames,
                                done: true,
                            },
                        );
                    }
                    other => {
                        assert!(
                            matches!(other, (0, Some(ClientRequest::Ping { .. }))),
                            "unexpected legacy interaction: {other:?}"
                        );
                    }
                }
            }
        });

        // Include a second dead endpoint to verify fallback stays on the preferred live legacy endpoint.
        let eps = vec![
            Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port: addr.port(),
            },
            Endpoint::Unix(PathBuf::from(
                "/tmp/barod_should_not_be_reached_999999.sock",
            )),
        ];
        let snap = fetch_latest_snapshot(&eps).expect("legacy fallback should return latest");
        assert_eq!(snap.timestamp_ms, expected_ts);
        assert_eq!(req_count.load(Ordering::Acquire), 2);
        srv.join().expect("legacy server thread cleanly exited");
    }
}

#[test]
fn fetch_latest_snapshot_propagates_auth_policy_and_generic_errors_without_retrying() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    for server_error in [
        "permission_denied: MonitoringReadOnly policy blocks access",
        "permission_denied: unsupported request for this scope",
        "unsupported request protocol version",
        "unknown variant in policy configuration",
        "invalid value: integer `5`, expected variant index 0..5",
        "device-policy.jsonc rejected peer grant",
        "internal collector failure",
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind denied peer");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let conn_count = Arc::new(AtomicUsize::new(0));
        let conn_count_srv = Arc::clone(&conn_count);
        let client_done = Arc::new(AtomicBool::new(false));
        let client_done_srv = Arc::clone(&client_done);
        let msg = String::from(server_error);

        let srv = std::thread::spawn(move || {
            let accept_deadline = Instant::now() + Duration::from_secs(2);
            let mut first_sock = None;
            while Instant::now() < accept_deadline {
                match listener.accept() {
                    Ok((sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        first_sock = Some(sock);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            if let Some(mut sock) = first_sock {
                let _ = conn_count_srv.fetch_add(1, Ordering::AcqRel);
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                if let Ok(Some(ClientRequest::Ping { nonce })) =
                    read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(2), None)
                {
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 1,
                        },
                    );
                    let _ = read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(2),
                        None,
                    );
                    let _ = write_frame(&mut sock, &ServerMessage::Error { message: msg });
                }
                drop(sock);
            }
            // Keep listener open for a bounded window to prove no fallback second connection arrives.
            let min_observe_until = Instant::now() + Duration::from_millis(100);
            let max_observe_until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < max_observe_until
                && (!client_done_srv.load(Ordering::Acquire) || Instant::now() < min_observe_until)
            {
                match listener.accept() {
                    Ok((_unexpected, _)) => {
                        let _ = conn_count_srv.fetch_add(1, Ordering::AcqRel);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: addr.port(),
        };
        let err = fetch_latest_snapshot(&[ep]).expect_err("auth/policy error must fail verbatim");
        client_done.store(true, Ordering::Release);
        srv.join().expect("server thread joined");
        assert!(
            err.to_string().contains(server_error),
            "expected verbatim error containing {server_error:?}, got {err}"
        );
        assert_eq!(
            conn_count.load(Ordering::Acquire),
            1,
            "must never retry RequestBackfill on {server_error:?}"
        );
    }
}

#[test]
fn accept_loops_shut_down_promptly_and_race_free_across_listeners() {
    for wait_until_parked in [false, true] {
        let mut sim = SimCollector::with_scenario(83, SimScenario::MlDataloader);
        let preseed = sim.preseed_history(2);
        let server = DaemonServer::spawn(
            sim,
            DaemonConfig {
                tick_ms: 60_000,
                preseed,
                ..DaemonConfig::default()
            },
        )
        .expect("spawn server");

        let (_tcp_addr, tcp_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
        let token_path = std::env::temp_dir().join(format!(
            "barod_shutdown_tok_{}_{}.token",
            std::process::id(),
            TEST_SOCK_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let (_adm_tcp_addr, adm_tcp_h) = server
            .serve_admin_tcp_authenticated(&token_path)
            .expect("serve admin tcp");

        #[cfg(unix)]
        let (sock_path, admin_sock_path, unix_h, admin_unix_h) = {
            let sock = unique_sock_path("sd_main");
            let admin_sock = unique_sock_path("sd_admin");
            let uh = server.serve_unix(&sock).expect("serve unix");
            let ah = server
                .serve_admin_unix(&admin_sock)
                .expect("serve admin unix");
            (sock, admin_sock, uh, ah)
        };

        if wait_until_parked {
            // Allow accept threads to enter blocking poll(2)/accept() before signaling shutdown.
            std::thread::sleep(Duration::from_millis(50));
        }

        let t0 = Instant::now();
        server.shutdown();
        tcp_h.join().expect("tcp accept join");
        adm_tcp_h.join().expect("admin tcp accept join");
        #[cfg(unix)]
        {
            unix_h.join().expect("unix accept join");
            admin_unix_h.join().expect("admin unix accept join");
            assert!(!sock_path.exists());
            assert!(!admin_sock_path.exists());
            if let Some(p) = sock_path.parent() {
                let _ = std::fs::remove_dir_all(p);
            }
            if let Some(p) = admin_sock_path.parent() {
                let _ = std::fs::remove_dir_all(p);
            }
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "blocking accept loops (parked={wait_until_parked}) took too long to shut down: {elapsed:?}"
        );
        assert!(!token_path.exists());
    }
}

#[test]
fn request_latest_preserves_v3_client_request_discriminants() {
    use std::io::Cursor;

    use baro_core::protocol::{encode_message, read_frame};

    // Existing ClientRequest variants keep their v3 postcard discriminants (0..=6);
    // RequestLatest is appended as discriminant 7.
    let ping_bytes = encode_message(&ClientRequest::Ping { nonce: 7 }).expect("encode ping");
    assert_eq!(ping_bytes.first().copied(), Some(2));

    let latest_req = ClientRequest::RequestLatest {
        protocol_version: PROTOCOL_VERSION,
    };
    let latest_bytes = encode_message(&latest_req).expect("encode latest");
    assert_eq!(latest_bytes.first().copied(), Some(7));

    let mut framed = Vec::new();
    write_frame(&mut framed, &latest_req).expect("write framed latest");
    let mut cursor = Cursor::new(framed);
    let decoded: Option<ClientRequest> = read_frame(&mut cursor).expect("read framed latest");
    assert_eq!(decoded, Some(latest_req));
}

#[cfg(unix)]
#[test]
// REASON(2026-12-27): Integration test invokes compiled barod --stdio binary to verify RequestLatest proxy forwarding.
#[allow(clippy::disallowed_types)]
fn stdio_proxy_forwards_request_latest_single_frame() {
    use std::process::{Command, Stdio};

    let sock_path = unique_sock_path("sp_latest");
    let (server, _tcp_addr, tcp_h) =
        spawn_sim_tcp_server(SimScenario::MlDataloader, 19, "stdio-latest", 12).expect("spawn");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
        .arg("--socket")
        .arg(&sock_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn barod stdio");
    let mut child_in = child.stdin.take().expect("stdin");
    let mut child_out = child.stdout.take().expect("stdout");

    write_frame(
        &mut child_in,
        &ClientRequest::RequestLatest {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .expect("write RequestLatest");
    let hello =
        read_frame_bounded::<_, ServerMessage>(&mut child_out, Duration::from_secs(3), None)
            .expect("read hello");
    assert!(matches!(
        hello,
        Some(ServerMessage::Hello { history_len, .. }) if history_len >= 12
    ));
    let batch =
        read_frame_bounded::<_, ServerMessage>(&mut child_out, Duration::from_secs(3), None)
            .expect("read batch");
    assert!(matches!(
        batch,
        Some(ServerMessage::Backfill { ref frames, done: true }) if frames.len() == 1
    ));

    drop(child_in);
    drop(child_out);
    server.shutdown();
    let _ = unix_h.join();
    let _ = tcp_h.join();
    let _ = child.wait();
    if let Some(p) = sock_path.parent() {
        let _ = std::fs::remove_dir_all(p);
    }
}
