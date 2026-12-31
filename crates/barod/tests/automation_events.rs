#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::net::TcpListener;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use baro_collectors::parsers::parse_environ_session_tag;
use baro_core::automation::{
    AttributionKind, AttributionSource, CallerContext, ErrorCode, EventCursor, QueryRequest,
    QueryStatus, SessionFilter, SourceKind, TimeSelection, session_tag_from_env,
};
use baro_core::collector::{CollectError, Collector};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
use baro_core::protocol::{
    BackfillContinuity, ClientRequest, DaemonSessionInfo, DaemonSessionMeta, HistoryQuery,
    HistoryReply, PROTOCOL_VERSION, ServerMessage, StreamFrame, read_frame_bounded, write_frame,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, ProcessSample, SystemSnapshot};
use barod::automation::{EventOptions, StopReason, TelemetryTarget, execute_query, run_events};
use barod::client::ManagerConfig;
use barod::server::{DaemonConfig, DaemonServer};
use serde_json::Value;

const SCENARIOS: [SimScenario; 3] = [
    SimScenario::MlDataloader,
    SimScenario::AgentsMemory,
    SimScenario::GamingStutter,
];

fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}

fn remote_caller() -> CallerContext {
    CallerContext {
        pid: 1,
        ppid: None,
        session_tag: None,
        telemetry_is_local: false,
    }
}

#[derive(Clone, Default)]
struct SharedWriter {
    buf: Arc<Mutex<Vec<u8>>>,
    closed: Arc<AtomicBool>,
    flush_delay: Option<Duration>,
}

impl SharedWriter {
    fn lines(&self) -> Vec<Value> {
        let buf = self.buf.lock().map_or_else(|_| Vec::new(), |b| b.clone());
        String::from_utf8_lossy(&buf)
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

impl Write for SharedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        self.buf
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?
            .extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(delay) = self.flush_delay {
            thread::sleep(delay);
        }
        Ok(())
    }
}

fn kinds(lines: &[Value]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|l| field(l, "kind").as_str().map(str::to_owned))
        .collect()
}

fn assert_monotonic(lines: &[Value]) {
    let seqs: Vec<u64> = lines
        .iter()
        .filter_map(|l| field(l, "seq").as_u64())
        .collect();
    assert_eq!(seqs.len(), lines.len());
    assert!(
        seqs.iter().zip(seqs.iter().skip(1)).all(|(a, b)| b > a),
        "seq must strictly increase: {seqs:?}"
    );
}

/// Simulated host that can also report extra processes (for `--session self`).
struct TestCollector {
    sim: SimCollector,
    extra: Vec<ProcessSample>,
}

impl Collector for TestCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let mut sample = self.sim.collect()?;
        sample.processes.extend(self.extra.iter().cloned());
        Ok(sample)
    }
}

fn spawn_daemon_scenario(
    scenario: SimScenario,
    skip_ticks: usize,
    extra: Vec<ProcessSample>,
) -> Result<DaemonServer, CollectError> {
    let mut sim = SimCollector::with_scenario(7, scenario);
    let _ = sim.preseed_history(skip_ticks);
    let mut preseed = sim.preseed_history(20);
    for sample in &mut preseed {
        sample.processes.extend(extra.iter().cloned());
    }
    DaemonServer::spawn(
        TestCollector { sim, extra },
        DaemonConfig {
            tick_ms: 50,
            history_capacity: NonZeroUsize::MIN.saturating_add(255),
            preseed,
            ..DaemonConfig::default()
        },
    )
}

fn spawn_daemon(
    skip_ticks: usize,
    extra: Vec<ProcessSample>,
) -> Result<DaemonServer, CollectError> {
    spawn_daemon_scenario(SimScenario::MlDataloader, skip_ticks, extra)
}

fn tcp_target(
    addr: std::net::SocketAddr,
) -> Result<TelemetryTarget, baro_core::automation::AutomationError> {
    TelemetryTarget::resolve(
        Some(&format!("tcp://{addr}")),
        &HostRegistry::default(),
        Endpoint::Unix("/nonexistent".into()),
    )
}

#[test]
fn demo_events_stream_hello_then_snapshots_in_all_three_scenarios() {
    for scenario in SCENARIOS {
        let writer = SharedWriter::default();
        let opts = EventOptions {
            max_events: Some(6),
            demo_interval: Duration::from_millis(2),
            timeout: Some(Duration::from_secs(10)),
            ..EventOptions::default()
        };
        let outcome = run_events(
            &TelemetryTarget::Demo(scenario),
            &opts,
            &remote_caller(),
            writer.clone(),
        )
        .expect("events");
        assert_eq!(outcome.stop, StopReason::MaxEvents);
        assert_eq!(outcome.delivered, 6);
        let lines = writer.lines();
        assert_eq!(lines.len(), 6);
        assert_monotonic(&lines);
        let kinds = kinds(&lines);
        assert_eq!(kinds.first().map(String::as_str), Some("hello"));
        assert!(kinds.iter().skip(1).any(|k| k == "snapshot"));
        for line in &lines {
            assert_eq!(field(line, "schema"), "baro.events.v1");
            assert_eq!(field(line, "host"), scenario.host_name());
        }
        let hello = lines.first().expect("hello");
        assert_eq!(field(field(hello, "data"), "source"), "demo");
        let cursor = field(lines.last().expect("last"), "cursor")
            .as_str()
            .expect("cursor");
        let parsed = EventCursor::parse(cursor).expect("parse");
        assert_eq!(parsed.host, scenario.host_name());
        assert!(parsed.event_idx.is_some());
    }
}

#[test]
fn demo_queries_cover_all_three_scenarios() {
    for scenario in SCENARIOS {
        let report = execute_query(
            &TelemetryTarget::Demo(scenario),
            &QueryRequest {
                time: TimeSelection::Window { secs: 30 },
                session: None,
            },
            &remote_caller(),
        )
        .expect("query");
        assert_eq!(report.status, QueryStatus::Ok);
        assert_eq!(report.source, SourceKind::Demo);
        assert_eq!(report.range.sample_count, 31);
        assert_ne!(report.workloads.len(), 0);
    }
}

#[test]
fn unresolved_session_ends_events_after_hello_without_broadening() {
    let writer = SharedWriter::default();
    let opts = EventOptions {
        session: Some(SessionFilter::Tag(String::from("baro:missing"))),
        demo_interval: Duration::from_millis(2),
        timeout: Some(Duration::from_secs(5)),
        ..EventOptions::default()
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::AgentsMemory),
        &opts,
        &remote_caller(),
        writer.clone(),
    )
    .expect("events");
    assert_eq!(outcome.stop, StopReason::SessionUnresolved);
    let lines = writer.lines();
    assert_eq!(
        lines.len(),
        1,
        "no snapshots may follow an unresolved filter"
    );
    let session = field(field(lines.first().expect("hello"), "data"), "session");
    assert_eq!(field(session, "status"), "unresolved");
    assert_eq!(field(session, "reason"), "no_matching_session");

    let self_writer = SharedWriter::default();
    let self_opts = EventOptions {
        session: Some(SessionFilter::Caller),
        ..opts
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &self_opts,
        &remote_caller(),
        self_writer.clone(),
    )
    .expect("events");
    assert_eq!(outcome.stop, StopReason::SessionUnresolved);
    let lines = self_writer.lines();
    let session = field(field(lines.first().expect("hello"), "data"), "session");
    assert_eq!(field(session, "reason"), "caller_not_on_host");
}

