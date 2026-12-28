#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use baro_core::handoff::{
    DEBUG_REDACTED, DEBUG_STATE_SCHEMA_ID, DEBUG_STATE_SCHEMA_VERSION, DebugCursorMode,
    DebugInterface, DebugStateSnapshot, HandoffError, HandoffRouteKind, ShutdownPhase,
    ShutdownReason, parse_handoff_uri, summarize_debug_streams,
};
use baro_core::hosts::{Endpoint, PeerStatus};
use baro_core::report::{HostAlias, IncidentReport, ReportBuildOptions, save_incident_report_file};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, HealthState, HostId, NonNegF32, Pid, ProcessSample};
use baro_tui::app::AppState;
use baro_tui::handoff_cli::{
    TuiSessionGuard, apply_handoff_to_tui_state, build_tui_debug_state,
    sync_tui_debug_state_write_result,
};
use baro_tui::theme::{ThemeKind, ThemePalette};
use baro_tui::ui;
use barod::client::{ManagerConfig, MultiHostManager, PeerSpec};
use barod::server::{DaemonConfig, DaemonServer};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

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

#[test]
fn debug_state_allowlist_redacts_filters_paths_credentials_and_opaque_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(5);
    if let Some(last) = frames.last_mut() {
        last.processes.push(ProcessSample {
            pid: Pid::new(9099).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::from("secret-worker"),
            cmdline: Arc::from("worker --token=abc123 /custom/secret/path"),
            cwd: Some(Arc::from("/custom/secret/path")),
            session_tag: Some(Arc::from("alice@secret.internal")),
            cpu_pct: NonNegF32::new(75.0),
            rss: Bytes(256 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 1024,
        });
    }
    let mut state = AppState::with_history(
        frames,
        baro_tui::theme::ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.filter_text = String::from("/custom/secret/path token=abc123 alice@secret.internal");
    state.selected_workload_id = Some(String::from("session:alice@secret.internal"));

    let snap = build_tui_debug_state(&state, DebugInterface::Tui, None, false);
    let json = snap.to_json_pretty()?;
    assert!(snap.selection.filter_active);
    assert_eq!(snap.selection.filter_len, state.filter_text.chars().count());
    assert_eq!(snap.selection.workload_id.as_deref(), Some(DEBUG_REDACTED));
    assert!(!json.contains("/custom/secret/path"));
    assert!(!json.contains("token=abc123"));
    assert!(!json.contains("alice@secret.internal"));
    assert!(!json.contains("filter_text"));
    Ok(())
}

#[test]
fn expired_explicit_timestamps_report_unavailable_and_unwritable_output_fails_nonzero()
-> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("expired-and-io")?;
    let out = cli.run(&[
        "open",
        "baro://host/linux-ml?from=1000&to=2000",
        "--demo",
        "--once",
        "--debug-state",
    ])?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let snap = DebugStateSnapshot::from_json_str(&String::from_utf8(out.stdout)?)?;
    assert_eq!(snap.cursor.mode, DebugCursorMode::Live);
    assert_eq!(snap.cursor.pinned_pair, None);
    let handoff = snap.handoff.ok_or("missing handoff metadata")?;
    assert!(!handoff.applied);
    assert!(
        handoff
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("unavailable"))
    );

    // Writing `--debug-state-out` to an existing directory must exit non-zero and report error.
    let dir_str = cli.0.to_str().ok_or("utf8 dir")?;
    let fail_out = cli.run(&[
        "--demo",
        "--once",
        "--debug-state",
        "--debug-state-out",
        dir_str,
    ])?;
    assert!(!fail_out.status.success());
    assert_ne!(fail_out.stderr, b"");
    Ok(())
}

