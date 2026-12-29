//! Native desktop GUI Fleet Overview tests: default single-host startup, modal registration,
//! sorting/filtering/selection stability, diagnostics hook, drill-down and return context, and
//! cross-interface verdict agreement (`#34`).
#![forbid(unsafe_code)]

use baro_core::fleet::{
    FLEET_SNAPSHOT_SCHEMA, FleetConnection, FleetConnectionKind, FleetHostRow, FleetRowInput,
    FleetSort, FleetState, epoch_ms_now,
};
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerOrigin, PeerStatus};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HostId, SystemSnapshot};
use baro_gui::actions::{GuiAction, WorkspaceKeyOutcome, map_workspace_key};
use baro_gui::fleet_view::{FleetGuiOutcome, FleetOverviewModal};
use baro_gui::state::GuiState;
use baro_gui::theme::{Density, GuiThemeMode};
use baro_gui::view::{
    BaroGuiView, TelemetrySource, demo_multi_host_collectors, preseed_demo_multi,
};
use barod::client::{LivePeerPlan, PeerSpec};
use gpui::{AppContext as _, TestAppContext, VisualTestContext, px, size};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn gui_test_snapshot(
    scenario: SimScenario,
    seed: u64,
    tick: usize,
    ts_ms: u64,
) -> Result<SystemSnapshot, String> {
    let mut sim = SimCollector::with_scenario(seed, scenario);
    let history = sim.preseed_history(tick + 1);
    let mut snap = history
        .last()
        .cloned()
        .ok_or_else(|| String::from("empty preseed"))?;
    snap.timestamp_ms = ts_ms;
    snap.host.hardware_summary = String::from("GUI fleet test host");
    Ok(snap)
}

#[test]
fn gui_state_fleet_snapshot_agrees_with_core_and_includes_inactive_hosts() -> TestResult {
    let ts_now = epoch_ms_now();
    let local_snap = gui_test_snapshot(SimScenario::MlDataloader, 7, 119, ts_now)?;
    let stalled_snap = gui_test_snapshot(SimScenario::MlDataloader, 7, 80, ts_now)?;
    let stale_snap = gui_test_snapshot(
        SimScenario::AgentsMemory,
        11,
        119,
        ts_now.saturating_sub(30_000),
    )?;

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("restored-dormant")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.50:47621")?],
        icon: None,
    });
    reg.mark_inactive("restored-dormant");

    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("gpu-box")?,
                PeerStatus::Connected {
                    rtt_ms: Some(4),
                    transport: String::from("tcp"),
                },
            ),
            (
                HostId::new("stale-box")?,
                PeerStatus::Connected {
                    rtt_ms: Some(12),
                    transport: String::from("ssh"),
                },
            ),
            (
                HostId::new("down-box")?,
                PeerStatus::Reconnecting {
                    last_error: Some(String::from("Connection refused")),
                },
            ),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_host_registry(reg);
    state.push_peer_snapshot(0, local_snap);
    state.push_peer_snapshot(1, stalled_snap.clone());
    state.push_peer_snapshot(2, stale_snap);

    let snap = state.fleet_snapshot_at(ts_now, FleetSort::Attention, "", false);
    assert_eq!(snap.schema, FLEET_SNAPSHOT_SCHEMA);
    assert_eq!(snap.hosts.len(), 5);
    let ordered: Vec<(&str, FleetState)> = snap
        .hosts
        .iter()
        .map(|row| (row.label.as_str(), row.state))
        .collect();
    assert_eq!(
        ordered,
        vec![
            ("gpu-box", FleetState::Stalled),
            ("down-box", FleetState::Offline),
            ("stale-box", FleetState::Stale),
            ("restored-dormant", FleetState::Inactive),
            ("local", FleetState::Healthy),
        ]
    );

    let core_row = FleetHostRow::from_observation(FleetRowInput {
        origin_key: PeerOrigin::Registry {
            key: HostId::new("gpu-box")?,
        }
        .preference_key(),
        label: HostId::new("gpu-box")?,
        endpoint_fingerprint: None,
        connection: FleetConnection {
            kind: FleetConnectionKind::Connected,
            transport: Some(String::from("tcp")),
            rtt_ms: Some(4),
            detail: None,
        },
        snapshot: Some(&stalled_snap),
        sample_age_ms: Some(0),
        stale_after_ms: 5_000,
        history_frames: Some(1),
        openable: true,
    });
    let first = snap.hosts.first().ok_or("missing first host")?;
    assert_eq!(first.state, core_row.state);
    assert_eq!(first.pressure, core_row.pressure);
    assert_eq!(first.cpu_pct, core_row.cpu_pct);
    Ok(())
}