#[test]
fn slow_reader_drops_oldest_events_with_explicit_notice() {
    let writer = SharedWriter {
        flush_delay: Some(Duration::from_millis(25)),
        ..SharedWriter::default()
    };
    let opts = EventOptions {
        max_buffer: NonZeroUsize::new(4).expect("cap"),
        max_events: Some(20),
        demo_interval: Duration::from_millis(1),
        timeout: Some(Duration::from_secs(5)),
        ..EventOptions::default()
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::GamingStutter),
        &opts,
        &remote_caller(),
        writer.clone(),
    )
    .expect("events");
    assert_eq!(outcome.stop, StopReason::MaxEvents);
    assert!(
        outcome.dropped > 0,
        "a 25ms reader must fall behind a 1ms producer"
    );
    let lines = writer.lines();
    assert_eq!(lines.len(), 20);
    assert_monotonic(&lines);
    let dropped: Vec<&Value> = lines
        .iter()
        .filter(|l| field(l, "kind") == "dropped")
        .collect();
    assert_ne!(dropped.len(), 0);
    let notice = field(dropped.first().expect("notice"), "data");
    assert_eq!(field(notice, "reason"), "slow_reader");
    assert!(field(notice, "count").as_u64().is_some_and(|n| n > 0));
}

#[test]
fn incremental_replay_streams_small_buffer_without_premature_drops() {
    // Fast reader with expired cursor and max_buffer=2 must stream incrementally without
    // pre-stuffing the queue and dropping everything before consumption begins.
    let writer = SharedWriter::default();
    let opts = EventOptions {
        cursor: Some(EventCursor {
            host: String::from("mbp-m4"),
            sample_ms: 1,
            event_idx: None,
        }),
        max_buffer: NonZeroUsize::new(2).expect("cap"),
        max_events: Some(12),
        demo_interval: Duration::from_millis(50),
        timeout: Some(Duration::from_secs(5)),
        ..EventOptions::default()
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::AgentsMemory),
        &opts,
        &remote_caller(),
        writer.clone(),
    )
    .expect("events");
    assert_eq!(outcome.stop, StopReason::MaxEvents);
    assert_eq!(
        outcome.dropped, 0,
        "fast reader must not drop during replay"
    );
    let lines = writer.lines();
    assert_eq!(lines.len(), 12);
    assert_monotonic(&lines);
    assert_eq!(field(lines.first().expect("hello"), "kind"), "hello");
    assert_eq!(field(lines.get(1).expect("gap"), "kind"), "gap");
    assert_eq!(
        field(field(lines.get(1).expect("gap"), "data"), "cause"),
        "cursor_expired"
    );
    assert_eq!(field(lines.get(2).expect("snap"), "kind"), "snapshot");

    // A genuinely slow reader during replay STILL overflows cleanly and preserves initial cursor.
    let slow_writer = SharedWriter {
        flush_delay: Some(Duration::from_millis(20)),
        ..SharedWriter::default()
    };
    let slow_opts = EventOptions {
        cursor: Some(EventCursor {
            host: String::from("linux-ml"),
            sample_ms: 1_765_320_090_000,
            event_idx: None,
        }),
        max_buffer: NonZeroUsize::new(2).expect("cap"),
        max_events: Some(6),
        demo_interval: Duration::from_millis(50),
        timeout: Some(Duration::from_secs(5)),
        ..EventOptions::default()
    };
    let slow_outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &slow_opts,
        &remote_caller(),
        slow_writer.clone(),
    )
    .expect("slow replay");
    assert!(slow_outcome.dropped > 0);
    let slow_lines = slow_writer.lines();
    assert!(slow_lines.iter().any(|l| {
        field(l, "kind") == "dropped" && field(field(l, "data"), "replay_cursor").as_str().is_some()
    }));

    // --max-events 1 exits immediately after hello without starting a producer.
    let hello_only = SharedWriter::default();
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &EventOptions {
            max_events: Some(1),
            ..EventOptions::default()
        },
        &remote_caller(),
        hello_only.clone(),
    )
    .expect("hello only");
    assert_eq!(outcome.stop, StopReason::MaxEvents);
    assert_eq!(outcome.delivered, 1);
    assert_eq!(hello_only.lines().len(), 1);
}

#[test]
fn short_timeout_cancels_promptly_even_with_long_demo_interval() {
    // Default demo_interval is 250ms; a 10ms timeout must cancel promptly near 10ms rather than
    // waiting out the 250ms sleep.
    let started = Instant::now();
    let writer = SharedWriter::default();
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &EventOptions {
            timeout: Some(Duration::from_millis(10)),
            ..EventOptions::default()
        },
        &remote_caller(),
        writer.clone(),
    )
    .expect("timeout events");
    let elapsed = started.elapsed();
    assert_eq!(outcome.stop, StopReason::Timeout);
    assert!(
        elapsed < Duration::from_millis(120),
        "10ms timeout took {elapsed:?} (should not block on 250ms demo_interval)"
    );
}

#[test]
fn inactive_and_unknown_hosts_are_refused_before_connecting() {
    let label = HostId::new("lab").expect("id");
    let mut registry = HostRegistry {
        hosts: vec![HostEntry {
            label,
            endpoints: vec![Endpoint::parse("tcp://192.0.2.1:7878").expect("ep")],
            icon: None,
        }],
        ..HostRegistry::default()
    };
    registry.mark_inactive("lab");
    let local = Endpoint::Unix("/nonexistent".into());
    let err =
        TelemetryTarget::resolve(Some("lab"), &registry, local.clone()).expect_err("inactive host");
    assert_eq!(err.code, ErrorCode::HostInactive);
    assert_eq!(err.exit_code(), 4);
    let err =
        TelemetryTarget::resolve(Some("nope"), &registry, local.clone()).expect_err("unknown host");
    assert_eq!(err.code, ErrorCode::UnknownHost);
    let local_target = TelemetryTarget::resolve(None, &registry, local.clone()).expect("local");
    assert!(local_target.is_local());
    let unix = TelemetryTarget::resolve(Some("unix:///tmp/x.sock"), &registry, local.clone())
        .expect("unix uri");
    assert_eq!(unix.source(), SourceKind::LocalDaemon);
    let tcp = TelemetryTarget::resolve(Some("tcp://127.0.0.1:1"), &registry, local).expect("tcp");
    assert_eq!(tcp.source(), SourceKind::RemoteDaemon);
    assert!(!tcp.is_local());
}

#[test]
fn unreachable_daemon_is_an_error_not_a_fallback() {
    let target = tcp_target("127.0.0.1:9".parse().expect("addr")).expect("tcp target");
    let err = execute_query(
        &target,
        &QueryRequest {
            time: TimeSelection::Retained,
            session: None,
        },
        &remote_caller(),
    )
    .expect_err("unreachable");
    assert_eq!(err.code, ErrorCode::TransportUnavailable);
}