#[cfg(unix)]
#[test]
fn local_cli_handoff_resolves_window_against_retained_daemon_history()
-> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("local-backfill")?;
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let preseed = sim.preseed_history(120);
    let from_ts = preseed.get(30).ok_or("frame 30")?.timestamp_ms;
    let to_ts = preseed.get(90).ok_or("frame 90")?.timestamp_ms;

    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 60_000,
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let listener = server.serve_unix(&cli.0.join("baro/barod.sock"))?;

    let win_out = cli.run(&["open", "baro://open?window=30", "--debug-state"])?;
    assert!(
        win_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&win_out.stderr)
    );
    let win_snap = DebugStateSnapshot::from_json_str(&String::from_utf8(win_out.stdout)?)?;
    assert_eq!(win_snap.cursor.history_len, 120);
    assert_eq!(win_snap.cursor.mode, DebugCursorMode::Scrubbed);
    assert!(
        win_snap
            .cursor
            .pinned_pair
            .is_some_and(|pair| pair.comparison_ready)
    );

    let exact_uri = format!("baro://open?from={from_ts}&to={to_ts}");
    let exact_out = cli.run(&["open", &exact_uri, "--debug-state"])?;
    assert!(
        exact_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&exact_out.stderr)
    );
    let exact_snap = DebugStateSnapshot::from_json_str(&String::from_utf8(exact_out.stdout)?)?;
    let pair = exact_snap
        .cursor
        .pinned_pair
        .ok_or("expected exact pinned pair from local daemon history")?;
    assert_eq!(pair.baseline_ms, from_ts);
    assert_eq!(pair.target_ms, Some(to_ts));
    assert!(pair.comparison_ready);

    server.shutdown();
    let _ = listener.join();
    Ok(())
}

#[test]
fn tui_session_guard_detaches_promptly_when_remote_endpoint_is_stalled()
-> Result<(), Box<dyn std::error::Error>> {
    // Blackhole listener accepts TCP connections and never replies, stalling the 3s handshake.
    let blackhole = TcpListener::bind("127.0.0.1:0")?;
    let addr = blackhole.local_addr()?;
    let endpoint = Endpoint::parse(&format!("tcp://{addr}"))?;

    let manager = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("stalled")?,
            endpoints: vec![endpoint],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(3),
            stream_read_timeout: Duration::from_secs(3),
            ..ManagerConfig::default()
        },
    );
    let streams = summarize_debug_streams([&PeerStatus::Connecting], false, false, false);
    let mut guard =
        TuiSessionGuard::new(manager, streams).with_detach_budget(Duration::from_millis(120));

    // Give the worker thread a moment to enter the stalled TCP handshake.
    std::thread::sleep(Duration::from_millis(60));
    let started = Instant::now();
    let report = guard.detach(ShutdownReason::TuiQuit);
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "stalled peer must not block TUI teardown for the 3s handshake timeout (elapsed: {:?})",
        started.elapsed()
    );
    assert_eq!(report.phase, ShutdownPhase::Detached);
    assert_eq!(report.remaining_streams, 0);
    assert!(guard.is_detached());

    drop(blackhole);
    Ok(())
}

#[test]
fn cli_redacts_opaque_and_ip_port_workload_markers_and_rejects_unavailable_once()
-> Result<(), Box<dyn std::error::Error>> {
    let cli = CliSandbox::new("marker-and-once")?;

    for blocked in ["rex:block:1234", "10.1.2.3:47621"] {
        let uri = format!("baro://host/linux-ml?lens=Compute&workload={blocked}");
        let out = cli.run(&["open", &uri, "--demo", "--once", "--debug-state"])?;
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout)?;
        let snap = DebugStateSnapshot::from_json_str(&text)?;
        assert!(!text.contains(blocked), "JSON leaked {blocked}: {text}");
        assert_eq!(
            snap.selection.workload_marker.as_deref(),
            Some(DEBUG_REDACTED)
        );
        let handoff = snap.handoff.ok_or("missing handoff")?;
        assert_eq!(handoff.requested_workload.as_deref(), Some(DEBUG_REDACTED));
        assert!(
            handoff
                .notice
                .as_deref()
                .is_some_and(|n| !n.contains(blocked) && n.contains(DEBUG_REDACTED))
        );
    }

    for valid in ["baro:build-1", "oap:run-42", "cargo"] {
        let uri = format!("baro://host/linux-ml?lens=Compute&workload={valid}");
        let out = cli.run(&["open", &uri, "--demo", "--once", "--debug-state"])?;
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let snap = DebugStateSnapshot::from_json_str(&String::from_utf8(out.stdout)?)?;
        assert_eq!(snap.selection.workload_marker.as_deref(), Some(valid));
    }

    // Ordinary `--once --json` must exit non-zero without printing latest sample when exact `from` is missing.
    let miss = cli.run(&[
        "open",
        "baro://open?from=1765320118999",
        "--demo",
        "--once",
        "--json",
    ])?;
    assert!(!miss.status.success());
    assert_eq!(miss.stdout, b"");
    let err = String::from_utf8(miss.stderr)?;
    assert!(
        err.contains("1765320118999") && err.contains("unavailable"),
        "{err}"
    );

    // Interactive TUI state also surfaces unavailable timestamp visibly in `host_notice`.
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(10);
    let mut tui_state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    let req = parse_handoff_uri("baro://open?from=1765320118999")?;
    let outcome = apply_handoff_to_tui_state(&mut tui_state, &req)?;
    assert!(!outcome.applied);
    assert!(
        tui_state
            .active_notice()
            .is_some_and(|n| n.contains("1765320118999") && n.contains("unavailable"))
    );
    Ok(())
}