#[test]
fn gui_palette_and_shortcuts_expose_fleet_overview_cleanly() -> TestResult {
    assert_eq!(
        map_workspace_key("f", false, false),
        WorkspaceKeyOutcome::Action(GuiAction::ToggleFleetOverview)
    );
    assert_eq!(
        map_workspace_key("F", false, false),
        WorkspaceKeyOutcome::Action(GuiAction::ToggleFleetOverview)
    );
    assert_eq!(
        map_workspace_key("f", true, false),
        WorkspaceKeyOutcome::Ignore
    );

    let mut state = GuiState::new(GuiThemeMode::Dark, Density::Comfortable);
    state.open_palette();
    state.set_palette_query(String::from("fleet"));
    let filtered = state.filtered_palette_commands();
    assert_eq!(filtered.len(), 1);
    let entry = filtered.first().ok_or("missing fleet palette entry")?;
    assert_eq!(entry.action, GuiAction::ToggleFleetOverview);
    assert_eq!(entry.label, "Open fleet overview");
    Ok(())
}

fn plan_without_alpha() -> Result<LivePeerPlan, Box<dyn std::error::Error>> {
    Ok(LivePeerPlan {
        specs: vec![
            PeerSpec::LocalDaemonOrFallback {
                label: HostId::new("local")?,
                socket_path: std::path::PathBuf::from("/tmp/barod.sock"),
                tcp_fallback: None,
                autostart: false,
                tick_ms: 1_000,
            },
            PeerSpec::Remote {
                label: HostId::new("beta")?,
                endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
            },
        ],
        initial_slots: vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("beta")?,
                PeerStatus::Connected {
                    rtt_ms: Some(7),
                    transport: String::from("ssh"),
                },
            ),
        ],
        origins: vec![
            PeerOrigin::Local,
            PeerOrigin::Registry {
                key: HostId::new("beta")?,
            },
        ],
        active_idx: 0,
    })
}

#[test]
fn gui_fleet_modal_preserves_selection_across_sort_filter_removal_and_reconnect() -> TestResult {
    let ts_now = epoch_ms_now();
    let healthy = gui_test_snapshot(SimScenario::MlDataloader, 7, 119, ts_now)?;
    let pressured = gui_test_snapshot(SimScenario::AgentsMemory, 11, 80, ts_now)?;

    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("alpha")?,
                PeerStatus::Connected {
                    rtt_ms: Some(3),
                    transport: String::from("tcp"),
                },
            ),
            (
                HostId::new("beta")?,
                PeerStatus::Connected {
                    rtt_ms: Some(7),
                    transport: String::from("ssh"),
                },
            ),
        ],
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    );
    state.push_peer_snapshot(0, healthy.clone());
    state.push_peer_snapshot(1, healthy);
    state.push_peer_snapshot(2, pressured);

    let mut modal = FleetOverviewModal::default();
    let snap1 = state.fleet_snapshot_at(ts_now, modal.view.sort, "", false);
    modal.open(Some(String::from("local")), &snap1);
    modal.select_row("registry:alpha", "alpha", &snap1);
    assert_eq!(
        modal.view.selected_origin.as_deref(),
        Some("registry:alpha")
    );

    let _ = modal.handle_key(&snap1, "s", false, false, false, Some("s"));
    assert_eq!(modal.view.sort, FleetSort::Name);
    assert_eq!(
        modal.view.selected_origin.as_deref(),
        Some("registry:alpha")
    );

    let _ = modal.handle_key(&snap1, "d", false, false, false, Some("d"));
    assert!(modal.view.diagnostics_open);
    assert_eq!(
        modal.diagnostics_target().map(|t| t.origin_key.as_str()),
        Some("registry:alpha")
    );

    state.reconcile_live_peers(&plan_without_alpha()?);
    let snap_removed = state.fleet_snapshot_at(ts_now, modal.view.sort, "", false);
    modal.reconcile(&snap_removed);
    assert_eq!(modal.view.removed_selection_label.as_deref(), Some("alpha"));
    assert_eq!(modal.open_selected(&snap_removed), FleetGuiOutcome::Changed);
    assert!(modal.open);

    modal.reconcile(&snap1);
    assert_eq!(modal.view.removed_selection_label, None);
    let outcome = modal.open_selected(&snap1);
    assert!(matches!(
        outcome,
        FleetGuiOutcome::OpenHost { ref origin_key, .. } if origin_key == "registry:alpha"
    ));
    assert!(!modal.open);
    Ok(())
}