#[test]
fn live_daemon_query_includes_standalone_workloads() {
    let server = spawn_daemon(0, Vec::new()).expect("daemon");
    let (addr, _handle) = server.serve_tcp("127.0.0.1:0").expect("serve");
    let report = execute_query(
        &tcp_target(addr).expect("tcp target"),
        &QueryRequest {
            time: TimeSelection::Retained,
            session: None,
        },
        &remote_caller(),
    )
    .expect("query");
    server.shutdown();
    assert_eq!(report.status, QueryStatus::Ok);
    assert_eq!(report.source, SourceKind::RemoteDaemon);
    assert_eq!(report.host, "linux-ml");
    assert!(report.workloads.iter().any(|w| {
        w.session_tag.is_none()
            && w.attribution.kind == AttributionKind::Unknown
            && w.attribution.source == AttributionSource::EnvironmentUnverified
    }));
}

fn serve_history_recorder(
    listener: TcpListener,
    samples: Vec<SystemSnapshot>,
    recorded: Arc<Mutex<Vec<HistoryQuery>>>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let oldest = samples.first().map(|s| s.timestamp_ms);
    let latest = samples.last().map(|s| s.timestamp_ms);
    thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut stream, Duration::from_secs(2), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 0,
                            },
                        );
                    }
                    ClientRequest::RequestHistory { query, .. } => {
                        if let Ok(mut guard) = recorded.lock() {
                            guard.push(query.clone());
                        }
                        respond_recorded_history(&mut stream, &samples, oldest, latest, &query);
                    }
                    _ => break,
                }
            }
        }
    })
}

fn respond_recorded_history(
    stream: &mut std::net::TcpStream,
    samples: &[SystemSnapshot],
    oldest: Option<u64>,
    latest: Option<u64>,
    query: &HistoryQuery,
) {
    let host_id = HostId::new("linux-ml").unwrap_or_else(|_| HostId::localhost());
    match *query {
        HistoryQuery::SessionInfo => {
            let info = DaemonSessionInfo {
                host_id,
                instance_id: 99,
                persistent_daemon: true,
                tick_ms: 1_000,
                history_len: samples.len(),
                history_capacity: 900,
                oldest_ts_ms: oldest,
                latest_ts_ms: latest,
                last_evicted_ts_ms: None,
            };
            let _ = write_frame(
                stream,
                &ServerMessage::History(HistoryReply::SessionInfo(info)),
            );
        }
        HistoryQuery::Window {
            from_ms,
            to_ms,
            max_frames,
        }
        | HistoryQuery::WindowCompressed {
            from_ms,
            to_ms,
            max_frames,
        } => {
            let _ = write_frame(
                stream,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: host_id.clone(),
                    history_len: samples.len(),
                    history_capacity: 900,
                    tick_ms: 1_000,
                },
            );
            let _ = write_frame(
                stream,
                &ServerMessage::SessionMeta(DaemonSessionMeta {
                    host_id,
                    instance_id: 99,
                    persistent_daemon: true,
                    oldest_ts_ms: oldest,
                    latest_ts_ms: latest,
                    last_evicted_ts_ms: None,
                    backfill_continuity: BackfillContinuity::Contiguous,
                }),
            );
            let selected: Vec<StreamFrame> = samples
                .iter()
                .filter(|s| {
                    from_ms.is_none_or(|f| s.timestamp_ms >= f)
                        && to_ms.is_none_or(|t| s.timestamp_ms <= t)
                })
                .take(max_frames.unwrap_or(usize::MAX))
                .cloned()
                .map(|s| StreamFrame::Full(Box::new(s)))
                .collect();
            let _ = write_frame(
                stream,
                &ServerMessage::Backfill {
                    frames: selected,
                    done: true,
                },
            );
        }
        _ => {}
    }
}

#[test]
fn bounded_query_sends_session_info_and_bounded_window_rpc() {
    let samples = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(120);
    let oldest = samples.first().expect("first").timestamp_ms;
    let latest = samples.last().expect("last").timestamp_ms;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let recorded: Arc<Mutex<Vec<HistoryQuery>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let handle =
        serve_history_recorder(listener, samples, Arc::clone(&recorded), Arc::clone(&stop));

    let target = tcp_target(addr).expect("target");
    let report = execute_query(
        &target,
        &QueryRequest {
            time: TimeSelection::Window { secs: 10 },
            session: None,
        },
        &remote_caller(),
    )
    .expect("bounded window query");
    assert_eq!(report.range.sample_count, 11);
    assert_eq!(report.range.retained_first_ms, oldest);
    assert_eq!(report.range.retained_last_ms, latest);

    // Out-of-range Between query should short-circuit after SessionInfo without sending Window.
    let empty_report = execute_query(
        &target,
        &QueryRequest {
            time: TimeSelection::Between {
                from_ms: 1,
                to_ms: 2,
            },
            session: None,
        },
        &remote_caller(),
    )
    .expect("empty query");
    assert_eq!(empty_report.status, QueryStatus::Empty);

    stop.store(true, Ordering::Release);
    let _ = handle.join();

    let queries = recorded.lock().expect("lock").clone();
    assert!(
        queries
            .iter()
            .any(|q| matches!(q, HistoryQuery::SessionInfo)),
        "expected SessionInfo RPC: {queries:?}"
    );
    let windows: Vec<&HistoryQuery> = queries
        .iter()
        .filter(|q| {
            matches!(
                q,
                HistoryQuery::Window { .. } | HistoryQuery::WindowCompressed { .. }
            )
        })
        .collect();
    assert_eq!(windows.len(), 1, "only in-range query should issue Window");
    let Some(
        HistoryQuery::Window {
            from_ms,
            to_ms,
            max_frames,
        }
        | HistoryQuery::WindowCompressed {
            from_ms,
            to_ms,
            max_frames,
        },
    ) = windows.first().copied()
    else {
        return;
    };
    assert_eq!(*from_ms, Some(latest - 10_000));
    assert_eq!(*to_ms, Some(latest));
    assert!(
        max_frames.is_some_and(|n| n >= 11),
        "expected non-truncating max_frames, got {max_frames:?}"
    );
}

#[test]
fn bounded_window_query_does_not_truncate_samples_when_tick_ms_is_large() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(120);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 60_000,
            history_capacity: NonZeroUsize::MIN.saturating_add(255),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("daemon");
    let (addr, _handle) = server.serve_tcp("127.0.0.1:0").expect("serve");
    let report = execute_query(
        &tcp_target(addr).expect("target"),
        &QueryRequest {
            time: TimeSelection::Window { secs: 30 },
            session: None,
        },
        &remote_caller(),
    )
    .expect("query");
    server.shutdown();
    assert_eq!(
        report.range.sample_count, 31,
        "large configured tick_ms must never truncate retained samples in a 30s window"
    );
}

