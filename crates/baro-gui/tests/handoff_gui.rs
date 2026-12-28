#![forbid(unsafe_code)]

use std::fs;
use std::future::Future as _;
use std::net::TcpListener;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use baro_core::handoff::{
    DEBUG_STATE_SCHEMA_ID, DEBUG_STATE_SCHEMA_VERSION, DebugCursorMode, DebugInterface,
    DebugStateSnapshot, ShutdownPhase, ShutdownReason, parse_handoff_uri,
};
use baro_core::hosts::{Endpoint, PeerOrigin, PeerStatus};
use baro_core::pairing::{GapReason, StaleGapMarker};
use baro_core::report::{HostAlias, IncidentReport, ReportBuildOptions, save_incident_report_file};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, HostId, NonNegF32, Pid, ProcessSample};
use baro_gui::actions::CloseWindow;
use baro_gui::handoff::{GuiDebugStateConfig, HandoffUrlQueue, apply_handoff_to_gui_state};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use barod::client::{LivePeerPlan, ManagerConfig, MultiHostManager, PeerSpec, PeerUpdate};
use barod::server::{DaemonConfig, DaemonServer};
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

static GUI_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_gui_test_dir(tag: &str) -> std::io::Result<PathBuf> {
    let seq = GUI_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "baro-gui-handoff-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn mount_handoff_window(
    state: GuiState,
    source: TelemetrySource,
    width_px: f32,
    height_px: f32,
    initial_handoff: Option<&str>,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let parsed_handoff = initial_handoff.and_then(|raw| parse_handoff_uri(raw).ok());
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(width_px), px(height_px)), |window, cx| {
        let mut gui = BaroGuiView::new(state, source, window, cx);
        if let Some(req) = parsed_handoff {
            gui.apply_initial_handoff(req);
        }
        gui
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();
    Ok((view, vcx))
}

fn open_demo_multi_window(
    width_px: f32,
    height_px: f32,
) -> gpui::Result<(Entity<BaroGuiView>, VisualTestContext)> {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 120);
    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 1_000,
        last_tick: Instant::now(),
    };
    mount_handoff_window(state, source, width_px, height_px, None)
}