#[test]
fn gpui_view_fleet_overview_drilldown_and_return_preserves_context() -> TestResult {
    let (slots, mut sims) = demo_multi_host_collectors();
    let mut state = GuiState::with_peers(slots, 1, GuiThemeMode::Dark, Density::Comfortable, None);
    preseed_demo_multi(&mut state, &mut sims, 30);

    let source = TelemetrySource::DemoMulti {
        hosts: sims,
        tick_ms: 60_000,
        last_tick: std::time::Instant::now(),
    };
    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1100.0), px(640.0)), |window, cx| {
        BaroGuiView::new(state, source, window, cx)
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();

    assert_eq!(vcx.read_entity(&view, |v, _| v.active_modal_name()), None);
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_view().host_label.to_owned()),
        "linux-ml"
    );

    vcx.simulate_keystrokes("f");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_modal_name()),
        Some("fleet_overview")
    );

    vcx.simulate_keystrokes("s / w i n enter d");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_modal_name()),
        Some("diagnostics")
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v
            .diagnostics_subject_label()
            .map(str::to_owned)),
        Some(String::from("win-gaming"))
    );

    // Closing #33 Diagnostics returns to Fleet Overview with sort, filter, and selection intact.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_modal_name()),
        Some("fleet_overview")
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.fleet.view.sort),
        FleetSort::Name
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.fleet.view.filter.clone()),
        "win"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.fleet.view.selected_origin.clone()),
        Some(String::from("registry:win-gaming"))
    );

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(&view, |v, _| v.active_modal_name()), None);
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.state.active_view().host_label.to_owned()),
        "win-gaming"
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.active_modal_name()),
        Some("fleet_overview")
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.fleet.view.sort),
        FleetSort::Name
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.fleet.view.filter.clone()),
        "win"
    );
    assert_eq!(
        vcx.read_entity(&view, |v, _| v.fleet.view.selected_origin.clone()),
        Some(String::from("registry:win-gaming"))
    );

    verify_reopen_clears_return_on_escape(&view, &mut vcx);

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    Ok(())
}

fn verify_reopen_clears_return_on_escape(
    view: &gpui::Entity<BaroGuiView>,
    vcx: &mut VisualTestContext,
) {
    // Manually reopening Fleet (`enter -> f -> d -> escape -> escape -> escape`) must clear
    // `return_on_escape` so the final Escape does not reopen Fleet Overview.
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(view, |v, _| v.active_modal_name()), None);
    vcx.simulate_keystrokes("f");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(view, |v, _| v.active_modal_name()),
        Some("fleet_overview")
    );
    vcx.simulate_keystrokes("d");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(view, |v, _| v.active_modal_name()),
        Some("diagnostics")
    );
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read_entity(view, |v, _| v.active_modal_name()),
        Some("fleet_overview")
    );
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(view, |v, _| v.active_modal_name()), None);
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(vcx.read_entity(view, |v, _| v.active_modal_name()), None);
}

