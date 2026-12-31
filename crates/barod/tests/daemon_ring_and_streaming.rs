#![forbid(unsafe_code)]

use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
#[cfg(unix)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baro_core::collector::{CollectError, Collector};
use baro_core::comparison::compare;
use baro_core::history::{AGED_COMPACT_MAX_PROCESSES, AGED_FULL_RECENT_FRAMES};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::pairing::GapReason;
use baro_core::protocol::{
    BackfillContinuity, ClientRequest, CompactedSnapshot, DeltaDecoder, DeltaEncoder, HistoryQuery,
    HistoryQueryRejection, HistoryReply, HistorySampleSummary, MAX_HISTORY_SUMMARY_CHUNK_SAMPLES,
    PROTOCOL_VERSION, ServerMessage, StreamFrame, encode_message, read_frame_bounded, write_frame,
};
use baro_core::report::{CoverageStatus, HostAlias, IncidentReport, ReportBuildOptions};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, HealthState, HostId, NonNegF32, Pid, ProcessSample, SystemSnapshot};
use barod::client::{
    HistoryFetchError, LiveSessionConfig, ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate,
    fetch_backfill_snapshots, fetch_backfill_window, fetch_history_exact_pair,
    fetch_history_peak_pair, fetch_history_summary, probe_endpoints,
};
use barod::server::{DaemonConfig, DaemonServer};

#[cfg(unix)]
static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct DenseHostCollector {
    sim: SimCollector,
    label: Option<HostId>,
    workers: Vec<ProcessSample>,
    ts_offset_ms: i64,
}

impl DenseHostCollector {
    fn new(seed: u64, scenario: SimScenario, label: &str, proc_count: u32) -> Self {
        let mut workers = Vec::with_capacity(usize::try_from(proc_count).unwrap_or(96));
        for i in 0..proc_count {
            let Some(pid) = Pid::new(2_000_u32.saturating_add(i)) else {
                continue;
            };
            let parent_pid = if i > 0 && i % 8 == 0 {
                2_000 + i - 1
            } else {
                1
            };
            workers.push(ProcessSample {
                pid,
                ppid: parent_pid,
                name: Arc::from(format!("worker-{i:03}")),
                cmdline: Arc::from(format!("/usr/bin/worker --slot {i}")),
                cwd: Some(Arc::from(format!("/srv/work-{i}"))),
                session_tag: Some(Arc::from(format!("job-{}", i / 12))),
                cpu_pct: NonNegF32::new(if i < 12 {
                    15.0 - f32::from(u8::try_from(i).unwrap_or(0))
                } else {
                    0.0
                }),
                rss: Bytes((16 + u64::from(i)) * 1024 * 1024),
                vram: Bytes(if i == 5 { 4 * 1_073_741_824 } else { 0 }),
                io_bytes_per_sec: if i == 6 { 128 * 1024 * 1024 } else { 0 },
            });
        }
        Self {
            sim: SimCollector::with_scenario(seed, scenario),
            label: HostId::new(label).ok(),
            workers,
            ts_offset_ms: 0,
        }
    }

    fn with_ts_offset(mut self, offset_ms: i64) -> Self {
        self.ts_offset_ms = offset_ms;
        self
    }

    fn preseed(&mut self, count: usize) -> Vec<SystemSnapshot> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Ok(snap) = self.collect() {
                out.push(snap);
            }
        }
        out
    }
}

impl Collector for DenseHostCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let mut snap = self.sim.collect()?;
        if let Some(id) = &self.label {
            snap.host.id = id.clone();
        }
        snap.timestamp_ms = if self.ts_offset_ms >= 0 {
            snap.timestamp_ms
                .saturating_add(self.ts_offset_ms.unsigned_abs())
        } else {
            snap.timestamp_ms
                .saturating_sub(self.ts_offset_ms.unsigned_abs())
        };
        snap.processes.clone_from(&self.workers);
        Ok(snap)
    }
}

