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
