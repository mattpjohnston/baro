//! End-to-end read-only diagnostics against real in-process `barod` servers and fake legacy,
//! revoking and unreachable peers.

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(unix)]
use baro_core::collector::{CollectError, Collector};
#[cfg(unix)]
use baro_core::diagnostics::MetricDiagnosticStatus;
use baro_core::diagnostics::{
    ConnectionState, DaemonCapability, DiagnosticsAccess, DiagnosticsReport, DiagnosticsVerdict,
    FactSource, LogCategory, RecoveryCode,
};
use baro_core::hosts::HostRegistry;
use baro_core::protocol::{
    ClientRequest, PROTOCOL_VERSION, ServerMessage, StreamFrame, read_frame_bounded, write_frame,
};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};
use barod::client::probe_endpoints;
use barod::diagnostics::{DiagnoseRequest, DiagnosticsTarget, diagnose};
use barod::server::{DaemonConfig, DaemonServer, RemoteConfigRuntime};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(tag: &str) -> TestResult<PathBuf> {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("bdiag_{tag}_{}_{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn request(target: DiagnosticsTarget) -> DiagnoseRequest {
    DiagnoseRequest {
        target,
        max_log_entries: 32,
        dial_inactive: false,
        cached_snapshot: None,
    }
}

fn run(target: DiagnosticsTarget) -> TestResult<DiagnosticsReport> {
    let report = diagnose(&request(target), &HostRegistry::default())?;
    report.validate()?;
    Ok(report)
}

fn spawn_sim(policy: Option<PathBuf>, settings: Option<PathBuf>) -> TestResult<DaemonServer> {
    let mut sim = SimCollector::new(7);
    let preseed = sim.preseed_history(30);
    let remote_config = match policy {
        Some(policy_path) => {
            let settings_path = match settings {
                Some(path) => path,
                None => scratch_dir("settings")?.join("daemon.json"),
            };
            Some(RemoteConfigRuntime {
                settings_path,
                persistent: true,
                allow_restart: true,
                policy_path: Some(policy_path),
            })
        }
        None => None,
    };
    Ok(DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 1_000,
            preseed,
            remote_config,
            ..DaemonConfig::default()
        },
    )?)
}