#[test]
fn cursor_replay_restores_predecessor_when_tick_ms_is_smaller_than_sample_gap() {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(120);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 250,
            history_capacity: NonZeroUsize::MIN.saturating_add(255),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .expect("daemon");
    let (addr, _handle) = server.serve_tcp("127.0.0.1:0").expect("serve");
    let writer = SharedWriter::default();
    let outcome = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            cursor: Some(EventCursor::parse("v1:1765320078000.0:linux-ml").expect("cursor")),
            max_events: Some(4),
            timeout: Some(Duration::from_secs(5)),
            ..EventOptions::default()
        },
        &remote_caller(),
        writer.clone(),
    )
    .expect("events");
    server.shutdown();
    assert_eq!(outcome.stop, StopReason::MaxEvents);
    let lines = writer.lines();
    let second = lines.get(1).expect("event after hello");
    assert_eq!(
        field(second, "kind"),
        "pressure_change",
        "true predecessor at 1765320077000 must be restored even with tick_ms=250: {lines:?}"
    );
    assert_eq!(field(second, "timestamp_ms"), 1_765_320_078_000_u64);
}

#[test]
fn initial_host_mismatch_between_session_info_and_backfill_fails_before_hello() {
    let ml_snaps = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(5);
    let wrong_snap = SimCollector::with_scenario(11, SimScenario::AgentsMemory)
        .preseed_history(5)
        .pop()
        .expect("wrong snap");
    let oldest = ml_snaps.first().expect("first").timestamp_ms;
    let latest = ml_snaps.last().expect("last").timestamp_ms;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut stream, Duration::from_secs(2), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 0,
                            },
                        );
                    }
                    ClientRequest::RequestHistory {
                        query: HistoryQuery::SessionInfo,
                        ..
                    } => {
                        let info = DaemonSessionInfo {
                            host_id: HostId::new("linux-ml")
                                .unwrap_or_else(|_| HostId::localhost()),
                            instance_id: 1,
                            persistent_daemon: true,
                            tick_ms: 1_000,
                            history_len: 5,
                            history_capacity: 64,
                            oldest_ts_ms: Some(oldest),
                            latest_ts_ms: Some(latest),
                            last_evicted_ts_ms: None,
                        };
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::History(HistoryReply::SessionInfo(info)),
                        );
                    }
                    ClientRequest::RequestLatest { .. } => {
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                host_id: HostId::new("mbp-m4")
                                    .unwrap_or_else(|_| HostId::localhost()),
                                history_len: 5,
                                history_capacity: 64,
                                tick_ms: 1_000,
                            },
                        );
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Backfill {
                                frames: vec![StreamFrame::Full(Box::new(wrong_snap.clone()))],
                                done: true,
                            },
                        );
                    }
                    _ => break,
                }
            }
        }
    });

    let writer = SharedWriter::default();
    let err = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            max_events: Some(1),
            timeout: Some(Duration::from_secs(5)),
            ..EventOptions::default()
        },
        &remote_caller(),
        writer.clone(),
    )
    .expect_err("initial host mismatch must fail before hello");
    stop.store(true, Ordering::Release);
    let _ = handle.join();
    assert_eq!(err.code, ErrorCode::HostMismatch);
    assert_eq!(
        writer.lines().len(),
        0,
        "no hello or event may be written on initial host mismatch"
    );
}

struct BlockingWriter {
    release: Arc<AtomicBool>,
}

impl Write for BlockingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        while !self.release.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn stalled_writer_and_stalled_daemon_socket_honor_timeout() {
    // 1. A paused/stalled stdout writer must not block past --timeout-ms 15 and must fail with
    //    an explicit error (never exit 0 with truncated/unterminated NDJSON).
    let release = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let err = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &EventOptions {
            timeout: Some(Duration::from_millis(15)),
            ..EventOptions::default()
        },
        &remote_caller(),
        BlockingWriter {
            release: Arc::clone(&release),
        },
    )
    .expect_err("stalled writer must return output timeout error");
    let elapsed = started.elapsed();
    release.store(true, Ordering::Release);
    assert_eq!(err.code, ErrorCode::Io);
    assert!(
        elapsed < Duration::from_millis(150),
        "stalled writer exceeded 15ms timeout: {elapsed:?}"
    );

    // 2. A stalled daemon TCP socket that accepts and sends nothing must abort at --timeout-ms 25.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let silent = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let mut held = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            if let Ok((s, _)) = listener.accept() {
                held.push(s);
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    let started = Instant::now();
    let err = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            timeout: Some(Duration::from_millis(25)),
            ..EventOptions::default()
        },
        &remote_caller(),
        SharedWriter::default(),
    )
    .expect_err("stalled daemon must time out");
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Release);
    let _ = silent.join();
    assert_eq!(err.code, ErrorCode::TransportUnavailable);
    assert!(
        elapsed < Duration::from_millis(250),
        "stalled daemon socket exceeded 25ms timeout: {elapsed:?}"
    );
}

fn serve_revoking_primary(
    listener: TcpListener,
    oldest: u64,
    latest: u64,
    latest_snap: SystemSnapshot,
    subscribe_attempts: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut stream, Duration::from_secs(2), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 0,
                            },
                        );
                    }
                    ClientRequest::RequestHistory {
                        query: HistoryQuery::SessionInfo,
                        ..
                    } => {
                        let info = DaemonSessionInfo {
                            host_id: HostId::new("linux-ml")
                                .unwrap_or_else(|_| HostId::localhost()),
                            instance_id: 1,
                            persistent_daemon: true,
                            tick_ms: 1_000,
                            history_len: 5,
                            history_capacity: 64,
                            oldest_ts_ms: Some(oldest),
                            latest_ts_ms: Some(latest),
                            last_evicted_ts_ms: None,
                        };
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::History(HistoryReply::SessionInfo(info)),
                        );
                    }
                    ClientRequest::RequestLatest { .. } => {
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                host_id: HostId::new("linux-ml")
                                    .unwrap_or_else(|_| HostId::localhost()),
                                history_len: 5,
                                history_capacity: 64,
                                tick_ms: 1_000,
                            },
                        );
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Backfill {
                                frames: vec![StreamFrame::Full(Box::new(latest_snap.clone()))],
                                done: true,
                            },
                        );
                    }
                    ClientRequest::SubscribeSession { .. }
                    | ClientRequest::SubscribeSessionCompressed { .. }
                    | ClientRequest::Subscribe { .. } => {
                        let _ = subscribe_attempts.fetch_add(1, Ordering::AcqRel);
                        let _ = write_frame(
                            &mut stream,
                            &ServerMessage::Error {
                                message: String::from("permission_denied: peer_revoked"),
                            },
                        );
                        break;
                    }
                    _ => break,
                }
            }
        }
    })
}

