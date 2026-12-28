#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use baro_core::handoff::{
    DEBUG_STATE_SCHEMA_ID, DEBUG_STATE_SCHEMA_VERSION, DebugCursorMode, DebugInterface,
    DebugStateSnapshot, HandoffRouteKind, ShutdownPhase, ShutdownReason, parse_handoff_uri,
    summarize_debug_streams,
};
use baro_core::hosts::{Endpoint, PeerStatus};
use baro_core::report::{HostAlias, IncidentReport, ReportBuildOptions, save_incident_report_file};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::HostId;
use baro_tui::app::AppState;
use baro_tui::handoff_cli::{TuiSessionGuard, apply_handoff_to_tui_state, build_tui_debug_state};
use baro_tui::theme::ThemeKind;
use barod::client::{ManagerConfig, MultiHostManager, PeerSpec};
use barod::server::{DaemonConfig, DaemonServer};

static TUI_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct CliSandbox(PathBuf);

impl CliSandbox {
    fn new(tag: &str) -> io::Result<Self> {
        let seq = TUI_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "baro-tui-handoff-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    // REASON(2026-12-28): Black-box CLI regression test drives the real built `baro` binary.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("HOME", &self.0)
            .env("XDG_RUNTIME_DIR", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .env("NO_COLOR", "1")
            .args(args)
            .output()
    }
}

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn demo_once_debug_state_emits_versioned_json() -> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("demo-debug")?;
    let out = cli.run(&["--demo", "--once", "--debug-state"])?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    let snap = DebugStateSnapshot::from_json_str(&text)?;
    assert_eq!(snap.schema, DEBUG_STATE_SCHEMA_ID);
    assert_eq!(snap.schema_version, DEBUG_STATE_SCHEMA_VERSION);
    assert_eq!(snap.interface, DebugInterface::Cli);
    assert_eq!(snap.active_host.as_deref(), Some("linux-ml"));
    assert_eq!(snap.hosts.len(), 1);
    assert_eq!(snap.cursor.mode, DebugCursorMode::Live);
    assert_eq!(snap.cursor.history_len, 120);
    assert!(!snap.offline_mode);
    assert_eq!(snap.modal, None);
    assert_eq!(snap.active_streams.demo, 1);

    let multi = cli.run(&["--demo-multi-host", "--once", "--debug-state"])?;
    assert!(
        multi.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&multi.stderr)
    );
    let multi_snap = DebugStateSnapshot::from_json_str(&String::from_utf8(multi.stdout)?)?;
    assert_eq!(multi_snap.hosts.len(), 3);
    assert_eq!(multi_snap.active_host.as_deref(), Some("linux-ml"));
    Ok(())
}

#[test]
fn open_baro_uri_routes_host_lens_window_and_workload_marker()
-> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("open-uri")?;
    let uri = "baro://host/linux-ml?lens=Compute&workload=oap:demo-1";
    let out = cli.run(&["open", uri, "--demo", "--once", "--debug-state"])?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let snap = DebugStateSnapshot::from_json_str(&String::from_utf8(out.stdout)?)?;
    assert_eq!(snap.active_host.as_deref(), Some("linux-ml"));
    assert_eq!(snap.active_lens, "Compute");
    assert_eq!(snap.requested_lens, "Compute");
    assert_eq!(
        snap.selection.workload_marker.as_deref(),
        Some("oap:demo-1")
    );
    let handoff = snap.handoff.as_ref().ok_or("missing handoff metadata")?;
    assert_eq!(handoff.route, HandoffRouteKind::Host);
    assert!(handoff.applied);
    assert_eq!(handoff.requested_host.as_deref(), Some("linux-ml"));
    assert_eq!(handoff.requested_lens.as_deref(), Some("Compute"));
    assert_eq!(handoff.requested_workload.as_deref(), Some("oap:demo-1"));

    // Positional URI form + time window pins a comparison pair cleanly.
    let pos_uri = "baro://host/mbp-m4?window=30&lens=Development";
    let pos = cli.run(&[pos_uri, "--demo-multi-host", "--once", "--debug-state"])?;
    assert!(
        pos.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pos.stderr)
    );
    let pos_snap = DebugStateSnapshot::from_json_str(&String::from_utf8(pos.stdout)?)?;
    assert_eq!(pos_snap.active_host.as_deref(), Some("mbp-m4"));
    assert_eq!(pos_snap.active_lens, "Development");
    assert_eq!(pos_snap.cursor.mode, DebugCursorMode::Scrubbed);
    let pair = pos_snap
        .cursor
        .pinned_pair
        .ok_or("expected pinned comparison pair")?;
    assert!(pair.comparison_ready);
    assert!(pair.target_ms.is_some_and(|t| t > pair.baseline_ms));

    // `--once --json` emits the resolved snapshot JSON cleanly.
    let once_json = cli.run(&["open", uri, "--demo", "--once", "--json"])?;
    assert!(
        once_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&once_json.stderr)
    );
    let sample: baro_core::types::SystemSnapshot = serde_json::from_slice(&once_json.stdout)?;
    assert_eq!(sample.host.id.as_str(), "linux-ml");
    Ok(())
}