/// Controllable TCP relay proxy that can drop active connections, pause reconnects, or retarget
/// a live endpoint to a replacement `DaemonServer` (simulating network outages and restarts).
struct SwitchableTcpProxy {
    addr: SocketAddr,
    backend: Arc<Mutex<Option<SocketAddr>>>,
    active_streams: Arc<Mutex<Vec<TcpStream>>>,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SwitchableTcpProxy {
    fn start(initial_backend: SocketAddr) -> io::Result<Self> {
        Self::start_with_initial_drops(initial_backend, 0)
    }

    fn start_with_initial_drops(
        initial_backend: SocketAddr,
        initial_drops: usize,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let backend = Arc::new(Mutex::new(Some(initial_backend)));
        let active_streams: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let b_clone = Arc::clone(&backend);
        let a_clone = Arc::clone(&active_streams);
        let acc_clone = Arc::clone(&accepted);
        let s_clone = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !s_clone.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut client_sock, _)) => {
                        let seq = acc_clone.fetch_add(1, Ordering::AcqRel);
                        if seq < initial_drops {
                            // Consume the client's handshake frame before closing so localhost
                            // TCP sends a clean FIN (pre-Hello EOF) rather than RST.
                            let _ = client_sock.set_nonblocking(false);
                            let _ = client_sock.set_read_timeout(Some(Duration::from_secs(1)));
                            let _ = read_frame_bounded::<_, ClientRequest>(
                                &mut client_sock,
                                Duration::from_secs(1),
                                None,
                            );
                            drop(client_sock);
                            continue;
                        }
                        let target = *b_clone
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let Some(target_addr) = target else {
                            drop(client_sock);
                            continue;
                        };
                        let Ok(server_sock) =
                            TcpStream::connect_timeout(&target_addr, Duration::from_secs(2))
                        else {
                            drop(client_sock);
                            continue;
                        };
                        let _ = client_sock.set_nonblocking(false);
                        let _ = server_sock.set_nonblocking(false);
                        if let (Ok(c_clone), Ok(s_sock_clone)) =
                            (client_sock.try_clone(), server_sock.try_clone())
                        {
                            let mut guard = a_clone
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.push(c_clone);
                            guard.push(s_sock_clone);
                        }
                        if let (Ok(mut c_read), Ok(mut s_write)) =
                            (client_sock.try_clone(), server_sock.try_clone())
                        {
                            let _ = thread::spawn(move || {
                                let _ = io::copy(&mut c_read, &mut s_write);
                                let _ = s_write.shutdown(std::net::Shutdown::Both);
                            });
                        }
                        let _ = thread::spawn(move || {
                            let mut s_read = server_sock;
                            let mut c_write = client_sock;
                            let _ = io::copy(&mut s_read, &mut c_write);
                            let _ = c_write.shutdown(std::net::Shutdown::Both);
                        });
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            addr,
            backend,
            active_streams,
            accepted,
            stop,
            handle: Some(handle),
        })
    }

    fn accepted_count(&self) -> usize {
        self.accepted.load(Ordering::Acquire)
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: self.addr.port(),
        }
    }

    fn cut(&self) {
        let mut b = self
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *b = None;
        drop(b);
        self.shutdown_active();
    }

    fn retarget(&self, next: SocketAddr) {
        let mut b = self
            .backend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *b = Some(next);
        drop(b);
        self.shutdown_active();
    }

    fn shutdown_active(&self) {
        let streams: Vec<TcpStream> = {
            let mut guard = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain(..).collect()
        };
        for s in streams {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for SwitchableTcpProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.shutdown_active();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn daemon_server_compacts_aged_frames_on_preseed_and_live_ticks_preserving_report_invariants() {
    let mut collector = DenseHostCollector::new(7, SimScenario::MlDataloader, "aged-box", 96);
    let preseed = collector.preseed(45);
    assert_eq!(preseed.first().expect("frame 0").processes.len(), 96);

    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(89),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn server");
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: addr.port(),
    };

    // Wait for at least 4 live ticks so tick-time compaction executes too.
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.snapshot_count() < 49 {
        assert!(
            Instant::now() < deadline,
            "daemon did not record live ticks"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let frames = fetch_backfill_snapshots(std::slice::from_ref(&ep), None).expect("backfill");
    assert!(frames.len() >= 49);
    let aged_count = frames.len() - AGED_FULL_RECENT_FRAMES;
    for (idx, frame) in frames.iter().enumerate() {
        if idx < aged_count {
            assert!(
                frame.processes.len() <= AGED_COMPACT_MAX_PROCESSES + 8,
                "aged frame {idx} kept {} processes",
                frame.processes.len()
            );
            assert!(
                frame.compacted_omitted_procs > 0,
                "aged frame {idx} lost compacted_omitted_procs over wire"
            );
            assert_eq!(
                frame.processes.len()
                    + usize::try_from(frame.compacted_omitted_procs).expect("u32"),
                96,
                "aged frame {idx} omitted count must account for every dropped process"
            );
        } else {
            assert_eq!(
                frame.processes.len(),
                96,
                "recent frame {idx} should retain full process list"
            );
            assert_eq!(frame.compacted_omitted_procs, 0);
        }
    }

    // Verify baro.incident_report.v1 invariants remain intact on daemon-compacted frames.
    let report = IncidentReport::from_snapshots(
        &frames,
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("aged-box").expect("alias"),
            history_capacity_frames: 90,
            ..ReportBuildOptions::default()
        },
    )
    .expect("build incident report");
    assert_eq!(report.coverage.status, CoverageStatus::PartialCompacted);
    assert_eq!(report.coverage.compacted_frame_count, aged_count);
    assert!(report.coverage.total_omitted_processes > 0);
    let json = report.to_json_pretty().expect("serialize report");
    let reloaded = IncidentReport::from_json_str(&json).expect("reload report");
    assert_eq!(reloaded, report);

    server.shutdown();
    let _ = accept_h.join();
}

fn spawn_tcp_dense_daemon(
    seed: u64,
    scenario: SimScenario,
    label: &str,
    proc_count: u32,
    offset_ms: i64,
    preseed_len: usize,
) -> io::Result<(DaemonServer, SocketAddr, JoinHandle<()>, u64)> {
    let mut collector =
        DenseHostCollector::new(seed, scenario, label, proc_count).with_ts_offset(offset_ms);
    let preseed = collector.preseed(preseed_len);
    let first_ts = preseed.first().map_or(0, |s| s.timestamp_ms);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(63),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .map_err(|err| io::Error::other(err.to_string()))?;
    let (addr, handle) = server.serve_tcp("127.0.0.1:0")?;
    Ok((server, addr, handle, first_ts))
}

fn spawn_legacy_history_server(
    frames_srv: Vec<SystemSnapshot>,
    send_unsupported_err: bool,
) -> io::Result<(SocketAddr, Arc<AtomicBool>, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                    let Ok(host_id) = HostId::new("linux-ml") else {
                        continue;
                    };
                    let send_backfill = |s: &mut TcpStream, since_ts_ms: Option<u64>| {
                        let _ = write_frame(
                            s,
                            &ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                host_id: host_id.clone(),
                                history_len: frames_srv.len(),
                                history_capacity: 120,
                                tick_ms: 1_000,
                            },
                        );
                        let out: Vec<StreamFrame> = if since_ts_ms == Some(u64::MAX) {
                            Vec::new()
                        } else {
                            frames_srv
                                .iter()
                                .cloned()
                                .map(|snap| StreamFrame::Full(Box::new(snap)))
                                .collect()
                        };
                        let _ = write_frame(
                            s,
                            &ServerMessage::Backfill {
                                frames: out,
                                done: true,
                            },
                        );
                    };
                    match read_frame_bounded::<_, ClientRequest>(
                        &mut sock,
                        Duration::from_secs(2),
                        None,
                    ) {
                        Ok(Some(ClientRequest::Ping { nonce })) => {
                            let _ = write_frame(
                                &mut sock,
                                &ServerMessage::Pong {
                                    nonce,
                                    server_ts_ms: 1,
                                },
                            );
                            match read_frame_bounded::<_, ClientRequest>(
                                &mut sock,
                                Duration::from_secs(2),
                                None,
                            ) {
                                Ok(Some(ClientRequest::RequestHistory { .. }))
                                    if send_unsupported_err =>
                                {
                                    let _ = write_frame(
                                        &mut sock,
                                        &ServerMessage::Error {
                                            message: String::from("unsupported request"),
                                        },
                                    );
                                }
                                Ok(Some(ClientRequest::RequestBackfill {
                                    since_ts_ms, ..
                                })) => {
                                    send_backfill(&mut sock, since_ts_ms);
                                }
                                _ => {}
                            }
                        }
                        Ok(Some(ClientRequest::RequestBackfill { since_ts_ms, .. })) => {
                            send_backfill(&mut sock, since_ts_ms);
                        }
                        _ => {}
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok((addr, stop, handle))
}

#[test]
fn request_history_preserves_v3_discriminants_and_compacted_delta_encoding() {
    assert_eq!(
        encode_message(&ClientRequest::Ping { nonce: 1 })
            .expect("ping")
            .first()
            .copied(),
        Some(2)
    );
    assert_eq!(
        encode_message(&ClientRequest::RequestLatest {
            protocol_version: PROTOCOL_VERSION,
        })
        .expect("latest")
        .first()
        .copied(),
        Some(7)
    );
    assert_eq!(
        encode_message(&ClientRequest::RequestHistory {
            protocol_version: PROTOCOL_VERSION,
            query: HistoryQuery::SessionInfo,
        })
        .expect("history")
        .first()
        .copied(),
        Some(8)
    );
    assert_eq!(
        encode_message(&ClientRequest::SubscribeSession {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
            expected_instance_id: None,
        })
        .expect("sub session")
        .first()
        .copied(),
        Some(9)
    );
    assert_eq!(
        encode_message(&ServerMessage::History(HistoryReply::Rejected(
            HistoryQueryRejection::Empty,
        )))
        .expect("history reply")
        .first()
        .copied(),
        Some(7)
    );

    let mut collector = DenseHostCollector::new(7, SimScenario::MlDataloader, "query-box", 96);
    let preseed = collector.preseed(4);
    let mut f0 = preseed.first().expect("f0").clone();
    let mut f1 = preseed.get(1).expect("f1").clone();
    let f2 = preseed.get(2).expect("f2").clone();
    baro_core::history::compact_snapshot_processes(&mut f0, AGED_COMPACT_MAX_PROCESSES);
    baro_core::history::compact_snapshot_processes(&mut f1, AGED_COMPACT_MAX_PROCESSES);

    // Default v3 encoder emits strictly tags 0 (Full) and 1 (Delta) for legacy clients.
    let mut legacy_enc = DeltaEncoder::new();
    let l0 = legacy_enc.encode(&f0);
    let l1 = legacy_enc.encode(&f1);
    assert!(matches!(l0, StreamFrame::Full(_)));
    assert!(matches!(l1, StreamFrame::Delta(_)));
    assert_eq!(encode_message(&l0).expect("l0").first().copied(), Some(0));
    assert_eq!(encode_message(&l1).expect("l1").first().copied(), Some(1));

    // Capability-negotiated encoder preserves compacted_omitted_procs via tags 2 and 3.
    let mut enc = DeltaEncoder::with_compacted_metadata();
    let mut dec = DeltaDecoder::new();
    let w0 = enc.encode(&f0);
    let w1 = enc.encode(&f1);
    let w2 = enc.encode(&f2);
    assert!(matches!(w0, StreamFrame::CompactedFull { .. }));
    assert!(matches!(w1, StreamFrame::CompactedDelta { .. }));
    assert!(matches!(w2, StreamFrame::Delta(_)));
    assert_eq!(
        dec.decode(w0).expect("d0").compacted_omitted_procs,
        f0.compacted_omitted_procs
    );
    assert_eq!(
        dec.decode(w1).expect("d1").compacted_omitted_procs,
        f1.compacted_omitted_procs
    );
    assert_eq!(dec.decode(w2).expect("d2").compacted_omitted_procs, 0);
}

#[test]
fn request_history_serves_summary_peak_exact_and_window_rpcs() {
    let mut collector = DenseHostCollector::new(7, SimScenario::MlDataloader, "query-box", 96);
    let preseed = collector.preseed(100);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 60_000,
            history_capacity: NonZeroUsize::MIN.saturating_add(199),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn query server");
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: addr.port(),
    };

    let probe = probe_endpoints(std::slice::from_ref(&ep)).expect("probe");
    assert_eq!(probe.instance_id, Some(server.instance_id()));
    assert_eq!(probe.persistent_daemon, Some(true));
    assert_eq!(probe.history_len, 100);

    let summary = fetch_history_summary(std::slice::from_ref(&ep), None, None).expect("summary");
    assert_eq!(summary.host_id.as_str(), "query-box");
    assert_eq!(summary.sample_count, 100);
    let aged_end = 100 - AGED_FULL_RECENT_FRAMES;
    for (idx, row) in summary.samples.iter().enumerate() {
        assert_eq!(row.partial, idx < aged_end, "row {idx} partial mismatch");
    }

    let peak = fetch_history_peak_pair(std::slice::from_ref(&ep)).expect("peak pair");
    assert!(peak.baseline_period.is_some());
    assert!(peak.before.timestamp_ms < peak.after.timestamp_ms);
    let exact = fetch_history_exact_pair(
        std::slice::from_ref(&ep),
        peak.before.timestamp_ms,
        peak.after.timestamp_ms,
    )
    .expect("exact pair");
    assert_eq!(exact.before.timestamp_ms, peak.before.timestamp_ms);
    assert_eq!(exact.after.timestamp_ms, peak.after.timestamp_ms);
    assert_eq!(
        exact.before.compacted_omitted_procs,
        peak.before.compacted_omitted_procs
    );
    assert_eq!(
        exact.after.compacted_omitted_procs,
        peak.after.compacted_omitted_procs
    );
    assert!(compare(&peak.before, &peak.after).is_some());

    let missing_err = fetch_history_exact_pair(
        std::slice::from_ref(&ep),
        summary.first_ms + 500,
        summary.last_ms,
    )
    .expect_err("missing sample must fail");
    assert!(matches!(
        missing_err,
        HistoryFetchError::Rejected(HistoryQueryRejection::SampleNotFound { missing_ms, .. })
            if missing_ms == summary.first_ms + 500
    ));

    let w_from = summary.samples.get(10).expect("s10").timestamp_ms;
    let w_to = summary.samples.get(39).expect("s39").timestamp_ms;
    let window = fetch_backfill_window(
        std::slice::from_ref(&ep),
        Some(w_from),
        Some(w_to),
        Some(12),
    )
    .expect("window");
    assert_eq!(window.frames.len(), 12);
    assert!(window.frames.first().expect("w0").timestamp_ms >= w_from);
    assert_eq!(window.frames.last().expect("wlast").timestamp_ms, w_to);
    let meta = window.session_meta.expect("window session meta");
    assert_eq!(meta.instance_id, server.instance_id());
    assert!(meta.persistent_daemon);
    assert_eq!(meta.backfill_continuity, BackfillContinuity::Contiguous);

    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn request_history_falls_back_to_request_backfill_on_legacy_daemons() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(90);
    let expected_first = preseed.first().expect("first").timestamp_ms;
    let expected_last = preseed.last().expect("last").timestamp_ms;

    for send_unsupported_err in [false, true] {
        let (addr, stop, srv) = spawn_legacy_history_server(preseed.clone(), send_unsupported_err)
            .expect("spawn legacy server");
        let ep = Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: addr.port(),
        };
        let probe = probe_endpoints(std::slice::from_ref(&ep)).expect("legacy probe");
        assert_eq!(probe.instance_id, None);
        assert_eq!(probe.persistent_daemon, None);
        assert_eq!(probe.history_len, 90);

        let sum =
            fetch_history_summary(std::slice::from_ref(&ep), None, None).expect("legacy summary");
        assert_eq!(sum.sample_count, 90);
        assert_eq!(sum.first_ms, expected_first);
        assert_eq!(sum.last_ms, expected_last);

        let peak = fetch_history_peak_pair(std::slice::from_ref(&ep)).expect("legacy peak");
        let exact = fetch_history_exact_pair(
            std::slice::from_ref(&ep),
            peak.before.timestamp_ms,
            peak.after.timestamp_ms,
        )
        .expect("legacy exact");
        assert_eq!(exact.after.timestamp_ms, peak.after.timestamp_ms);

        let win = fetch_backfill_window(
            std::slice::from_ref(&ep),
            Some(expected_first + 5_000),
            Some(expected_first + 14_000),
            Some(4),
        )
        .expect("legacy window");
        assert_eq!(win.frames.len(), 4);
        assert!(win.session_meta.is_none());

        stop.store(true, Ordering::Release);
        srv.join().expect("legacy server joined");
    }
}