#[test]
fn with_history_preserves_full_900_frame_backfill_and_detach_without_joining_is_nonblocking()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames = sim.preseed_history(900);
    let oldest_ts = frames.first().ok_or("frame 0")?.timestamp_ms;
    let latest_ts = frames.last().ok_or("frame 899")?.timestamp_ms;

    let mut state = AppState::with_history(frames, ThemePalette::from_kind(ThemeKind::Dark));
    assert_eq!(state.history.len(), 900);
    let uri = format!("baro://open?from={oldest_ts}&to={latest_ts}");
    let req = parse_handoff_uri(&uri)?;
    let outcome = apply_handoff_to_tui_state(&mut state, &req)?;
    assert!(outcome.applied);
    assert_eq!(
        state.pinned_baseline().map(|p| p.timestamp_ms),
        Some(oldest_ts)
    );

    // `detach_without_joining()` returns immediately (<50ms) even on a 3s stalled TCP listener.
    let blackhole = TcpListener::bind("127.0.0.1:0")?;
    let addr = blackhole.local_addr()?;
    let stalled_mgr = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("stalled-fallback")?,
            endpoints: vec![Endpoint::parse(&format!("tcp://{addr}"))?],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_secs(3),
            stream_read_timeout: Duration::from_secs(3),
            ..ManagerConfig::default()
        },
    );
    std::thread::sleep(Duration::from_millis(40));
    let started = Instant::now();
    stalled_mgr.detach_without_joining();
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "detach_without_joining must not block on stalled worker (elapsed: {:?})",
        started.elapsed()
    );
    drop(blackhole);

    // `signal_shutdown()` flips worker stop flag so a responsive remote worker closes cleanly.
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(7, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let (live_addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let live_mgr = MultiHostManager::start_with_config(
        vec![PeerSpec::Remote {
            label: HostId::new("live-signal")?,
            endpoints: vec![Endpoint::parse(&format!("tcp://{live_addr}"))?],
        }],
        ManagerConfig {
            handshake_timeout: Duration::from_millis(500),
            stream_read_timeout: Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );
    let stop_started = Instant::now();
    live_mgr.signal_shutdown();
    drop(live_mgr);
    assert!(stop_started.elapsed() < Duration::from_secs(1));
    server.shutdown();
    let _ = listener.join();
    Ok(())
}

fn render_tui_text(state: &AppState, cols: u16, rows: u16) -> String {
    let backend = TestBackend::new(cols, rows);
    let Ok(mut terminal) = Terminal::new(backend);
    let Ok(_) = terminal.draw(|frame| ui::render(frame, state));
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..rows {
        for x in 0..cols {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn tui_debug_state_notice_surfaces_in_live_and_offline_views_and_clears_on_recovery()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut live = AppState::with_history(
        sim.preseed_history(5),
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    let mut last_err: Option<String> = None;

    assert!(sync_tui_debug_state_write_result(
        &mut live,
        Err(HandoffError::Io(String::from("permission denied"))),
        &mut last_err
    ));
    assert!(!sync_tui_debug_state_write_result(
        &mut live,
        Err(HandoffError::Io(String::from("permission denied"))),
        &mut last_err
    ));
    let live_err_screen = render_tui_text(&live, 100, 30);
    assert!(
        live_err_screen.contains("Could not write debug state output file"),
        "live screen missing error notice:\n{live_err_screen}"
    );
    assert!(sync_tui_debug_state_write_result(
        &mut live,
        Ok(()),
        &mut last_err
    ));
    assert_eq!(last_err, None);
    let live_ok_screen = render_tui_text(&live, 100, 30);
    assert!(!live_ok_screen.contains("Could not write debug state output file"));

    // Offline report viewer also visibly renders `debug_state_notice` and clears it on recovery.
    let mut offline = AppState::new(ThemeKind::Dark);
    let doc = IncidentReport::from_snapshots(&[], None, ReportBuildOptions::default())?;
    offline.open_offline_viewer(doc, None);
    assert!(sync_tui_debug_state_write_result(
        &mut offline,
        Err(HandoffError::Io(String::from("read-only fs"))),
        &mut last_err
    ));
    let offline_err_screen = render_tui_text(&offline, 100, 30);
    assert!(
        offline_err_screen.contains("Could not write debug state output file"),
        "offline report screen missing error notice:\n{offline_err_screen}"
    );
    assert!(sync_tui_debug_state_write_result(
        &mut offline,
        Ok(()),
        &mut last_err
    ));
    let offline_ok_screen = render_tui_text(&offline, 100, 30);
    assert!(!offline_ok_screen.contains("Could not write debug state output file"));
    Ok(())
}

#[test]
fn narrow_tui_shows_debug_state_notice_beside_active_anomaly()
-> Result<(), Box<dyn std::error::Error>> {
    const NOTICE: &str = "Could not write debug state output file";
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    // The simulated stall comes and goes, so end the history on a frame where it is active.
    let mut frames = sim.preseed_history(120);
    let (mut state, anomaly) = loop {
        let state =
            AppState::with_history(frames.clone(), ThemePalette::from_kind(ThemeKind::Dark));
        let active = state
            .evaluated()
            .and_then(|eval| eval.anomaly.clone())
            .filter(|anomaly| anomaly.state >= HealthState::Pressured);
        if let Some(anomaly) = active {
            break (state, anomaly);
        }
        frames.pop().ok_or("scenario must raise an anomaly")?;
    };
    let baseline = render_tui_text(&state, 58, 16);
    assert!(baseline.contains(&anomaly.title), "{baseline}");

    state.debug_state_notice = Some(String::from(NOTICE));
    for rows in [15, 16, 17, 18, 24] {
        let screen = render_tui_text(&state, 58, rows);
        assert!(screen.contains(NOTICE), "58x{rows}:\n{screen}");
        assert!(screen.contains(&anomaly.title), "58x{rows}:\n{screen}");
    }
    // Too short for a second status row, so the write failure takes the only one.
    for rows in 12..15 {
        let screen = render_tui_text(&state, 58, rows);
        assert!(screen.contains(NOTICE), "58x{rows}:\n{screen}");
    }

    // An open comparison and inspector must not reclaim the notice row.
    let latest = state.history.len() - 1;
    state.set_scrub_index(Some(0));
    assert!(state.pin_baseline());
    state.set_scrub_index(Some(latest));
    state.inspector_open = true;
    assert!(state.has_comparison_state());
    let screen = render_tui_text(&state, 58, 16);
    assert!(screen.contains(NOTICE), "comparison + inspector:\n{screen}");
    Ok(())
}

#[test]
fn report_preview_shows_report_status_and_debug_state_notice_together()
-> Result<(), Box<dyn std::error::Error>> {
    const NOTICE: &str = "Could not write debug state output file";
    const STATUS: &str = "Reopen failed: invalid report";
    let mut state = AppState::new(ThemeKind::Dark);
    let doc = IncidentReport::from_snapshots(&[], None, ReportBuildOptions::default())?;
    state.open_offline_viewer(doc, None);
    state.report_status = Some(String::from(STATUS));
    state.debug_state_notice = Some(String::from(NOTICE));

    for (cols, rows) in [(100, 30), (58, 16)] {
        let screen = render_tui_text(&state, cols, rows);
        let row_of = |needle: &str| screen.lines().position(|line| line.contains(needle));
        let status_row = row_of(STATUS).ok_or_else(|| format!("missing status:\n{screen}"))?;
        let notice_row = row_of(NOTICE).ok_or_else(|| format!("missing notice:\n{screen}"))?;
        assert_eq!(notice_row, status_row + 1, "{cols}x{rows}:\n{screen}");
    }
    Ok(())
}