#[test]
fn rejects_invalid_uris_and_unknown_hosts_without_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("reject-uri")?;
    for bad in [
        "baro://user@host/linux-ml",
        "baro://host/../etc",
        "baro://host/linux-ml?from=500&to=100",
        "baro://host/linux-ml?cmd=shutdown",
        "https://example.com",
    ] {
        let out = cli.run(&["open", bad, "--demo", "--once", "--debug-state"])?;
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad}");
        assert_eq!(out.stdout, b"");
    }

    let missing_host = cli.run(&[
        "open",
        "baro://host/unknown-machine",
        "--demo",
        "--once",
        "--debug-state",
    ])?;
    assert_eq!(missing_host.status.code(), Some(1));
    assert_eq!(missing_host.stdout, b"");

    let unconfigured = cli.run(&[
        "open",
        "baro://host/unconfigured-peer",
        "--once",
        "--debug-state",
    ])?;
    assert_eq!(unconfigured.status.code(), Some(1));
    assert_eq!(unconfigured.stdout, b"");
    Ok(())
}

#[test]
fn open_report_and_live_host_debug_state_never_leak_endpoints_or_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("redact-debug")?;

    // Offline report introspection works without TTY and reports offline_mode=true.
    let report_path = cli.0.join("saved-incident.json");
    let report = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("offline-lab").map_err(|e| e.to_string())?,
            ..ReportBuildOptions::default()
        },
    )?;
    let _ = save_incident_report_file(&report_path, &report)?;
    let report_str = report_path.to_str().ok_or("utf8 path")?;
    let offline_out = cli.run(&["--open-report", report_str, "--debug-state"])?;
    assert!(
        offline_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&offline_out.stderr)
    );
    let offline_text = String::from_utf8(offline_out.stdout)?;
    let offline_snap = DebugStateSnapshot::from_json_str(&offline_text)?;
    assert!(offline_snap.offline_mode);
    assert_eq!(offline_snap.modal.as_deref(), Some("report_offline"));
    assert_eq!(offline_snap.active_streams.total, 0);
    assert!(!offline_text.contains(report_str));

    // Live TCP host introspection via `-S` and `baro open` never leaks raw `tcp://` or IP:port.
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(9, SimScenario::GamingStutter),
        DaemonConfig::default(),
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let endpoint = format!("tcp://{addr}");
    assert!(
        cli.run(&["hosts", "add", "lab", &endpoint])?
            .status
            .success()
    );

    let direct_out = cli.run(&["-S", &endpoint, "--once", "--debug-state"])?;
    assert!(
        direct_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&direct_out.stderr)
    );
    let direct_text = String::from_utf8(direct_out.stdout)?;
    let direct_snap = DebugStateSnapshot::from_json_str(&direct_text)?;
    assert_eq!(direct_snap.active_host.as_deref(), Some("endpoint"));
    assert!(!direct_text.contains("tcp://"));
    assert!(!direct_text.contains(&addr.to_string()));

    let handoff_out = cli.run(&[
        "open",
        "baro://host/lab?lens=Gaming",
        "--once",
        "--debug-state",
    ])?;
    assert!(
        handoff_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&handoff_out.stderr)
    );
    let handoff_text = String::from_utf8(handoff_out.stdout)?;
    let handoff_snap = DebugStateSnapshot::from_json_str(&handoff_text)?;
    assert_eq!(handoff_snap.active_host.as_deref(), Some("lab"));
    assert_eq!(handoff_snap.active_lens, "Gaming");
    assert!(!handoff_text.contains("tcp://"));
    assert!(!handoff_text.contains(&addr.to_string()));

    server.shutdown();
    let _ = listener.join();
    Ok(())
}

#[test]
fn tui_session_guard_detaches_live_remote_stream_cleanly_within_budget()
-> Result<(), Box<dyn std::error::Error>> {
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(7, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let endpoint = Endpoint::parse(&format!("tcp://{addr}"))?;

    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("lab")?,
            endpoints: vec![endpoint],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_millis(500),
            stream_read_timeout: Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );

    let streams = summarize_debug_streams(
        [&PeerStatus::Connected {
            transport: String::from("tcp"),
            rtt_ms: Some(1),
        }],
        false,
        false,
        false,
    );
    let mut guard = TuiSessionGuard::new(manager, streams);

    // Wait briefly until at least one backfill/tick arrives over the live TCP stream.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut received = false;
    while Instant::now() < deadline {
        if let Some(mgr) = guard.manager_mut()
            && !mgr.drain_updates().is_empty()
        {
            received = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(received, "expected live TCP stream updates before shutdown");
    assert_eq!(guard.active_stream_count(), 1);
    assert!(!guard.is_detached());

    let started = Instant::now();
    let report = guard.detach(ShutdownReason::TuiQuit);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown guard must detach and join remote worker promptly"
    );
    assert_eq!(report.phase, ShutdownPhase::Detached);
    assert_eq!(report.active_streams_before, 1);
    assert_eq!(report.active_remote_streams_before, 1);
    assert_eq!(report.remaining_streams, 0);
    assert!(report.notice.is_some());
    assert!(guard.is_detached());
    assert_eq!(guard.active_stream_count(), 0);

    // Offline TUI state refuses handoff routing without leaving offline mode.
    let mut offline = AppState::new(ThemeKind::Dark);
    let report_doc = IncidentReport::from_snapshots(&[], None, ReportBuildOptions::default())?;
    offline.open_offline_viewer(report_doc, None);
    let req = parse_handoff_uri("baro://host/lab?lens=Compute")?;
    let outcome = apply_handoff_to_tui_state(&mut offline, &req)?;
    assert!(!outcome.applied);
    offline.record_shutdown(report);
    let snap = build_tui_debug_state(&offline, DebugInterface::Tui, None, true);
    assert!(snap.offline_mode);
    assert_eq!(snap.active_streams.total, 0);
    assert!(snap.active_streams.detached);

    server.shutdown();
    let _ = listener.join();
    Ok(())
}