#[test]
fn revoked_access_after_initial_read_stops_without_retry_or_failover() {
    let samples = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(5);
    let oldest = samples.first().expect("first").timestamp_ms;
    let latest = samples.last().expect("last").timestamp_ms;
    let latest_snap = samples.last().expect("last").clone();

    let ep1_listener = TcpListener::bind("127.0.0.1:0").expect("bind ep1");
    let ep1_addr = ep1_listener.local_addr().expect("ep1 addr");
    let ep1_subscribe_attempts = Arc::new(AtomicUsize::new(0));
    let ep2_listener = TcpListener::bind("127.0.0.1:0").expect("bind ep2");
    let ep2_addr = ep2_listener.local_addr().expect("ep2 addr");
    let ep2_conns = Arc::new(AtomicUsize::new(0));
    let ep2_conns_srv = Arc::clone(&ep2_conns);

    let stop = Arc::new(AtomicBool::new(false));
    let h1 = serve_revoking_primary(
        ep1_listener,
        oldest,
        latest,
        latest_snap,
        Arc::clone(&ep1_subscribe_attempts),
        Arc::clone(&stop),
    );
    let stop2 = Arc::clone(&stop);
    let h2 = thread::spawn(move || {
        let _ = ep2_listener.set_nonblocking(true);
        while !stop2.load(Ordering::Acquire) {
            if ep2_listener.accept().is_ok() {
                let _ = ep2_conns_srv.fetch_add(1, Ordering::AcqRel);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let target = TelemetryTarget::Daemon {
        label: HostId::new("lab").expect("id"),
        endpoints: vec![
            Endpoint::parse(&format!("tcp://{ep1_addr}")).expect("ep1"),
            Endpoint::parse(&format!("tcp://{ep2_addr}")).expect("ep2"),
        ],
        source: SourceKind::RemoteDaemon,
    };
    let writer = SharedWriter::default();
    let err = run_events(
        &target,
        &EventOptions {
            timeout: Some(Duration::from_secs(5)),
            ..EventOptions::default()
        },
        &remote_caller(),
        writer.clone(),
    )
    .expect_err("revoked live stream must terminate with PermissionDenied");

    stop.store(true, Ordering::Release);
    let _ = h1.join();
    let _ = h2.join();

    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert_eq!(err.exit_code(), 4);
    assert_eq!(
        ep1_subscribe_attempts.load(Ordering::Acquire),
        1,
        "revoked live stream must not retry SubscribeSession"
    );
    assert_eq!(
        ep2_conns.load(Ordering::Acquire),
        0,
        "revoked live stream must never fail over to secondary endpoint"
    );
}

#[test]
fn live_daemon_restart_switching_host_id_fails_closed() {
    let first = spawn_daemon_scenario(SimScenario::MlDataloader, 0, Vec::new()).expect("first");
    let (addr, handle) = first.serve_tcp("127.0.0.1:0").expect("serve");
    let target = tcp_target(addr).expect("target");
    let writer = SharedWriter::default();
    let stream_writer = writer.clone();
    let opts = EventOptions {
        timeout: Some(Duration::from_secs(15)),
        heartbeat: Duration::from_millis(200),
        manager: ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(100),
            ..ManagerConfig::default()
        },
        ..EventOptions::default()
    };
    let runner = thread::spawn(move || run_events(&target, &opts, &remote_caller(), stream_writer));

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if kinds(&writer.lines())
            .iter()
            .filter(|k| *k == "snapshot")
            .count()
            >= 2
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    first.shutdown();
    let _ = handle.join();

    // Restart on the same port as a DIFFERENT host (`mbp-m4` instead of `linux-ml`).
    let imposter = spawn_daemon_scenario(SimScenario::AgentsMemory, 400, Vec::new()).expect("s2");
    let (_addr2, _h2) = imposter.serve_tcp(&addr.to_string()).expect("rebind");

    let err = runner
        .join()
        .expect("join")
        .expect_err("replacement host must trigger HostMismatch");
    imposter.shutdown();

    assert_eq!(err.code, ErrorCode::HostMismatch);
    // No event may have labelled the replacement machine's workloads under linux-ml.
    for line in writer.lines() {
        if field(&line, "kind") == "snapshot" {
            let workloads = field(field(&line, "data"), "workloads")
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                !workloads
                    .iter()
                    .any(|w| field(w, "session_tag") == "agents/web"),
                "replacement host mbp-m4 workload leaked into linux-ml stream"
            );
        }
    }
}

#[test]
fn cursor_for_another_host_is_rejected() {
    let opts = EventOptions {
        cursor: Some(EventCursor {
            host: String::from("mbp-m4"),
            sample_ms: 1,
            event_idx: None,
        }),
        ..EventOptions::default()
    };
    let err = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &opts,
        &remote_caller(),
        SharedWriter::default(),
    )
    .expect_err("mismatch");
    assert_eq!(err.code, ErrorCode::CursorHostMismatch);
}

#[test]
fn live_daemon_restart_surfaces_reconnect_gap_and_reader_close_stops_cleanly() {
    let first = spawn_daemon(0, Vec::new()).expect("daemon");
    let (addr, handle) = first.serve_tcp("127.0.0.1:0").expect("serve");
    let target = tcp_target(addr).expect("tcp target");
    let writer = SharedWriter::default();
    let closed = Arc::clone(&writer.closed);
    let stream_writer = writer.clone();
    let opts = EventOptions {
        timeout: Some(Duration::from_secs(30)),
        heartbeat: Duration::from_millis(200),
        manager: ManagerConfig {
            handshake_timeout: Duration::from_secs(2),
            stream_read_timeout: Duration::from_millis(100),
            ..ManagerConfig::default()
        },
        ..EventOptions::default()
    };
    let runner = thread::spawn(move || run_events(&target, &opts, &remote_caller(), stream_writer));

    let wait_for = |pred: &dyn Fn(&[Value]) -> bool, secs: u64| {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if pred(&writer.lines()) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    };
    assert!(
        wait_for(
            &|l| kinds(l).iter().filter(|k| *k == "snapshot").count() >= 3,
            10
        ),
        "live snapshots before restart: {:?}",
        kinds(&writer.lines())
    );

    first.shutdown();
    let _ = handle.join();
    let second = spawn_daemon(400, Vec::new()).expect("daemon");
    let (_addr2, _handle2) = second
        .serve_tcp(&addr.to_string())
        .expect("rebind same port");

    assert!(
        wait_for(&|l| kinds(l).iter().any(|k| k == "gap"), 20),
        "expected an explicit gap after the daemon restarted: {:?}",
        kinds(&writer.lines())
    );
    let lines = writer.lines();
    let gap = lines
        .iter()
        .find(|l| field(l, "kind") == "gap")
        .expect("gap line");
    let data = field(gap, "data");
    assert!(
        field(data, "duration_ms")
            .as_u64()
            .is_some_and(|d| d > 3_000)
    );
    assert!(wait_for(
        &|l| {
            let gap_seq = l
                .iter()
                .find(|x| field(x, "kind") == "gap")
                .and_then(|x| field(x, "seq").as_u64());
            l.iter()
                .any(|x| field(x, "kind") == "snapshot" && field(x, "seq").as_u64() > gap_seq)
        },
        10
    ));

    closed.store(true, Ordering::Release);
    let outcome = runner.join().expect("join").expect("events");
    assert_eq!(outcome.stop, StopReason::ReaderClosed);
    assert_monotonic(&writer.lines());
    second.shutdown();
}

#[test]
fn caller_env_matches_the_collector_parser() {
    let cases: [&[(&str, &str)]; 5] = [
        &[("BARO_WORKLOAD", "ml"), ("TMUX_PANE", "%1")],
        &[("TMUX_PANE", "%3"), ("REX_BLOCK", "b")],
        &[("ZELLIJ_SESSION_NAME", "dev"), ("ZELLIJ_PANE_ID", "7")],
        &[("ZELLIJ_PANE_ID", "7")],
        &[("HOME", "/root")],
    ];
    for case in cases {
        let environ: Vec<u8> = case
            .iter()
            .flat_map(|(k, v)| format!("{k}={v}\0").into_bytes())
            .collect();
        let from_env = session_tag_from_env(|key| {
            case.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        });
        assert_eq!(from_env, parse_environ_session_tag(&environ), "{case:?}");
    }
}

#[cfg(unix)]
#[test]
fn session_self_resolves_against_the_local_daemon_and_rejects_unverified_caller() {
    use baro_core::automation::{Confidence, MatchRule, ResolutionStatus, UnresolvedReason};
    use baro_core::types::{Bytes, NonNegF32, Pid};

    let pid = std::process::id();
    let me = ProcessSample {
        pid: Pid::new(pid).expect("pid"),
        ppid: 1,
        name: Arc::from("a44-agent"),
        cmdline: Arc::from("a44-agent"),
        cwd: Some(Arc::from("/srv/a44")),
        session_tag: Some(Arc::from("baro:a44-self")),
        cpu_pct: NonNegF32::new(5.0),
        rss: Bytes(1 << 20),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    };
    let server = spawn_daemon(0, vec![me]).expect("daemon");
    let dir = std::env::temp_dir().join(format!("baro-a44-self-{pid}"));
    std::fs::create_dir_all(&dir).expect("dir");
    let socket = dir.join("barod.sock");
    let _ = std::fs::remove_file(&socket);
    let _handle = server.serve_unix(&socket).expect("serve unix");
    let target = TelemetryTarget::resolve(
        Some(&format!("unix://{}", socket.display())),
        &HostRegistry::default(),
        Endpoint::Unix("/nonexistent".into()),
    )
    .expect("unix target");
    assert!(target.is_local());
    let caller = CallerContext {
        pid,
        ppid: None,
        session_tag: Some(String::from("baro:a44-self")),
        telemetry_is_local: target.is_local(),
    };
    let request = QueryRequest {
        time: TimeSelection::Retained,
        session: Some(SessionFilter::Caller),
    };
    let report = execute_query(&target, &request, &caller).expect("query");
    let session = report.session.as_ref().expect("session");
    assert_eq!(session.status, ResolutionStatus::Resolved);
    assert_eq!(session.matched_by, Some(MatchRule::CallerEnvironment));
    assert_eq!(session.confidence, Some(Confidence::High));
    assert!(
        session
            .caller
            .as_ref()
            .is_some_and(|c| c.observed_in_latest_sample)
    );
    assert!(
        report
            .workloads
            .iter()
            .all(|w| w.session_tag.as_deref() == Some("baro:a44-self"))
    );
    assert_eq!(report.workloads.len(), 1);

    // An unrelated PID carrying the same tag must NOT claim this run.
    let unverified = CallerContext {
        pid: pid.saturating_add(99_999),
        ppid: None,
        session_tag: Some(String::from("baro:a44-self")),
        telemetry_is_local: target.is_local(),
    };
    let report = execute_query(&target, &request, &unverified).expect("query");
    assert_eq!(report.status, QueryStatus::Unresolved);
    assert_eq!(report.workloads.len(), 0);
    assert_eq!(
        report.session.and_then(|s| s.reason),
        Some(UnresolvedReason::CallerLifetimeUnverified)
    );

    let standalone_caller = CallerContext {
        session_tag: None,
        ..caller
    };
    let report = execute_query(&target, &request, &standalone_caller).expect("query");
    assert_eq!(report.status, QueryStatus::Unresolved);
    assert_eq!(report.workloads.len(), 0);
    assert_eq!(
        report.session.and_then(|s| s.reason),
        Some(UnresolvedReason::CallerHasNoSession)
    );
    server.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

fn spawn_mock_rpc_server<F>(
    handler: F,
) -> io::Result<(
    std::net::SocketAddr,
    Arc<AtomicBool>,
    thread::JoinHandle<()>,
)>
where
    F: Fn(ClientRequest, &mut std::net::TcpStream) -> bool + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut stream, Duration::from_secs(2), None)
            {
                if let ClientRequest::Ping { nonce } = req {
                    let _ = write_frame(
                        &mut stream,
                        &ServerMessage::Pong {
                            nonce,
                            server_ts_ms: 0,
                        },
                    );
                    continue;
                }
                if !handler(req, &mut stream) {
                    break;
                }
            }
        }
    });
    Ok((addr, stop, handle))
}

