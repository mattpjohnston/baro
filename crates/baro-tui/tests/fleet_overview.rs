//! End-to-end tests for Fleet Overview CLI (`baro fleet`), interactive TUI (`F`),
//! selection stability, cross-interface verdict agreement, and narrow `58x24` rendering (`#34`).
#![forbid(unsafe_code)]

mod common;

use std::net::TcpListener;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::collector::{CollectError, Collector};
use baro_core::fleet::{
    FLEET_SNAPSHOT_SCHEMA, FleetConnection, FleetConnectionKind, FleetSnapshot, FleetSort,
    epoch_ms_now,
};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerOrigin, PeerStatus};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::fleet_cli::{
    CliFleetSort, EXIT_ATTENTION, EXIT_OK, EXIT_USAGE, FleetArgs, emit_fleet_snapshot,
    run_fleet_action,
};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::client::{LivePeerPlan, PeerSpec};
use barod::fleet::{FleetProbeOptions, LocalProbeMode, probe_fleet};
use barod::server::{DaemonConfig, DaemonServer};
use common::{assert_no_box_corners, render_to_string};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct FixedCollector(SystemSnapshot);

impl Collector for FixedCollector {
    fn collect(&mut self) -> Result<SystemSnapshot, CollectError> {
        Ok(self.0.clone())
    }
}