#[test]
fn gui_debug_state_captures_window_hosts_cursor_gaps_modal_and_handoff()
-> Result<(), Box<dyn std::error::Error>> {
    let (view, mut vcx) = open_demo_multi_window(1120.0, 700.0)?;

    // Inject an explicit workload tagged with BARO_WORKLOAD=oap:run-73 and a stale gap marker.
    let (from_ts, to_ts) = vcx.update_entity(&view, |gui, cx| {
        gui.state.select_host(1); // linux-ml
        let from_ts = gui
            .state
            .history()
            .get(30)
            .map_or(0, |snap| snap.timestamp_ms);
        if let Some(mut latest) = gui.state.history().latest().cloned() {
            latest.timestamp_ms = latest.timestamp_ms.saturating_add(1_000);
            latest.processes.push(ProcessSample {
                pid: Pid::new(9073).unwrap_or(Pid::ONE),
                ppid: 1,
                name: Arc::from("oap-worker"),
                cmdline: Arc::from("oap-worker --run 73"),
                cwd: Some(Arc::from("~/work/oap")),
                session_tag: Some(Arc::from("baro:oap:run-73")),
                cpu_pct: NonNegF32::new(55.0),
                rss: Bytes(512 * 1024 * 1024),
                vram: Bytes(0),
                io_bytes_per_sec: 1_024,
            });
            gui.state.push_local_snapshot(latest);
        }
        let to_ts = gui
            .state
            .history()
            .latest()
            .map_or(0, |snap| snap.timestamp_ms);
        gui.state.apply_peer_update(PeerUpdate::StaleGap {
            host_idx: 1,
            gap: StaleGapMarker {
                from_ts_ms: from_ts,
                to_ts_ms: from_ts.saturating_add(5_000),
                reason: GapReason::SystemSuspendWake,
            },
        });
        cx.notify();
        (from_ts, to_ts)
    });

    let uri =
        format!("baro://host/linux-ml?from={from_ts}&to={to_ts}&lens=Compute&workload=oap:run-73");
    let req = parse_handoff_uri(&uri)?;
    let outcome = vcx.update_entity(&view, |gui, cx| gui.apply_handoff_request(&req, cx));
    assert!(outcome.applied);

    // Open Command Palette modal and refresh to capture rendered window metrics.
    vcx.update_entity(&view, |gui, cx| {
        gui.state.open_palette();
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();

    let snap = vcx.read_entity(&view, |gui, _| gui.debug_state_snapshot());
    let json = snap.to_json_pretty()?;
    let decoded = DebugStateSnapshot::from_json_str(&json)?;
    assert_eq!(decoded.schema, DEBUG_STATE_SCHEMA_ID);
    assert_eq!(decoded.schema_version, DEBUG_STATE_SCHEMA_VERSION);
    assert_eq!(decoded.interface, DebugInterface::Gui);
    let win = decoded.window.ok_or("missing window metrics")?;
    assert!(win.width >= 1000.0);
    assert!(win.height >= 600.0);
    assert_eq!(decoded.active_host.as_deref(), Some("linux-ml"));
    assert_eq!(decoded.hosts.len(), 3);
    assert_eq!(decoded.active_lens, "Compute");
    assert_eq!(
        decoded.selection.workload_id.as_deref(),
        Some("session:baro:oap:run-73")
    );
    assert_eq!(
        decoded.selection.workload_marker.as_deref(),
        Some("oap:run-73")
    );
    assert_eq!(decoded.cursor.mode, DebugCursorMode::Scrubbed);
    let pair = decoded.cursor.pinned_pair.ok_or("missing pinned pair")?;
    assert_eq!(pair.baseline_ms, from_ts);
    assert_eq!(pair.target_ms, Some(to_ts));
    assert!(pair.comparison_ready);
    assert_eq!(decoded.gaps.count, 1);
    assert!(!decoded.offline_mode);
    assert_eq!(decoded.modal.as_deref(), Some("palette"));
    assert_eq!(decoded.active_streams.demo, 3);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}

#[test]
fn offline_report_mode_refuses_handoff_and_q_triggers_clean_offline_shutdown()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_gui_test_dir("offline")?;
    let report_path = dir.join("incident.json");
    let report = IncidentReport::from_snapshots(
        &[],
        None,
        ReportBuildOptions {
            host_alias: HostAlias::new("isolated-host").map_err(|e| e.to_string())?,
            ..ReportBuildOptions::default()
        },
    )?;
    let _ = save_incident_report_file(&report_path, &report)?;

    let mut state = GuiState::with_peers(
        vec![(HostId::new("offline-report")?, PeerStatus::Local)],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    state.open_offline_report_session(&report_path)?;

    let (view, mut vcx) =
        mount_handoff_window(state, TelemetrySource::OfflineReport, 1024.0, 640.0, None)?;

    let before_handoff = vcx.read_entity(&view, |gui, _| gui.handoff_state().cloned());
    assert_eq!(before_handoff, None);

    let req = parse_handoff_uri("baro://host/linux-ml?lens=Compute")?;
    let outcome = vcx.update_entity(&view, |gui, cx| gui.apply_handoff_request(&req, cx));
    assert!(!outcome.applied);
    assert!(
        outcome
            .notice
            .as_deref()
            .is_some_and(|msg| msg.contains("offline"))
    );

    // Offline URL delivery must not mutate stored handoff metadata or session state.
    assert_eq!(
        vcx.read_entity(&view, |gui, _| gui.handoff_state().cloned()),
        before_handoff
    );

    let snap = vcx.read_entity(&view, |gui, _| gui.debug_state_snapshot());
    assert!(snap.offline_mode);
    assert_eq!(snap.modal.as_deref(), Some("report_offline"));
    assert_eq!(snap.active_streams.total, 0);
    assert_eq!(snap.handoff, None);

    // Close the modal with Esc, then press `q` in offline mode to trigger OfflineQuit shutdown.
    vcx.update_entity(&view, |gui, cx| {
        gui.state.close_report_preview();
        cx.notify();
    });
    vcx.refresh()?;
    vcx.simulate_keystrokes("q");
    vcx.run_until_parked();

    let shutdown = vcx.read_entity(&view, |gui, _| gui.shutdown_report().cloned());
    let shutdown = shutdown.ok_or("expected offline shutdown report")?;
    assert_eq!(shutdown.phase, ShutdownPhase::Detached);
    assert_eq!(shutdown.reason, ShutdownReason::OfflineQuit);
    assert_eq!(shutdown.remaining_streams, 0);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

fn open_live_remote_window(
    endpoint: Endpoint,
) -> Result<(Entity<BaroGuiView>, VisualTestContext), Box<dyn std::error::Error>> {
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
    let state = GuiState::with_peers(
        vec![(
            HostId::new("lab")?,
            PeerStatus::Connected {
                transport: String::from("tcp"),
                rtt_ms: Some(1),
            },
        )],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    Ok(mount_handoff_window(
        state,
        TelemetrySource::LiveMulti(manager),
        1120.0,
        700.0,
        None,
    )?)
}

#[test]
fn non_tray_window_close_detaches_live_remote_streams_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(7, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let endpoint = Endpoint::parse(&format!("tcp://{addr}"))?;

    let (view, mut vcx) = open_live_remote_window(endpoint)?;
    assert_eq!(
        vcx.read_entity(&view, |gui, _| gui.active_stream_summary().remote),
        1
    );

    let started = Instant::now();
    vcx.dispatch_action(CloseWindow);
    vcx.run_until_parked();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "window close must detach remote streams promptly"
    );

    let (detached, report, remaining_streams) = vcx.read_entity(&view, |gui, _| {
        (
            gui.is_source_detached(),
            gui.shutdown_report().cloned(),
            gui.active_stream_summary().total,
        )
    });
    assert!(detached);
    assert_eq!(remaining_streams, 0);
    let report = report.ok_or("expected shutdown report on non-tray close")?;
    assert_eq!(report.phase, ShutdownPhase::Detached);
    assert_eq!(report.active_remote_streams_before, 1);
    assert_eq!(report.remaining_streams, 0);
    assert!(report.notice.is_some());

    server.shutdown();
    let _ = listener.join();
    Ok(())
}

#[test]
fn tray_keep_alive_preserves_streams_until_explicit_quit() -> Result<(), Box<dyn std::error::Error>>
{
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(7, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let endpoint = Endpoint::parse(&format!("tcp://{addr}"))?;

    let (tray_view, mut tray_vcx) = open_live_remote_window(endpoint)?;
    tray_vcx.update_entity(&tray_view, |gui, _| gui.set_keep_alive_in_tray(true));
    tray_vcx.dispatch_action(CloseWindow);
    tray_vcx.run_until_parked();

    let (still_attached, tray_report) = tray_vcx.read_entity(&tray_view, |gui, _| {
        (!gui.is_source_detached(), gui.shutdown_report().cloned())
    });
    assert!(still_attached, "tray keep-alive must preserve live streams");
    let tray_report = tray_report.ok_or("expected tray keep-alive report")?;
    assert_eq!(tray_report.phase, ShutdownPhase::KeptAliveInTray);
    assert!(tray_report.kept_alive_in_tray);
    assert_eq!(tray_report.remaining_streams, 1);

    let quit_report = tray_vcx.update_entity(&tray_view, |gui, _| {
        gui.set_keep_alive_in_tray(false);
        gui.detach_sessions_for_shutdown(ShutdownReason::ExplicitQuit)
    });
    assert_eq!(quit_report.phase, ShutdownPhase::Detached);
    assert_eq!(quit_report.remaining_streams, 0);
    assert!(tray_vcx.read_entity(&tray_view, |gui, _| gui.is_source_detached()));

    server.shutdown();
    let _ = listener.join();
    Ok(())
}

#[test]
fn one_shot_debug_state_writes_file_and_url_queue_delivers_fifo()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_gui_test_dir("oneshot")?;
    let out_file = dir.join("gui-debug.json");

    let (view, mut vcx) = open_demo_multi_window(1080.0, 680.0)?;
    vcx.update_entity(&view, |gui, cx| {
        gui.configure_debug_state(GuiDebugStateConfig {
            one_shot: true,
            out_path: Some(out_file.clone()),
            exit_error_slot: None,
        });
        cx.notify();
    });
    vcx.refresh()?;
    vcx.run_until_parked();

    let raw = fs::read_to_string(&out_file)?;
    let parsed = DebugStateSnapshot::from_json_str(&raw)?;
    assert_eq!(parsed.interface, DebugInterface::Gui);
    assert_eq!(parsed.hosts.len(), 3);
    assert!(parsed.window.is_some());

    // Async URL queue starts Pending, wakes on push_all, delivers FIFO, and terminates on close.
    let queue = HandoffUrlQueue::new();
    let waker = Waker::noop();
    let mut task_cx = Context::from_waker(waker);
    let mut pending_recv = pin!(queue.recv());
    assert_eq!(pending_recv.as_mut().poll(&mut task_cx), Poll::Pending);

    queue.push_all([
        String::from("baro://host/linux-ml?lens=Compute"),
        String::from("baro://host/mbp-m4?lens=Development"),
    ]);
    queue.close();

    assert_eq!(
        pending_recv.as_mut().poll(&mut task_cx),
        Poll::Ready(Some(String::from("baro://host/linux-ml?lens=Compute")))
    );
    let mut second_recv = pin!(queue.recv());
    assert_eq!(
        second_recv.as_mut().poll(&mut task_cx),
        Poll::Ready(Some(String::from("baro://host/mbp-m4?lens=Development")))
    );
    let mut closed_recv = pin!(queue.recv());
    assert_eq!(closed_recv.as_mut().poll(&mut task_cx), Poll::Ready(None));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn runtime_handoff_retains_pending_investigation_until_backfill_arrives()
-> Result<(), Box<dyn std::error::Error>> {
    let state = GuiState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("lab")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(1),
                },
            ),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let (view, mut vcx) =
        mount_handoff_window(state, TelemetrySource::Detached, 1120.0, 700.0, None)?;

    // Deliver a runtime `baro://` URL while `lab` still has zero retained frames.
    let req = parse_handoff_uri("baro://host/lab?window=30&lens=Compute&workload=oap:late-1")?;
    let initial = vcx.update_entity(&view, |gui, cx| gui.apply_handoff_request(&req, cx));
    assert!(initial.applied);
    assert_eq!(
        vcx.read_entity(&view, |gui, _| gui.state.active_host_index()),
        1
    );

    // Backfill arrives for `lab` with a matching `BARO_WORKLOAD=oap:late-1` process.
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut frames = sim.preseed_history(120);
    if let Some(last) = frames.last_mut() {
        last.processes.push(ProcessSample {
            pid: Pid::new(9173).unwrap_or(Pid::ONE),
            ppid: 1,
            name: Arc::from("late-worker"),
            cmdline: Arc::from("late-worker"),
            cwd: Some(Arc::from("~/work/late")),
            session_tag: Some(Arc::from("baro:oap:late-1")),
            cpu_pct: NonNegF32::new(60.0),
            rss: Bytes(128 * 1024 * 1024),
            vram: Bytes(0),
            io_bytes_per_sec: 512,
        });
    }
    let applied = vcx.update_entity(&view, |gui, cx| {
        gui.state.apply_peer_update(PeerUpdate::Backfill {
            host_idx: 1,
            frames,
            status: PeerStatus::Connected {
                transport: String::from("tcp"),
                rtt_ms: Some(1),
            },
        });
        let changed = gui.apply_pending_handoff_if_ready();
        cx.notify();
        changed
    });
    assert!(applied, "pending runtime handoff must apply on backfill");

    let snap = vcx.read_entity(&view, |gui, _| gui.debug_state_snapshot());
    assert_eq!(snap.active_host.as_deref(), Some("lab"));
    assert_eq!(snap.active_lens, "Compute");
    assert_eq!(
        snap.selection.workload_id.as_deref(),
        Some("session:baro:oap:late-1")
    );
    assert_eq!(snap.cursor.mode, DebugCursorMode::Scrubbed);
    assert!(
        snap.cursor
            .pinned_pair
            .is_some_and(|pair| pair.comparison_ready)
    );
    Ok(())
}

#[test]
fn gui_shutdown_does_not_block_ui_thread_on_stalled_remote_endpoint()
-> Result<(), Box<dyn std::error::Error>> {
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
    let state = GuiState::with_peers(
        vec![(HostId::new("stalled")?, PeerStatus::Connecting)],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let (view, mut vcx) = mount_handoff_window(
        state,
        TelemetrySource::LiveMulti(manager),
        1120.0,
        700.0,
        None,
    )?;

    std::thread::sleep(Duration::from_millis(60));
    let started = Instant::now();
    vcx.dispatch_action(CloseWindow);
    vcx.run_until_parked();
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "UI close must never block behind a 3s stalled connect (elapsed: {:?})",
        started.elapsed()
    );
    assert!(vcx.read_entity(&view, |gui, _| gui.is_source_detached()));

    drop(blackhole);
    Ok(())
}

#[test]
fn gui_debug_state_output_errors_propagate_for_oneshot_and_surface_for_continuous()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_gui_test_dir("unwritable")?;

    // One-shot write to an existing directory must record an exit error in the slot.
    let exit_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (view_one, mut vcx_one) = open_demo_multi_window(1080.0, 680.0)?;
    vcx_one.update_entity(&view_one, |gui, cx| {
        gui.configure_debug_state(GuiDebugStateConfig {
            one_shot: true,
            out_path: Some(dir.clone()),
            exit_error_slot: Some(Arc::clone(&exit_slot)),
        });
        cx.notify();
    });
    vcx_one.refresh()?;
    vcx_one.run_until_parked();

    let recorded = exit_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        recorded.is_some(),
        "one-shot debug-state failure must populate exit error slot"
    );
    assert!(vcx_one.read_entity(&view_one, |gui, _| gui.last_debug_state_error().is_some()));

    // Continuous write to an existing directory must surface error + user notice cleanly.
    let (view_cont, mut vcx_cont) = open_demo_multi_window(1080.0, 680.0)?;
    vcx_cont.update_entity(&view_cont, |gui, cx| {
        gui.configure_debug_state(GuiDebugStateConfig {
            one_shot: false,
            out_path: Some(dir.clone()),
            exit_error_slot: None,
        });
        cx.notify();
    });
    vcx_cont.refresh()?;
    vcx_cont.run_until_parked();

    let (err_msg, notice) = vcx_cont.read_entity(&view_cont, |gui, _| {
        (
            gui.last_debug_state_error().map(str::to_owned),
            gui.state.host_notice.clone(),
        )
    });
    assert!(err_msg.is_some());
    assert!(notice.is_some());

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn hostless_pending_handoff_stays_bound_to_original_peer_origin_and_unavailable_surfaces_notice()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim_a = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let frames_a = sim_a.preseed_history(120);
    let mut sim_b = SimCollector::with_scenario(11, SimScenario::AgentsMemory);
    let frames_b = sim_b.preseed_history(120);

    // Host A ("alpha") starts empty; Host B ("beta") is already populated.
    let mut state = GuiState::with_peers(
        vec![
            (
                HostId::new("alpha")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(1),
                },
            ),
            (
                HostId::new("beta")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(2),
                },
            ),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: frames_b,
        status: PeerStatus::Connected {
            transport: String::from("tcp"),
            rtt_ms: Some(2),
        },
    });

    let (view, mut vcx) =
        mount_handoff_window(state, TelemetrySource::Detached, 1120.0, 700.0, None)?;

    // Queue a hostless investigation on empty host A ("alpha").
    let hostless_req = parse_handoff_uri("baro://open?window=30&lens=Compute")?;
    let outcome = vcx.update_entity(&view, |gui, cx| {
        gui.apply_handoff_request(&hostless_req, cx)
    });
    assert!(outcome.applied);

    // Switch to already-populated host B ("beta") before A gets backfill: B must NOT consume A's request.
    let beta_consumed = vcx.update_entity(&view, |gui, cx| {
        gui.state.select_host(1);
        let applied = gui.apply_pending_handoff_if_ready();
        cx.notify();
        applied
    });
    assert!(
        !beta_consumed,
        "host B must not consume a hostless investigation bound to host A"
    );
    assert_eq!(
        vcx.read_entity(&view, |gui, _| gui.debug_state_snapshot().cursor.mode),
        DebugCursorMode::Live
    );

    // Backfill arrives for A; switch back to A -> A consumes and applies the pending investigation.
    let alpha_consumed = vcx.update_entity(&view, |gui, cx| {
        gui.state.apply_peer_update(PeerUpdate::Backfill {
            host_idx: 0,
            frames: frames_a,
            status: PeerStatus::Connected {
                transport: String::from("tcp"),
                rtt_ms: Some(1),
            },
        });
        gui.state.select_host(0);
        let applied = gui.apply_pending_handoff_if_ready();
        cx.notify();
        applied
    });
    assert!(
        alpha_consumed,
        "host A must consume its bound pending investigation"
    );
    let snap = vcx.read_entity(&view, |gui, _| gui.debug_state_snapshot());
    assert_eq!(snap.active_host.as_deref(), Some("alpha"));
    assert_eq!(snap.cursor.mode, DebugCursorMode::Scrubbed);
    assert!(snap.cursor.pinned_pair.is_some_and(|p| p.comparison_ready));

    // Unavailable explicit timestamp in GUI visibly populates `state.handoff_notice`.
    let miss_req = parse_handoff_uri("baro://open?from=1765320118999")?;
    let miss = vcx.update_entity(&view, |gui, cx| gui.apply_handoff_request(&miss_req, cx));
    assert!(!miss.applied);
    let notice = vcx.read_entity(&view, |gui, _| gui.state.handoff_notice.clone());
    assert!(
        notice
            .as_deref()
            .is_some_and(|n| n.contains("1765320118999") && n.contains("unavailable"))
    );
    Ok(())
}