#[test]
fn request_history_propagates_auth_error_without_falling_back() {
    let denied_listener = TcpListener::bind("127.0.0.1:0").expect("bind denied");
    denied_listener.set_nonblocking(true).expect("nonblocking");
    let denied_addr = denied_listener.local_addr().expect("addr");
    let conns = Arc::new(AtomicUsize::new(0));
    let conns_srv = Arc::clone(&conns);
    let done = Arc::new(AtomicBool::new(false));
    let done_srv = Arc::clone(&done);
    let denied_srv = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            match denied_listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = conns_srv.fetch_add(1, Ordering::AcqRel);
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Ok(Some(ClientRequest::Ping { nonce })) =
                        read_frame_bounded::<_, ClientRequest>(
                            &mut sock,
                            Duration::from_secs(2),
                            None,
                        )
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
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Error {
                                message: String::from("permission_denied: MonitoringReadOnly"),
                            },
                        );
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: denied_addr.port(),
    };
    let err = fetch_history_summary(&[ep], None, None).expect_err("auth error must not fallback");
    done.store(true, Ordering::Release);
    denied_srv.join().expect("denied server joined");
    assert!(matches!(err, HistoryFetchError::Transport(_)));
    assert!(err.to_string().contains("permission_denied"));
    assert_eq!(conns.load(Ordering::Acquire), 1);
}