fn press(state: &mut AppState, code: KeyCode) -> LoopAction {
    state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn press_ctrl(state: &mut AppState, ch: char) -> LoopAction {
    state.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
}

fn tui_test_snapshot(
    scenario: SimScenario,
    seed: u64,
    tick: usize,
    ts_ms: u64,
) -> Result<SystemSnapshot, String> {
    let mut frames = SimCollector::with_scenario(seed, scenario).preseed_history(tick + 1);
    let mut snap = frames.pop().ok_or_else(|| String::from("empty preseed"))?;
    snap.timestamp_ms = ts_ms;
    snap.host.hardware_summary = String::from("TUI fleet test host");
    Ok(snap)
}

fn assert_narrow_58_frame(rendered: &str) {
    assert_no_box_corners(rendered);
    for line in rendered.lines() {
        assert!(
            line.chars().count() <= 58,
            "line exceeded 58 columns ({} cols): {line:?}",
            line.chars().count()
        );
        assert!(
            !line
                .split_whitespace()
                .any(|w| w.len() > 3 && w.chars().all(|c| c.is_ascii_uppercase())),
            "ALL-CAPS label detected in: {line:?}"
        );
    }
    assert!(
        rendered.contains('─'),
        "hairline divider expected in:\n{rendered}"
    );
}

#[test]
fn cli_demo_multi_host_json_text_sort_filter_and_validation() -> TestResult {
    let mut out = Vec::new();
    run_fleet_action(
        &FleetArgs {
            json: true,
            sort: CliFleetSort::Name,
            filter: String::new(),
            timeout_ms: 2_000,
            demo_multi_host: true,
        },
        &mut out,
    )?;
    let snap: FleetSnapshot = serde_json::from_slice(&out)?;
    assert_eq!(snap.schema, FLEET_SNAPSHOT_SCHEMA);
    assert_eq!(snap.recommended_exit_code(), EXIT_OK);
    assert_eq!(snap.sort, FleetSort::Name);
    let names: Vec<&str> = snap.hosts.iter().map(|h| h.label.as_str()).collect();
    assert_eq!(names, vec!["linux-ml", "mbp-m4", "win-gaming"]);

    let mut cpu_out = Vec::new();
    run_fleet_action(
        &FleetArgs {
            json: true,
            sort: CliFleetSort::Cpu,
            filter: String::new(),
            timeout_ms: 2_000,
            demo_multi_host: true,
        },
        &mut cpu_out,
    )?;
    let cpu_snap: FleetSnapshot = serde_json::from_slice(&cpu_out)?;
    assert_eq!(
        cpu_snap.hosts.first().map(|h| h.label.as_str()),
        Some("linux-ml")
    );

    let mut text_out = Vec::new();
    run_fleet_action(
        &FleetArgs {
            json: false,
            sort: CliFleetSort::Attention,
            filter: String::from("win-gaming"),
            timeout_ms: 2_000,
            demo_multi_host: true,
        },
        &mut text_out,
    )?;
    let text = String::from_utf8(text_out)?;
    assert!(text.contains("win-gaming"));
    assert!(!text.contains("linux-ml"));
    assert_no_box_corners(&text);

    let mut err_out = Vec::new();
    let bad_timeout = run_fleet_action(
        &FleetArgs {
            json: true,
            sort: CliFleetSort::Attention,
            filter: String::new(),
            timeout_ms: 0,
            demo_multi_host: true,
        },
        &mut err_out,
    );
    assert_eq!(bad_timeout.err().map(|e| e.exit_code), Some(EXIT_USAGE));
    let err_json: serde_json::Value = serde_json::from_slice(&err_out)?;
    assert_eq!(
        err_json
            .get("exit_code")
            .and_then(serde_json::Value::as_u64),
        Some(2)
    );
    assert_eq!(
        err_json
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(serde_json::Value::as_str),
        Some("usage")
    );

    let mut bad_filter_out = Vec::new();
    let bad_filter = run_fleet_action(
        &FleetArgs {
            json: false,
            sort: CliFleetSort::Attention,
            filter: String::from("bad\nfilter"),
            timeout_ms: 2_000,
            demo_multi_host: true,
        },
        &mut bad_filter_out,
    );
    assert_eq!(bad_filter.err().map(|e| e.exit_code), Some(EXIT_USAGE));
    Ok(())
}

fn registry_with_tcp_peers(
    entries: &[(&str, u16, bool)],
) -> Result<HostRegistry, Box<dyn std::error::Error>> {
    let mut registry = HostRegistry::default();
    for &(label, port, inactive) in entries {
        registry.upsert(HostEntry {
            label: HostId::new(label)?,
            endpoints: vec![Endpoint::Tcp {
                host: String::from("127.0.0.1"),
                port,
            }],
            icon: None,
        });
        if inactive {
            registry.mark_inactive(label);
        }
    }
    Ok(registry)
}

#[test]
fn mixed_fleet_probe_and_cross_interface_verdict_agreement() -> TestResult {
    let ts_now = epoch_ms_now();
    let local_snap = tui_test_snapshot(SimScenario::MlDataloader, 7, 119, ts_now)?;
    let pressured_snap = tui_test_snapshot(SimScenario::AgentsMemory, 11, 80, ts_now)?;

    let cap = NonZeroUsize::new(16).ok_or("nonzero cap")?;
    let pressured_srv = DaemonServer::spawn(
        FixedCollector(pressured_snap.clone()),
        DaemonConfig {
            tick_ms: 1_000,
            history_capacity: cap,
            ..DaemonConfig::default()
        },
    )?;
    let (pressured_addr, _pressured_handle) = pressured_srv.serve_tcp("127.0.0.1:0")?;
    let refused_port = {
        let l = TcpListener::bind("127.0.0.1:0")?;
        l.local_addr()?.port()
    };
    let blackhole = TcpListener::bind("127.0.0.1:0")?;
    let blackhole_port = blackhole.local_addr()?.port();
    let _blackhole_t = thread::spawn(move || {
        if let Ok((_s, _)) = blackhole.accept() {
            thread::sleep(Duration::from_secs(5));
        }
    });
    let inactive_listener = TcpListener::bind("127.0.0.1:0")?;
    let inactive_port = inactive_listener.local_addr()?.port();
    let _ = inactive_listener.set_nonblocking(true);
    let inactive_dials = Arc::new(AtomicUsize::new(0));
    let dials_c = Arc::clone(&inactive_dials);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let watcher = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            if inactive_listener.accept().is_ok() {
                dials_c.fetch_add(1, Ordering::Relaxed);
            }
            thread::sleep(Duration::from_millis(10));
        }
    });

    let reg = registry_with_tcp_peers(&[
        ("pressured-box", pressured_addr.port(), false),
        ("offline-box", refused_port, false),
        ("slow-blackhole", blackhole_port, false),
        ("inactive-restored", inactive_port, true),
    ])?;

    let t0 = Instant::now();
    let cli_fleet = probe_fleet(
        &reg,
        &FleetProbeOptions {
            timeout: Duration::from_millis(300),
            local: LocalProbeMode::StaticSnapshot {
                label: HostId::new("local")?,
                snapshot: Box::new(local_snap.clone()),
                connection: FleetConnection {
                    kind: FleetConnectionKind::Local,
                    transport: Some(String::from("local")),
                    rtt_ms: None,
                    detail: None,
                },
            },
            include_inactive: true,
            sort: FleetSort::Attention,
            filter: String::new(),
        },
    );
    let elapsed = t0.elapsed();

    stop.store(true, Ordering::Relaxed);
    let _ = watcher.join();
    pressured_srv.shutdown();

    assert!(
        elapsed < Duration::from_millis(1_500),
        "elapsed: {elapsed:?}"
    );
    assert_eq!(inactive_dials.load(Ordering::Relaxed), 0);

    let mut json_buf = Vec::new();
    let cli_err = emit_fleet_snapshot(&cli_fleet, true, &mut json_buf);
    assert_eq!(cli_err.err().map(|e| e.exit_code), Some(EXIT_ATTENTION));
    let parsed: FleetSnapshot = serde_json::from_slice(&json_buf)?;
    assert_eq!(parsed.hosts.len(), 5);

    assert_tui_matches_cli_verdicts(reg, local_snap, pressured_snap, ts_now, &cli_fleet)
}