#[test]
fn interrupted_backfill_eof_before_done_fails_query_and_events() {
    let samples = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(6);
    let oldest = samples.first().expect("first").timestamp_ms;
    let latest = samples.last().expect("last").timestamp_ms;
    let host_id = samples.first().expect("first").host.id.clone();

    let (addr, stop, srv) = spawn_mock_rpc_server(move |req, stream| match req {
        ClientRequest::RequestHistory {
            query: HistoryQuery::SessionInfo,
            ..
        } => {
            let info = DaemonSessionInfo {
                host_id: host_id.clone(),
                instance_id: 1,
                persistent_daemon: true,
                tick_ms: 1_000,
                history_len: samples.len(),
                history_capacity: 64,
                oldest_ts_ms: Some(oldest),
                latest_ts_ms: Some(latest),
                last_evicted_ts_ms: None,
            };
            let _ = write_frame(
                stream,
                &ServerMessage::History(HistoryReply::SessionInfo(info)),
            );
            true
        }
        ClientRequest::RequestHistory {
            query: HistoryQuery::Window { .. } | HistoryQuery::WindowCompressed { .. },
            ..
        }
        | ClientRequest::RequestLatest { .. } => {
            let _ = write_frame(
                stream,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: host_id.clone(),
                    history_len: samples.len(),
                    history_capacity: 64,
                    tick_ms: 1_000,
                },
            );
            let _ = write_frame(
                stream,
                &ServerMessage::Backfill {
                    frames: vec![StreamFrame::Full(Box::new(
                        samples.first().expect("s0").clone(),
                    ))],
                    done: false,
                },
            );
            false
        }
        _ => false,
    })
    .expect("mock server");

    let target = tcp_target(addr).expect("target");
    let q_req = QueryRequest {
        time: TimeSelection::Retained,
        session: None,
    };
    let q_err = execute_query(&target, &q_req, &remote_caller())
        .expect_err("truncated backfill must fail query");
    assert_eq!(q_err.code, ErrorCode::TransportUnavailable);
    let e_err = run_events(
        &target,
        &EventOptions {
            max_events: Some(2),
            timeout: Some(Duration::from_secs(2)),
            ..EventOptions::default()
        },
        &remote_caller(),
        SharedWriter::default(),
    )
    .expect_err("truncated backfill must fail events");
    assert_eq!(e_err.code, ErrorCode::TransportUnavailable);

    stop.store(true, Ordering::Release);
    let _ = srv.join();
}