#[test]
fn contiguous_reconnect_backfill_emits_zero_gaps_while_ring_retains_range() {
    let mut collector = DenseHostCollector::new(11, SimScenario::MlDataloader, "contig-box", 16);
    let preseed = collector.preseed(5);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(199),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn server");
    let (srv_addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let proxy = SwitchableTcpProxy::start(srv_addr).expect("start proxy");

    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("contig-box").expect("id"),
            endpoints: vec![proxy.endpoint()],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            gap_threshold_ms: 3_000,
            ..ManagerConfig::default()
        },
    );

    let mut received_ts = Vec::new();
    let mut gaps = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while received_ts.len() < 7 && Instant::now() < deadline {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Backfill { frames, .. } => {
                    received_ts.extend(frames.into_iter().map(|f| f.timestamp_ms));
                }
                PeerUpdate::Tick { snapshot, .. } => received_ts.push(snapshot.timestamp_ms),
                PeerUpdate::StaleGap { gap, .. } => gaps.push(gap),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(received_ts.len() >= 7 && gaps.is_empty());
    let info_before = manager.peer_session_info(0).expect("session info");
    assert_eq!(info_before.instance_id, server.instance_id());
    assert!(info_before.persistent_daemon);

    let count_before_cut = server.snapshot_count();
    proxy.cut();
    let wait_ticks = Instant::now() + Duration::from_secs(2);
    while server.snapshot_count() < count_before_cut + 4 {
        assert!(Instant::now() < wait_ticks, "daemon stalled during outage");
        thread::sleep(Duration::from_millis(20));
    }

    proxy.retarget(srv_addr);
    let reconnect_deadline = Instant::now() + Duration::from_secs(6);
    let (mut saw_reconnect_backfill, mut saw_post_tick) = (false, false);
    while (!saw_reconnect_backfill || !saw_post_tick) && Instant::now() < reconnect_deadline {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Backfill { frames, .. } => {
                    assert!(frames.len() >= 3, "got {} frames", frames.len());
                    received_ts.extend(frames.into_iter().map(|f| f.timestamp_ms));
                    saw_reconnect_backfill = true;
                }
                PeerUpdate::Tick { snapshot, .. } => {
                    received_ts.push(snapshot.timestamp_ms);
                    saw_post_tick |= saw_reconnect_backfill;
                }
                PeerUpdate::StaleGap { gap, .. } => gaps.push(gap),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_reconnect_backfill && saw_post_tick);
    assert!(gaps.is_empty(), "unexpected gaps: {gaps:?}");
    for pair in received_ts.windows(2) {
        let [a, b] = pair else { continue };
        assert_eq!(b.saturating_sub(*a), 1_000, "discontinuity {a} -> {b}");
    }
    assert_eq!(
        manager.peer_session_info(0).map(|i| i.instance_id),
        Some(server.instance_id())
    );

    drop(manager);
    drop(proxy);
    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn ring_overflow_emits_explicit_backfill_expired_gap_below_wall_threshold() {
    let mut collector = DenseHostCollector::new(17, SimScenario::MlDataloader, "overflow-box", 12);
    let preseed = collector.preseed(4);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(3), // 4-frame ring
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn tiny-ring server");
    let (srv_addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let proxy = SwitchableTcpProxy::start(srv_addr).expect("start proxy");

    // Deliberately huge wall-clock gap threshold (60s) so ONLY explicit ring-overflow signaling
    // can produce the BackfillExpired gap marker.
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("overflow-box").expect("id"),
            endpoints: vec![proxy.endpoint()],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            gap_threshold_ms: 60_000,
            ..ManagerConfig::default()
        },
    );

    let mut last_ts_before_cut = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while last_ts_before_cut.is_none() && Instant::now() < deadline {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Tick { snapshot, .. } = upd {
                last_ts_before_cut = Some(snapshot.timestamp_ms);
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    let cut_ts = last_ts_before_cut.expect("received live tick before cut");

    // Cut connection and let daemon overflow its 4-frame ring (advance by >= 8 frames).
    proxy.cut();
    let overflow_deadline = Instant::now() + Duration::from_secs(4);
    let srv_ep = Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: srv_addr.port(),
    };
    loop {
        let win = fetch_backfill_window(std::slice::from_ref(&srv_ep), Some(cut_ts), None, None)
            .expect("probe overflow window");
        if matches!(
            win.session_meta.as_ref().map(|m| m.backfill_continuity),
            Some(BackfillContinuity::RingOverflow { .. })
        ) {
            break;
        }
        assert!(
            Instant::now() < overflow_deadline,
            "daemon ring did not overflow within deadline"
        );
        thread::sleep(Duration::from_millis(30));
    }

    // Reconnect and assert explicit GapReason::BackfillExpired marker arrives.
    proxy.retarget(srv_addr);
    let mut expired_gap = None;
    let gap_deadline = Instant::now() + Duration::from_secs(6);
    while expired_gap.is_none() && Instant::now() < gap_deadline {
        for upd in manager.drain_updates() {
            if let PeerUpdate::StaleGap { gap, .. } = upd {
                expired_gap = Some(gap);
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let gap = expired_gap.expect("ring overflow must emit explicit StaleGap");
    assert_eq!(gap.reason, GapReason::BackfillExpired);
    assert!(gap.from_ts_ms >= cut_ts);
    assert!(gap.to_ts_ms > gap.from_ts_ms);

    drop(manager);
    drop(proxy);
    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn daemon_restart_instance_id_and_timestamp_discontinuity_emit_explicit_gaps() {
    let (srv1, addr1, h1, _) =
        spawn_tcp_dense_daemon(23, SimScenario::MlDataloader, "restart-box", 8, 0, 4)
            .expect("srv1");
    let proxy = SwitchableTcpProxy::start(addr1).expect("proxy");
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("restart-box").expect("id"),
            endpoints: vec![proxy.endpoint()],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            gap_threshold_ms: 60_000,
            ..ManagerConfig::default()
        },
    );

    let mut ts1 = None;
    let d1 = Instant::now() + Duration::from_secs(5);
    while ts1.is_none() && Instant::now() < d1 {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Tick { snapshot, .. } = upd {
                ts1 = Some(snapshot.timestamp_ms);
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(ts1.is_some());
    assert_eq!(
        manager.peer_session_info(0).map(|i| i.instance_id),
        Some(srv1.instance_id())
    );

    // Instance #2: restarted daemon with NEW instance_id and forward timestamps (+20s).
    let (srv2, addr2, h2, _) =
        spawn_tcp_dense_daemon(24, SimScenario::MlDataloader, "restart-box", 8, 20_000, 3)
            .expect("srv2");
    assert_ne!(srv1.instance_id(), srv2.instance_id());
    proxy.retarget(addr2);

    let mut restart_gap_1 = None;
    let d2 = Instant::now() + Duration::from_secs(6);
    while restart_gap_1.is_none() && Instant::now() < d2 {
        for upd in manager.drain_updates() {
            if let PeerUpdate::StaleGap { gap, .. } = upd {
                restart_gap_1 = Some(gap);
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        restart_gap_1.expect("gap after restart #2").reason,
        GapReason::BackfillExpired
    );
    assert_eq!(
        manager.peer_session_info(0).map(|i| i.instance_id),
        Some(srv2.instance_id())
    );

    // Instance #3: restarted daemon with NEW instance_id AND backward timestamp discontinuity (-100s).
    let (srv3, addr3, h3, expected_back_ts) =
        spawn_tcp_dense_daemon(25, SimScenario::MlDataloader, "restart-box", 8, -100_000, 2)
            .expect("srv3");
    proxy.retarget(addr3);

    let mut restart_gap_2 = None;
    let mut post_stepback_tick = false;
    let d3 = Instant::now() + Duration::from_secs(6);
    while (restart_gap_2.is_none() || !post_stepback_tick) && Instant::now() < d3 {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::StaleGap { gap, .. } => restart_gap_2 = Some(gap),
                PeerUpdate::Tick { snapshot, .. }
                    if restart_gap_2.is_some() && snapshot.timestamp_ms >= expected_back_ts =>
                {
                    post_stepback_tick = true;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let gap2 = restart_gap_2.expect("gap after step-back");
    assert_eq!(gap2.reason, GapReason::BackfillExpired);
    assert!(gap2.to_ts_ms < gap2.from_ts_ms);
    assert!(post_stepback_tick);
    assert_eq!(
        manager.peer_session_info(0).map(|i| i.instance_id),
        Some(srv3.instance_id())
    );

    drop(manager);
    drop(proxy);
    srv1.shutdown();
    srv2.shutdown();
    srv3.shutdown();
    let _ = h1.join();
    let _ = h2.join();
    let _ = h3.join();
}

#[cfg(unix)]
#[test]
// REASON(2026-12-28): Integration test runs compiled `barod --stdio` binary to prove persistent proxy vs ephemeral session-only distinction.
#[expect(clippy::disallowed_types)]
fn persistent_daemon_vs_ssh_session_only_collector_distinction() {
    use std::process::{Command, Stdio};

    let pid = std::process::id();
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("b_persist_{pid}_{seq}"));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let live_sock = dir.join("barod.sock");
    let missing_sock = dir.join("missing.sock");

    let mut collector = DenseHostCollector::new(31, SimScenario::MlDataloader, "persist-box", 8);
    let preseed = collector.preseed(6);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(63),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn persistent daemon");
    let unix_h = server.serve_unix(&live_sock).expect("serve unix");

    let query_stdio_session = |args: &[&str]| -> (u64, bool, usize) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_barod"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn barod stdio");
        let mut cin = child.stdin.take().expect("stdin");
        let mut cout = child.stdout.take().expect("stdout");

        write_frame(
            &mut cin,
            &ClientRequest::RequestHistory {
                protocol_version: PROTOCOL_VERSION,
                query: HistoryQuery::SessionInfo,
            },
        )
        .expect("write SessionInfo");
        let reply = read_frame_bounded::<_, ServerMessage>(&mut cout, Duration::from_secs(4), None)
            .expect("read SessionInfo");
        drop(cin);
        drop(cout);
        let _ = child.wait();
        let Some(ServerMessage::History(HistoryReply::SessionInfo(info))) = reply else {
            assert!(
                matches!(
                    reply,
                    Some(ServerMessage::History(HistoryReply::SessionInfo(_)))
                ),
                "expected SessionInfo reply, got {reply:?}"
            );
            return (0, false, 0);
        };
        (info.instance_id, info.persistent_daemon, info.history_len)
    };

    // 1. Proxying `barod --stdio` to a live persistent daemon preserves instance_id & persistent=true.
    let live_sock_str = live_sock.to_string_lossy().into_owned();
    let (id_a, persist_a, len_a) = query_stdio_session(&["--socket", &live_sock_str, "--stdio"]);
    assert!(
        persist_a,
        "proxied daemon must report persistent_daemon=true"
    );
    assert_eq!(id_a, server.instance_id());
    assert!(len_a >= 6);

    thread::sleep(Duration::from_millis(120));
    let (id_b, persist_b, len_b) = query_stdio_session(&["--socket", &live_sock_str, "--stdio"]);
    assert!(persist_b);
    assert_eq!(id_b, id_a, "persistent daemon instance_id must stay stable");
    assert!(
        len_b > len_a,
        "persistent daemon keeps recording between SSH sessions"
    );

    // 2. Session-only `barod --stdio` (missing socket) reports persistent_daemon=false & new instance_id each time.
    let missing_sock_str = missing_sock.to_string_lossy().into_owned();
    let (ephem_a, ephem_persist_a, _) = query_stdio_session(&[
        "--socket",
        &missing_sock_str,
        "--stdio",
        "--demo",
        "--history-frames",
        "4",
    ]);
    let (ephem_b, ephem_persist_b, _) = query_stdio_session(&[
        "--socket",
        &missing_sock_str,
        "--stdio",
        "--demo",
        "--history-frames",
        "4",
    ]);
    assert!(
        !ephem_persist_a && !ephem_persist_b,
        "session-only stdio collector must report persistent_daemon=false"
    );
    assert_ne!(
        ephem_a, ephem_b,
        "ephemeral session-only stdio collectors must mint distinct instance_ids"
    );

    server.shutdown();
    let _ = unix_h.join();
    let _ = std::fs::remove_dir_all(&dir);
}

fn tcp_ep(addr: SocketAddr) -> Endpoint {
    Endpoint::Tcp {
        host: String::from("127.0.0.1"),
        port: addr.port(),
    }
}

#[test]
fn endpoint_change_reconciles_target_without_gapping_steady_peer() {
    let (steady_srv, steady_addr, steady_h, _) =
        spawn_tcp_dense_daemon(41, SimScenario::AgentsMemory, "steady-box", 8, 0, 4)
            .expect("steady srv");
    let (old_srv, old_addr, old_h, _) =
        spawn_tcp_dense_daemon(42, SimScenario::MlDataloader, "gpu-node", 8, 0, 4)
            .expect("old srv");
    let (new_srv, new_addr, new_h, _) =
        spawn_tcp_dense_daemon(43, SimScenario::MlDataloader, "gpu-node", 8, 0, 4)
            .expect("new srv");
    let (steady_ep, old_ep, new_ep) = (tcp_ep(steady_addr), tcp_ep(old_addr), tcp_ep(new_addr));

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("steady").expect("id"),
        endpoints: vec![steady_ep.clone()],
        icon: None,
    });
    reg.upsert(HostEntry {
        label: HostId::new("gpu").expect("id"),
        endpoints: vec![old_ep],
        icon: None,
    });

    let session = LiveSessionConfig::new(None, Vec::new(), false, 100);
    let initial = session.build_initial_plan(&reg).expect("initial plan");
    let mut manager = MultiHostManager::start_plan_with_config(
        &initial,
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(80),
            ..ManagerConfig::default()
        },
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while (manager.peer_session_info(1).is_none() || manager.peer_session_info(2).is_none())
        && Instant::now() < deadline
    {
        let _ = manager.drain_updates();
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        manager.peer_session_info(1).map(|i| i.instance_id),
        Some(steady_srv.instance_id())
    );
    assert_eq!(
        manager.peer_session_info(2).map(|i| i.instance_id),
        Some(old_srv.instance_id())
    );

    reg.upsert(HostEntry {
        label: HostId::new("gpu").expect("id"),
        endpoints: vec![new_ep.clone()],
        icon: None,
    });
    let plan = manager
        .reconcile_registry(&session, &reg)
        .expect("reconcile")
        .expect("endpoint change triggers plan");
    assert_eq!(plan.initial_slots.len(), 3);
    assert_eq!(manager.peer_endpoints(1), std::slice::from_ref(&steady_ep));
    assert_eq!(manager.peer_endpoints(2), std::slice::from_ref(&new_ep));

    let mut steady_gaps = 0_usize;
    let mut gpu_switched = false;
    let d2 = Instant::now() + Duration::from_secs(5);
    while !gpu_switched && Instant::now() < d2 {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::StaleGap { host_idx: 1, .. } => steady_gaps += 1,
                PeerUpdate::Backfill {
                    host_idx: 2,
                    frames,
                    ..
                } if frames
                    .first()
                    .is_some_and(|s| s.host.id.as_str() == "gpu-node")
                    && manager.peer_session_info(2).map(|i| i.instance_id)
                        == Some(new_srv.instance_id()) =>
                {
                    gpu_switched = true;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(gpu_switched && steady_gaps == 0);
    assert_eq!(
        manager.peer_session_info(1).map(|i| i.instance_id),
        Some(steady_srv.instance_id())
    );

    drop(manager);
    steady_srv.shutdown();
    old_srv.shutdown();
    new_srv.shutdown();
    let _ = steady_h.join();
    let _ = old_h.join();
    let _ = new_h.join();
}

#[test]
fn host_registry_preserves_stable_host_id_and_route_order_across_multi_route_upserts() {
    let mut id_reg = HostRegistry::default();
    let stable_id = HostId::new("gpu-node").expect("id");
    id_reg.upsert_by_host_id(
        &stable_id,
        HostId::new("gpu").expect("id"),
        vec![
            Endpoint::Ssh {
                target: String::from("ops@gpu-node"),
                port: None,
                remote_bin: None,
            },
            Endpoint::Pair {
                endpoint_id: "a".repeat(64),
                relay_url: None,
                host_id: None,
                direct_addrs: Vec::new(),
            },
        ],
        None,
    );
    id_reg.upsert_by_host_id(
        &stable_id,
        HostId::new("gpu-lan").expect("id"),
        vec![Endpoint::Tcp {
            host: String::from("127.0.0.1"),
            port: 47_621,
        }],
        None,
    );
    assert_eq!(id_reg.list().len(), 1);
    let merged = id_reg.list().first().expect("merged entry");
    assert_eq!(merged.stable_host_id(), "gpu-node");
    let transports: Vec<&str> = merged
        .endpoints
        .iter()
        .map(Endpoint::transport_name)
        .collect();
    assert_eq!(transports, vec!["tcp", "pair", "ssh"]);
}

fn spawn_canned_pipelined_reply_server(
    replies: Vec<ServerMessage>,
) -> io::Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                    if let Ok(Some(ClientRequest::Ping { nonce })) =
                        read_frame_bounded::<_, ClientRequest>(
                            &mut sock,
                            Duration::from_secs(2),
                            None,
                        )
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
                        for msg in &replies {
                            if write_frame(&mut sock, msg).is_err() {
                                break;
                            }
                        }
                    }
                    break;
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok((addr, handle))
}

#[test]
fn legacy_subscribe_and_request_backfill_emit_only_v3_tags_while_negotiated_rpcs_preserve_compaction()
 {
    let (server, addr, accept_h, _) =
        spawn_tcp_dense_daemon(51, SimScenario::MlDataloader, "compat-box", 96, 0, 45)
            .expect("spawn compat daemon");

    let assert_legacy_wire_tags = |req: &ClientRequest, expect_tick: bool| {
        let mut sock = TcpStream::connect(addr).expect("connect raw tcp");
        sock.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        write_frame(&mut sock, req).expect("write legacy req");
        assert!(matches!(
            read_frame_bounded::<_, ServerMessage>(&mut sock, Duration::from_secs(2), None)
                .expect("read hello"),
            Some(ServerMessage::Hello { .. })
        ));
        let mut decoded_count = 0_usize;
        loop {
            match read_frame_bounded::<_, ServerMessage>(&mut sock, Duration::from_secs(2), None)
                .expect("read backfill")
            {
                Some(ServerMessage::Backfill { frames, done }) => {
                    for frame in frames {
                        assert!(
                            matches!(frame, StreamFrame::Full(_) | StreamFrame::Delta(_)),
                            "legacy v3 path must never emit CompactedFull/CompactedDelta"
                        );
                        decoded_count += 1;
                    }
                    if done {
                        break;
                    }
                }
                other => assert!(
                    matches!(other, Some(ServerMessage::Backfill { .. })),
                    "unexpected legacy message: {other:?}"
                ),
            }
        }
        assert!(decoded_count >= 45);
        if expect_tick {
            let tick =
                read_frame_bounded::<_, ServerMessage>(&mut sock, Duration::from_secs(2), None)
                    .expect("read tick");
            assert!(matches!(
                tick,
                Some(ServerMessage::Tick(
                    StreamFrame::Full(_) | StreamFrame::Delta(_)
                ))
            ));
        }
    };

    assert_legacy_wire_tags(
        &ClientRequest::RequestBackfill {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
        false,
    );
    assert_legacy_wire_tags(
        &ClientRequest::Subscribe {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
        true,
    );

    // Capability-negotiated Window preserves compacted_omitted_procs on aged frames.
    let ep = tcp_ep(addr);
    let win = fetch_backfill_window(std::slice::from_ref(&ep), None, None, None).expect("window");
    let aged_len = win.frames.len() - AGED_FULL_RECENT_FRAMES;
    assert!(aged_len >= 15);
    for (idx, frame) in win.frames.iter().enumerate() {
        assert_eq!(frame.compacted_omitted_procs > 0, idx < aged_len);
    }

    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn history_summary_and_backfill_enforce_client_memory_and_chunk_caps() {
    let host_id = HostId::new("flood-box").expect("host id");
    // 1. Oversized single chunk (> MAX_HISTORY_SUMMARY_CHUNK_SAMPLES) is rejected.
    let oversized: Vec<HistorySampleSummary> = (0..=MAX_HISTORY_SUMMARY_CHUNK_SAMPLES)
        .map(|i| HistorySampleSummary {
            timestamp_ms: 1_000 + u64::try_from(i).unwrap_or(0) * 1_000,
            health: HealthState::Healthy,
            partial: false,
        })
        .collect();
    let (addr1, h1) = spawn_canned_pipelined_reply_server(vec![ServerMessage::History(
        HistoryReply::SummaryChunk {
            host_id: host_id.clone(),
            first_ms: 1_000,
            last_ms: 1_000 + u64::try_from(MAX_HISTORY_SUMMARY_CHUNK_SAMPLES).unwrap_or(0) * 1_000,
            total_count: MAX_HISTORY_SUMMARY_CHUNK_SAMPLES + 1,
            samples: oversized,
            done: true,
        },
    )])
    .expect("spawn oversized chunk");
    let err1 = fetch_history_summary(&[tcp_ep(addr1)], None, None)
        .expect_err("oversized summary chunk must be rejected");
    let _ = h1.join();
    assert!(matches!(err1, HistoryFetchError::Transport(_)));

    // 2. Excess advertised total_count (> 65_536) is rejected immediately before reserving.
    let (addr2, h2) = spawn_canned_pipelined_reply_server(vec![ServerMessage::History(
        HistoryReply::SummaryChunk {
            host_id: host_id.clone(),
            first_ms: 1_000,
            last_ms: 2_000,
            total_count: 100_000,
            samples: vec![HistorySampleSummary {
                timestamp_ms: 1_000,
                health: HealthState::Healthy,
                partial: false,
            }],
            done: false,
        },
    )])
    .expect("spawn huge total");
    let err2 = fetch_history_summary(&[tcp_ep(addr2)], None, None)
        .expect_err("excess summary total must be rejected");
    let _ = h2.join();
    assert!(matches!(err2, HistoryFetchError::Transport(_)));

    // 3. Window backfill sending more frames than requested max_frames is rejected.
    let mut sim = SimCollector::new(7);
    let five_frames: Vec<StreamFrame> = sim
        .preseed_history(5)
        .into_iter()
        .map(|s| StreamFrame::Full(Box::new(s)))
        .collect();
    let (addr3, h3) = spawn_canned_pipelined_reply_server(vec![
        ServerMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_id,
            history_len: 5,
            history_capacity: 60,
            tick_ms: 1_000,
        },
        ServerMessage::Backfill {
            frames: five_frames,
            done: true,
        },
    ])
    .expect("spawn excess window");
    let err3 = fetch_backfill_window(&[tcp_ep(addr3)], None, None, Some(2))
        .expect_err("backfill exceeding requested max_frames must be rejected");
    let _ = h3.join();
    assert!(err3.to_string().contains("limit"));
}

#[test]
fn history_summary_rejects_malformed_server_replies() {
    let host_a = HostId::new("host-a").expect("host a");
    let host_b = HostId::new("host-b").expect("host b");
    let row = |ts| HistorySampleSummary {
        timestamp_ms: ts,
        health: HealthState::Healthy,
        partial: false,
    };

    // 1. Summary chunk #2 switches host_id.
    let (addr1, h1) = spawn_canned_pipelined_reply_server(vec![
        ServerMessage::History(HistoryReply::SummaryChunk {
            host_id: host_a.clone(),
            first_ms: 1_000,
            last_ms: 2_000,
            total_count: 2,
            samples: vec![row(1_000)],
            done: false,
        }),
        ServerMessage::History(HistoryReply::SummaryChunk {
            host_id: host_b,
            first_ms: 1_000,
            last_ms: 2_000,
            total_count: 2,
            samples: vec![row(2_000)],
            done: true,
        }),
    ])
    .expect("spawn mixed host summary");
    assert!(fetch_history_summary(&[tcp_ep(addr1)], None, None).is_err());
    let _ = h1.join();

    // 2. Summary chunk repeats timestamp (non-increasing).
    let (addr2, h2) = spawn_canned_pipelined_reply_server(vec![ServerMessage::History(
        HistoryReply::SummaryChunk {
            host_id: host_a.clone(),
            first_ms: 1_000,
            last_ms: 1_000,
            total_count: 2,
            samples: vec![row(1_000), row(1_000)],
            done: true,
        },
    )])
    .expect("spawn duplicate ts summary");
    assert!(fetch_history_summary(&[tcp_ep(addr2)], None, None).is_err());
    let _ = h2.join();

    // 3. Summary chunk finishes with fewer samples than advertised total_count.
    let (addr3, h3) = spawn_canned_pipelined_reply_server(vec![ServerMessage::History(
        HistoryReply::SummaryChunk {
            host_id: host_a,
            first_ms: 1_000,
            last_ms: 3_000,
            total_count: 3,
            samples: vec![row(1_000)],
            done: true,
        },
    )])
    .expect("spawn truncated summary");
    assert!(fetch_history_summary(&[tcp_ep(addr3)], None, None).is_err());
    let _ = h3.join();
}

#[test]
fn history_exact_pair_rejects_mismatched_timestamps() {
    let mut sim = SimCollector::new(7);
    let mut snaps = sim.preseed_history(3);
    let wrong_after = snaps.pop().expect("s2");
    let wrong_before = snaps.pop().expect("s1");
    let req_from = snaps.pop().expect("s0").timestamp_ms;
    let req_to = wrong_after.timestamp_ms;
    let (addr, handle) =
        spawn_canned_pipelined_reply_server(vec![ServerMessage::History(HistoryReply::Pair {
            before: CompactedSnapshot::from_snapshot(wrong_before),
            after: CompactedSnapshot::from_snapshot(wrong_after),
            baseline_period: None,
        })])
        .expect("spawn wrong pair");
    let err = fetch_history_exact_pair(&[tcp_ep(addr)], req_from, req_to)
        .expect_err("mismatched exact pair timestamps must be rejected");
    let _ = handle.join();
    assert!(matches!(err, HistoryFetchError::Transport(_)));
}

fn spawn_repeating_denied_server() -> io::Result<(SocketAddr, Arc<AtomicBool>, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Ok(Some(ClientRequest::Ping { nonce })) =
                        read_frame_bounded::<_, ClientRequest>(
                            &mut sock,
                            Duration::from_secs(2),
                            None,
                        )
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
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Error {
                                message: String::from("permission_denied: MonitoringReadOnly"),
                            },
                        );
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok((addr, stop, handle))
}

#[test]
fn policy_denial_on_first_endpoint_is_terminal_without_falling_through() {
    let (denied_addr, stop_denied, denied_srv) =
        spawn_repeating_denied_server().expect("spawn denied");

    // Endpoint 2 counts connections; it must NEVER be contacted after endpoint 1's denial.
    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
    backup_listener.set_nonblocking(true).expect("nonblocking");
    let backup_addr = backup_listener.local_addr().expect("addr");
    let backup_conns = Arc::new(AtomicUsize::new(0));
    let backup_conns_srv = Arc::clone(&backup_conns);
    let stop_backup = Arc::new(AtomicBool::new(false));
    let stop_backup_srv = Arc::clone(&stop_backup);
    let backup_srv = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop_backup_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            match backup_listener.accept() {
                Ok((_sock, _)) => {
                    let _ = backup_conns_srv.fetch_add(1, Ordering::AcqRel);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let endpoints = [tcp_ep(denied_addr), tcp_ep(backup_addr)];
    assert!(
        fetch_history_summary(&endpoints, None, None)
            .expect_err("summary must fail")
            .to_string()
            .contains("permission_denied")
    );
    assert!(
        fetch_history_peak_pair(&endpoints)
            .expect_err("peak must fail")
            .to_string()
            .contains("permission_denied")
    );
    assert!(
        probe_endpoints(&endpoints)
            .expect_err("probe must fail")
            .to_string()
            .contains("permission_denied")
    );
    assert!(
        fetch_backfill_window(&endpoints, None, None, None)
            .expect_err("window must fail")
            .to_string()
            .contains("permission_denied")
    );

    stop_denied.store(true, Ordering::Release);
    stop_backup.store(true, Ordering::Release);
    let _ = denied_srv.join();
    let _ = backup_srv.join();
    assert_eq!(
        backup_conns.load(Ordering::Acquire),
        0,
        "terminal policy denial must not fall through to secondary endpoints"
    );
}

#[test]
fn short_suspend_overflowing_small_ring_preserves_system_suspend_wake_gap() {
    let mut collector = DenseHostCollector::new(61, SimScenario::MlDataloader, "wake-box", 12);
    let preseed = collector.preseed(4);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(3),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn tiny-ring daemon");
    let (srv_addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");
    let ep = tcp_ep(srv_addr);

    // Huge gap threshold so supervisor's threshold check alone would clear pending wake reason.
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("wake-box").expect("id"),
            endpoints: vec![ep.clone()],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            gap_threshold_ms: 60_000,
            ..ManagerConfig::default()
        },
    );

    let mut last_ts_before_suspend = None;
    let d1 = Instant::now() + Duration::from_secs(5);
    while last_ts_before_suspend.is_none() && Instant::now() < d1 {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Tick { snapshot, .. } = upd {
                last_ts_before_suspend = Some(snapshot.timestamp_ms);
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(last_ts_before_suspend.is_some());

    // Suspend and wait until the worker confirms suspension, tracking the final tick seen.
    manager.notify_system_suspend();
    let mut saw_suspended = false;
    let susp_deadline = Instant::now() + Duration::from_secs(3);
    while !saw_suspended && Instant::now() < susp_deadline {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Tick { snapshot, .. } => {
                    last_ts_before_suspend = Some(snapshot.timestamp_ms);
                }
                PeerUpdate::Status {
                    status: baro_core::hosts::PeerStatus::Reconnecting { last_error },
                    ..
                } if last_error.as_deref() == Some("system suspended") => {
                    saw_suspended = true;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_suspended, "worker did not enter suspended state");
    let cut_ts = last_ts_before_suspend.expect("tick before suspend");

    let overflow_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let win = fetch_backfill_window(std::slice::from_ref(&ep), Some(cut_ts), None, None)
            .expect("probe overflow");
        if matches!(
            win.session_meta.as_ref().map(|m| m.backfill_continuity),
            Some(BackfillContinuity::RingOverflow { last_evicted_ms, .. })
                if last_evicted_ms > cut_ts
        ) {
            break;
        }
        assert!(Instant::now() < overflow_deadline, "ring did not overflow");
        thread::sleep(Duration::from_millis(30));
    }
    manager.notify_system_wake();

    let mut wake_gap = None;
    let d2 = Instant::now() + Duration::from_secs(5);
    while wake_gap.is_none() && Instant::now() < d2 {
        for upd in manager.drain_updates() {
            if let PeerUpdate::StaleGap { gap, .. } = upd {
                wake_gap = Some(gap);
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let gap = wake_gap.expect("short suspend + ring overflow must emit explicit gap");
    assert_eq!(gap.reason, GapReason::SystemSuspendWake);

    drop(manager);
    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn transient_pre_hello_eof_renegotiates_subscribe_session_and_session_meta() {
    let (server, srv_addr, accept_h, _) =
        spawn_tcp_dense_daemon(71, SimScenario::MlDataloader, "eof-box", 8, 0, 5)
            .expect("spawn server");

    // Proxy drops connections #1 (SubscribeSessionCompressed) and #2 (SubscribeSession) before
    // Hello (transient EOF), forwards #3 (one-shot legacy fallback), then after we drop #3
    // forwards #4 with SubscribeSessionCompressed intact.
    let proxy = SwitchableTcpProxy::start_with_initial_drops(srv_addr, 2).expect("start proxy");

    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("eof-box").expect("id"),
            endpoints: vec![proxy.endpoint()],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );

    // Wait for one-shot legacy fallback connection #3 to deliver ticks.
    let mut got_tick = false;
    let d1 = Instant::now() + Duration::from_secs(5);
    while !got_tick && Instant::now() < d1 {
        for upd in manager.drain_updates() {
            if matches!(upd, PeerUpdate::Tick { .. }) {
                got_tick = true;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(got_tick, "fallback connection did not stream ticks");
    assert!(manager.peer_session_info(0).is_none());

    // Drop connection #3 so the worker reconnects on #4 and renegotiates SessionMeta.
    proxy.retarget(srv_addr);

    let d2 = Instant::now() + Duration::from_secs(6);
    while manager.peer_session_info(0).is_none() && Instant::now() < d2 {
        let _ = manager.drain_updates();
        thread::sleep(Duration::from_millis(20));
    }
    let info = manager
        .peer_session_info(0)
        .expect("reconnect after transient pre-Hello EOF must restore SessionMeta");
    assert_eq!(info.instance_id, server.instance_id());
    assert!(info.persistent_daemon);
    assert!(proxy.accepted_count() >= 4);

    drop(manager);
    drop(proxy);
    server.shutdown();
    let _ = accept_h.join();
}

#[test]
fn legacy_window_fallback_uses_bounded_rolling_decode_for_max_frames() {
    let mut base = SimCollector::with_scenario(7, SimScenario::MlDataloader)
        .collect()
        .expect("base snap");
    // 1 MiB os_name across 160 delta frames would exceed the 128 MiB cap if buffered into a Vec
    // before filtering, so succeeding with max_frames=Some(4) proves bounded rolling VecDeque decode.
    base.host.os_name = "x".repeat(1_024 * 1_024);
    let start_ts = base.timestamp_ms;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind legacy rolling");
    let addr = listener.local_addr().expect("addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        let rd = Duration::from_secs(2);
        let deadline = Instant::now() + Duration::from_secs(6);
        while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            let Ok((mut sock, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = sock.set_nonblocking(false);
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(3)));
            match read_frame_bounded::<_, ClientRequest>(&mut sock, rd, None) {
                Ok(Some(ClientRequest::Ping { nonce })) => {
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 1,
                        },
                    );
                    let _ = read_frame_bounded::<_, ClientRequest>(&mut sock, rd, None);
                }
                Ok(Some(ClientRequest::RequestBackfill { .. })) => {
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            host_id: base.host.id.clone(),
                            history_len: 160,
                            history_capacity: 200,
                            tick_ms: 1_000,
                        },
                    );
                    let mut enc = DeltaEncoder::new();
                    let first_wire = enc.encode(&base);
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Backfill {
                            frames: vec![first_wire],
                            done: false,
                        },
                    );
                    let deltas: Vec<StreamFrame> = (1..160_u64)
                        .map(|step| {
                            let mut next = base.clone();
                            next.timestamp_ms = start_ts.saturating_add(step * 1_000);
                            enc.encode(&next)
                        })
                        .collect();
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Backfill {
                            frames: deltas,
                            done: true,
                        },
                    );
                    break;
                }
                _ => {}
            }
        }
    });

    let win = fetch_backfill_window(
        &[tcp_ep(addr)],
        Some(start_ts + 20_000),
        Some(start_ts + 149_000),
        Some(4),
    )
    .expect("bounded rolling legacy window decode must succeed");
    stop.store(true, Ordering::Release);
    let _ = srv.join();

    assert!(win.session_meta.is_none());
    let got_ts: Vec<u64> = win.frames.iter().map(|s| s.timestamp_ms).collect();
    assert_eq!(
        got_ts,
        vec![
            start_ts + 146_000,
            start_ts + 147_000,
            start_ts + 148_000,
            start_ts + 149_000,
        ]
    );
    assert!(
        win.frames
            .iter()
            .all(|s| s.host.os_name.len() == 1_024 * 1_024)
    );
}

#[test]
fn legacy_window_fallback_bounds_decoder_state_for_out_of_window_frames() {
    const CMDLINE_BYTES: usize = 3_500_000;
    // 40 x 3.5 MB of live process metadata exceeds the 128 MiB client budget.
    const FRAMES: u32 = 40;

    let mut base = SimCollector::with_scenario(7, SimScenario::MlDataloader)
        .collect()
        .expect("base snap");
    let start_ts = base.timestamp_ms;
    let template = base.processes.first().cloned().expect("sim process");
    base.processes.clear();
    let cmdline: Arc<str> = "x".repeat(CMDLINE_BYTES).into();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind legacy flood");
    let addr = listener.local_addr().expect("addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv = thread::spawn(move || {
        let rd = Duration::from_secs(2);
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut sock, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = sock.set_nonblocking(false);
            let _ = sock.set_read_timeout(Some(rd));
            let _ = sock.set_write_timeout(Some(rd));
            match read_frame_bounded::<_, ClientRequest>(&mut sock, rd, None) {
                Ok(Some(ClientRequest::Ping { nonce })) => {
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 1,
                        },
                    );
                    let _ = read_frame_bounded::<_, ClientRequest>(&mut sock, rd, None);
                }
                Ok(Some(ClientRequest::RequestBackfill { .. })) => {
                    let _ = write_frame(
                        &mut sock,
                        &ServerMessage::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            host_id: base.host.id.clone(),
                            history_len: 40,
                            history_capacity: 60,
                            tick_ms: 1_000,
                        },
                    );
                    let mut enc = DeltaEncoder::new();
                    let mut next = base.clone();
                    for step in 1..=FRAMES {
                        // Each delta adds one process, so only the decoder's state accumulates.
                        next.timestamp_ms = start_ts + u64::from(step) * 1_000;
                        let mut worker = template.clone();
                        worker.pid = Pid::new(step).expect("pid");
                        worker.cmdline = Arc::clone(&cmdline);
                        next.processes.push(worker);
                        let msg = ServerMessage::Backfill {
                            frames: vec![enc.encode(&next)],
                            done: step == FRAMES,
                        };
                        if write_frame(&mut sock, &msg).is_err() {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    });

    let zero_frames = fetch_backfill_window(&[tcp_ep(addr)], None, None, Some(0));
    let after_window =
        fetch_backfill_window(&[tcp_ep(addr)], Some(start_ts + 3_600_000), None, None);
    let before_window = fetch_backfill_window(&[tcp_ep(addr)], None, Some(start_ts), None);
    stop.store(true, Ordering::Release);
    let _ = srv.join();

    for (case, result) in [
        ("max_frames=0", zero_frames),
        ("from_ms after stream", after_window),
        ("to_ms before stream", before_window),
    ] {
        let err = result.expect_err(case);
        assert!(
            err.to_string().contains("client memory limit"),
            "{case}: {err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn failed_retry_dial_after_pre_hello_eof_does_not_leak_legacy_subscribe() {
    use std::os::unix::net::UnixListener;

    let pid = std::process::id();
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("b_eof_dial_{pid}_{seq}"));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let sock_path = dir.join("barod.sock");

    // Step 1: bind a temporary Unix listener that accepts conn #1, reads SubscribeSession,
    // closes cleanly (pre-Hello EOF -> LegacySubscribeFallback { confirmed: false }), then removes
    // the socket so the immediate legacy retry dial fails with ENOENT.
    let listener = UnixListener::bind(&sock_path).expect("bind temp unix");
    let eof_done = Arc::new(AtomicBool::new(false));
    let eof_done_srv = Arc::clone(&eof_done);
    let sock_for_eof = sock_path.clone();
    let eof_h = thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_frame_bounded::<_, ClientRequest>(&mut s, Duration::from_secs(2), None);
            drop(s);
        }
        drop(listener);
        let _ = std::fs::remove_file(&sock_for_eof);
        eof_done_srv.store(true, Ordering::Release);
    });

    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("dial-fail-box").expect("id"),
            endpoints: vec![Endpoint::Unix(sock_path.clone())],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );

    let d1 = Instant::now() + Duration::from_secs(3);
    while !eof_done.load(Ordering::Acquire) && Instant::now() < d1 {
        let _ = manager.drain_updates();
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        eof_done.load(Ordering::Acquire),
        "did not trigger pre-Hello EOF"
    );
    let _ = eof_h.join();

    // Give the immediate retry dial time to fail against the absent socket and enter backoff.
    thread::sleep(Duration::from_millis(120));

    // Step 2: start the healthy modern DaemonServer on the same socket path. The next reconnect
    // cycle MUST negotiate SubscribeSession (never leaking legacy Subscribe from the failed retry).
    let mut collector = DenseHostCollector::new(73, SimScenario::MlDataloader, "dial-fail-box", 8);
    let preseed = collector.preseed(4);
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(63),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn modern unix daemon");
    let unix_h = server.serve_unix(&sock_path).expect("serve unix");

    let mut saw_first_tick = false;
    let d2 = Instant::now() + Duration::from_secs(5);
    while !saw_first_tick && Instant::now() < d2 {
        for upd in manager.drain_updates() {
            if matches!(upd, PeerUpdate::Tick { .. }) {
                saw_first_tick = true;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_first_tick,
        "did not receive live tick from healthy daemon"
    );
    let info = manager
        .peer_session_info(0)
        .expect("first healthy reconnect after failed retry dial must use SubscribeSession");
    assert_eq!(info.instance_id, server.instance_id());
    assert!(info.persistent_daemon);

    drop(manager);
    server.shutdown();
    let _ = unix_h.join();
    let _ = std::fs::remove_dir_all(&dir);
}

fn read_backfill_exchange(
    addr: SocketAddr,
    req: &ClientRequest,
    expect_session_meta: bool,
    expect_compressed: bool,
) -> Result<(usize, Vec<SystemSnapshot>), Box<dyn std::error::Error>> {
    use baro_core::protocol::decode_backfill_frames;
    use std::io::Read;

    let read_raw_msg =
        |stream: &mut TcpStream| -> Result<(usize, ServerMessage), Box<dyn std::error::Error>> {
            let mut hdr = [0_u8; 4];
            stream.read_exact(&mut hdr)?;
            let len = usize::try_from(u32::from_be_bytes(hdr))?;
            let mut body = vec![0_u8; len];
            stream.read_exact(&mut body)?;
            let msg: ServerMessage = baro_core::protocol::decode_message(&body)?;
            Ok((4 + len, msg))
        };

    let mut sock = TcpStream::connect(addr)?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    write_frame(&mut sock, req)?;
    assert!(matches!(
        read_raw_msg(&mut sock)?.1,
        ServerMessage::Hello { .. }
    ));
    if expect_session_meta {
        assert!(matches!(
            read_raw_msg(&mut sock)?.1,
            ServerMessage::SessionMeta(_)
        ));
    }
    let mut wire_bytes = 0_usize;
    let mut dec = DeltaDecoder::new();
    let mut snaps = Vec::new();
    loop {
        let (n, msg) = read_raw_msg(&mut sock)?;
        wire_bytes += n;
        let (frames, done) = match (expect_compressed, msg) {
            (true, ServerMessage::CompressedBackfill { payload, done }) => {
                (decode_backfill_frames(&payload)?, done)
            }
            (false, ServerMessage::Backfill { frames, done }) => {
                for frame in &frames {
                    assert!(
                        !matches!(frame, StreamFrame::CompressedFull(_)),
                        "uncompressed request must never emit CompressedFull"
                    );
                }
                (frames, done)
            }
            (_, other) => {
                assert!(
                    !expect_compressed && matches!(other, ServerMessage::Backfill { .. }),
                    "unexpected backfill variant (expect_compressed={expect_compressed}): {other:?}"
                );
                break;
            }
        };
        for frame in frames {
            snaps.push(dec.decode(frame)?);
        }
        if done {
            break;
        }
    }
    Ok((wire_bytes, snaps))
}

#[test]
fn compressed_subscribe_and_window_shrink_wire_bytes_while_legacy_stays_uncompressed() {
    let mut collector = DenseHostCollector::new(71, SimScenario::MlDataloader, "wire-comp", 240);
    let mut preseed = Vec::with_capacity(6);
    for _ in 0..6 {
        preseed.push(collector.collect().expect("dense snap"));
    }
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            history_capacity: NonZeroUsize::new(32).expect("cap"),
            tick_ms: 60_000,
            preseed,
            max_backfill_batch_bytes: 512 * 1024,
            max_tcp_clients: NonZeroUsize::new(8).expect("clients"),
            ..DaemonConfig::default()
        },
    )
    .expect("spawn server");
    let (addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");

    let (_, legacy_snaps) = read_backfill_exchange(
        addr,
        &ClientRequest::Subscribe {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
        },
        false,
        false,
    )
    .expect("legacy");
    let (sess_bytes, sess_snaps) = read_backfill_exchange(
        addr,
        &ClientRequest::SubscribeSession {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
            expected_instance_id: None,
        },
        true,
        false,
    )
    .expect("session");
    let (comp_bytes, comp_snaps) = read_backfill_exchange(
        addr,
        &ClientRequest::SubscribeSessionCompressed {
            protocol_version: PROTOCOL_VERSION,
            since_ts_ms: None,
            expected_instance_id: None,
        },
        true,
        true,
    )
    .expect("compressed");
    assert_eq!(comp_snaps, sess_snaps);
    assert_eq!(legacy_snaps.len(), comp_snaps.len());
    assert!(
        comp_bytes * 100 < sess_bytes * 35,
        "expected CompressedBackfill < 35% of uncompressed ({comp_bytes} vs {sess_bytes} B)"
    );

    let (_, win_plain_snaps) = read_backfill_exchange(
        addr,
        &ClientRequest::RequestHistory {
            protocol_version: PROTOCOL_VERSION,
            query: HistoryQuery::Window {
                from_ms: None,
                to_ms: None,
                max_frames: None,
            },
        },
        true,
        false,
    )
    .expect("win plain");
    let (win_comp_bytes, win_comp_snaps) = read_backfill_exchange(
        addr,
        &ClientRequest::RequestHistory {
            protocol_version: PROTOCOL_VERSION,
            query: HistoryQuery::WindowCompressed {
                from_ms: None,
                to_ms: None,
                max_frames: None,
            },
        },
        true,
        true,
    )
    .expect("win compressed");
    assert_eq!(win_comp_snaps, win_plain_snaps);
    assert!(
        win_comp_bytes * 100 < sess_bytes * 35,
        "expected WindowCompressed < 35% of uncompressed ({win_comp_bytes} vs {sess_bytes} B)"
    );

    server.shutdown();
    let _ = accept_h.join();
}

struct Alpha11CompatServer {
    addr: SocketAddr,
    sub_comp_hits: Arc<AtomicUsize>,
    sub_plain_hits: Arc<AtomicUsize>,
    drop_sub: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

fn write_alpha11_compacted_reply(
    stream: &mut std::net::TcpStream,
    host_id: &HostId,
    snap: &SystemSnapshot,
    instance_id: u64,
    omitted_procs: u32,
) {
    use baro_core::protocol::{BackfillContinuity, DaemonSessionMeta};
    let _ = write_frame(
        stream,
        &ServerMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_id: host_id.clone(),
            history_len: 1,
            history_capacity: 8,
            tick_ms: 50,
        },
    );
    let _ = write_frame(
        stream,
        &ServerMessage::SessionMeta(DaemonSessionMeta {
            host_id: host_id.clone(),
            instance_id,
            persistent_daemon: true,
            oldest_ts_ms: Some(snap.timestamp_ms),
            latest_ts_ms: Some(snap.timestamp_ms),
            last_evicted_ts_ms: None,
            backfill_continuity: BackfillContinuity::Contiguous,
        }),
    );
    let _ = write_frame(
        stream,
        &ServerMessage::Backfill {
            frames: vec![StreamFrame::CompactedFull {
                snapshot: Box::new(snap.clone()),
                compacted_omitted_procs: omitted_procs,
            }],
            done: true,
        },
    );
}

struct Alpha11State {
    host_id: HostId,
    snap: SystemSnapshot,
    instance_id: u64,
    omitted_procs: u32,
    sc: Arc<AtomicUsize>,
    sp: Arc<AtomicUsize>,
    ds: Arc<AtomicBool>,
    st: Arc<AtomicBool>,
}

fn handle_alpha11_conn(mut stream: std::net::TcpStream, state: &Alpha11State) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    while !state.st.load(Ordering::Acquire) {
        let Ok(Some(req)) =
            read_frame_bounded::<_, ClientRequest>(&mut stream, Duration::from_secs(2), None)
        else {
            break;
        };
        match req {
            ClientRequest::Ping { nonce } => {
                let _ = write_frame(
                    &mut stream,
                    &ServerMessage::Pong {
                        nonce,
                        server_ts_ms: state.snap.timestamp_ms,
                    },
                );
            }
            // Simulate v0.1.0-alpha.10/alpha.11 closing before Hello on unknown tags.
            ClientRequest::SubscribeSessionCompressed { .. } => {
                let _ = state.sc.fetch_add(1, Ordering::AcqRel);
                break;
            }
            ClientRequest::SubscribeSession { .. } => {
                let hit = state.sp.fetch_add(1, Ordering::AcqRel);
                let mut aged = state.snap.clone();
                aged.host.id = state.host_id.clone();
                write_alpha11_compacted_reply(
                    &mut stream,
                    &state.host_id,
                    &aged,
                    state.instance_id,
                    state.omitted_procs,
                );
                if hit == 0 {
                    while !state.ds.load(Ordering::Acquire) && !state.st.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(10));
                    }
                } else {
                    aged.timestamp_ms = aged.timestamp_ms.saturating_add(50);
                    let _ = write_frame(
                        &mut stream,
                        &ServerMessage::Tick(StreamFrame::CompactedFull {
                            snapshot: Box::new(aged),
                            compacted_omitted_procs: state.omitted_procs,
                        }),
                    );
                    while !state.st.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                break;
            }
            ClientRequest::RequestHistory {
                query: HistoryQuery::Window { .. },
                ..
            } => {
                let mut aged = state.snap.clone();
                aged.host.id = state.host_id.clone();
                write_alpha11_compacted_reply(
                    &mut stream,
                    &state.host_id,
                    &aged,
                    state.instance_id,
                    state.omitted_procs,
                );
                break;
            }
            _ => break,
        }
    }
}

fn spawn_alpha11_compat_server(
    snap: SystemSnapshot,
    instance_id: u64,
    omitted_procs: u32,
) -> Result<Alpha11CompatServer, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let host_id = HostId::new("alpha11-box")?;
    let sub_comp_hits = Arc::new(AtomicUsize::new(0));
    let sub_plain_hits = Arc::new(AtomicUsize::new(0));
    let drop_sub = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let state = Alpha11State {
        host_id,
        snap,
        instance_id,
        omitted_procs,
        sc: Arc::clone(&sub_comp_hits),
        sp: Arc::clone(&sub_plain_hits),
        ds: Arc::clone(&drop_sub),
        st: Arc::clone(&stop),
    };

    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !state.st.load(Ordering::Acquire) && Instant::now() < deadline {
            let Ok((stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            handle_alpha11_conn(stream, &state);
        }
    });
    Ok(Alpha11CompatServer {
        addr,
        sub_comp_hits,
        sub_plain_hits,
        drop_sub,
        stop,
        handle,
    })
}

#[test]
fn released_daemon_rejecting_compressed_tags_preserves_session_meta_and_compaction() {
    let mut sim = SimCollector::new(29);
    let snap = sim.preseed_history(1).remove(0);
    let Alpha11CompatServer {
        addr,
        sub_comp_hits,
        sub_plain_hits,
        drop_sub,
        stop,
        handle: srv_h,
    } = spawn_alpha11_compat_server(snap, 999, 17).expect("spawn alpha11 mock");

    // 1. WindowCompressed -> Window step-down preserves SessionMeta and compacted_omitted_procs.
    let win = fetch_backfill_window(&[tcp_ep(addr)], None, None, None).expect("window fallback");
    let win_meta = win.session_meta.expect("window must keep SessionMeta");
    assert_eq!(win_meta.instance_id, 999);
    assert!(win_meta.persistent_daemon);
    assert_eq!(win.frames.len(), 1);
    assert_eq!(
        win.frames.first().expect("frame").compacted_omitted_procs,
        17
    );

    // 2. SubscribeSessionCompressed -> SubscribeSession preserves SessionMeta & compacted_omitted_procs
    // and caches Session so the subsequent reconnect skips the wasted compressed dial.
    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("alpha11-box").expect("id"),
            endpoints: vec![tcp_ep(addr)],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(100),
            ..ManagerConfig::default()
        },
    );

    let mut saw_omitted = None;
    let d1 = Instant::now() + Duration::from_secs(5);
    while (manager.peer_session_info(0).is_none() || saw_omitted.is_none()) && Instant::now() < d1 {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Backfill { frames, .. } = upd
                && let Some(first) = frames.first()
            {
                saw_omitted = Some(first.compacted_omitted_procs);
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let info = manager
        .peer_session_info(0)
        .expect("SubscribeSession fallback must preserve SessionMeta");
    assert_eq!(info.instance_id, 999);
    assert_eq!(saw_omitted, Some(17));
    assert_eq!(sub_comp_hits.load(Ordering::Acquire), 1);
    assert_eq!(sub_plain_hits.load(Ordering::Acquire), 1);

    // Trigger reconnect #2 and verify SubscribeSession is dialed directly (no second compressed hit).
    drop_sub.store(true, Ordering::Release);
    let d2 = Instant::now() + Duration::from_secs(5);
    while sub_plain_hits.load(Ordering::Acquire) < 2 && Instant::now() < d2 {
        let _ = manager.drain_updates();
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sub_plain_hits.load(Ordering::Acquire), 2);
    assert_eq!(
        sub_comp_hits.load(Ordering::Acquire),
        1,
        "reconnect must reuse cached SubscribeSession mode without re-probing compressed tag"
    );

    drop(manager);
    stop.store(true, Ordering::Release);
    let _ = srv_h.join();
}

#[test]
fn latest_only_backfill_delivers_single_newest_frame_and_streams_live_deltas() {
    let mut collector = DenseHostCollector::new(19, SimScenario::MlDataloader, "latest-box", 12);
    let preseed = collector.preseed(10);
    let expected_latest_preseed_ts = preseed
        .last()
        .expect("preseed must contain frames")
        .timestamp_ms;
    let server = DaemonServer::spawn(
        collector,
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(199),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("spawn server");
    let (srv_addr, accept_h) = server.serve_tcp("127.0.0.1:0").expect("serve tcp");

    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("latest-box").expect("id"),
            endpoints: vec![tcp_ep(srv_addr)],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(50),
            latest_only: true,
            ..ManagerConfig::default()
        },
    );

    let mut backfill_len = None;
    let mut backfill_ts = None;
    let mut live_ticks = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while live_ticks.len() < 2 && Instant::now() < deadline {
        for upd in manager.drain_updates() {
            match upd {
                PeerUpdate::Backfill { frames, .. } => {
                    backfill_len = Some(frames.len());
                    backfill_ts = frames.first().map(|s| s.timestamp_ms);
                }
                PeerUpdate::Tick { snapshot, .. } => {
                    live_ticks.push(snapshot.timestamp_ms);
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        backfill_len,
        Some(1),
        "latest_only must retain 1 backfill frame"
    );
    let bf_ts = backfill_ts.expect("backfill timestamp");
    assert!(
        bf_ts >= expected_latest_preseed_ts,
        "latest_only backfill frame ({bf_ts}) must be at least newest preseed ({expected_latest_preseed_ts})"
    );
    assert!(
        live_ticks.len() >= 2 && live_ticks.iter().all(|&ts| ts > bf_ts),
        "subsequent live delta ticks must advance cleanly past backfill ts ({bf_ts}): {live_ticks:?}"
    );
    assert!(
        live_ticks.windows(2).all(|w| matches!(w, [a, b] if b > a)),
        "live delta ticks must strictly increase: {live_ticks:?}"
    );

    drop(manager);
    drop(server);
    let _ = accept_h.join();
}