fn assert_tui_matches_cli_verdicts(
    reg: HostRegistry,
    local_snap: SystemSnapshot,
    pressured_snap: SystemSnapshot,
    ts_now: u64,
    cli_fleet: &FleetSnapshot,
) -> TestResult {
    let mut tui = AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("pressured-box")?,
                PeerStatus::Connected {
                    rtt_ms: Some(2),
                    transport: String::from("tcp"),
                },
            ),
            (
                HostId::new("offline-box")?,
                PeerStatus::Reconnecting {
                    last_error: Some(String::from("Connection refused")),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_host_registry(reg);
    tui.push_peer_snapshot(0, local_snap);
    tui.push_peer_snapshot(1, pressured_snap);
    let tui_fleet = tui.fleet_snapshot_at(ts_now);

    for name in ["local", "pressured-box", "offline-box", "inactive-restored"] {
        let cli_row = cli_fleet
            .hosts
            .iter()
            .find(|r| r.label.as_str() == name)
            .ok_or("missing cli row")?;
        let tui_row = tui_fleet
            .hosts
            .iter()
            .find(|r| r.label.as_str() == name)
            .ok_or("missing tui row")?;
        assert_eq!(cli_row.state, tui_row.state, "state mismatch for {name}");
        assert_eq!(cli_row.pressure.domain, tui_row.pressure.domain);
        assert_eq!(cli_row.pressure.compact, tui_row.pressure.compact);
        assert_eq!(cli_row.cpu_pct, tui_row.cpu_pct);
    }
    Ok(())
}

fn build_mixed_tui_state() -> Result<AppState, Box<dyn std::error::Error>> {
    let ts_now = epoch_ms_now();
    let healthy_local = tui_test_snapshot(SimScenario::MlDataloader, 7, 119, ts_now)?;
    let stalled_peer = tui_test_snapshot(SimScenario::MlDataloader, 7, 80, ts_now)?;
    let pressured_peer = tui_test_snapshot(SimScenario::AgentsMemory, 11, 80, ts_now)?;

    let reg = registry_with_tcp_peers(&[
        ("ml-rig", 47621, false),
        ("mac-dev", 47622, false),
        ("dormant-box", 47623, true),
    ])?;

    let mut state = AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("ml-rig")?,
                PeerStatus::Connected {
                    rtt_ms: Some(4),
                    transport: String::from("tcp"),
                },
            ),
            (
                HostId::new("mac-dev")?,
                PeerStatus::Connected {
                    rtt_ms: Some(9),
                    transport: String::from("ssh"),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_host_registry(reg);
    state.push_peer_snapshot(0, healthy_local);
    state.push_peer_snapshot(1, stalled_peer);
    state.push_peer_snapshot(2, pressured_peer);
    Ok(state)
}

#[test]
fn tui_fleet_overview_keys_selection_stability_drilldown_and_58_col_render() -> TestResult {
    let mut state = build_mixed_tui_state()?;

    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.active_modal_name(), None);

    assert_eq!(press(&mut state, KeyCode::Char('F')), LoopAction::Redraw);
    assert_eq!(state.input_mode, InputMode::FleetOverview);
    assert_eq!(state.active_modal_name(), Some("fleet_overview"));

    let narrow_58 = render_to_string(&state, 58, 24);
    assert_narrow_58_frame(&narrow_58);
    assert!(narrow_58.contains("Fleet overview"), "{narrow_58}");
    assert!(narrow_58.contains("ml-rig"), "{narrow_58}");
    assert!(narrow_58.contains("Stalled"), "{narrow_58}");
    assert!(narrow_58.contains("mac-dev"), "{narrow_58}");
    assert!(narrow_58.contains("Pressured"), "{narrow_58}");
    assert!(narrow_58.contains("dormant-box"), "{narrow_58}");
    assert!(narrow_58.contains("Inactive"), "{narrow_58}");

    let wide_110 = render_to_string(&state, 110, 32);
    assert_no_box_corners(&wide_110);
    assert!(wide_110.contains("Connection"), "{wide_110}");

    let _ = press(&mut state, KeyCode::Char('g'));
    let _ = press(&mut state, KeyCode::Char('j'));
    assert_eq!(
        state.fleet.selected_origin.as_deref(),
        Some("registry:mac-dev")
    );
    let _ = press(&mut state, KeyCode::Char('s'));
    assert_eq!(state.fleet.sort, FleetSort::Name);
    assert_eq!(
        state.fleet.selected_origin.as_deref(),
        Some("registry:mac-dev")
    );

    let _ = press(&mut state, KeyCode::Char('d'));
    assert!(state.fleet.diagnostics_open);
    let diag_58 = render_to_string(&state, 58, 24);
    assert_narrow_58_frame(&diag_58);
    assert!(diag_58.contains("Diagnostics"), "{diag_58}");
    let _ = press(&mut state, KeyCode::Esc);
    assert!(!state.fleet.diagnostics_open);

    let _ = press(&mut state, KeyCode::Char('/'));
    for ch in "mac".chars() {
        let _ = press(&mut state, KeyCode::Char(ch));
    }
    let _ = press(&mut state, KeyCode::Enter);
    assert_eq!(state.fleet.filter, "mac");

    let _ = press(&mut state, KeyCode::Enter);
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.active_host_label(), Some("mac-dev"));

    let _ = press(&mut state, KeyCode::Esc);
    assert_eq!(state.input_mode, InputMode::FleetOverview);
    assert_eq!(
        state.fleet.selected_origin.as_deref(),
        Some("registry:mac-dev")
    );
    assert_eq!(state.fleet.sort, FleetSort::Name);
    assert_eq!(state.fleet.filter, "mac");

    verify_removed_host_guard(&mut state)
}