#[test]
fn backfill_exceeding_requested_frame_limit_is_rejected() {
    let samples = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(5);
    let oldest = samples.first().expect("first").timestamp_ms;
    let latest = samples.last().expect("last").timestamp_ms;
    let host_id = samples.first().expect("first").host.id.clone();

    let (addr, stop, srv) = spawn_mock_rpc_server(move |req, stream| match req {
        ClientRequest::RequestHistory {
            query: HistoryQuery::SessionInfo,
            ..
        } => {
            let info = DaemonSessionInfo {
                host_id: host_id.clone(),
                instance_id: 1,
                persistent_daemon: true,
                tick_ms: 1_000,
                history_len: 2,
                history_capacity: 2,
                oldest_ts_ms: Some(oldest),
                latest_ts_ms: Some(latest),
                last_evicted_ts_ms: None,
            };
            let _ = write_frame(
                stream,
                &ServerMessage::History(HistoryReply::SessionInfo(info)),
            );
            true
        }
        ClientRequest::RequestHistory {
            query: HistoryQuery::Window { .. } | HistoryQuery::WindowCompressed { .. },
            ..
        }
        | ClientRequest::RequestLatest { .. } => {
            let _ = write_frame(
                stream,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: host_id.clone(),
                    history_len: 2,
                    history_capacity: 2,
                    tick_ms: 1_000,
                },
            );
            let frames: Vec<StreamFrame> = samples
                .iter()
                .map(|s| StreamFrame::Full(Box::new(s.clone())))
                .collect();
            let _ = write_frame(stream, &ServerMessage::Backfill { frames, done: true });
            false
        }
        _ => false,
    })
    .expect("mock server");

    let target = tcp_target(addr).expect("target");
    let q_req = QueryRequest {
        time: TimeSelection::Retained,
        session: None,
    };
    assert!(
        execute_query(&target, &q_req, &remote_caller()).is_err(),
        "Window returning more frames than requested cap must be rejected"
    );
    assert!(
        run_events(
            &target,
            &EventOptions {
                max_events: Some(2),
                timeout: Some(Duration::from_secs(2)),
                ..EventOptions::default()
            },
            &remote_caller(),
            SharedWriter::default(),
        )
        .is_err(),
        "RequestLatest returning >1 frame must be rejected"
    );

    stop.store(true, Ordering::Release);
    let _ = srv.join();
}

#[test]
fn cursor_replay_detects_evicted_samples_when_ring_advances() {
    use baro_core::protocol::{BackfillContinuity, DaemonSessionMeta};

    let mut base_samples =
        SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(8);
    let host_id = base_samples.first().expect("s0").host.id.clone();
    for (idx, snap) in base_samples.iter_mut().enumerate() {
        snap.timestamp_ms = 1_765_500_001_000 + u64::try_from(idx).unwrap_or(0) * 50;
    }
    let info_oldest = base_samples.first().expect("s0").timestamp_ms;
    let info_latest = base_samples.get(3).expect("s3").timestamp_ms;
    let cursor_ts = base_samples.get(1).expect("s1").timestamp_ms;
    let advanced_ring: Vec<SystemSnapshot> =
        base_samples.get(2..6).expect("advanced slice").to_vec();

    let (addr, stop, srv) = spawn_mock_rpc_server(move |req, stream| match req {
        ClientRequest::RequestHistory {
            query: HistoryQuery::SessionInfo,
            ..
        } => {
            let info = DaemonSessionInfo {
                host_id: host_id.clone(),
                instance_id: 1,
                persistent_daemon: true,
                tick_ms: 50,
                history_len: 4,
                history_capacity: 4,
                oldest_ts_ms: Some(info_oldest),
                latest_ts_ms: Some(info_latest),
                last_evicted_ts_ms: None,
            };
            let _ = write_frame(
                stream,
                &ServerMessage::History(HistoryReply::SessionInfo(info)),
            );
            true
        }
        ClientRequest::RequestHistory {
            query: HistoryQuery::Window { .. } | HistoryQuery::WindowCompressed { .. },
            ..
        } => {
            let _ = write_frame(
                stream,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: host_id.clone(),
                    history_len: advanced_ring.len(),
                    history_capacity: 4,
                    tick_ms: 50,
                },
            );
            let meta = DaemonSessionMeta {
                host_id: host_id.clone(),
                instance_id: 1,
                persistent_daemon: true,
                oldest_ts_ms: advanced_ring.first().map(|s| s.timestamp_ms),
                latest_ts_ms: advanced_ring.last().map(|s| s.timestamp_ms),
                last_evicted_ts_ms: Some(cursor_ts),
                backfill_continuity: BackfillContinuity::Contiguous,
            };
            let _ = write_frame(stream, &ServerMessage::SessionMeta(meta));
            let frames: Vec<StreamFrame> = advanced_ring
                .iter()
                .map(|s| StreamFrame::Full(Box::new(s.clone())))
                .collect();
            let _ = write_frame(stream, &ServerMessage::Backfill { frames, done: true });
            false
        }
        _ => false,
    })
    .expect("mock server");

    let writer = SharedWriter::default();
    let outcome = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            cursor: Some(EventCursor {
                host: String::from("linux-ml"),
                sample_ms: cursor_ts,
                event_idx: Some(0),
            }),
            max_events: Some(4),
            timeout: Some(Duration::from_secs(2)),
            ..EventOptions::default()
        },
        &remote_caller(),
        writer.clone(),
    )
    .expect("events");
    stop.store(true, Ordering::Release);
    let _ = srv.join();

    assert_eq!(outcome.stop, StopReason::MaxEvents);
    let lines = writer.lines();
    assert_eq!(field(lines.first().expect("hello"), "kind"), "hello");
    assert_eq!(
        field(lines.get(1).expect("gap"), "kind"),
        "gap",
        "evicted cursor sample must emit cursor_expired gap instead of silently skipping: {lines:?}"
    );
    assert_eq!(
        field(field(lines.get(1).expect("gap"), "data"), "cause"),
        "cursor_expired"
    );
}

#[test]
fn legacy_fallback_shares_single_absolute_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_count_srv = Arc::clone(&conn_count);
    let srv = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let mut held = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let idx = conn_count_srv.fetch_add(1, Ordering::AcqRel);
            if idx == 0 {
                // First RPC: reply Ping + legacy "unsupported request" to trigger fallback.
                while let Ok(Some(req)) = read_frame_bounded::<_, ClientRequest>(
                    &mut stream,
                    Duration::from_secs(1),
                    None,
                ) {
                    match req {
                        ClientRequest::Ping { nonce } => {
                            let _ = write_frame(
                                &mut stream,
                                &ServerMessage::Pong {
                                    nonce,
                                    server_ts_ms: 0,
                                },
                            );
                        }
                        ClientRequest::RequestHistory { .. } => {
                            let _ = write_frame(
                                &mut stream,
                                &ServerMessage::Error {
                                    message: String::from("unsupported request"),
                                },
                            );
                            break;
                        }
                        _ => break,
                    }
                }
            } else {
                // Fallback connection: hold socket open silently.
                held.push(stream);
            }
        }
    });

    let started = Instant::now();
    let err = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            timeout: Some(Duration::from_millis(60)),
            ..EventOptions::default()
        },
        &remote_caller(),
        SharedWriter::default(),
    )
    .expect_err("stalled legacy fallback must honor absolute deadline");
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Release);
    let _ = srv.join();

    assert_eq!(err.code, ErrorCode::TransportUnavailable);
    assert!(
        conn_count.load(Ordering::Acquire) >= 2,
        "expected fallback connection attempt"
    );
    assert!(
        elapsed < Duration::from_millis(400),
        "legacy fallback started fresh budget instead of sharing 60ms deadline: {elapsed:?}"
    );
}