fn write_policy(dir: &Path, body: &str) -> TestResult<PathBuf> {
    let path = dir.join("device-policy.jsonc");
    std::fs::write(&path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(path)
}

#[cfg(unix)]
#[test]
fn healthy_local_daemon_reports_version_uptime_capabilities_and_access_logs() -> TestResult {
    let dir = scratch_dir("healthy")?;
    let sock = dir.join("b.sock");
    let srv = spawn_sim(None, None)?;
    let _h = srv.serve_unix(&sock)?;

    let report = run(DiagnosticsTarget::Local {
        socket: Some(sock.clone()),
    })?;
    assert_eq!(report.client.connection, ConnectionState::Connected);
    assert_eq!(report.client.daemon_capability, DaemonCapability::Full);
    assert_eq!(report.verdict, DiagnosticsVerdict::Healthy, "{report:#?}");
    assert_eq!(report.exit_code(), 0);
    let daemon = report.daemon.as_ref().ok_or("daemon facts")?;
    assert_eq!(daemon.daemon_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(daemon.protocol_version, PROTOCOL_VERSION);
    assert_eq!(daemon.access, DiagnosticsAccess::Local);
    assert_eq!(daemon.instance_id, srv.instance_id());
    assert_eq!(daemon.source, FactSource::DaemonReported);
    assert!(
        !daemon.sample_is_stale(),
        "simulated clock must not look stale"
    );
    assert!(
        report
            .metrics
            .iter()
            .all(|m| m.source == FactSource::DaemonReported)
    );
    assert!(
        report
            .logs
            .iter()
            .any(|e| e.category == LogCategory::Daemon && e.message.starts_with("Daemon started"))
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn remote_read_only_peers_get_diagnostics_without_access_log_entries() -> TestResult {
    let dir = scratch_dir("remote")?;
    let policy = dir.join("missing-policy.jsonc");
    let srv = spawn_sim(Some(policy), None)?;
    let (addr, _h) = srv.serve_tcp("127.0.0.1:0")?;

    // A refused remote shutdown leaves an access log entry in the ring.
    let mut sock = std::net::TcpStream::connect(addr)?;
    write_frame(&mut sock, &ClientRequest::Shutdown)?;
    let reply = read_frame_bounded::<_, ServerMessage>(&mut sock, Duration::from_secs(3), None)?;
    assert!(matches!(reply, Some(ServerMessage::Error { .. })));
    drop(sock);

    let report = run(DiagnosticsTarget::Tcp(addr.to_string()))?;
    let daemon = report.daemon.as_ref().ok_or("daemon facts")?;
    assert_eq!(daemon.access, DiagnosticsAccess::MonitoringReadOnly);
    assert!(
        report
            .logs
            .iter()
            .all(|e| e.category != LogCategory::Access),
        "remote read-only peers must not see access decisions: {:?}",
        report.logs
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn device_policy_denial_fails_closed_without_leaking_daemon_details() -> TestResult {
    let dir = scratch_dir("denied")?;
    let policy = write_policy(&dir, r#"{"remote_pairing_enabled": false}"#)?;
    let srv = spawn_sim(Some(policy), None)?;
    let (addr, _h) = srv.serve_tcp("127.0.0.1:0")?;

    let report = run(DiagnosticsTarget::Tcp(addr.to_string()))?;
    assert_eq!(
        report.client.connection,
        ConnectionState::AuthorizationDenied
    );
    assert_eq!(report.verdict, DiagnosticsVerdict::Denied);
    assert_eq!(report.exit_code(), 1);
    assert!(report.daemon.is_none());
    assert_eq!(report.metrics, Vec::new());
    assert_eq!(report.logs, Vec::new());
    assert_eq!(
        report.recovery.first().map(|r| r.code),
        Some(RecoveryCode::RequestAccess)
    );
    let json = serde_json::to_string(&report)?;
    assert!(
        !json.contains("linux-ml"),
        "denied report leaked host identity: {json}"
    );

    // Malformed policy files also fail closed.
    let bad = write_policy(&dir, "{ not json")?;
    let srv2 = spawn_sim(Some(bad), None)?;
    let (addr2, _h2) = srv2.serve_tcp("127.0.0.1:0")?;
    let report2 = run(DiagnosticsTarget::Tcp(addr2.to_string()))?;
    assert_eq!(
        report2.client.connection,
        ConnectionState::AuthorizationDenied
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Fake peer that answers the pipelined ping, then replies to every other request with `error`.
fn spawn_erroring_peer(error: &'static str) -> TestResult<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let handle = std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
        while let Ok(Some(req)) =
            read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(3), None)
        {
            let msg = match req {
                ClientRequest::Ping { nonce } => ServerMessage::Pong {
                    nonce,
                    server_ts_ms: 1,
                },
                _ => ServerMessage::Error {
                    message: String::from(error),
                },
            };
            if write_frame(&mut sock, &msg).is_err() {
                break;
            }
        }
    });
    Ok((addr, handle))
}

#[test]
fn revoked_peer_is_reported_as_revoked_with_pairing_guidance() -> TestResult {
    let (addr, handle) =
        spawn_erroring_peer("permission denied: peer_revoked: access was revoked by host")?;
    let report = run(DiagnosticsTarget::Tcp(addr.to_string()))?;
    assert_eq!(report.client.connection, ConnectionState::AccessRevoked);
    assert_eq!(report.verdict, DiagnosticsVerdict::Denied);
    assert!(report.daemon.is_none() && report.logs.is_empty() && report.metrics.is_empty());
    assert_eq!(
        report.recovery.first().map(|r| r.code),
        Some(RecoveryCode::PairAgain)
    );
    assert!(handle.join().is_ok());
    Ok(())
}

/// Fake pre-diagnostics daemon: closes the stream on any request it does not know.
fn spawn_legacy_peer(frames: Vec<SystemSnapshot>) -> TestResult<(SocketAddr, JoinHandle<usize>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let legacy_host_id = HostId::new("legacy-host")?;
    let handle = std::thread::spawn(move || {
        let mut conns = 0;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && conns < 4 {
            let Ok((mut sock, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            conns += 1;
            let _ = sock.set_nonblocking(false);
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(3), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 1,
                            },
                        );
                    }
                    ClientRequest::RequestBackfill { since_ts_ms, .. } => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                host_id: legacy_host_id.clone(),
                                history_len: frames.len(),
                                history_capacity: 64,
                                tick_ms: 1_000,
                            },
                        );
                        let batch = if since_ts_ms == Some(u64::MAX) {
                            Vec::new()
                        } else {
                            frames
                                .iter()
                                .cloned()
                                .map(|s| StreamFrame::Full(Box::new(s)))
                                .collect()
                        };
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Backfill {
                                frames: batch,
                                done: true,
                            },
                        );
                    }
                    // A real legacy daemon fails to decode newer requests and closes.
                    _ => break,
                }
            }
        }
        conns
    });
    Ok((addr, handle))
}

#[test]
fn legacy_daemons_fall_back_to_client_observed_facts_with_a_capability_note() -> TestResult {
    let mut sim = SimCollector::with_scenario(5, SimScenario::AgentsMemory);
    let frames = sim.preseed_history(3);
    let (addr, handle) = spawn_legacy_peer(frames)?;
    let report = run(DiagnosticsTarget::Tcp(addr.to_string()))?;
    assert_eq!(report.client.connection, ConnectionState::Connected);
    assert_eq!(
        report.client.daemon_capability,
        DaemonCapability::LegacyUnsupported
    );
    assert!(report.daemon.is_none());
    assert!(report.capability_note.is_some());
    assert_eq!(report.verdict, DiagnosticsVerdict::Degraded);
    assert_eq!(report.exit_code(), 3);
    assert!(
        !report.metrics.is_empty(),
        "legacy fallback classifies the latest sample"
    );
    assert!(
        report
            .metrics
            .iter()
            .all(|m| m.source == FactSource::ClientLocal)
    );
    assert_eq!(
        report.recovery.first().map(|r| r.code),
        Some(RecoveryCode::UpgradeDaemon)
    );
    assert!(handle.join().is_ok_and(|n| n >= 2));
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreachable_local_daemon_reports_start_guidance() -> TestResult {
    let dir = scratch_dir("down")?;
    let report = run(DiagnosticsTarget::Local {
        socket: Some(dir.join("absent.sock")),
    })?;
    assert_eq!(report.client.connection, ConnectionState::Unreachable);
    assert_eq!(report.exit_code(), 1);
    assert!(
        report
            .metrics
            .iter()
            .all(|m| m.status == MetricDiagnosticStatus::UnreachableDaemon)
    );
    assert_eq!(
        report.recovery.first().map(|r| r.code),
        Some(RecoveryCode::StartLocalDaemon)
    );
    let json = serde_json::to_string(&report)?;
    assert!(!json.contains("absent.sock"), "socket path leaked: {json}");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Collector that succeeds once (so the daemon starts) then fails with secret-bearing errors.
#[cfg(unix)]
#[derive(Debug)]
struct FailingCollector {
    inner: SimCollector,
    calls: u32,
}

#[cfg(unix)]
impl Collector for FailingCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        self.calls += 1;
        if self.calls == 1 {
            return self.inner.collect();
        }
        Err(CollectError::Io(String::from(
            "open /home/alice/.ssh/id_rsa failed --token sk-live-abc123 for alice@lab.example.com",
        )))
    }
}