fn verify_removed_host_guard(state: &mut AppState) -> TestResult {
    let _ = press_ctrl(state, 'u');
    assert_eq!(state.fleet.filter, "");
    let plan_without_mac = LivePeerPlan {
        specs: vec![
            PeerSpec::LocalDaemonOrFallback {
                label: HostId::new("local")?,
                socket_path: std::path::PathBuf::from("/tmp/barod.sock"),
                tcp_fallback: None,
                autostart: false,
                tick_ms: 1_000,
            },
            PeerSpec::Remote {
                label: HostId::new("ml-rig")?,
                endpoints: vec![Endpoint::parse("tcp://10.0.0.10:47621")?],
            },
        ],
        initial_slots: vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("ml-rig")?,
                PeerStatus::Connected {
                    rtt_ms: Some(4),
                    transport: String::from("tcp"),
                },
            ),
        ],
        origins: vec![
            PeerOrigin::Local,
            PeerOrigin::Registry {
                key: HostId::new("ml-rig")?,
            },
        ],
        active_idx: 0,
    };
    state.reconcile_live_peers(&plan_without_mac);
    assert_eq!(
        state.fleet.removed_selection_label.as_deref(),
        Some("mac-dev")
    );
    let _ = press(state, KeyCode::Enter);
    assert_eq!(state.input_mode, InputMode::FleetOverview);
    assert!(
        state
            .fleet
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("was removed"))
    );
    let _ = press(state, KeyCode::Char('F'));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.fleet.sort, FleetSort::Name);
    Ok(())
}