#[test]
fn next_valid_handoff_clears_only_the_previous_handoff_notice()
-> Result<(), Box<dyn std::error::Error>> {
    let mut sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    for frame in sim.preseed_history(120) {
        state.push_local_snapshot(frame);
    }
    let valid_ts = state.history().get(30).ok_or("frame 30")?.timestamp_ms;
    let host_before = state.active_host_index();
    let host_notice = "Could not write debug state output file";
    state.host_notice = Some(String::from(host_notice));
    let valid = parse_handoff_uri(&format!("baro://open?from={valid_ts}"))?;

    for (uri, expected) in [
        (
            "baro://open?from=1765320118999",
            "Sample unavailable at 1765320118999 ms",
        ),
        ("baro://host/not-configured", "not-configured"),
    ] {
        let failed = apply_handoff_to_gui_state(&mut state, &parse_handoff_uri(uri)?, false);
        assert!(!failed.applied, "{uri}");
        let handoff_notice = state.handoff_notice.clone().ok_or("handoff notice")?;
        assert!(handoff_notice.contains(expected), "{handoff_notice}");
        assert_eq!(state.host_notice.as_deref(), Some(host_notice));
        let rendered = state.active_notice().ok_or("active notice")?.into_owned();
        assert!(
            rendered.contains(&handoff_notice) && rendered.contains(host_notice),
            "{rendered}"
        );

        assert!(apply_handoff_to_gui_state(&mut state, &valid, false).applied);
        assert_eq!(state.active_host_index(), host_before);
        assert_eq!(state.handoff_notice, None);
        assert_eq!(state.host_notice.as_deref(), Some(host_notice));
    }
    Ok(())
}

#[test]
fn automatic_host_removal_clears_handoff_notice_and_keeps_removal_notice()
-> Result<(), Box<dyn std::error::Error>> {
    let local = (HostId::new("local")?, PeerStatus::Local);
    let mut state = GuiState::with_peers(
        vec![local.clone(), (HostId::new("alpha")?, PeerStatus::Local)],
        1,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    let failed = apply_handoff_to_gui_state(
        &mut state,
        &parse_handoff_uri("baro://host/not-configured")?,
        false,
    );
    assert!(!failed.applied);
    assert!(state.handoff_notice.is_some());

    state.reconcile_live_peers(&LivePeerPlan {
        specs: Vec::new(),
        initial_slots: vec![local],
        origins: vec![PeerOrigin::Local],
        active_idx: 0,
    });
    assert_eq!(state.active_host_index(), 0);
    assert_eq!(state.handoff_notice, None);
    assert_eq!(
        state.active_notice().as_deref(),
        Some("Switched to local: host 'alpha' was removed")
    );
    Ok(())
}