#[cfg(unix)]
#[test]
fn collector_errors_are_counted_redacted_and_degrade_the_verdict() -> TestResult {
    let dir = scratch_dir("collector")?;
    let sock = dir.join("b.sock");
    let srv = DaemonServer::spawn(
        FailingCollector {
            inner: SimCollector::new(3),
            calls: 0,
        },
        DaemonConfig {
            tick_ms: 50,
            ..DaemonConfig::default()
        },
    )?;
    let _h = srv.serve_unix(&sock)?;

    let deadline = Instant::now() + Duration::from_secs(10);
    let report = loop {
        let report = run(DiagnosticsTarget::Local {
            socket: Some(sock.clone()),
        })?;
        let errors = report
            .daemon
            .as_ref()
            .map_or(0, |d| d.collector_error_count);
        if errors >= 2 || Instant::now() >= deadline {
            break report;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let daemon = report.daemon.as_ref().ok_or("daemon facts")?;
    assert!(daemon.collector_error_count >= 2);
    assert!(daemon.has_recent_collector_errors());
    assert_eq!(report.verdict, DiagnosticsVerdict::Degraded);
    assert!(
        report
            .recovery
            .iter()
            .any(|r| r.code == RecoveryCode::ReviewCollectorErrors)
    );
    assert!(
        report
            .logs
            .iter()
            .any(|e| e.category == LogCategory::Collector)
    );
    let json = serde_json::to_string(&report)?;
    for secret in [
        "/home/alice",
        "id_rsa",
        "sk-live-abc123",
        "--token",
        "alice@",
        "example.com",
    ] {
        assert!(!json.contains(secret), "leaked {secret}: {json}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn diagnostics_are_read_only_for_settings_policy_and_daemon_lifecycle() -> TestResult {
    let dir = scratch_dir("readonly")?;
    let policy = write_policy(
        &dir,
        r#"{"remote_pairing_enabled": true, "allowed_scopes": ["baro_read_only"]}"#,
    )?;
    let settings = dir.join("daemon.json");
    std::fs::write(&settings, br#"{"tick_ms": 1000, "history_frames": 900}"#)?;
    let before_settings = std::fs::read(&settings)?;
    let before_policy = std::fs::read(&policy)?;
    let srv = spawn_sim(Some(policy.clone()), Some(settings.clone()))?;
    let (addr, _h) = srv.serve_tcp("127.0.0.1:0")?;
    let instance = srv.instance_id();

    for _ in 0..3 {
        let report = run(DiagnosticsTarget::Tcp(addr.to_string()))?;
        assert!(report.read_only);
        assert_eq!(report.client.connection, ConnectionState::Connected);
    }
    assert_eq!(std::fs::read(&settings)?, before_settings);
    assert_eq!(std::fs::read(&policy)?, before_policy);
    assert!(!srv.take_restart_requested());
    assert_eq!(srv.instance_id(), instance);
    let ep = baro_core::hosts::Endpoint::parse(&format!("tcp://{addr}"))?;
    let probe = probe_endpoints(&[ep])?;
    assert_eq!(probe.instance_id, Some(instance));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[test]
fn remote_diagnostics_request_over_local_socket_still_enforces_daemon_policy() -> TestResult {
    let dir = scratch_dir("remote-over-uds")?;
    let policy = write_policy(&dir, r#"{"remote_pairing_enabled": false}"#)?;
    let sock = dir.join("b.sock");
    let srv = spawn_sim(Some(policy), None)?;
    let _h = srv.serve_unix(&sock)?;

    // Local RequestDiagnostics succeeds on the local Unix socket, while RequestRemoteDiagnostics
    // (sent by the SSH stdio proxy) must enforce the daemon's own denying policy and fail closed.
    let mut local_stream = std::os::unix::net::UnixStream::connect(&sock)?;
    write_frame(
        &mut local_stream,
        &ClientRequest::RequestRemoteDiagnostics {
            protocol_version: PROTOCOL_VERSION,
            max_log_entries: 8,
        },
    )?;
    let reply =
        read_frame_bounded::<_, ServerMessage>(&mut local_stream, Duration::from_secs(3), None)?;
    match reply {
        Some(ServerMessage::Error { message }) => {
            assert!(
                message.contains("permission_denied"),
                "expected permission_denied, got {message}"
            );
        }
        other => {
            assert!(
                matches!(other, Some(ServerMessage::Error { .. })),
                "expected policy denial error, got {other:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[derive(Debug)]
struct HintedCollector {
    inner: SimCollector,
}

#[cfg(unix)]
impl Collector for HintedCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        let mut snap = self.inner.collect()?;
        snap.frame = None;
        snap.cpu.power_w = None;
        Ok(snap)
    }

    fn diagnostic_hints(
        &self,
    ) -> Vec<(
        baro_core::diagnostics::MetricId,
        MetricDiagnosticStatus,
        String,
    )> {
        vec![
            (
                baro_core::diagnostics::MetricId::FramePacing,
                MetricDiagnosticStatus::DisabledProvider,
                String::from("PresentMon service is disabled"),
            ),
            (
                baro_core::diagnostics::MetricId::CpuPower,
                MetricDiagnosticStatus::UnsupportedSensor,
                String::from("IOReport did not report CPU power"),
            ),
        ]
    }
}

#[cfg(unix)]
#[test]
fn collector_diagnostic_hints_flow_into_daemon_report_without_fabrication() -> TestResult {
    let dir = scratch_dir("hints")?;
    let sock = dir.join("b.sock");
    let srv = DaemonServer::spawn(
        HintedCollector {
            inner: SimCollector::with_scenario(9, SimScenario::GamingStutter),
        },
        DaemonConfig::default(),
    )?;
    let _h = srv.serve_unix(&sock)?;

    let report = run(DiagnosticsTarget::Local {
        socket: Some(sock.clone()),
    })?;
    let frame = report
        .metric(baro_core::diagnostics::MetricId::FramePacing)
        .ok_or("frame pacing")?;
    assert_eq!(frame.status, MetricDiagnosticStatus::DisabledProvider);
    assert!(frame.detail.contains("PresentMon"));
    let power = report
        .metric(baro_core::diagnostics::MetricId::CpuPower)
        .ok_or("cpu power")?;
    assert_eq!(power.status, MetricDiagnosticStatus::UnsupportedSensor);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn explicit_target_validation_respects_inactive_local_tcp_scheme_and_failover_routes() -> TestResult
{
    // 1. Inactive saved host named "Local" must report InactiveHost, never dial local Unix daemon.
    let mut registry = HostRegistry::default();
    registry.upsert(baro_core::hosts::HostEntry {
        label: HostId::new("Local")?,
        endpoints: vec![baro_core::hosts::Endpoint::parse("tcp://192.0.2.1:47621")?],
        icon: None,
    });
    registry.mark_inactive("Local");
    let inactive_report = diagnose(
        &request(DiagnosticsTarget::Host(String::from("Local"))),
        &registry,
    )?;
    assert_eq!(
        inactive_report.client.connection,
        ConnectionState::InactiveHost
    );
    assert!(inactive_report.daemon.is_none());

    // 2. --tcp must reject non-TCP schemes such as unix://.
    let bad_tcp = diagnose(
        &request(DiagnosticsTarget::Tcp(String::from(
            "unix:///example/absent.sock",
        ))),
        &HostRegistry::default(),
    );
    assert!(bad_tcp.is_err(), "unix:// must be rejected under --tcp");

    // 3. Explicit multi-endpoint targets preserve failover routes (dead route 0 -> live route 1).
    let dir = scratch_dir("failover")?;
    let policy = dir.join("missing-policy.jsonc");
    let srv = spawn_sim(Some(policy), None)?;
    let (live_addr, _h) = srv.serve_tcp("127.0.0.1:0")?;
    let dead_listener = TcpListener::bind("127.0.0.1:0")?;
    let dead_addr = dead_listener.local_addr()?;
    drop(dead_listener);
    let report = diagnose(
        &request(DiagnosticsTarget::Endpoints {
            label: String::from("alias-rig"),
            endpoints: vec![
                baro_core::hosts::Endpoint::parse(&format!("tcp://{dead_addr}"))?,
                baro_core::hosts::Endpoint::parse(&format!("tcp://{live_addr}"))?,
            ],
        }),
        &HostRegistry::default(),
    )?;
    report.validate()?;
    assert_eq!(report.client.connection, ConnectionState::Connected);
    assert_eq!(report.verdict, DiagnosticsVerdict::Healthy);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn legacy_fallback_uses_single_connection_and_never_masks_denial_with_cache() -> TestResult {
    // 1. Endpoint 0 fails on attempt 1 (and would serve a DIFFERENT host on attempt 2 if re-tried),
    //    while Endpoint 1 is a legacy daemon. Diagnostics must fetch probe + snapshot from Endpoint 1 alone.
    let mut sim_legacy = SimCollector::with_scenario(5, SimScenario::AgentsMemory);
    let legacy_frames = sim_legacy.preseed_history(2);
    let expected_ts = legacy_frames.last().ok_or("legacy frame")?.timestamp_ms;
    let (legacy_addr, legacy_h) = spawn_legacy_peer(legacy_frames)?;

    let flaky_listener = TcpListener::bind("127.0.0.1:0")?;
    let flaky_addr = flaky_listener.local_addr()?;
    let flaky_conns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let flaky_conns_srv = std::sync::Arc::clone(&flaky_conns);
    let flaky_h = std::thread::spawn(move || {
        let _ = flaky_listener.set_nonblocking(true);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let Ok((sock, _)) = flaky_listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = flaky_conns_srv.fetch_add(1, Ordering::AcqRel);
            // Drop immediately on attempt 1 so diagnostics fails over to Endpoint 1.
            drop(sock);
            break;
        }
    });

    let report = diagnose(
        &request(DiagnosticsTarget::Endpoints {
            label: String::from("legacy-failover"),
            endpoints: vec![
                baro_core::hosts::Endpoint::parse(&format!("tcp://{flaky_addr}"))?,
                baro_core::hosts::Endpoint::parse(&format!("tcp://{legacy_addr}"))?,
            ],
        }),
        &HostRegistry::default(),
    )?;
    report.validate()?;
    assert_eq!(
        report.client.daemon_capability,
        DaemonCapability::LegacyUnsupported
    );
    assert_eq!(report.client.last_sample_ms, Some(expected_ts));
    assert_eq!(
        flaky_conns.load(Ordering::Acquire),
        1,
        "endpoint 0 must not be re-dialed after endpoint 1 answered legacy probe"
    );
    let _ = flaky_h.join();
    let _ = legacy_h.join();

    // 2. Legacy peer denying backfill with permission_denied must return Denied and NOT cached metrics.
    let deny_listener = TcpListener::bind("127.0.0.1:0")?;
    let deny_addr = deny_listener.local_addr()?;
    let deny_h = std::thread::spawn(move || {
        for attempt in 0..2 {
            let Ok((mut sock, _)) = deny_listener.accept() else {
                break;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(3), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 1,
                            },
                        );
                    }
                    ClientRequest::RequestDiagnostics { .. } if attempt == 0 => break,
                    _ => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Error {
                                message: String::from("permission_denied: revoked"),
                            },
                        );
                        break;
                    }
                }
            }
        }
    });
    let mut cached_sim = SimCollector::new(1);
    let cached_snap = cached_sim.preseed_history(1).pop();
    let denied_report = diagnose(
        &DiagnoseRequest {
            target: DiagnosticsTarget::Tcp(deny_addr.to_string()),
            max_log_entries: 8,
            dial_inactive: false,
            cached_snapshot: cached_snap,
        },
        &HostRegistry::default(),
    )?;
    denied_report.validate()?;
    assert_eq!(denied_report.verdict, DiagnosticsVerdict::Denied);
    assert_eq!(denied_report.metrics, Vec::new());
    let _ = deny_h.join();
    Ok(())
}

#[test]
fn failover_preserves_terminal_policy_denial_over_secondary_route() -> TestResult {
    // Route 1 returns a disabled-policy error; Route 2 is a healthy daemon. Failover MUST stop
    // immediately at Route 1 and report Denied instead of masking the denial with Route 2.
    let (policy_err_addr, policy_h) =
        spawn_erroring_peer("pairing disabled by device policy: remote_pairing_enabled is false")?;
    let healthy_srv = spawn_sim(None, None)?;
    let (healthy_addr, _healthy_h) = healthy_srv.serve_tcp("127.0.0.1:0")?;

    let report = diagnose(
        &request(DiagnosticsTarget::Endpoints {
            label: String::from("dual-route"),
            endpoints: vec![
                baro_core::hosts::Endpoint::parse(&format!("tcp://{policy_err_addr}"))?,
                baro_core::hosts::Endpoint::parse(&format!("tcp://{healthy_addr}"))?,
            ],
        }),
        &HostRegistry::default(),
    )?;
    report.validate()?;
    assert_eq!(
        report.client.connection,
        ConnectionState::AuthorizationDenied
    );
    assert_eq!(report.verdict, DiagnosticsVerdict::Denied);
    assert!(report.daemon.is_none());
    assert_eq!(report.metrics, Vec::new());
    let _ = policy_h.join();
    Ok(())
}

#[test]
fn adhoc_endpoint_uris_never_leak_hostnames_or_pair_ids() -> TestResult {
    let dir = scratch_dir("adhoc-redact")?;
    let pair_eid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let closed_tcp = TcpListener::bind("127.0.0.1:0")?;
    let closed_port = closed_tcp.local_addr()?.port();
    drop(closed_tcp);

    // Ad-hoc `tcp://` and `ssh://` URIs derive generic labels, never exposing hostnames or pair IDs.
    let cases = [
        (format!("tcp://buildrunner:{closed_port}"), "tcp-host"),
        (String::from("ssh://buildrunner"), "ssh-host"),
        (format!("pair://{pair_eid}"), "paired-host"),
    ];
    for (uri, expected_label) in cases {
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let report = barod::diagnostics::diagnose_cancellable(
            &request(DiagnosticsTarget::Host(uri.clone())),
            &HostRegistry::default(),
            Some(&cancel),
        )?;
        report.validate()?;
        assert_eq!(
            report.client.target_label, expected_label,
            "unexpected label for {uri}"
        );
        let json = serde_json::to_string(&report)?;
        assert!(
            !json.contains("buildrunner"),
            "{uri} leaked hostname: {json}"
        );
        assert!(
            !json.contains("0123456789"),
            "{uri} leaked endpoint ID prefix: {json}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn in_flight_diagnostics_probe_cancels_promptly() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stop_srv = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv_t = std::sync::Arc::clone(&stop_srv);
    let srv = std::thread::spawn(move || {
        let Ok((_sock, _)) = listener.accept() else {
            return;
        };
        let until = Instant::now() + Duration::from_secs(4);
        while !stop_srv_t.load(Ordering::Acquire) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_t = std::sync::Arc::clone(&cancel);
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_t.store(true, Ordering::Release);
    });

    let t0 = Instant::now();
    let res = barod::client::fetch_diagnostics_cancellable(
        &[baro_core::hosts::Endpoint::parse(&format!("tcp://{addr}"))?],
        8,
        Some(&cancel),
    );
    let elapsed = t0.elapsed();
    stop_srv.store(true, Ordering::Release);
    let _ = trigger.join();
    let _ = srv.join();

    assert!(res.is_err(), "cancelled probe must fail");
    assert!(
        elapsed < Duration::from_millis(900),
        "in-flight diagnostics read stalled past cancellation: {elapsed:?}"
    );
    Ok(())
}

#[test]
fn legacy_request_latest_fallback_never_downloads_full_history() -> TestResult {
    let mut sim = SimCollector::with_scenario(9, SimScenario::MlDataloader);
    let latest_snap = sim.preseed_history(1).pop().ok_or("sim snapshot")?;
    let expected_ts = latest_snap.timestamp_ms;
    let host_id = HostId::new("legacy-latest")?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let latest_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backfill_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let latest_t = std::sync::Arc::clone(&latest_calls);
    let backfill_t = std::sync::Arc::clone(&backfill_calls);

    let srv = std::thread::spawn(move || {
        for _ in 0..3 {
            let Ok((mut sock, _)) = listener.accept() else {
                break;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(3), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 1,
                            },
                        );
                    }
                    ClientRequest::RequestLatest { .. } => {
                        let _ = latest_t.fetch_add(1, Ordering::AcqRel);
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                host_id: host_id.clone(),
                                history_len: 20_000,
                                history_capacity: 20_000,
                                tick_ms: 1_000,
                            },
                        );
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Backfill {
                                frames: vec![StreamFrame::Full(Box::new(latest_snap.clone()))],
                                done: true,
                            },
                        );
                        return;
                    }
                    ClientRequest::RequestBackfill { .. } => {
                        let _ = backfill_t.fetch_add(1, Ordering::AcqRel);
                        break;
                    }
                    _ => break,
                }
            }
        }
    });

    let report = run(DiagnosticsTarget::Tcp(addr.to_string()))?;
    let _ = srv.join();
    assert_eq!(report.client.connection, ConnectionState::Connected);
    assert_eq!(
        report.client.daemon_capability,
        DaemonCapability::LegacyUnsupported
    );
    assert_eq!(report.client.last_sample_ms, Some(expected_ts));
    assert_eq!(latest_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        backfill_calls.load(Ordering::Acquire),
        0,
        "legacy fallback must use RequestLatest instead of downloading full history"
    );
    Ok(())
}

