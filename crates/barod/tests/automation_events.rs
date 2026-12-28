#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use baro_collectors::parsers::parse_environ_session_tag;
use baro_core::automation::{
    AttributionKind, CallerContext, ErrorCode, EventCursor, QueryRequest, QueryStatus,
    SessionFilter, SourceKind, TimeSelection, session_tag_from_env,
};
use baro_core::collector::{CollectError, Collector};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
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

fn spawn_daemon(
    skip_ticks: usize,
    extra: Vec<ProcessSample>,
) -> Result<DaemonServer, CollectError> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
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
            &mut writer.clone(),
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
        // Every event after the first sample carries a resumable cursor for this host.
        let cursor = field(lines.last().expect("last"), "cursor")
            .as_str()
            .expect("cursor");
        assert_eq!(
            EventCursor::parse(cursor).expect("parse").host,
            scenario.host_name()
        );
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
        &mut writer.clone(),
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
        &mut self_writer.clone(),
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
        demo_interval: Duration::from_millis(1),
        timeout: Some(Duration::from_millis(800)),
        ..EventOptions::default()
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::GamingStutter),
        &opts,
        &remote_caller(),
        &mut writer.clone(),
    )
    .expect("events");
    assert_eq!(outcome.stop, StopReason::Timeout);
    assert!(
        outcome.dropped > 0,
        "a 25ms reader must fall behind a 1ms producer"
    );
    let lines = writer.lines();
    assert_monotonic(&lines);
    let dropped: Vec<&Value> = lines
        .iter()
        .filter(|l| field(l, "kind") == "dropped")
        .collect();
    assert_ne!(dropped.len(), 0);
    let notice = field(dropped.first().expect("notice"), "data");
    assert_eq!(field(notice, "reason"), "slow_reader");
    assert!(field(notice, "count").as_u64().is_some_and(|n| n > 0));
    // Written lines stay bounded by delivery time, not by how much was produced.
    assert!(lines.len() < 60);
}

#[test]
fn replay_overflow_preserves_initial_cursor_and_max_events_one_stops_on_hello() {
    let writer = SharedWriter::default();
    let opts = EventOptions {
        cursor: Some(EventCursor {
            host: String::from("linux-ml"),
            sample_ms: 1_765_320_090_000,
        }),
        max_buffer: NonZeroUsize::new(3).expect("cap"),
        max_events: Some(5),
        demo_interval: Duration::from_millis(50),
        timeout: Some(Duration::from_secs(5)),
        ..EventOptions::default()
    };
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &opts,
        &remote_caller(),
        &mut writer.clone(),
    )
    .expect("events");
    assert_eq!(outcome.stop, StopReason::MaxEvents);
    assert!(outcome.dropped > 0);
    let lines = writer.lines();
    assert_eq!(lines.len(), 5);
    assert_monotonic(&lines);
    let dropped = lines.get(1).expect("dropped notice after hello");
    assert_eq!(field(dropped, "kind"), "dropped");
    assert_eq!(
        field(field(dropped, "data"), "replay_cursor"),
        "v1:1765320090000:linux-ml"
    );

    let hello_only = SharedWriter::default();
    let outcome = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &EventOptions {
            max_events: Some(1),
            ..EventOptions::default()
        },
        &remote_caller(),
        &mut hello_only.clone(),
    )
    .expect("hello only");
    assert_eq!(outcome.stop, StopReason::MaxEvents);
    assert_eq!(outcome.delivered, 1);
    assert_eq!(hello_only.lines().len(), 1);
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
    assert!(
        report
            .workloads
            .iter()
            .any(|w| w.session_tag.is_none()
                && w.attribution.kind == AttributionKind::ConfirmedAbsent)
    );
}

#[test]
fn cursor_for_another_host_is_rejected() {
    let opts = EventOptions {
        cursor: Some(EventCursor {
            host: String::from("mbp-m4"),
            sample_ms: 1,
        }),
        ..EventOptions::default()
    };
    let err = run_events(
        &TelemetryTarget::Demo(SimScenario::MlDataloader),
        &opts,
        &remote_caller(),
        &mut SharedWriter::default(),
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
    let mut stream_writer = writer.clone();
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
    let runner =
        thread::spawn(move || run_events(&target, &opts, &remote_caller(), &mut stream_writer));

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
fn session_self_resolves_against_the_local_daemon() {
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