#[test]
fn unresolved_session_with_tiny_timeout_still_returns_unresolved() {
    let opts = EventOptions {
        session: Some(SessionFilter::parse("missing-session").expect("filter")),
        timeout: Some(Duration::from_millis(1)),
        ..EventOptions::default()
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &opts,
        &remote_caller(),
        SharedWriter::default(),
    )
    .expect("unresolved session must return SessionUnresolved, not error");
    assert_eq!(
        outcome.stop,
        StopReason::SessionUnresolved,
        "unresolved session with --timeout-ms 1 must never report StopReason::Timeout"
    );
}

#[test]
fn trickle_daemon_honors_single_absolute_deadline_per_read() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind trickle");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            // Trickle 1 byte every 25ms forever; a per-batch timeout would reset on every byte,
            // whereas per-read remaining-deadline recomputation aborts cleanly at 60ms.
            for _ in 0..40 {
                if stop_srv.load(Ordering::Acquire) || stream.write_all(&[0x00]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    });

    let started = Instant::now();
    let err = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            timeout: Some(Duration::from_millis(60)),
            ..EventOptions::default()
        },
        &remote_caller(),
        SharedWriter::default(),
    )
    .expect_err("trickle peer must hit absolute 60ms deadline");
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Release);
    let _ = srv.join();
    assert_eq!(err.code, ErrorCode::TransportUnavailable);
    assert!(
        elapsed < Duration::from_millis(300),
        "trickle peer outlived 60ms deadline: {elapsed:?}"
    );
}

fn spawn_alpha11_window_server(
    host_id: HostId,
    ring: Vec<SystemSnapshot>,
    cursor_ts: u64,
    info_latest: u64,
    comp_rejects: Arc<AtomicUsize>,
    win_hits: Arc<AtomicUsize>,
) -> std::io::Result<(
    std::net::SocketAddr,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
)> {
    use baro_core::protocol::{BackfillContinuity, DaemonSessionMeta};
    spawn_mock_rpc_server(move |req, stream| match req {
        ClientRequest::RequestHistory {
            query: HistoryQuery::SessionInfo,
            ..
        } => {
            let info = DaemonSessionInfo {
                host_id: host_id.clone(),
                instance_id: 7,
                persistent_daemon: true,
                tick_ms: 50,
                history_len: 2,
                history_capacity: 2,
                oldest_ts_ms: ring.first().map(|s| s.timestamp_ms),
                latest_ts_ms: Some(info_latest),
                last_evicted_ts_ms: Some(cursor_ts),
            };
            let _ = write_frame(
                stream,
                &ServerMessage::History(HistoryReply::SessionInfo(info)),
            );
            true
        }
        // Simulate v0.1.0-alpha.10/alpha.11 closing before Hello on WindowCompressed.
        ClientRequest::RequestHistory {
            query: HistoryQuery::WindowCompressed { .. },
            ..
        } => {
            let _ = comp_rejects.fetch_add(1, Ordering::AcqRel);
            false
        }
        ClientRequest::RequestHistory {
            query: HistoryQuery::Window { .. },
            ..
        } => {
            let _ = win_hits.fetch_add(1, Ordering::AcqRel);
            let _ = write_frame(
                stream,
                &ServerMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: host_id.clone(),
                    history_len: ring.len(),
                    history_capacity: 2,
                    tick_ms: 50,
                },
            );
            let _ = write_frame(
                stream,
                &ServerMessage::SessionMeta(DaemonSessionMeta {
                    host_id: host_id.clone(),
                    instance_id: 7,
                    persistent_daemon: true,
                    oldest_ts_ms: ring.first().map(|s| s.timestamp_ms),
                    latest_ts_ms: ring.last().map(|s| s.timestamp_ms),
                    last_evicted_ts_ms: Some(cursor_ts),
                    backfill_continuity: BackfillContinuity::Contiguous,
                }),
            );
            let frames: Vec<StreamFrame> = ring
                .iter()
                .map(|s| StreamFrame::CompactedFull {
                    snapshot: Box::new(s.clone()),
                    compacted_omitted_procs: 19,
                })
                .collect();
            let _ = write_frame(stream, &ServerMessage::Backfill { frames, done: true });
            false
        }
        _ => false,
    })
}

#[test]
fn automation_window_stepdown_rejecting_compressed_preserves_session_meta() {
    let mut samples = SimCollector::with_scenario(7, SimScenario::MlDataloader).preseed_history(4);
    let host_id = samples.first().expect("s0").host.id.clone();
    for (idx, snap) in samples.iter_mut().enumerate() {
        snap.timestamp_ms = 1_765_500_002_000 + u64::try_from(idx).unwrap_or(0) * 50;
    }
    let cursor_ts = samples.first().expect("s0").timestamp_ms;
    let info_latest = samples.last().expect("s3").timestamp_ms;
    let ring: Vec<SystemSnapshot> = samples.get(2..4).expect("tail").to_vec();
    let comp_rejects = Arc::new(AtomicUsize::new(0));
    let win_hits = Arc::new(AtomicUsize::new(0));

    let (addr, stop, srv) = spawn_alpha11_window_server(
        host_id,
        ring,
        cursor_ts,
        info_latest,
        Arc::clone(&comp_rejects),
        Arc::clone(&win_hits),
    )
    .expect("mock server");

    let writer = SharedWriter::default();
    let outcome = run_events(
        &tcp_target(addr).expect("target"),
        &EventOptions {
            cursor: Some(EventCursor {
                host: String::from("linux-ml"),
                sample_ms: cursor_ts,
                event_idx: Some(0),
            }),
            max_events: Some(4),
            timeout: Some(Duration::from_secs(2)),
            ..EventOptions::default()
        },
        &remote_caller(),
        writer.clone(),
    )
    .expect("events");
    stop.store(true, Ordering::Release);
    let _ = srv.join();

    assert_eq!(outcome.stop, StopReason::MaxEvents);
    assert!(comp_rejects.load(Ordering::Acquire) >= 1);
    assert!(win_hits.load(Ordering::Acquire) >= 1);
    let lines = writer.lines();
    assert_eq!(field(lines.first().expect("hello"), "kind"), "hello");
    assert_eq!(
        field(lines.get(1).expect("gap"), "kind"),
        "gap",
        "SessionMeta.last_evicted_ts_ms must survive WindowCompressed -> Window step-down: {lines:?}"
    );
}