#[test]
fn adhoc_endpoint_uris_never_leak_hostnames_even_on_success() -> TestResult {
    let mut sim = SimCollector::with_scenario(9, SimScenario::MlDataloader);
    let snap = sim.preseed_history(1).pop().ok_or("sim snapshot")?;
    let host_id = HostId::new("buildrunner")?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let srv = std::thread::spawn(move || {
        for _ in 0..3 {
            let Ok((mut sock, _)) = listener.accept() else {
                break;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            while let Ok(Some(req)) =
                read_frame_bounded::<_, ClientRequest>(&mut sock, Duration::from_secs(3), None)
            {
                match req {
                    ClientRequest::Ping { nonce } => {
                        let _ = write_frame(
                            &mut sock,
                            &ServerMessage::Pong {
                                nonce,
                                server_ts_ms: 1,
                            },
                        );
                    }
                    ClientRequest::RequestDiagnostics {
                        max_log_entries, ..
                    } => {
                        let mut demo = baro_core::diagnostics::demo_report_with_max_logs(
                            baro_core::diagnostics::DemoDiagnosticsScenario::Healthy,
                            host_id.as_str(),
                            baro_core::diagnostics::TargetKind::Remote,
                            &snap,
                            max_log_entries,
                        );
                        if let Some(mut health) = demo.daemon.take() {
                            health.host_label = host_id.as_str().to_owned();
                            let payload = baro_core::diagnostics::DaemonDiagnosticsPayload {
                                health,
                                metrics: demo.metrics,
                                logs: demo.logs,
                                logs_omitted: demo.logs_omitted,
                            };
                            let _ = write_frame(
                                &mut sock,
                                &ServerMessage::Diagnostics(Box::new(payload)),
                            );
                        }
                        break;
                    }
                    _ => break,
                }
            }
        }
    });

    let cases = [
        (
            DiagnosticsTarget::Host(format!("tcp://{addr}")),
            "local",
            "local",
        ),
        (DiagnosticsTarget::Tcp(addr.to_string()), "local", "local"),
        (
            DiagnosticsTarget::Endpoints {
                label: String::from("tcp-host"),
                endpoints: vec![baro_core::hosts::Endpoint::parse(&format!("tcp://{addr}"))?],
            },
            "tcp-host",
            "tcp-host",
        ),
    ];
    for (target, expected_client_label, expected_daemon_label) in cases {
        let report = run(target)?;
        assert_eq!(report.client.connection, ConnectionState::Connected);
        assert_eq!(report.client.target_label, expected_client_label);
        let daemon = report.daemon.as_ref().ok_or("expected daemon summary")?;
        assert_eq!(daemon.host_label, expected_daemon_label);
        let json = serde_json::to_string(&report)?;
        assert!(
            !json.contains("buildrunner"),
            "successful ad-hoc diagnostics leaked hostname: {json}"
        );
    }
    let _ = srv.join();
    Ok(())
}

#[test]
fn authenticated_local_tcp_diagnostics_bypass_remote_policy_and_include_access_logs() -> TestResult
{
    use baro_core::protocol::{RemoteConfigCommand, RemoteConfigReply};
    use barod::client::{
        DiagnosticsFetch, fetch_local_authenticated_diagnostics_cancellable,
        stop_authenticated_local_tcp,
    };
    use barod::server::{local_auth_path_for, read_local_auth_file};
    use std::io::Write as _;

    let dir = scratch_dir("local-tcp-auth")?;
    let policy = write_policy(&dir, r#"{"remote_pairing_enabled": false}"#)?;
    let srv = spawn_sim(Some(policy), None)?;
    let (tcp_addr, tcp_h) = srv.serve_tcp("127.0.0.1:0")?;
    let fake_sock = dir.join("barod.sock");
    let auth_path = local_auth_path_for(&fake_sock);
    let (_auth_addr, auth_h) = srv.serve_local_tcp_authenticated(&auth_path)?;
    assert!(auth_path.is_file(), "local auth file must exist");

    // Unauthenticated TCP remains strictly denied and records a refused shutdown access event.
    let mut raw = std::net::TcpStream::connect(tcp_addr)?;
    write_frame(&mut raw, &ClientRequest::Shutdown)?;
    let raw_reply = read_frame_bounded::<_, ServerMessage>(&mut raw, Duration::from_secs(3), None)?;
    assert!(matches!(raw_reply, Some(ServerMessage::Error { .. })));
    drop(raw);

    let unauthed = run(DiagnosticsTarget::Tcp(tcp_addr.to_string()))?;
    assert_eq!(
        unauthed.client.connection,
        ConnectionState::AuthorizationDenied
    );
    assert_eq!(unauthed.exit_code(), 1);
    let unauthed_json = serde_json::to_string(&unauthed)?;
    assert!(
        !unauthed_json.contains("linux-ml"),
        "denied TCP diagnostics leaked host identity: {unauthed_json}"
    );
    let unauthed_err = unauthed.client.error.unwrap_or_default();
    assert!(
        !unauthed_err.contains("collector I/O error: tcp: collector I/O error:"),
        "stacked error prefix: {unauthed_err}"
    );

    let auth = read_local_auth_file(&auth_path)?;
    let inspect = ClientRequest::RemoteConfig {
        protocol_version: PROTOCOL_VERSION,
        command: RemoteConfigCommand::Inspect,
    };
    assert_local_auth_rejects_bad_tokens(auth.addr, &inspect)?;

    // Valid token still forbids RemoteConfig and PairingMutation.
    let mut authed = std::net::TcpStream::connect(auth.addr)?;
    authed.set_read_timeout(Some(Duration::from_secs(2)))?;
    authed.write_all(&auth.secret)?;
    authed.flush()?;
    write_frame(&mut authed, &inspect)?;
    let rc_reply =
        read_frame_bounded::<_, ServerMessage>(&mut authed, Duration::from_secs(2), None)?;
    assert!(
        matches!(
            rc_reply,
            Some(ServerMessage::RemoteConfig(
                RemoteConfigReply::Denied { .. }
            ))
        ),
        "expected RemoteConfig Denied on local auth listener, got {rc_reply:?}"
    );
    write_frame(
        &mut authed,
        &ClientRequest::PairingMutation {
            action: String::from("confirm"),
        },
    )?;
    let pm_reply =
        read_frame_bounded::<_, ServerMessage>(&mut authed, Duration::from_secs(2), None)?;
    assert!(matches!(pm_reply, Some(ServerMessage::Error { .. })));
    drop(authed);

    // Local authenticated diagnostics succeed with DiagnosticsAccess::Local and access logs.
    let fetch = fetch_local_authenticated_diagnostics_cancellable(&auth_path, 32, None)?;
    let DiagnosticsFetch::Supported { payload, .. } = fetch else {
        return Err("expected DiagnosticsFetch::Supported".into());
    };
    assert_eq!(payload.health.access, DiagnosticsAccess::Local);
    assert!(
        payload
            .logs
            .iter()
            .any(|e| e.category == LogCategory::Access),
        "expected access log entries on local authenticated diagnostics: {:?}",
        payload.logs
    );

    // Local authenticated shutdown stops the daemon, returns PID, and removes auth_path.
    let stopped_pid = stop_authenticated_local_tcp(&auth_path)?;
    assert_eq!(stopped_pid, std::process::id());
    let _ = auth_h.join();
    let _ = tcp_h.join();
    assert!(
        !auth_path.exists(),
        "local auth file must be removed on exit"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn assert_local_auth_rejects_bad_tokens(addr: SocketAddr, inspect: &ClientRequest) -> TestResult {
    use std::io::Write as _;

    // Wrong 32-byte token must disconnect without replying.
    let mut wrong = std::net::TcpStream::connect(addr)?;
    wrong.set_read_timeout(Some(Duration::from_secs(2)))?;
    wrong.write_all(&[0_u8; 32])?;
    wrong.flush()?;
    let _ = write_frame(&mut wrong, inspect);
    assert!(matches!(
        read_frame_bounded::<_, ServerMessage>(&mut wrong, Duration::from_secs(2), None),
        Ok(None) | Err(_)
    ));

    // Short token must disconnect without replying.
    let mut short = std::net::TcpStream::connect(addr)?;
    short.set_read_timeout(Some(Duration::from_secs(2)))?;
    short.write_all(&[1_u8; 8])?;
    short.flush()?;
    short.shutdown(std::net::Shutdown::Write)?;
    assert!(matches!(
        read_frame_bounded::<_, ServerMessage>(&mut short, Duration::from_secs(2), None),
        Ok(None) | Err(_)
    ));
    Ok(())
}

#[test]
fn read_local_auth_file_rejects_symlinks_non_loopback_and_invalid_tokens() -> TestResult {
    use barod::server::read_local_auth_file;
    use std::io::ErrorKind;

    let dir = scratch_dir("local-auth-validate")?;
    let valid_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let write_case = |name: &str, body: &str| -> TestResult<PathBuf> {
        let path = dir.join(name);
        std::fs::write(&path, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(path)
    };

    let bad_ip = write_case(
        "non_loopback.auth",
        &format!(r#"{{"addr":"10.0.0.1:47621","token":"{valid_token}"}}"#),
    )?;
    assert_eq!(
        read_local_auth_file(&bad_ip)
            .expect_err("non-loopback")
            .kind(),
        ErrorKind::InvalidData
    );

    let port_zero = write_case(
        "port_zero.auth",
        &format!(r#"{{"addr":"127.0.0.1:0","token":"{valid_token}"}}"#),
    )?;
    assert_eq!(
        read_local_auth_file(&port_zero)
            .expect_err("port zero")
            .kind(),
        ErrorKind::InvalidData
    );

    let bad_hex = write_case(
        "bad_hex.auth",
        r#"{"addr":"127.0.0.1:47621","token":"zz23456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
    )?;
    assert_eq!(
        read_local_auth_file(&bad_hex).expect_err("bad hex").kind(),
        ErrorKind::InvalidData
    );

    let short_hex = write_case(
        "short_hex.auth",
        r#"{"addr":"127.0.0.1:47621","token":"0123"}"#,
    )?;
    assert_eq!(
        read_local_auth_file(&short_hex)
            .expect_err("short hex")
            .kind(),
        ErrorKind::InvalidData
    );

    let unknown_field = write_case(
        "unknown.auth",
        &format!(r#"{{"addr":"127.0.0.1:47621","token":"{valid_token}","extra":true}}"#),
    )?;
    assert_eq!(
        read_local_auth_file(&unknown_field)
            .expect_err("unknown field")
            .kind(),
        ErrorKind::InvalidData
    );

    let oversized = write_case("oversized.auth", &"x".repeat(513))?;
    assert_eq!(
        read_local_auth_file(&oversized)
            .expect_err("oversized")
            .kind(),
        ErrorKind::InvalidData
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let valid = write_case(
            "valid.auth",
            &format!(r#"{{"addr":"127.0.0.1:47621","token":"{valid_token}"}}"#),
        )?;
        let link = dir.join("link.auth");
        symlink(&valid, &link)?;
        assert_eq!(
            read_local_auth_file(&link).expect_err("symlink").kind(),
            ErrorKind::PermissionDenied
        );

        let loose = write_case(
            "loose.auth",
            &format!(r#"{{"addr":"127.0.0.1:47621","token":"{valid_token}"}}"#),
        )?;
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            read_local_auth_file(&loose).expect_err("0644 mode").kind(),
            ErrorKind::PermissionDenied
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn transport_and_protocol_errors_do_not_stack_io_prefixes() -> TestResult {
    use std::io::Write as _;

    // 1. Server replies with policy error: no double "collector I/O error: tcp: collector I/O error:".
    let (err_addr, err_h) =
        spawn_erroring_peer("permission_denied: device policy does not allow remote diagnostics")?;
    let denied = run(DiagnosticsTarget::Tcp(err_addr.to_string()))?;
    let denied_msg = denied.client.error.ok_or("expected denied error")?;
    assert!(
        !denied_msg.contains("collector I/O error: tcp: collector I/O error:"),
        "stacked collector error prefix: {denied_msg}"
    );
    assert!(err_h.join().is_ok());

    // 2. Peer accepts, answers Ping, then writes a truncated frame and closes (protocol I/O / EOF).
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let trunc_addr = listener.local_addr()?;
    let trunc_h = std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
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
            let _ = sock.write_all(&[0_u8, 0_u8, 0_u8, 16_u8, 1_u8, 2_u8]);
            let _ = sock.flush();
        }
    });
    let trunc = run(DiagnosticsTarget::Tcp(trunc_addr.to_string()))?;
    let trunc_msg = trunc.client.error.ok_or("expected truncation error")?;
    assert!(
        !trunc_msg.contains("collector I/O error: tcp: collector I/O error:")
            && !trunc_msg.contains("protocol I/O error:"),
        "stacked protocol/collector error prefix: {trunc_msg}"
    );
    assert!(trunc_h.join().is_ok());
    Ok(())
}