#[test]
fn gui_live_filter_drop_blocks_open_and_tracks_diagnostics_and_scroll() -> TestResult {
    let ts_now = epoch_ms_now();
    let healthy = gui_test_snapshot(SimScenario::MlDataloader, 7, 119, ts_now)?;
    let mut pressured = gui_test_snapshot(SimScenario::AgentsMemory, 11, 80, ts_now + 1_000)?;
    pressured.host.id = healthy.host.id.clone();
    let stalled = gui_test_snapshot(SimScenario::MlDataloader, 7, 80, ts_now + 2_000)?;

    let mut peers = vec![(HostId::new("linux-ml")?, PeerStatus::Local)];
    for idx in 1..=15_usize {
        peers.push((
            HostId::new(format!("peer-{idx:02}"))?,
            PeerStatus::Connected {
                rtt_ms: Some(3),
                transport: String::from("tcp"),
            },
        ));
    }
    let mut state = GuiState::with_peers(peers, 0, GuiThemeMode::Dark, Density::Comfortable, None);
    for idx in 0..=15_usize {
        state.push_peer_snapshot(idx, healthy.clone());
    }

    let mut modal = FleetOverviewModal::default();
    let snap1 = state.fleet_snapshot_at(ts_now, modal.view.sort, "", false);
    modal.open(Some(String::from("registry:linux-ml")), &snap1);

    // Type "healthy" while staying in filter-edit mode, then a live tick transitions linux-ml to
    // Pressured before the user presses Enter to commit the filter edit.
    modal.start_filter_edit();
    modal.paste_filter("healthy", &snap1);
    modal.select_row("registry:linux-ml", "linux-ml", &snap1);
    let _ = modal.toggle_diagnostics(&snap1);
    assert!(modal.view.diagnostics_open);
    assert_eq!(
        modal.diagnostics_target().map(|t| t.label.as_str()),
        Some("linux-ml")
    );

    // Live tick transitions linux-ml to Pressured -> drops out of "healthy" filter while editing.
    state.push_peer_snapshot(0, pressured);
    let snap2 = state.fleet_snapshot_at(ts_now + 1_000, modal.view.sort, "", false);
    modal.reconcile(&snap2);
    assert_eq!(
        modal.view.filtered_out_selection_label.as_deref(),
        Some("linux-ml")
    );
    assert!(!modal.view.diagnostics_open);
    assert_eq!(modal.diagnostics_target(), None);
    // Pressing Enter to commit the active filter edit must NOT silently retarget selection.
    let _ = modal.handle_key(&snap2, "enter", false, false, false, None);
    assert!(!modal.view.filter_editing);
    assert_eq!(
        modal.view.filtered_out_selection_label.as_deref(),
        Some("linux-ml")
    );
    // Cancelling or committing an unchanged filter edit must NOT silently retarget selection either.
    modal.start_filter_edit();
    let _ = modal.handle_key(&snap2, "escape", false, false, false, None);
    assert_eq!(
        modal.view.filtered_out_selection_label.as_deref(),
        Some("linux-ml")
    );
    modal.start_filter_edit();
    let _ = modal.handle_key(&snap2, "enter", false, false, false, None);
    assert_eq!(
        modal.view.filtered_out_selection_label.as_deref(),
        Some("linux-ml")
    );
    assert_eq!(modal.open_selected(&snap2), FleetGuiOutcome::Changed);
    assert!(modal.open);

    // Clear filter, select bottom host peer-15, open diagnostics, then move selection and reorder live.
    modal.clear_filter(&snap2);
    modal.select_row("registry:peer-15", "peer-15", &snap2);
    assert!(modal.view.scroll > 0);
    let _ = modal.toggle_diagnostics(&snap2);
    assert_eq!(
        modal.diagnostics_target().map(|t| t.label.as_str()),
        Some("peer-15")
    );

    // Spiking peer-15 to Stalled moves it to row 0; reconcile scrolls back to 0 cleanly.
    state.push_peer_snapshot(15, stalled);
    let snap3 = state.fleet_snapshot_at(ts_now + 2_000, modal.view.sort, "", false);
    modal.reconcile(&snap3);
    assert_eq!(modal.view.scroll, 0);
    assert_eq!(
        modal.diagnostics_target().map(|t| t.state),
        Some(FleetState::Stalled)
    );
    Ok(())
}
