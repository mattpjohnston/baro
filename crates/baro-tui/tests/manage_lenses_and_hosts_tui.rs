mod common;

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::collector::Collector as _;
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerStatus};
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::profiles::LensBook;
use baro_core::profiles::{Grouping, Metric, SortBy, Trigger};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{Bytes, HostId, NonNegF32, Pid, SystemSnapshot};
use baro_tui::app::{AppState, InputMode, LoopAction};
use baro_tui::host_manager::{
    HostCommand, HostEvent, HostField, HostManagerView, HostProbeState, HostProbeSummary,
    ProbeTarget,
};
use baro_tui::lens_manager::{LensCommand, LensEvent, LensManagerView};
use baro_tui::theme::{ThemeKind, ThemePalette};
use barod::client::PeerUpdate;
use barod::preferences::{HostEdit, LensEdit, preview_lens};
use common::{assert_no_box_corners, render_to_string};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn shift(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::SHIFT)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn type_str(state: &mut AppState, text: &str) {
    for ch in text.chars() {
        let mods = if ch.is_ascii_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
        state.handle_key(KeyEvent::new(KeyCode::Char(ch), mods));
    }
}

fn sample_snapshot() -> Result<SystemSnapshot, Box<dyn std::error::Error>> {
    let mut snap = SimCollector::with_scenario(11, SimScenario::MlDataloader).collect()?;
    let mut p1 = snap.processes.first().ok_or("missing process")?.clone();
    p1.pid = Pid::new(8101).ok_or("pid")?;
    p1.name = Arc::from("postgres-primary");
    p1.cpu_pct = NonNegF32::new(45.0);
    p1.rss = Bytes(512 * 1024 * 1024);
    let mut p2 = p1.clone();
    p2.pid = Pid::new(8102).ok_or("pid")?;
    p2.name = Arc::from("postgres-replica");
    p2.cpu_pct = NonNegF32::new(10.0);
    p2.rss = Bytes(1024 * 1024 * 1024);
    let mut p3 = p1.clone();
    p3.pid = Pid::new(8103).ok_or("pid")?;
    p3.name = Arc::from("idle-worker");
    p3.cpu_pct = NonNegF32::new(2.0);
    p3.rss = Bytes(32 * 1024 * 1024);
    snap.processes = vec![p1, p2, p3];
    Ok(snap)
}

fn apply_queued_lens_save(state: &mut AppState) -> Result<LensEdit, Box<dyn std::error::Error>> {
    let cmd = state
        .take_lens_command()
        .ok_or("expected queued LensCommand::Save")?;
    let LensCommand::Save {
        expected,
        edit,
        intent,
        prefer_guard: _,
    } = cmd
    else {
        return Err("expected LensCommand::Save".into());
    };
    let edit_val = *edit;
    let updated = preview_lens(&expected, &edit_val)?;
    state.apply_lens_event(&LensEvent::Saved {
        book: updated,
        intent,
    });
    Ok(edit_val)
}

fn open_manager_with_database_lens() -> Result<AppState, Box<dyn std::error::Error>> {
    let snap = sample_snapshot()?;
    let mut state = AppState::with_history(vec![snap], ThemePalette::from_kind(ThemeKind::Dark));
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    state.handle_key(key(KeyCode::Char('n')));
    type_str(&mut state, "Database");
    state.handle_key(key(KeyCode::Tab));
    for _ in 0..4 {
        state.handle_key(key(KeyCode::Right));
    }
    state.handle_key(key(KeyCode::Enter));
    let edit = apply_queued_lens_save(&mut state)?;
    assert_eq!(
        edit,
        LensEdit::Create {
            from: String::from("Server"),
            name: String::from("Database"),
        }
    );
    Ok(state)
}

fn populate_all_edit_fields(state: &mut AppState) {
    state.handle_key(ctrl('u'));
    type_str(state, "Postgres");
    state.handle_key(key(KeyCode::Tab)); // CPU
    state.handle_key(key(KeyCode::Tab)); // Memory
    state.handle_key(key(KeyCode::Tab)); // GPU -> On
    state.handle_key(key(KeyCode::Char(' ')));
    state.handle_key(key(KeyCode::Tab)); // Storage
    state.handle_key(key(KeyCode::Tab)); // Network
    state.handle_key(key(KeyCode::Tab)); // Frame -> On
    state.handle_key(key(KeyCode::Char(' ')));
    state.handle_key(key(KeyCode::Tab)); // Ribbon -> Off
    state.handle_key(key(KeyCode::Char(' ')));
    state.handle_key(key(KeyCode::Tab)); // Column -> VRAM
    state.handle_key(key(KeyCode::Right));
    state.handle_key(key(KeyCode::Tab)); // Grouping -> Process
    state.handle_key(key(KeyCode::Right));
    state.handle_key(key(KeyCode::Tab)); // Sort -> Memory (Io->Name->Cpu->Memory)
    state.handle_key(key(KeyCode::Right));
    state.handle_key(key(KeyCode::Right));
    state.handle_key(key(KeyCode::Right));
    state.handle_key(key(KeyCode::Tab)); // Filter
    type_str(state, "postgres");
    state.handle_key(key(KeyCode::Tab)); // Memory warning -> invalid 99 rejected, then 55
    state.handle_key(ctrl('u'));
    type_str(state, "99");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_lens_command(), None);
    assert!(state.lens_edit_preview().is_none());
    state.handle_key(ctrl('u'));
    type_str(state, "55");
    state.handle_key(key(KeyCode::Tab)); // CPU PSI warning -> 40
    state.handle_key(ctrl('u'));
    type_str(state, "40");
    state.handle_key(key(KeyCode::Tab)); // Trigger -> Storage
    for _ in 0..4 {
        state.handle_key(key(KeyCode::Right));
    }
}

#[test]
fn lens_manager_onboarding_create_and_all_field_edit_with_live_preview_and_conflict()
-> Result<(), Box<dyn std::error::Error>> {
    let snap = sample_snapshot()?;
    let mut state = AppState::with_history(vec![snap], ThemePalette::from_kind(ThemeKind::Dark));

    // Help onboarding at 58x20 exposes lens/host management and quick-jumps with `v`.
    assert_eq!(
        state.handle_key(key(KeyCode::Char('?'))),
        LoopAction::Redraw
    );
    let help_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&help_58);
    assert!(help_58.contains("restore lenses"), "{help_58}");
    assert!(help_58.contains("saved hosts"), "{help_58}");
    assert_eq!(
        state.handle_key(key(KeyCode::Char('v'))),
        LoopAction::Redraw
    );
    assert_eq!(state.input_mode, InputMode::LensSwitcher);
    assert!(render_to_string(&state, 58, 20).contains("[m]Manage"));

    // Invalid creation name shows inline validation and never saves.
    state.handle_key(key(KeyCode::Char('m')));
    state.handle_key(key(KeyCode::Char('n')));
    type_str(&mut state, "-bad");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_lens_command(), None);
    let bad_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&bad_58);
    assert!(bad_58.contains("-bad"), "{bad_58}");

    // Seed Database lens and edit all fields with live preview.
    let mut state = open_manager_with_database_lens()?;
    state.handle_key(key(KeyCode::Char('e')));
    populate_all_edit_fields(&mut state);

    // Pure live preview reflects unsaved edits without modifying saved `state.lenses`.
    assert!(state.lenses.visible().any(|v| v == "Database"));
    assert!(!state.lenses.visible().any(|v| v == "Postgres"));
    let (eval, rows) = state
        .lens_edit_preview()
        .ok_or("expected valid live preview")?;
    assert_eq!(eval.label, "Postgres");
    assert!(!eval.ribbon);
    assert_eq!(eval.extra_col, ExtraWorkloadColumn::Vram);
    assert_eq!(eval.sort, SortBy::Memory);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.first().ok_or("row")?.group.label, "postgres-replica");

    let edit_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&edit_58);
    assert!(edit_58.contains("Live preview"), "{edit_58}");

    // Full preview (`Ctrl+P`) renders unsaved layout without saving; Esc returns to Edit form.
    state.handle_key(ctrl('p'));
    let full_110 = render_to_string(&state, 110, 32);
    assert_no_box_corners(&full_110);
    assert!(full_110.contains("Preview 'Postgres' (unsaved)"));
    assert!(full_110.contains("postgres-replica"));
    assert!(!full_110.contains("idle-worker"));
    assert_eq!(state.take_lens_command(), None);
    state.handle_key(key(KeyCode::Esc));

    // Optimistic concurrency conflict preserves the unsaved draft; retry saves all fields.
    state.handle_key(ctrl('s'));
    let _ = state.take_lens_command().ok_or("initial save")?;
    let ext = preview_lens(
        &state.lenses,
        &LensEdit::SetHidden {
            name: String::from("Gaming"),
            hidden: true,
        },
    )?;
    state.apply_lens_event(&LensEvent::SaveConflict {
        message: String::from("changed in another client"),
        latest: Ok(ext),
    });
    assert!(state.lens_manager.conflict);
    assert!(matches!(state.lens_manager.view, LensManagerView::Edit(_)));

    state.handle_key(key(KeyCode::Enter));
    let saved = apply_queued_lens_save(&mut state)?;
    match saved {
        LensEdit::Replace { original, profile } => {
            assert_eq!(original, "Database");
            assert_eq!(profile.name, "Postgres");
            assert!(!profile.ribbon);
            assert_eq!(profile.column, ExtraWorkloadColumn::Vram);
            assert_eq!(profile.grouping, Grouping::Process);
            assert_eq!(profile.sort, SortBy::Memory);
            assert_eq!(profile.filter, "postgres");
            assert_eq!(profile.memory_warning, 55);
            assert_eq!(profile.cpu_psi_warning, 40);
            assert_eq!(profile.when, Trigger::Storage);
            assert_eq!(profile.metrics.len(), 6);
            assert!(profile.metrics.contains(&Metric::Frame));
        }
        other => return Err(format!("expected Replace, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn lens_refresh_cancels_pending_deletion() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = open_manager_with_database_lens()?;
    state.handle_key(key(KeyCode::Char('d')));
    assert!(render_to_string(&state, 58, 20).contains("Delete lens 'Database'"));
    let changed = preview_lens(
        &state.lenses,
        &LensEdit::SetHidden {
            name: String::from("Database"),
            hidden: true,
        },
    )?;
    state.apply_lens_event(&LensEvent::ExternalUpdated(Ok(changed)));
    state.handle_key(key(KeyCode::Char('y')));
    assert_eq!(state.take_lens_command(), None);
    assert!(render_to_string(&state, 58, 20).contains("Deletion cancelled"));
    Ok(())
}

#[test]
fn enter_after_a_concurrent_preset_deletion_cannot_restore_it()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = AppState::with_history(
        vec![sample_snapshot()?],
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    type_str(&mut state, "vmjjjjjd");
    assert!(render_to_string(&state, 58, 20).contains("Delete lens 'Server'"));
    let changed = preview_lens(&state.lenses, &LensEdit::Delete(String::from("Server")))?;
    state.apply_lens_event(&LensEvent::ExternalUpdated(Ok(changed)));
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_lens_command(), None);
    state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(
        apply_queued_lens_save(&mut state)?,
        LensEdit::Restore(String::from("Server"))
    );
    Ok(())
}

#[test]
fn lens_manager_reorder_prefer_hide_delete_restore_and_external_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = open_manager_with_database_lens()?;

    // Reorder up (`K`) moves Database from #5 to #4.
    state.handle_key(shift(KeyCode::Char('K')));
    assert_eq!(
        apply_queued_lens_save(&mut state)?,
        LensEdit::Move {
            name: String::from("Database"),
            position: 4,
        }
    );

    // Prefer (`p`) sets host preference for `local`, then activates (`a`).
    state.handle_key(key(KeyCode::Char('p')));
    assert_eq!(
        apply_queued_lens_save(&mut state)?,
        LensEdit::PreferPeer {
            key: String::from("local"),
            name: String::from("Database"),
        }
    );
    state.handle_key(key(KeyCode::Char('a')));
    assert_eq!(state.lenses.label(state.lens), "Database");

    // Hiding the active lens switches view to Default with an explanatory notice.
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    state.handle_key(key(KeyCode::Char('h')));
    assert_eq!(
        apply_queued_lens_save(&mut state)?,
        LensEdit::SetHidden {
            name: String::from("Database"),
            hidden: true,
        }
    );
    assert_eq!(state.lenses.label(state.lens), "Default");
    assert!(
        state
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.contains("Database") && n.contains("Default"))
    );

    // Delete Server (cancel first with `n`, then confirm `y`), then restore (`r`).
    let server_row = baro_tui::lens_manager::catalog_rows(&state.lenses)
        .iter()
        .position(|r| r.name() == "Server")
        .ok_or("Server row")?;
    state.lens_manager.selected_idx = server_row;
    state.handle_key(key(KeyCode::Char('d')));
    assert!(render_to_string(&state, 58, 20).contains("Delete lens 'Server'"));
    state.handle_key(key(KeyCode::Char('n')));
    assert_eq!(state.take_lens_command(), None);
    state.handle_key(key(KeyCode::Char('d')));
    state.handle_key(key(KeyCode::Char('y')));
    assert_eq!(
        apply_queued_lens_save(&mut state)?,
        LensEdit::Delete(String::from("Server"))
    );
    // Move to row 0 so first `r` jumps to deleted preset and second `r` restores it.
    state.lens_manager.selected_idx = 0;
    state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(state.take_lens_command(), None);
    state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(
        apply_queued_lens_save(&mut state)?,
        LensEdit::Restore(String::from("Server"))
    );

    // External live refresh hiding active lens falls back to Default on dashboard.
    state.handle_key(key(KeyCode::Esc));
    let dev_idx = state
        .lenses
        .visible()
        .position(|v| v == "Development")
        .ok_or("Dev")?;
    state.set_lens(dev_idx);
    let ext = preview_lens(
        &state.lenses,
        &LensEdit::SetHidden {
            name: String::from("Development"),
            hidden: true,
        },
    )?;
    state.apply_lens_event(&LensEvent::ExternalUpdated(Ok(ext)));
    assert_eq!(state.lenses.label(state.lens), "Default");
    assert!(render_to_string(&state, 58, 20).contains("Development"));

    // Tiny viewports never panic.
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    for (w, h) in [(40, 12), (24, 8), (10, 4), (1, 1)] {
        assert_no_box_corners(&render_to_string(&state, w, h));
    }
    Ok(())
}

fn multi_peer_host_state() -> Result<AppState, Box<dyn std::error::Error>> {
    let mut local_sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut remote_sim = SimCollector::with_scenario(19, SimScenario::AgentsMemory);
    let local_frames = local_sim.preseed_history(10);
    let mut remote_frames = remote_sim.preseed_history(10);
    let remote_id = HostId::new("linux-ml")?;
    for frame in &mut remote_frames {
        frame.host.id = remote_id.clone();
    }
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                remote_id,
                PeerStatus::Connected {
                    rtt_ms: Some(4),
                    transport: String::from("tcp"),
                },
            ),
        ],
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    );
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: local_frames,
        status: PeerStatus::Local,
    });
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: remote_frames,
        status: PeerStatus::Connected {
            rtt_ms: Some(4),
            transport: String::from("tcp"),
        },
    });
    Ok(state)
}

fn fill_reordered_lab_gpu_draft(state: &mut AppState) -> Result<(), Box<dyn std::error::Error>> {
    state.handle_key(key(KeyCode::BackTab));
    type_str(state, "G");
    state.handle_key(key(KeyCode::BackTab));
    state.handle_key(ctrl('u'));
    type_str(state, "lab-gpu");
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(ctrl('u'));
    type_str(state, "tcp://10.0.0.5:47621");
    state.handle_key(ctrl('a'));
    type_str(state, "ssh://ops@lab-gpu");
    state.handle_key(ctrl('k'));
    if let HostManagerView::Edit(draft) = &state.host_manager.view {
        assert_eq!(draft.focused, HostField::Endpoint(0));
        assert_eq!(
            draft.endpoints,
            vec![
                String::from("ssh://ops@lab-gpu"),
                String::from("tcp://10.0.0.5:47621"),
            ]
        );
        Ok(())
    } else {
        Err("expected Edit view".into())
    }
}

fn check_draft_probes(state: &mut AppState) -> Result<(), Box<dyn std::error::Error>> {
    state.handle_key(ctrl('t'));
    let Some(HostCommand::Probe {
        probe_id,
        target,
        endpoints,
    }) = state.take_host_command()
    else {
        return Err("expected draft Probe".into());
    };
    assert_eq!(target, ProbeTarget::Draft);
    assert_eq!(endpoints.len(), 2);
    state.apply_host_event(HostEvent::Probed {
        probe_id,
        target,
        result: Ok(HostProbeSummary {
            transport: String::from("tcp"),
            rtt_ms: 3,
            history_len: 120,
            history_capacity: 900,
        }),
    });
    assert!(render_to_string(state, 58, 20).contains("Probe OK: tcp 3ms"));

    state.handle_key(ctrl('j'));
    assert!(!render_to_string(state, 58, 20).contains("Probe OK:"));
    state.handle_key(ctrl('t'));
    let Some(HostCommand::Probe {
        probe_id, target, ..
    }) = state.take_host_command()
    else {
        return Err("expected second draft probe".into());
    };
    state.handle_key(ctrl('k'));
    state.apply_host_event(HostEvent::Probed {
        probe_id,
        target,
        result: Err(String::from("obsolete draft result")),
    });
    assert_eq!(state.host_manager.draft_probe, None);

    Ok(())
}

#[test]
fn host_manager_add_reorder_probe_conflict_and_target_stability()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = multi_peer_host_state()?;

    state.handle_key(key(KeyCode::Char('h')));
    assert!(render_to_string(&state, 58, 20).contains("[m] Manage"));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.take_host_command(), Some(HostCommand::Reload));
    state.apply_host_event(HostEvent::Reloaded(Ok(HostRegistry::default())));
    assert!(render_to_string(&state, 58, 20).contains("Active target: linux-ml"));

    // Invalid draft refuses to save and keeps inline error.
    state.handle_key(key(KeyCode::Char('a')));
    type_str(&mut state, "bad host");
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(key(KeyCode::Tab));
    type_str(&mut state, "http://unsupported");
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.take_host_command(), None);
    assert!(render_to_string(&state, 58, 20).contains("unsupported endpoint scheme"));

    // Valid label, icon, two reordered endpoints, and draft probe without saving.
    fill_reordered_lab_gpu_draft(&mut state)?;

    check_draft_probes(&mut state)?;

    // Conflict preserves draft; retry saves cleanly while active target stays on `linux-ml`.
    state.handle_key(key(KeyCode::Enter));
    let _ = state.take_host_command().ok_or("first save")?;
    let mut external = HostRegistry::default();
    external.upsert(HostEntry {
        label: HostId::new("nas")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.9:47621")?],
        icon: None,
    });
    state.apply_host_event(HostEvent::SaveConflict {
        message: String::from("changed externally"),
        latest: Ok(external.clone()),
    });
    assert!(state.host_manager.conflict);
    state.handle_key(ctrl('s'));
    let Some(HostCommand::Save {
        expected,
        edit,
        focus_label,
    }) = state.take_host_command()
    else {
        return Err("expected retry save".into());
    };
    assert_eq!(expected, external);
    assert_eq!(
        edit,
        HostEdit::Save {
            original: None,
            label: String::from("lab-gpu"),
            endpoints: vec![
                String::from("ssh://ops@lab-gpu"),
                String::from("tcp://10.0.0.5:47621"),
            ],
            icon: Some(String::from("G")),
        }
    );
    let mut saved = external;
    saved.upsert(HostEntry {
        label: HostId::new("lab-gpu")?,
        endpoints: vec![
            Endpoint::parse("ssh://ops@lab-gpu")?,
            Endpoint::parse("tcp://10.0.0.5:47621")?,
        ],
        icon: Some(String::from("G")),
    });
    state.apply_host_event(HostEvent::Saved {
        registry: saved,
        focus_label,
        summary: String::from("Added host 'lab-gpu'."),
    });
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.active_host_label(), Some("linux-ml"));
    Ok(())
}

#[test]
fn host_refresh_invalidates_removal_and_probes_for_changed_endpoints()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = |uri: &str| -> Result<HostRegistry, Box<dyn std::error::Error>> {
        Ok(HostRegistry {
            hosts: vec![HostEntry {
                label: HostId::new("lab")?,
                endpoints: vec![Endpoint::parse(uri)?],
                icon: None,
            }],
            ..HostRegistry::default()
        })
    };
    let mut state = multi_peer_host_state()?;
    type_str(&mut state, "hm");
    assert_eq!(state.take_host_command(), Some(HostCommand::Reload));
    state.apply_host_event(HostEvent::Reloaded(Ok(registry("ssh://old")?)));
    for completed in [true, false] {
        state.handle_key(key(KeyCode::Char('t')));
        let Some(HostCommand::Probe {
            probe_id, target, ..
        }) = state.take_host_command()
        else {
            return Err("expected saved probe".into());
        };
        let reply = HostEvent::Probed {
            probe_id,
            target,
            result: Err(String::from("obsolete result")),
        };
        if completed {
            state.apply_host_event(reply.clone());
            assert!(render_to_string(&state, 58, 20).contains("obsolete result"));
            state.apply_host_event(HostEvent::ExternalUpdated(Ok(registry("ssh://new")?)));
        } else {
            state.handle_key(key(KeyCode::Char('d')));
            assert!(render_to_string(&state, 58, 20).contains("Remove saved host 'lab'"));
            state.apply_host_event(HostEvent::ExternalUpdated(Ok(registry("ssh://latest")?)));
            state.handle_key(key(KeyCode::Char('y')));
            assert_eq!(state.take_host_command(), None);
            assert!(render_to_string(&state, 58, 20).contains("Removal cancelled"));
            state.apply_host_event(reply);
        }
        assert!(!state.host_manager.probes.contains_key("lab"));
        assert!(!render_to_string(&state, 58, 20).contains("obsolete result"));
    }
    Ok(())
}

#[test]
fn host_manager_saved_probe_cancel_edit_remove_and_tiny_viewports()
-> Result<(), Box<dyn std::error::Error>> {
    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("lab-gpu")?,
        endpoints: vec![
            Endpoint::parse("ssh://ops@lab-gpu")?,
            Endpoint::parse("tcp://10.0.0.5:47621")?,
        ],
        icon: Some(String::from("G")),
    });
    let mut state = multi_peer_host_state()?.with_host_registry(reg.clone());
    state.handle_key(key(KeyCode::Char('h')));
    state.handle_key(key(KeyCode::Char('m')));
    let _ = state.take_host_command();
    state.apply_host_event(HostEvent::Reloaded(Ok(reg.clone())));

    // Stale probe response is ignored; latest probe result renders in 58 cols.
    state.handle_key(key(KeyCode::Char('t')));
    let Some(HostCommand::Probe {
        probe_id: p1,
        target: t1,
        ..
    }) = state.take_host_command()
    else {
        return Err("probe 1".into());
    };
    state.handle_key(key(KeyCode::Char('t')));
    let Some(HostCommand::Probe {
        probe_id: p2,
        target: t2,
        ..
    }) = state.take_host_command()
    else {
        return Err("probe 2".into());
    };
    state.apply_host_event(HostEvent::Probed {
        probe_id: p1,
        target: t1,
        result: Err(String::from("stale")),
    });
    assert!(matches!(
        state.host_manager.probes.get("lab-gpu"),
        Some(HostProbeState::Probing { probe_id }) if *probe_id == p2
    ));
    state.apply_host_event(HostEvent::Probed {
        probe_id: p2,
        target: t2,
        result: Ok(HostProbeSummary {
            transport: String::from("ssh"),
            rtt_ms: 9,
            history_len: 50,
            history_capacity: 900,
        }),
    });
    assert!(render_to_string(&state, 58, 20).contains("ssh 9ms"));

    // Edit + remove endpoint + Esc cancels without saving.
    state.handle_key(key(KeyCode::Char('e')));
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(key(KeyCode::Tab));
    state.handle_key(ctrl('d'));
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.take_host_command(), None);
    assert_eq!(
        state
            .host_manager
            .registry
            .get("lab-gpu")
            .ok_or("lab-gpu")?
            .endpoints
            .len(),
        2
    );

    // Remove confirmation (`n` cancels, `y` removes) preserves active target.
    state.handle_key(key(KeyCode::Char('d')));
    assert!(render_to_string(&state, 58, 20).contains("Remove saved host 'lab-gpu'"));
    state.handle_key(key(KeyCode::Char('n')));
    assert_eq!(state.take_host_command(), None);
    state.handle_key(key(KeyCode::Char('d')));
    state.handle_key(key(KeyCode::Char('y')));
    let Some(HostCommand::Save { edit, .. }) = state.take_host_command() else {
        return Err("remove save".into());
    };
    assert_eq!(edit, HostEdit::Remove(String::from("lab-gpu")));
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.active_host_label(), Some("linux-ml"));

    for (w, h) in [(40, 12), (24, 8), (10, 4), (1, 1)] {
        assert_no_box_corners(&render_to_string(&state, w, h));
    }
    Ok(())
}

#[cfg(unix)]
struct DirCleanup(std::path::PathBuf);

#[cfg(unix)]
impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
const PTY_MANAGE_DRIVER: &str = r#"
import codecs, fcntl, json, os, pty, re, select, struct, subprocess, sys, termios, time

baro_bin = sys.argv[1]
tcp_addr = sys.argv[2]
lenses_path = sys.argv[3]
hosts_path = sys.argv[4]

master, slave = pty.openpty()
ROWS, COLS = 20, 58
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))

def attach_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

cmd = [baro_bin, "--demo", "--demo-scenario", "ml"]
proc = None
try:
    proc = subprocess.Popen(
        cmd,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=attach_ctty,
    )
    os.close(slave)
    slave = None

    grid = [[" "] * COLS for _ in range(ROWS)]
    row = col = 0
    pending = ""
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    TOKEN = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])|\x1b[^\[]|\x1b\[[0-9;?]*$|\x1b$|(.)", re.S)

    def feed(chunk):
        global row, col, pending
        text, pending = pending + decoder.decode(chunk), ""
        for token in TOKEN.finditer(text):
            args, command, char = token.groups()
            if command == "H":
                parts = (args or "1;1").split(";")
                row = max(0, int(parts[0] or "1") - 1)
                col = max(0, int(parts[1] if len(parts) > 1 and parts[1] else "1") - 1)
            elif command == "J":
                mode_j = int((args or "0").split(";")[0] or "0")
                if mode_j == 0:
                    if row < ROWS:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    for r in range(row + 1, ROWS):
                        grid[r][:] = [" "] * COLS
                elif mode_j == 1:
                    for r in range(0, min(row, ROWS)):
                        grid[r][:] = [" "] * COLS
                    if row < ROWS:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                elif mode_j in (2, 3):
                    for line in grid:
                        line[:] = [" "] * COLS
            elif command == "K":
                mode_k = int((args or "0").split(";")[0] or "0")
                if row < ROWS:
                    if mode_k == 0:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    elif mode_k == 1:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                    elif mode_k == 2:
                        grid[row][:] = [" "] * COLS
            elif command == "C":
                col += int((args or "1").split(";")[0] or "1")
            elif char is not None:
                if row < ROWS and col < COLS and char.isprintable():
                    grid[row][col] = char
                    col += 1
            elif command is None and token.end() == len(text):
                pending = token.group()

    def screen():
        return "\n".join("".join(line) for line in grid)

    def pump(timeout=0.05):
        r, _, _ = select.select([master], [], [], timeout)
        if not r:
            return False
        try:
            chunk = os.read(master, 4096)
        except OSError:
            return False
        if not chunk:
            return False
        feed(chunk)
        return True

    def wait_for(text, shown=True, timeout=15.0):
        deadline = time.monotonic() + timeout
        while (text in screen()) != shown:
            if time.monotonic() > deadline:
                sys.exit(f"timed out waiting for {text!r} shown={shown}:\n{screen()}")
            pump(0.05)

    def send(data, text, shown=True):
        os.write(master, data)
        wait_for(text, shown)

    def wait_exit(timeout=10.0):
        deadline = time.monotonic() + timeout
        while proc.poll() is None:
            pump(0.05)
            if time.monotonic() > deadline:
                sys.exit("timed out waiting for baro to exit")
        while pump(0.05):
            pass
        return proc.wait()

    snapshots = []
    def capture():
        snapshots.append(screen())

    wait_for("Quit")

    # 1. Open Help (?) -> jump to Lenses (v) -> Manage lenses (m)
    send(b"?", "Keyboard controls")
    send(b"v", "[m]Manage")
    send(b"m", "Manage lenses")
    wait_for("Default")
    capture()

    # 2. Create custom lens "LabView" from Default
    send(b"n", "New lens")
    send(b"LabView", "LabView")
    send(b"\r", "Created 'LabView'.")

    # 3. Edit "LabView": rename to "DbView", ribbon off, filter "train", memory warn 55, full preview Ctrl+P, save
    send(b"e", "Edit lens 'LabView'")
    send(b"\x15DbView", "DbView")
    os.write(master, b"\t\t\t\t\t\t\t ")
    send(b"\t\t\t\ttrain", "train")
    send(b"\t\x1555", "55")
    send(b"\x10", "Preview 'DbView'")
    capture()
    send(b"\x1b", "Preview 'DbView'", shown=False)
    send(b"\r", "Saved 'DbView'.")

    # 4. Reorder up (K), prefer for local (p), hide Auto, delete & restore Server
    send(b"K", "Moved 'DbView'.")
    send(b"p", "Preferred lens for 'local' set to 'DbView'.")
    send(b"kkkk", "▸   2 Auto")
    send(b"h", "Hidden 'Auto'.")
    send(b"jjjjj", "▸   6 Server")
    send(b"d", "Delete lens 'Server'?")
    send(b"y", "Deleted 'Server'.")
    send(b"r", "Restored preset 'Server'.")

    # 5. External live refresh while Lens Manager is open
    with open(lenses_path, "r", encoding="utf-8") as f:
        data = json.load(f)
    ext_profile = dict(data["profiles"][0])
    ext_profile["name"] = "ExtLive"
    ext_profile["hidden"] = False
    ext_profile["when"] = "never"
    data["profiles"].append(ext_profile)
    tmp = lenses_path + ".ext.tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2)
    os.replace(tmp, lenses_path)
    wait_for("ExtLive")
    capture()

    # Close Lens Manager -> Normal
    send(b"\x1b", "Manage lenses", shown=False)

    # 6. Open Host Switcher (h) -> Manage hosts (m)
    send(b"h", "[m] Manage")
    send(b"m", "No saved hosts")
    wait_for("Hosts registry")
    capture()

    # 7. Add host "probe-node" -> probe draft (Ctrl+T) -> save -> probe saved (t) -> edit icon -> save
    send(b"a", "Add host")
    send(b"probe-node", "probe-node")
    send(b"\t\t" + ("tcp://" + tcp_addr).encode("utf-8"), tcp_addr)
    send(b"\x14", "Probe OK:")
    capture()
    send(b"\r", "Added host 'probe-node'.")
    assert "Probe OK: probe-node via tcp " not in screen()
    send(b"t", "Probe OK: probe-node via tcp ")
    capture()
    send(b"e", "Edit host")
    send(b"\tL\r", "Saved host 'probe-node'.")

    # 8. External hosts.json live refresh while Host Manager is open
    with open(hosts_path, "r", encoding="utf-8") as f:
        hdata = json.load(f)
    hdata["hosts"].append({
        "label": "ext-host",
        "endpoints": [{"Tcp": {"host": "127.0.0.1", "port": 47699}}],
        "icon": None
    })
    htmp = hosts_path + ".ext.tmp"
    with open(htmp, "w", encoding="utf-8") as f:
        json.dump(hdata, f, indent=2)
    os.replace(htmp, hosts_path)
    wait_for("ext-host")
    capture()

    # 9. Remove ext-host via keyboard confirmation
    send(b"j", "▸ ext-host")
    send(b"d", "Confirm remove")
    send(b"y", "Removed host 'ext-host'.")

    # Close Host Manager and quit cleanly
    send(b"\x1b", "Hosts registry", shown=False)
    os.write(master, b"q")

    rc = wait_exit(timeout=10.0)
    sys.stdout.write("\n".join(snapshots))
    sys.exit(rc)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5)
    for fd in (slave, master):
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
"#;

#[cfg(unix)]
// REASON(2026-12-19): Drives the real `baro` binary inside an isolated 58x20 PTY for black-box E2E verification.
#[expect(clippy::disallowed_types)]
fn run_pty_manage(
    sandbox: &std::path::Path,
    tcp_addr: &str,
    lenses_path: &std::path::Path,
    hosts_path: &std::path::Path,
) -> std::io::Result<std::process::Output> {
    std::process::Command::new("python3")
        .arg("-c")
        .arg(PTY_MANAGE_DRIVER)
        .arg(env!("CARGO_BIN_EXE_baro"))
        .arg(tcp_addr)
        .arg(lenses_path)
        .arg(hosts_path)
        .env("XDG_CONFIG_HOME", sandbox.join("config"))
        .env("XDG_RUNTIME_DIR", sandbox)
        .env("BARO_LENSES_PATH", lenses_path)
        .env("BARO_HOSTS_PATH", hosts_path)
        .env("TERM", "xterm-256color")
        .output()
}

#[cfg(unix)]
#[test]
fn pty_58_col_lens_and_host_management_probe_and_live_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use barod::server::{DaemonConfig, DaemonServer};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let sandbox = std::env::temp_dir().join(format!(
        "baro-pty-manage-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&sandbox)?;
    let _cleanup = DirCleanup(sandbox.clone());

    let lenses_path = sandbox.join("lenses.json");
    let hosts_path = sandbox.join("hosts.json");

    let server = DaemonServer::spawn(
        SimCollector::with_scenario(19, SimScenario::AgentsMemory),
        DaemonConfig::default(),
    )?;
    let (tcp_addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let output = run_pty_manage(&sandbox, &tcp_addr.to_string(), &lenses_path, &hosts_path)?;
    server.shutdown();
    listener
        .join()
        .map_err(|_| "daemon listener thread panicked")?;

    assert!(
        output.status.success(),
        "58-col manage PTY failed ({:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let screen = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "Manage lenses",
        "Preview 'DbView'",
        "ExtLive",
        "Hosts registry",
        "Probe OK:",
        "probe-node via tcp ",
        "ext-host",
    ] {
        assert!(screen.contains(needle), "missing {needle:?} in PTY output");
    }

    let saved_lenses: LensBook = serde_json::from_str(&fs::read_to_string(&lenses_path)?)?;
    assert!(saved_lenses.config().hide_auto);
    assert!(
        saved_lenses
            .config()
            .profiles
            .iter()
            .any(|p| p.name == "Server")
    );
    assert!(
        saved_lenses
            .config()
            .profiles
            .iter()
            .any(|p| p.name == "ExtLive")
    );
    let db_view = saved_lenses
        .config()
        .profiles
        .iter()
        .find(|p| p.name == "DbView")
        .ok_or("DbView missing")?;
    assert!(!db_view.ribbon);
    assert_eq!(db_view.filter, "train");
    assert_eq!(db_view.memory_warning, 55);
    assert_eq!(
        saved_lenses
            .config()
            .peer_hosts
            .get("local")
            .map(String::as_str),
        Some("DbView")
    );

    let saved_hosts = barod::client::load_host_registry(&hosts_path)?;
    let probe_entry = saved_hosts.get("probe-node").ok_or("probe-node missing")?;
    assert_eq!(probe_entry.icon.as_deref(), Some("L"));
    assert_eq!(
        probe_entry.endpoints,
        vec![Endpoint::parse(&format!("tcp://{tcp_addr}"))?]
    );
    assert!(saved_hosts.get("ext-host").is_none());
    Ok(())
}

#[cfg(unix)]
const PTY_MULTI_HOST_PREFS_DRIVER: &str = r#"
import codecs, fcntl, os, pty, re, select, struct, subprocess, sys, termios, time

baro_bin = sys.argv[1]
master, slave = pty.openpty()
ROWS, COLS = 20, 58
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))

def attach_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

cmd = [baro_bin, "--demo-multi-host", "-S", "mac-studio"]
proc = None
try:
    proc = subprocess.Popen(
        cmd,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=attach_ctty,
    )
    os.close(slave)
    slave = None

    # The app redraws only changed cells, so words can arrive in pieces. Keep a real 58x20 screen
    # and match against that instead of the raw output.
    grid = [[" "] * COLS for _ in range(ROWS)]
    row = col = 0
    pending = ""
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    TOKEN = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])|\x1b[^\[]|\x1b\[[0-9;?]*$|\x1b$|(.)", re.S)

    def feed(chunk):
        global row, col, pending
        text, pending = pending + decoder.decode(chunk), ""
        for token in TOKEN.finditer(text):
            args, command, char = token.groups()
            if command == "H":
                parts = (args or "1;1").split(";")
                row = max(0, int(parts[0] or "1") - 1)
                col = max(0, int(parts[1] if len(parts) > 1 and parts[1] else "1") - 1)
            elif command == "J":
                mode_j = int((args or "0").split(";")[0] or "0")
                if mode_j == 0:
                    if row < ROWS:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    for r in range(row + 1, ROWS):
                        grid[r][:] = [" "] * COLS
                elif mode_j == 1:
                    for r in range(0, min(row, ROWS)):
                        grid[r][:] = [" "] * COLS
                    if row < ROWS:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                elif mode_j in (2, 3):
                    for line in grid:
                        line[:] = [" "] * COLS
            elif command == "K":
                mode_k = int((args or "0").split(";")[0] or "0")
                if row < ROWS:
                    if mode_k == 0:
                        for c in range(min(col, COLS), COLS):
                            grid[row][c] = " "
                    elif mode_k == 1:
                        for c in range(0, min(col + 1, COLS)):
                            grid[row][c] = " "
                    elif mode_k == 2:
                        grid[row][:] = [" "] * COLS
            elif command == "C":
                col += int((args or "1").split(";")[0] or "1")
            elif char is not None:
                if row < ROWS and col < COLS and char.isprintable():
                    grid[row][col] = char
                    col += 1
            elif command is None and token.end() == len(text):
                pending = token.group()

    def screen():
        return "\n".join("".join(line) for line in grid)

    def pump(timeout=0.05):
        r, _, _ = select.select([master], [], [], timeout)
        if not r:
            return False
        try:
            chunk = os.read(master, 4096)
        except OSError:
            return False
        if not chunk:
            return False
        feed(chunk)
        return True

    def wait_for(text, shown=True, timeout=20.0):
        deadline = time.monotonic() + timeout
        while (text in screen()) != shown:
            if time.monotonic() > deadline:
                sys.exit(f"timed out waiting for {text!r} shown={shown}:\n{screen()}")
            pump(0.05)

    # The app ignores keys while it loads or saves, and Esc merges with a key sent right after it,
    # so each step waits for the screen the last key leads to.
    def send(data, text, shown=True):
        os.write(master, data)
        wait_for(text, shown)

    def wait_exit(timeout=20.0):
        deadline = time.monotonic() + timeout
        while proc.poll() is None:
            pump(0.05)
            if time.monotonic() > deadline:
                sys.exit("timed out waiting for baro to exit")
        while pump(0.05):
            pass
        return proc.wait()

    wait_for("mac-studio")

    # 1. Open Lens Manager and prefer Compute (row 3) for `mac-studio`.
    send(b"v", "[m]Manage")
    send(b"m", "host: mac-studio")
    wait_for("saving", shown=False)
    print(screen())
    send(b"jjj", "▸   4 Compute")
    send(b"p", "Compute #2 [pref]")
    wait_for("saving", shown=False)
    wait_for("host: mac-studio")
    send(b"\x1b", "Manage lenses", shown=False)

    # 2. Open Host Manager, wait until loading/syncing clears on the reconstructed screen,
    #    add a host, verify active host stayed mac-studio, then quit.
    send(b"h", "[m] Manage")
    send(b"m", "No saved hosts")
    wait_for("Active target: mac-studio")
    wait_for("syncing", shown=False)
    wait_for("Loading saved hosts", shown=False)
    print(screen())
    send(b"a", "Add host")
    send(b"gpu-rack\t\ttcp://10.20.30.40:47621\r", "Added host 'gpu-rack'.")
    wait_for("syncing", shown=False)
    wait_for("saving", shown=False)
    wait_for("Active target: mac-studio")
    print(screen())
    send(b"\x1b", "Hosts registry", shown=False)
    os.write(master, b"q")

    rc = wait_exit(timeout=20.0)
    sys.exit(rc)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5)
    for fd in (slave, master):
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
"#;

#[cfg(unix)]
#[test]
fn pty_58_col_multi_host_prefers_active_peer_and_keeps_target_stable()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let sandbox = std::env::temp_dir().join(format!(
        "baro-pty-multi-manage-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&sandbox)?;
    let _cleanup = DirCleanup(sandbox.clone());

    let lenses_path = sandbox.join("lenses.json");
    let hosts_path = sandbox.join("hosts.json");

    // REASON(2026-12-19): Exercises the multi-host TUI event loop inside a real 58x20 PTY.
    #[expect(clippy::disallowed_types)]
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(PTY_MULTI_HOST_PREFS_DRIVER)
        .arg(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_CONFIG_HOME", sandbox.join("config"))
        .env("XDG_RUNTIME_DIR", &sandbox)
        .env("BARO_LENSES_PATH", &lenses_path)
        .env("BARO_HOSTS_PATH", &hosts_path)
        .env("TERM", "xterm-256color")
        .output()?;

    assert!(
        output.status.success(),
        "multi-host PTY failed ({:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let screen = String::from_utf8_lossy(&output.stdout);
    assert!(
        screen.contains("host: mac-studio"),
        "missing peer key in Lens Manager"
    );
    assert!(
        screen.contains("Active target: mac-studio"),
        "missing stable target note in Host Manager"
    );

    let saved_lenses: LensBook = serde_json::from_str(&fs::read_to_string(&lenses_path)?)?;
    assert_eq!(
        saved_lenses
            .config()
            .peer_hosts
            .get("registry:mac-studio")
            .map(String::as_str),
        Some("Compute")
    );
    assert!(saved_lenses.config().hosts.is_empty());
    let saved_hosts = barod::client::load_host_registry(&hosts_path)?;
    assert!(saved_hosts.get("gpu-rack").is_some());
    Ok(())
}

fn live_plan_with_entries(
    entries: &[(&str, &str)],
    active_host: Option<&str>,
) -> Result<(HostRegistry, barod::client::LivePeerPlan), Box<dyn std::error::Error>> {
    let mut reg = HostRegistry::default();
    for (label, uri) in entries {
        reg.upsert(HostEntry {
            label: HostId::new(*label)?,
            endpoints: vec![Endpoint::parse(uri)?],
            icon: None,
        });
    }
    let session = barod::client::LiveSessionConfig::new(
        active_host.map(str::to_owned),
        Vec::new(),
        false,
        1_000,
    );
    let plan = session.rebuild_plan_for_reload(&reg)?;
    Ok((reg, plan))
}

fn assert_connecting_transport_visibility(state: &mut AppState) {
    let waiting_58 = render_to_string(state, 58, 20);
    assert!(
        waiting_58.contains("lab") && waiting_58.contains("tcp"),
        "{waiting_58}"
    );
    assert!(
        !waiting_58.contains("10.0.0.5"),
        "leaked IP before connect: {waiting_58}"
    );
    state.handle_key(key(KeyCode::Char('h')));
    let switcher_58 = render_to_string(state, 58, 20);
    assert_no_box_corners(&switcher_58);
    assert!(switcher_58.contains("tcp"), "{switcher_58}");
    assert!(switcher_58.contains("ssh"), "{switcher_58}");
    assert!(
        !switcher_58.contains("ops@nas-box"),
        "leaked ssh target: {switcher_58}"
    );
    state.handle_key(key(KeyCode::Esc));
}

fn assert_tui_reconnecting_notice_clears_on_connected_tick(state: &mut AppState) {
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("lab") && n.contains("endpoints changed"))
    );
    let mut reconn_sim = SimCollector::with_scenario(23, SimScenario::AgentsMemory);
    state.lens_notice = Some(String::from("Lens fallback preserved"));
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: 1,
        snapshot: Box::new(reconn_sim.preseed_history(1).remove(0)),
        status: PeerStatus::Connected {
            rtt_ms: Some(5),
            transport: String::from("ssh"),
        },
    });
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("lab") && n.contains("endpoints changed"))
    );
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: 2,
        snapshot: Box::new(reconn_sim.preseed_history(1).remove(0)),
        status: PeerStatus::Connected {
            rtt_ms: Some(2),
            transport: String::from("tcp"),
        },
    });
    assert_eq!(state.host_notice, None);
    assert_eq!(
        state.lens_notice.as_deref(),
        Some("Lens fallback preserved")
    );
    state.host_notice = Some(String::from("Invalid hosts.json: keep unrelated"));
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: 2,
        snapshot: Box::new(reconn_sim.preseed_history(1).remove(0)),
        status: PeerStatus::Connected {
            rtt_ms: Some(2),
            transport: String::from("tcp"),
        },
    });
    assert_eq!(
        state.host_notice.as_deref(),
        Some("Invalid hosts.json: keep unrelated")
    );
    state.host_notice = None;
    state.lens_notice = None;
}

#[test]
fn live_peer_reconciliation_shows_transport_reorders_replaces_and_removes_active_peer()
-> Result<(), Box<dyn std::error::Error>> {
    let (initial_reg, initial_plan) = live_plan_with_entries(
        &[
            ("lab", "tcp://10.0.0.5:47621"),
            ("nas", "ssh://ops@nas-box"),
        ],
        Some("lab"),
    )?;
    let mut state = AppState::with_peers(
        initial_plan.initial_slots.clone(),
        initial_plan.active_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_peer_endpoints(initial_plan.peer_endpoints())
    .with_host_registry(initial_reg);

    assert_connecting_transport_visibility(&mut state);

    let mut local_sim = SimCollector::with_scenario(7, SimScenario::MlDataloader);
    let mut lab_sim = SimCollector::with_scenario(19, SimScenario::AgentsMemory);
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: local_sim.preseed_history(5),
        status: PeerStatus::Local,
    });
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: lab_sim.preseed_history(6),
        status: PeerStatus::Connected {
            rtt_ms: Some(3),
            transport: String::from("tcp"),
        },
    });
    assert_eq!(state.active_host_label(), Some("lab"));
    assert_eq!(state.history.len(), 6);

    let (_, reordered_plan) = live_plan_with_entries(
        &[
            ("nas", "ssh://ops@nas-box"),
            ("lab", "tcp://10.0.0.5:47621"),
            ("gpu", "tcp://10.0.0.8:47621"),
        ],
        Some("lab"),
    )?;
    state.reconcile_live_peers(&reordered_plan);
    assert_eq!(state.active_host_index(), 2);
    assert_eq!(state.active_host_label(), Some("lab"));
    assert_eq!(state.history.len(), 6);

    let (_, replaced_plan) = live_plan_with_entries(
        &[
            ("nas", "ssh://ops@nas-box"),
            ("lab", "tcp://10.0.0.99:47621"),
            ("gpu", "tcp://10.0.0.8:47621"),
        ],
        Some("lab"),
    )?;
    state.reconcile_live_peers(&replaced_plan);
    assert_eq!(state.active_host_label(), Some("lab"));
    assert_eq!(state.history.len(), 0);
    assert_tui_reconnecting_notice_clears_on_connected_tick(&mut state);

    let (_, removed_plan) = live_plan_with_entries(
        &[
            ("nas", "ssh://ops@nas-box"),
            ("gpu", "tcp://10.0.0.8:47621"),
        ],
        Some("lab"),
    )?;
    state.reconcile_live_peers(&removed_plan);
    assert_eq!(state.active_host_index(), 0);
    assert_eq!(state.active_host_label(), Some("local"));
    assert_eq!(state.history.len(), 5);
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("lab") && n.contains("local"))
    );
    let after_remove_58 = render_to_string(&state, 58, 20);
    assert_no_box_corners(&after_remove_58);
    assert!(
        after_remove_58.contains("Switched to local") && after_remove_58.contains("lab"),
        "58-col fallback notice must keep destination `local` and removed host visible:\n{after_remove_58}"
    );

    state.apply_host_event(HostEvent::ExternalUpdated(Err(String::from(
        "syntax error",
    ))));
    assert_eq!(state.host_count(), 3);
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("Invalid hosts.json"))
    );

    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    state.handle_key(shift(KeyCode::Char('P')));
    let lm_58 = render_to_string(&state, 58, 20);
    assert!(lm_58.contains("host: nas"), "{lm_58}");
    Ok(())
}

#[test]
fn tui_explicit_host_uri_stays_pinned_when_saved_host_with_same_endpoint_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let mut lab_sim = SimCollector::with_scenario(19, SimScenario::AgentsMemory);
    let (reg_a, plan_a) = live_plan_with_entries(
        &[("lab", "tcp://10.0.0.10:47621")],
        Some("tcp://10.0.0.10:47621"),
    )?;
    let mut pinned = AppState::with_peers(
        plan_a.initial_slots.clone(),
        plan_a.active_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_a)
    .with_host_registry(reg_a);
    pinned.apply_peer_update(PeerUpdate::Backfill {
        host_idx: plan_a.active_idx,
        frames: lab_sim.preseed_history(4),
        status: PeerStatus::Connected {
            rtt_ms: Some(2),
            transport: String::from("tcp"),
        },
    });
    let (_, plan_b) = live_plan_with_entries(
        &[("lab", "tcp://10.0.0.20:47621")],
        Some("tcp://10.0.0.10:47621"),
    )?;
    pinned.reconcile_live_peers(&plan_b);
    assert_eq!(pinned.active_host_index(), 2);
    assert_eq!(pinned.active_host_label(), Some("10.0.0.10"));
    assert_eq!(pinned.history.len(), 4);
    assert_eq!(pinned.host_notice, None);

    // Literal `--peer tcp://10.0.0.10:47621` must also preserve its `CliAdHoc` slot and history
    // when a saved registry host with identical endpoints is added.
    let peer_session = barod::client::LiveSessionConfig::new(
        None,
        vec![String::from("tcp://10.0.0.10:47621")],
        false,
        1_000,
    );
    let peer_init = peer_session.build_initial_plan(&HostRegistry::default())?;
    let mut peer_state = AppState::with_peers(
        peer_init.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&peer_init);
    peer_state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: lab_sim.preseed_history(4),
        status: PeerStatus::Connected {
            rtt_ms: Some(2),
            transport: String::from("tcp"),
        },
    });
    let mut reg_match = HostRegistry::default();
    reg_match.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.10:47621")?],
        icon: None,
    });
    let peer_after = peer_session.rebuild_plan_for_reload(&reg_match)?;
    peer_state.reconcile_live_peers(&peer_after);
    assert_eq!(peer_state.active_host_index(), 2);
    assert_eq!(peer_state.active_host_label(), Some("10.0.0.10"));
    assert_eq!(peer_state.history.len(), 4);
    assert_eq!(peer_state.host_notice, None);
    Ok(())
}

#[test]
fn tui_reconnecting_notice_clears_after_display_label_shifts_from_local_2_to_local_3()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::LiveSessionConfig;

    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let mut reg_v1 = HostRegistry::default();
    reg_v1.upsert(HostEntry {
        label: HostId::new("local")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let plan_v1 = session.build_initial_plan(&reg_v1)?;
    assert_eq!(
        plan_v1.initial_slots.get(1).map(|(h, _)| h.as_str()),
        Some("local-2")
    );
    let mut state = AppState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_v1);

    // Replace saved `local`'s endpoints -> shows `local-2` reconnecting notice.
    let mut reg_v2 = HostRegistry::default();
    reg_v2.upsert(HostEntry {
        label: HostId::new("local")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    let plan_v2 = session.rebuild_plan_for_reload(&reg_v2)?;
    state.reconcile_live_peers(&plan_v2);
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("local-2") && n.contains("reconnecting"))
    );

    // Open Lens Manager (`v` -> `m`) and select saved `local` (`local-2`) via Shift+P so it tracks PeerOrigin.
    state.host_manager.registry = reg_v2.clone();
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.input_mode, InputMode::LensManager);
    state.handle_key(key(KeyCode::Char('P'))); // active `local-2` -> `local`
    assert_eq!(state.lens_manager.target_host.as_deref(), Some("local"));
    state.handle_key(key(KeyCode::Char('P'))); // `local` -> `local-2` (Registry { key: "local" })
    assert_eq!(state.lens_manager.target_host.as_deref(), Some("local-2"));

    // Add a saved host literally named `local-2` -> active saved `local` shifts to `local-3`.
    let mut reg_v3 = reg_v2;
    reg_v3.upsert(HostEntry {
        label: HostId::new("local-2")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.3:47621")?],
        icon: None,
    });
    let plan_v3 = session.rebuild_plan_for_reload(&reg_v3)?;
    state.host_manager.registry = reg_v3;
    state.reconcile_live_peers(&plan_v3);
    assert_eq!(state.active_host_label(), Some("local-3"));
    assert_eq!(
        state.host_notice.as_deref(),
        Some("Host 'local-3' endpoints changed; reconnecting"),
        "reconnecting notice text must refresh when rendered label shifts local-2 -> local-3"
    );
    assert_eq!(
        state.lens_manager.target_host.as_deref(),
        Some("local-3"),
        "TUI lens preference target must follow PeerOrigin local-2 -> local-3 instead of new local-2"
    );
    assert_eq!(
        state.lens_manager.banner.as_ref().map(|b| b.text.as_str()),
        Some("Host preference target set to 'local-3'."),
        "target-selection banner must refresh when rendered label shifts local-2 -> local-3"
    );
    state.handle_key(key(KeyCode::Esc));

    // Connected telemetry on `local-3` still clears the reconnecting notice keyed by PeerOrigin.
    let mut sim = SimCollector::with_scenario(43, SimScenario::AgentsMemory);
    state.apply_peer_update(PeerUpdate::Tick {
        host_idx: state.active_host_index(),
        snapshot: Box::new(sim.preseed_history(1).remove(0)),
        status: PeerStatus::Connected {
            rtt_ms: Some(2),
            transport: String::from("tcp"),
        },
    });
    assert_eq!(state.host_notice, None);
    Ok(())
}

#[test]
fn tui_demo_multi_host_shift_p_cycles_all_three_demo_hosts_with_empty_registry()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Even if all 3 multi-host demo slots start with `PeerStatus::Local`, `AppState::with_peers`
    //    gives each named peer a distinct `PeerOrigin`, so Shift+P cycles all 3 with an empty registry.
    let demo_slots = vec![
        (HostId::new("mac-studio")?, PeerStatus::Local),
        (HostId::new("linux-ml")?, PeerStatus::Local),
        (HostId::new("win-gaming")?, PeerStatus::Local),
    ];
    let mut state = AppState::with_peers(
        demo_slots.clone(),
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_demo_mode(true);
    assert_eq!(state.host_manager.registry.list(), []);
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.input_mode, InputMode::LensManager);

    state.handle_key(key(KeyCode::Char('P')));
    assert_eq!(state.lens_manager.target_host.as_deref(), Some("linux-ml"));
    state.handle_key(key(KeyCode::Char('P')));
    assert_eq!(
        state.lens_manager.target_host.as_deref(),
        Some("win-gaming")
    );
    state.handle_key(key(KeyCode::Char('P')));
    assert_eq!(
        state.lens_manager.target_host.as_deref(),
        Some("mac-studio")
    );

    // 2. Starting on a non-local demo host (`win-gaming`) must still cycle through `mac-studio`
    //    and `linux-ml` without replacing `mac-studio` with `"local"`.
    let mut remote_active =
        AppState::with_peers(demo_slots, 2, ThemePalette::from_kind(ThemeKind::Dark))
            .with_demo_mode(true);
    remote_active.handle_key(key(KeyCode::Char('v')));
    remote_active.handle_key(key(KeyCode::Char('m')));
    remote_active.handle_key(key(KeyCode::Char('P')));
    assert_eq!(
        remote_active.lens_manager.target_host.as_deref(),
        Some("mac-studio")
    );
    remote_active.handle_key(key(KeyCode::Char('P')));
    assert_eq!(
        remote_active.lens_manager.target_host.as_deref(),
        Some("linux-ml")
    );
    remote_active.handle_key(key(KeyCode::Char('P')));
    assert_eq!(
        remote_active.lens_manager.target_host.as_deref(),
        Some("win-gaming")
    );
    Ok(())
}

#[test]
fn tui_lens_switch_and_preview_cancel_preserve_invalid_lenses_warning() {
    let mut state = AppState::with_palette(ThemePalette::from_kind(ThemeKind::Dark));
    state.apply_lens_event(&LensEvent::ExternalUpdated(Err(String::from(
        "broken json",
    ))));
    assert!(
        state
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json") && n.contains("broken json"))
    );

    // Previewing a lens (`v` -> `j`) and cancelling (`Esc`) must preserve the invalid-file warning.
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.lens, 0);
    assert!(
        state
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json") && n.contains("broken json")),
        "cancelling lens preview wiped Invalid lenses.json warning: {:?}",
        state.lens_notice
    );

    // Switching to another lens (`v` -> `j` -> `Enter`) must also preserve the warning.
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.lens, 1);
    assert!(
        state
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json") && n.contains("broken json")),
        "switching lenses wiped Invalid lenses.json warning: {:?}",
        state.lens_notice
    );

    // Clean reload clears the warning.
    state.apply_lens_event(&LensEvent::ExternalUpdated(Ok(
        baro_core::profiles::LensBook::default(),
    )));
    assert_eq!(state.lens_notice, None);
}

#[test]
fn tui_live_reload_preserves_peer_origin_and_picker_target()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::LiveSessionConfig;

    // 1. Removing active saved `lab` must NOT transfer focus to an unrelated ad-hoc `--peer tcp://lab:47699`.
    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let adhoc_session = LiveSessionConfig::new(
        Some(String::from("lab")),
        vec![String::from("tcp://lab:47699")],
        false,
        1_000,
    );
    let initial = adhoc_session.build_initial_plan(&reg)?;
    let mut state = AppState::with_peers(
        initial.initial_slots.clone(),
        initial.active_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&initial);
    let mut local_sim = SimCollector::with_scenario(1, SimScenario::AgentsMemory);
    let mut adhoc_sim = SimCollector::with_scenario(2, SimScenario::MlDataloader);
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 0,
        frames: local_sim.preseed_history(3),
        status: PeerStatus::Local,
    });
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 2,
        frames: adhoc_sim.preseed_history(4),
        status: PeerStatus::Connected {
            rtt_ms: Some(5),
            transport: String::from("tcp"),
        },
    });
    assert_eq!(state.active_host_index(), 1);
    assert_eq!(state.active_host_label(), Some("lab"));

    let empty = HostRegistry::default();
    let after_remove = adhoc_session.rebuild_plan_for_reload(&empty)?;
    state.reconcile_live_peers(&after_remove);
    // Focus switches cleanly to `local`, while ad-hoc peer keeps its history at slot 1.
    assert_eq!(state.active_host_index(), 0);
    assert_eq!(state.active_host_label(), Some("local"));
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("Switched to local") && n.contains("lab"))
    );
    state.switch_host(1);
    assert_eq!(state.history.len(), 4);

    // 2. Host Switcher highlight follows reordered peers by identity and invalidates on removal.
    let (_, plan_ab) = live_plan_with_entries(
        &[
            ("alpha", "tcp://10.0.0.1:47621"),
            ("beta", "tcp://10.0.0.2:47621"),
        ],
        Some("local"),
    )?;
    let mut picker_state = AppState::with_peers(
        plan_ab.initial_slots.clone(),
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_ab);
    picker_state.handle_key(key(KeyCode::Char('h')));
    picker_state.handle_key(key(KeyCode::Char('j'))); // highlight alpha (1)
    picker_state.handle_key(key(KeyCode::Char('j'))); // highlight beta (2)
    assert_eq!(picker_state.host_picker_idx, 2);
    let (_, plan_ba) = live_plan_with_entries(
        &[
            ("beta", "tcp://10.0.0.2:47621"),
            ("alpha", "tcp://10.0.0.1:47621"),
        ],
        Some("local"),
    )?;
    picker_state.reconcile_live_peers(&plan_ba);
    assert_eq!(picker_state.host_picker_idx, 1);
    picker_state.handle_key(key(KeyCode::Enter));
    assert_eq!(picker_state.active_host_label(), Some("beta"));

    // Highlight `alpha` (now at index 2), remove `alpha` while switcher is open: Enter & 'c' must not retarget!
    picker_state.handle_key(key(KeyCode::Char('h')));
    picker_state.handle_key(key(KeyCode::Char('j'))); // highlight alpha (2)
    let (_, plan_only_beta) =
        live_plan_with_entries(&[("beta", "tcp://10.0.0.2:47621")], Some("local"))?;
    picker_state.reconcile_live_peers(&plan_only_beta);
    picker_state.handle_key(key(KeyCode::Char('c')));
    assert_eq!(picker_state.input_mode, InputMode::HostSwitcher);
    picker_state.handle_key(key(KeyCode::Enter));
    assert_eq!(picker_state.input_mode, InputMode::HostSwitcher);
    assert_eq!(picker_state.active_host_label(), Some("beta"));
    Ok(())
}

#[test]
fn tui_unrelated_host_reload_preserves_active_lens_preview_and_selection()
-> Result<(), Box<dyn std::error::Error>> {
    let (_, plan_ab) = live_plan_with_entries(
        &[
            ("alpha", "tcp://10.0.0.1:47621"),
            ("beta", "tcp://10.0.0.2:47621"),
        ],
        Some("alpha"),
    )?;
    let mut state = AppState::with_peers(
        plan_ab.initial_slots.clone(),
        plan_ab.active_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_ab);
    let mut sim = SimCollector::with_scenario(17, SimScenario::AgentsMemory);
    state.apply_peer_update(PeerUpdate::Backfill {
        host_idx: 1,
        frames: sim.preseed_history(5),
        status: PeerStatus::Connected {
            rtt_ms: Some(4),
            transport: String::from("tcp"),
        },
    });
    // Select second workload and open Lens Switcher previewing a different lens.
    state.handle_key(key(KeyCode::Char('j')));
    let original_workload = state.selected_workload_id.clone();
    assert!(original_workload.is_some());
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('j')));
    state.handle_key(key(KeyCode::Char('j')));
    let preview_idx = state.lens_picker_idx;
    assert_eq!(state.input_mode, InputMode::LensSwitcher);
    assert_ne!(preview_idx, state.lens);

    // Unrelated host add + reorder + removal must NOT interrupt active lens preview or saved selection.
    let (_, plan_with_gamma) = live_plan_with_entries(
        &[
            ("beta", "tcp://10.0.0.2:47621"),
            ("alpha", "tcp://10.0.0.1:47621"),
            ("gamma", "tcp://10.0.0.3:47621"),
        ],
        Some("alpha"),
    )?;
    state.reconcile_live_peers(&plan_with_gamma);
    assert_eq!(state.active_host_index(), 2);
    assert_eq!(state.input_mode, InputMode::LensSwitcher);
    assert_eq!(state.lens_picker_idx, preview_idx);

    // Pressing Esc cancels preview cleanly and restores original lens + saved workload selection.
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert_eq!(state.selected_workload_id, original_workload);
    Ok(())
}

#[test]
fn tui_host_save_conflict_reconciles_live_peers_while_preserving_draft()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let session = LiveSessionConfig::new(Some(String::from("lab")), Vec::new(), false, 1_000);
    let conflict_init = session.build_initial_plan(&reg)?;
    let mut manager = MultiHostManager::start_with_config(
        conflict_init.specs.clone(),
        ManagerConfig {
            handshake_timeout: std::time::Duration::from_millis(50),
            stream_read_timeout: std::time::Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );
    let mut conflict_state = AppState::with_peers(
        conflict_init.initial_slots.clone(),
        conflict_init.active_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&conflict_init)
    .with_host_registry(reg.clone());
    conflict_state.handle_key(key(KeyCode::Char('h')));
    conflict_state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(
        conflict_state.take_host_command(),
        Some(HostCommand::Reload)
    );
    conflict_state
        .apply_host_event_live(HostEvent::Reloaded(Ok(reg)), Some((&mut manager, &session)));
    conflict_state.handle_key(key(KeyCode::Char('e'))); // open Edit draft on `lab`
    conflict_state.handle_key(key(KeyCode::Char('x'))); // dirty unsaved draft
    conflict_state.handle_key(key(KeyCode::Enter)); // submit save -> triggers conflict
    assert!(matches!(
        conflict_state.take_host_command(),
        Some(HostCommand::Save { .. })
    ));
    conflict_state.apply_host_event_live(
        HostEvent::SaveConflict {
            message: String::from("Hosts changed in another client, reload before continuing"),
            latest: Ok(HostRegistry::default()),
        },
        Some((&mut manager, &session)),
    );
    // Unsaved draft stays open while live peers reconcile and active removed peer switches to local.
    assert!(matches!(
        conflict_state.host_manager.view,
        baro_tui::host_manager::HostManagerView::Edit(_)
    ));
    assert_eq!(conflict_state.host_count(), 1);
    assert_eq!(conflict_state.active_host_index(), 0);
    assert_eq!(conflict_state.active_host_label(), Some("local"));
    assert_eq!(manager.peer_endpoints(1), []);
    Ok(())
}

#[cfg(unix)]
const PTY_LIVE_CROSS_CLIENT_DRIVER: &str = r#"
import codecs, fcntl, os, pty, re, select, struct, subprocess, sys, termios, time

baro_bin = sys.argv[1]
alpha_uri = sys.argv[2]
beta_uri = sys.argv[3]
lenses_path = sys.argv[4]
hosts_path = sys.argv[5]
sandbox = sys.argv[6]

env = dict(os.environ)
env["XDG_CONFIG_HOME"] = os.path.join(sandbox, "config")
env["XDG_RUNTIME_DIR"] = sandbox
env["BARO_LENSES_PATH"] = lenses_path
env["BARO_HOSTS_PATH"] = hosts_path
env["TERM"] = "xterm-256color"

def run_cli(*args):
    res = subprocess.run([baro_bin, *args], env=env, capture_output=True, text=True, check=True)
    return res.stdout

# Pre-seed hosts.json with `alpha` via real CLI before launching live TUI focused on `alpha`.
run_cli("hosts", "add", "alpha", alpha_uri)

ROWS, COLS = 22, 76
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
proc = subprocess.Popen(
    [baro_bin, "--no-autostart", "-S", "alpha"],
    stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True,
)
os.close(slave)

grid = [[" "] * COLS for _ in range(ROWS)]
cur_r, cur_c = 0, 0
pending = ""
utf8_decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
CSI_RE = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])")

def feed(data):
    global cur_r, cur_c, pending
    text = pending + utf8_decoder.decode(data)
    pending = ""
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "\x1b":
            if i + 1 >= n:
                pending = text[i:]
                break
            if text[i + 1] == "[":
                m = CSI_RE.match(text, i)
                if not m:
                    if n - i < 32:
                        pending = text[i:]
                        break
                    i += 1
                    continue
                params, cmd = m.group(1), m.group(2)
                if cmd in ("H", "f"):
                    parts = [p for p in params.split(";") if p]
                    cur_r = max(0, min(ROWS - 1, (int(parts[0]) - 1) if len(parts) >= 1 else 0))
                    cur_c = max(0, min(COLS - 1, (int(parts[1]) - 1) if len(parts) >= 2 else 0))
                elif cmd == "C":
                    cur_c = min(COLS - 1, cur_c + (int(params) if params.isdigit() else 1))
                elif cmd == "J" and params in ("2", "3"):
                    for r in range(ROWS):
                        grid[r] = [" "] * COLS
                elif cmd == "K":
                    for c in range(cur_c, COLS):
                        grid[cur_r][c] = " "
                i = m.end()
                continue
            i += 2
            continue
        if ch == "\r":
            cur_c = 0
        elif ch == "\n":
            cur_r = min(ROWS - 1, cur_r + 1)
        elif ch >= " ":
            if 0 <= cur_r < ROWS and 0 <= cur_c < COLS:
                grid[cur_r][cur_c] = ch
                cur_c += 1
        i += 1

def screen_text():
    return "\n".join("".join(row).rstrip() for row in grid)

history = []

def drain(duration):
    end = time.monotonic() + duration
    while time.monotonic() < end:
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 4096)
                if not chunk:
                    break
                feed(chunk)
            except OSError:
                break

def send(data, pause=0.2):
    os.write(master, data)
    drain(pause)

def wait_for(needle, timeout=8.0):
    deadline = time.monotonic() + timeout
    while needle not in screen_text() and time.monotonic() < deadline:
        drain(0.1)
    snap = screen_text()
    assert needle in snap, f"timed out waiting for {needle!r}; screen:\n{snap}"
    history.append(snap)

# Wait until live TUI connects to `alpha` and renders live telemetry.
wait_for("alpha", 8.0)
wait_for("CPU", 8.0)

# 1. External CLI creates a custom lens -> reaches running TUI without relaunching -> activate -> CLI deletes it -> fallback to Default!
run_cli("lenses", "create", "LiveOps", "--from", "Server", "--filter", "train", "--memory-warning", "52")
deadline = time.monotonic() + 5.0
while "LiveOps" not in screen_text() and time.monotonic() < deadline:
    send(b"7", 0.25)
assert "LiveOps" in screen_text(), f"timed out waiting for external LiveOps lens activation:\n{screen_text()}"
history.append(screen_text())
run_cli("lenses", "delete", "LiveOps")
wait_for("switched to Default", 5.0)

# 2. External CLI adds `beta` -> appears live in Host Switcher without relaunching!
run_cli("hosts", "add", "beta", beta_uri)
send(b"h", 0.2)
wait_for("beta", 5.0)
send(b"h", 0.2)

# 3. External CLI removes the currently active peer (`alpha`) -> running TUI switches cleanly to `local` with notice (no crash, no silent retarget to `beta`)!
run_cli("hosts", "remove", "alpha")
wait_for("Switched to local: host 'alpha' was removed", 5.0)

# 4. Open Host Switcher to confirm `local` and `beta` remain selectable and `alpha` is gone from the host table.
send(b"h", 0.25)
wait_for("beta", 5.0)
final_switcher = screen_text()
switcher_rows = "\n".join(final_switcher.splitlines()[10:])
assert "local" in switcher_rows, f"local missing from Host Switcher:\n{final_switcher}"
assert "beta" in switcher_rows, f"beta missing from Host Switcher:\n{final_switcher}"
assert "alpha" not in switcher_rows, f"removed alpha still in Host Switcher:\n{final_switcher}"
send(b"h", 0.15)
send(b"q", 0.25)

rc = proc.wait(timeout=6)
os.close(master)
sys.stdout.write("\n---\n".join(history))
sys.exit(rc)
"#;

#[cfg(unix)]
#[test]
// REASON(2026-12-25): Drives the real `baro` CLI and live multi-host TUI against two live TCP daemons inside a PTY.
#[expect(clippy::disallowed_types)]
fn pty_live_cli_edits_reload_running_tui_lenses_and_hosts_with_active_peer_removal()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use barod::server::{DaemonConfig, DaemonServer};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let sandbox = std::env::temp_dir().join(format!(
        "baro-pty-live-reload-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&sandbox)?;
    let _cleanup = DirCleanup(sandbox.clone());

    let lenses_path = sandbox.join("lenses.json");
    let hosts_path = sandbox.join("hosts.json");

    let alpha_srv = DaemonServer::spawn(
        SimCollector::with_scenario(19, SimScenario::AgentsMemory),
        DaemonConfig::default(),
    )?;
    let (alpha_addr, alpha_listener) = alpha_srv.serve_tcp("127.0.0.1:0")?;

    let beta_srv = DaemonServer::spawn(
        SimCollector::with_scenario(29, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let (beta_addr, beta_listener) = beta_srv.serve_tcp("127.0.0.1:0")?;

    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(PTY_LIVE_CROSS_CLIENT_DRIVER)
        .arg(env!("CARGO_BIN_EXE_baro"))
        .arg(format!("tcp://{alpha_addr}"))
        .arg(format!("tcp://{beta_addr}"))
        .arg(&lenses_path)
        .arg(&hosts_path)
        .arg(&sandbox)
        .output()?;

    alpha_srv.shutdown();
    beta_srv.shutdown();
    alpha_listener
        .join()
        .map_err(|_| "alpha listener thread panicked")?;
    beta_listener
        .join()
        .map_err(|_| "beta listener thread panicked")?;

    assert!(
        output.status.success(),
        "live cross-client PTY failed ({:?}):\nSTDOUT:\n{}\nSTDERR:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let screen = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "LiveOps",
        "switched to Default",
        "beta",
        "Switched to local",
    ] {
        assert!(screen.contains(needle), "missing {needle:?} in PTY output");
    }
    Ok(())
}

#[test]
fn tui_saved_local_preference_persists_across_disambiguation_and_restart()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::profiles::{LensBook, LensConfig};
    use baro_tui::lens_manager::LensCommand;
    use barod::client::LiveSessionConfig;
    use barod::preferences::LensEdit;

    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let mut reg_v1 = HostRegistry::default();
    reg_v1.upsert(HostEntry {
        label: HostId::new("local")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let plan_v1 = session.build_initial_plan(&reg_v1)?;

    // Open Lens Manager while saved `local` (rendered `local-2`) is active and press `p` on Compute:
    // the queued edit must persist under stable key `registry:local`, not transient `local-2`.
    let mut state = AppState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_v1);
    assert_eq!(state.preferred_host_display_label(), "local-2");
    assert_eq!(state.preferred_host_storage_key(), "registry:local");
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    for _ in 0..3 {
        state.handle_key(key(KeyCode::Char('j')));
    }
    state.handle_key(key(KeyCode::Char('p')));
    let queued = state.lens_manager.take_command();
    assert!(
        matches!(
            queued.as_ref(),
            Some(LensCommand::Save {
                edit,
                prefer_guard: Some(guard),
                ..
            }) if matches!(
                edit.as_ref(),
                LensEdit::PreferPeer { key, name }
                    if key == "registry:local" && name == "Compute"
            ) && guard.display_label == "local-2"
                && guard.origin == baro_core::hosts::PeerOrigin::Registry {
                    key: HostId::new("local").unwrap_or_else(|_| HostId::localhost()),
                }
        ),
        "expected stable registry:local prefer edit with PreferTargetGuard, got {queued:?}"
    );
    // Simulate a host-target conflict from `save_lens_checked` arriving back at Lens Manager.
    state.apply_lens_event(&LensEvent::SaveConflict {
        message: String::from(
            "Host target 'local-2' changed in another client; reload and reconfirm before saving its preferred lens",
        ),
        latest: Ok(state.lenses.clone()),
    });
    assert!(
        state
            .lens_manager
            .banner
            .as_ref()
            .is_some_and(|b| b.text.contains("Host target 'local-2' changed")),
        "expected host-target conflict banner, got {:?}",
        state.lens_manager.banner
    );
    state.handle_key(key(KeyCode::Esc));

    // Apply saved book with `peer_hosts["registry:local"] -> Compute`, then add literal `local-2`.
    let mut cfg = LensConfig::default();
    cfg.peer_hosts
        .insert(String::from("registry:local"), String::from("Compute"));
    let book = LensBook::try_from(cfg)?;
    let mut state = AppState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_v1)
    .with_host_registry(reg_v1.clone())
    .with_lenses(book.clone());
    assert_eq!(state.lenses.label(state.lens), "Compute");

    let mut reg_v2 = reg_v1;
    reg_v2.upsert(HostEntry {
        label: HostId::new("local-2")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    let plan_v2 = session.rebuild_plan_for_reload(&reg_v2)?;
    state.reconcile_live_peers(&plan_v2);
    assert_eq!(state.active_host_label(), Some("local-3"));
    assert_eq!(state.lenses.label(state.lens), "Compute");
    state.switch_host(2);
    assert_eq!(state.active_host_label(), Some("local-2"));
    assert_eq!(state.lenses.label(state.lens), "Default");

    let mut restarted = AppState::with_peers(
        plan_v2.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_v2)
    .with_lenses(book);
    assert_eq!(restarted.active_host_label(), Some("local-3"));
    assert_eq!(restarted.lenses.label(restarted.lens), "Compute");
    restarted.switch_host(2);
    assert_eq!(restarted.active_host_label(), Some("local-2"));
    assert_eq!(restarted.lenses.label(restarted.lens), "Default");
    Ok(())
}

#[test]
fn tui_legacy_prefer_clear_and_adhoc_hash_key_persist_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::profiles::{LensBook, LensConfig};
    use baro_tui::lens_manager::LensCommand;
    use barod::client::LiveSessionConfig;
    use barod::preferences::LensEdit;

    // 1. Static legacy ownership: saved `lab` reads legacy `hosts["lab"] -> Gaming` and pressing
    //    `p` on Gaming in TUI toggles it OFF to Default under `registry:lab` with `PreferTargetGuard`,
    //    while saved `local` ignores unrelated collision-suffix `hosts["local-2"]`.
    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let mut reg_v1 = HostRegistry::default();
    reg_v1.upsert(HostEntry {
        label: HostId::new("local")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    reg_v1.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    let plan_v1 = session.build_initial_plan(&reg_v1)?;
    let mut legacy_cfg = LensConfig::default();
    legacy_cfg
        .hosts
        .insert(String::from("local-2"), String::from("Gaming"));
    legacy_cfg
        .hosts
        .insert(String::from("lab"), String::from("Gaming"));
    let legacy_book = LensBook::try_from(legacy_cfg)?;
    let mut legacy_state = AppState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_v1)
    .with_host_registry(reg_v1)
    .with_lenses(legacy_book);
    // Slot 1 is saved `local` (displayed as `local-2`): it must NOT inherit `hosts["local-2"]`.
    assert_eq!(legacy_state.active_host_label(), Some("local-2"));
    assert_eq!(legacy_state.lenses.label(legacy_state.lens), "Default");
    // Slot 2 is saved `lab`: it inherits static legacy `hosts["lab"] -> Gaming`.
    legacy_state.switch_host(2);
    assert_eq!(legacy_state.active_host_label(), Some("lab"));
    assert_eq!(legacy_state.lenses.label(legacy_state.lens), "Gaming");
    legacy_state.handle_key(key(KeyCode::Char('v')));
    legacy_state.handle_key(key(KeyCode::Char('m')));
    // Opening Lens Manager focuses the active lens (`Gaming`), so pressing `p` immediately toggles it off.
    legacy_state.handle_key(key(KeyCode::Char('p')));
    let clear_cmd = legacy_state.lens_manager.take_command();
    assert!(
        matches!(
            clear_cmd.as_ref(),
            Some(LensCommand::Save {
                edit,
                prefer_guard: Some(guard),
                ..
            }) if matches!(
                edit.as_ref(),
                LensEdit::PreferPeer { key, name }
                    if key == "registry:lab" && name == "Default"
            ) && guard.display_label == "lab"
        ),
        "pressing p on legacy-preferred Gaming must toggle to Default with guard, got {clear_cmd:?}"
    );
    legacy_state.handle_key(key(KeyCode::Esc));
    assert_tui_adhoc_hash_key_persists_cleanly()
}

fn assert_tui_adhoc_hash_key_persists_cleanly() -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::profiles::{LensBook, LensConfig};
    use barod::client::LiveSessionConfig;

    // 2. Ad-hoc `--peer tcp://lab:47621` uses hashed `adhoc:<hex>` key so adding saved `lab`
    //    shifts ad-hoc to `lab-2` without losing its preference or leaking it to saved `lab`.
    let adhoc_session =
        LiveSessionConfig::new(None, vec![String::from("tcp://lab:47621")], false, 1_000);
    let adhoc_plan_v1 = adhoc_session.build_initial_plan(&HostRegistry::default())?;
    let mut adhoc_state = AppState::with_peers(
        adhoc_plan_v1.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&adhoc_plan_v1);
    let adhoc_key = adhoc_state.preferred_host_storage_key();
    assert!(adhoc_key.starts_with("adhoc:"));
    assert!(!adhoc_key.contains("lab") && !adhoc_key.contains("47621"));
    let mut adhoc_cfg = LensConfig::default();
    adhoc_cfg
        .peer_hosts
        .insert(adhoc_key, String::from("Compute"));
    let adhoc_book = LensBook::try_from(adhoc_cfg)?;
    adhoc_state = adhoc_state.with_lenses(adhoc_book.clone());
    assert_eq!(adhoc_state.lenses.label(adhoc_state.lens), "Compute");
    let mut reg_lab = HostRegistry::default();
    reg_lab.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.9:47621")?],
        icon: None,
    });
    let adhoc_plan_v2 = adhoc_session.rebuild_plan_for_reload(&reg_lab)?;
    adhoc_state.reconcile_live_peers(&adhoc_plan_v2);
    assert_eq!(adhoc_state.active_host_label(), Some("lab-2"));
    assert_eq!(adhoc_state.lenses.label(adhoc_state.lens), "Compute");
    let adhoc_restarted = AppState::with_peers(
        adhoc_plan_v2.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&adhoc_plan_v2)
    .with_host_registry(reg_lab.clone())
    .with_lenses(adhoc_book);
    assert_eq!(adhoc_restarted.active_host_label(), Some("lab"));
    assert_eq!(
        adhoc_restarted.lenses.label(adhoc_restarted.lens),
        "Default"
    );
    Ok(())
}

#[test]
fn tui_cli_alias_legacy_isolation_and_demo_multi_host_prefer_parity()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::profiles::{LensBook, LensConfig};
    use barod::client::LiveSessionConfig;

    let mut reg_lab = HostRegistry::default();
    reg_lab.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.9:47621")?],
        icon: None,
    });

    // CLI alias `--peer lab=tcp://10.0.0.55:47621` must NOT inherit registry-owned legacy
    // `hosts["lab"] -> Gaming` when saved `lab` exists in hosts.json, and CLI
    // `peer_hosts["registry:mac-studio"] -> Compute` applies directly to `--demo-multi-host`.
    let alias_session = LiveSessionConfig::new(
        None,
        vec![String::from("lab=tcp://10.0.0.55:47621")],
        false,
        1_000,
    );
    let alias_plan = alias_session.build_initial_plan(&reg_lab)?;
    let mut legacy_lab_cfg = LensConfig::default();
    legacy_lab_cfg
        .hosts
        .insert(String::from("lab"), String::from("Gaming"));
    legacy_lab_cfg
        .peer_hosts
        .insert(String::from("registry:mac-studio"), String::from("Compute"));
    let legacy_lab_book = LensBook::try_from(legacy_lab_cfg)?;
    let alias_idx = alias_plan
        .origins
        .iter()
        .position(|o| {
            matches!(
                o,
                baro_core::hosts::PeerOrigin::CliAlias { label } if label.as_str() == "lab"
            )
        })
        .ok_or("missing CliAlias(lab) in alias_plan")?;
    let alias_state = AppState::with_peers(
        alias_plan.initial_slots.clone(),
        alias_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&alias_plan)
    .with_host_registry(reg_lab)
    .with_lenses(legacy_lab_book.clone());
    assert_eq!(alias_state.active_host_label(), Some("lab"));
    assert_eq!(
        alias_state.active_host_origin(),
        Some(&baro_core::hosts::PeerOrigin::CliAlias {
            label: HostId::new("lab")?,
        })
    );
    assert_eq!(alias_state.lenses.label(alias_state.lens), "Default");

    let demo_state = AppState::with_peers(
        vec![
            (HostId::new("mac-studio")?, PeerStatus::Local),
            (
                HostId::new("linux-ml")?,
                PeerStatus::Connected {
                    transport: String::from("ts"),
                    rtt_ms: Some(4),
                },
            ),
            (
                HostId::new("win-gaming")?,
                PeerStatus::Connected {
                    transport: String::from("ssh"),
                    rtt_ms: Some(12),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_demo_mode(true)
    .with_lenses(legacy_lab_book);
    assert_eq!(demo_state.active_host_label(), Some("mac-studio"));
    assert_eq!(
        demo_state.preferred_host_storage_key(),
        "registry:mac-studio"
    );
    assert_eq!(demo_state.lenses.label(demo_state.lens), "Compute");
    Ok(())
}

#[test]
fn tui_manager_close_and_host_switch_preserve_invalid_file_warnings()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("alpha")?,
                PeerStatus::Connected {
                    transport: String::from("tcp"),
                    rtt_ms: Some(3),
                },
            ),
        ],
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    );

    // 1. Malformed hosts.json first observed while Host Manager is open reaches workspace on Esc
    //    and survives host switching until clean reload or explicit Esc dismissal.
    state.handle_key(key(KeyCode::Char('h')));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.input_mode, InputMode::HostManager);
    state.apply_host_event(HostEvent::Reloaded(Ok(HostRegistry::default())));
    state.apply_host_event(HostEvent::ExternalUpdated(Err(String::from("bad hosts"))));
    assert_eq!(state.host_notice, None);
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid hosts.json") && n.contains("bad hosts")),
        "closing Host Manager must surface active Invalid hosts.json warning: {:?}",
        state.host_notice
    );
    state.switch_host(1);
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid hosts.json") && n.contains("bad hosts")),
        "switching hosts must preserve active Invalid hosts.json warning: {:?}",
        state.host_notice
    );
    state.apply_host_event(HostEvent::ExternalUpdated(Ok(HostRegistry::default())));
    assert_eq!(state.host_notice, None);

    // 2. Malformed lenses.json first observed while Lens Manager is open reaches workspace on Esc.
    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.input_mode, InputMode::LensManager);
    state.apply_lens_event(&LensEvent::Reloaded(Ok(
        baro_core::profiles::LensBook::default(),
    )));
    state.apply_lens_event(&LensEvent::ExternalUpdated(Err(String::from("bad lenses"))));
    assert_eq!(state.lens_notice, None);
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.input_mode, InputMode::Normal);
    assert!(
        state
            .lens_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid lenses.json") && n.contains("bad lenses")),
        "closing Lens Manager must surface active Invalid lenses.json warning: {:?}",
        state.lens_notice
    );
    state.apply_lens_event(&LensEvent::ExternalUpdated(Ok(
        baro_core::profiles::LensBook::default(),
    )));
    assert_eq!(state.lens_notice, None);
    Ok(())
}

#[test]
fn tui_host_remove_and_edit_copy_uses_active_peer_origin() -> Result<(), Box<dyn std::error::Error>>
{
    use baro_tui::host_manager::{HostDraft, HostManagerView};
    use barod::client::LiveSessionConfig;

    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let mut reg = HostRegistry::default();
    let entry = HostEntry {
        label: HostId::new("local")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    };
    reg.upsert(entry.clone());
    let plan = session.build_initial_plan(&reg)?;

    // Saved host `local` is active and displayed as `local-2`.
    let mut state = AppState::with_peers(
        plan.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan);
    state.host_manager.registry = reg;
    state.input_mode = InputMode::HostManager;

    // 1. ConfirmRemove for registry key `local` must identify it as the active host (`local-2`).
    state.host_manager.view = HostManagerView::ConfirmRemove {
        label: String::from("local"),
    };
    let remove_screen = render_to_string(&state, 96, 18);
    assert!(
        remove_screen.contains("Removing active host 'local-2' (saved as 'local')"),
        "ConfirmRemove must match active PeerOrigin even when label is disambiguated:\n{remove_screen}"
    );
    assert!(!remove_screen.contains("Active telemetry target remains"));

    // 2. Editing active saved `local` without renaming warns endpoint changes reconnect;
    //    renaming warns renaming switches to local.
    let mut draft = HostDraft::from_entry(&entry);
    state.host_manager.view = HostManagerView::Edit(Box::new(draft.clone()));
    let edit_same_screen = render_to_string(&state, 96, 18);
    assert!(
        edit_same_screen.contains("endpoint changes reconnect"),
        "editing active host must not claim saved edits never switch target:\n{edit_same_screen}"
    );

    draft.label = String::from("local-renamed");
    state.host_manager.view = HostManagerView::Edit(Box::new(draft));
    let rename_screen = render_to_string(&state, 96, 18);
    assert!(
        rename_screen.contains("renaming switches to local"),
        "renaming active host must warn it switches to local:\n{rename_screen}"
    );

    // 3. Adding a new host keeps the non-active promise.
    state.host_manager.view = HostManagerView::Edit(Box::new(HostDraft::new_host()));
    let add_screen = render_to_string(&state, 96, 18);
    assert!(
        add_screen.contains("saved edits never switch target"),
        "adding a new host should preserve non-disruptive note:\n{add_screen}"
    );
    Ok(())
}

#[test]
fn tui_demo_mode_host_remove_and_edit_copy_keeps_active_target()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_tui::host_manager::{HostDraft, HostManagerView};

    // In `--demo-multi-host -S linux-ml`, demo reconciliation is disabled, so removing or renaming
    // a saved host named `linux-ml` must NOT promise disconnecting/switching to local.
    let mut demo_reg = HostRegistry::default();
    let ml_entry = HostEntry {
        label: HostId::new("linux-ml")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.5:47621")?],
        icon: None,
    };
    demo_reg.upsert(ml_entry.clone());
    let mut demo_state = AppState::with_peers(
        vec![
            (HostId::new("mac-studio")?, PeerStatus::Local),
            (
                HostId::new("linux-ml")?,
                PeerStatus::Connected {
                    transport: String::from("ts"),
                    rtt_ms: Some(4),
                },
            ),
        ],
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_demo_mode(true);
    demo_state.host_manager.registry = demo_reg;
    demo_state.input_mode = InputMode::HostManager;
    demo_state.host_manager.view = HostManagerView::ConfirmRemove {
        label: String::from("linux-ml"),
    };
    let demo_remove = render_to_string(&demo_state, 96, 18);
    assert!(
        demo_remove.contains("Active telemetry target remains 'linux-ml'"),
        "demo mode removal copy must not promise switching to local:\n{demo_remove}"
    );
    let mut demo_draft = HostDraft::from_entry(&ml_entry);
    demo_draft.label = String::from("linux-ml-renamed");
    demo_state.host_manager.view = HostManagerView::Edit(Box::new(demo_draft));
    let demo_edit = render_to_string(&demo_state, 96, 18);
    assert!(
        demo_edit.contains("saved edits never switch target"),
        "demo mode edit copy must not promise switching to local:\n{demo_edit}"
    );
    Ok(())
}

#[test]
fn tui_demo_multi_host_settings_ignores_matching_saved_pair_host()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_tui::settings::SettingsTarget;

    // A saved `pair://` host in `hosts.json` sharing the name `linux-ml` must NEVER turn a
    // simulated `--demo-multi-host` peer into a real remote SettingsTarget (which would spin
    // loading forever because demo mode runs with no SettingsWorker).
    let pair_uri = format!("pair://{}", "a".repeat(64));
    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("linux-ml")?,
        endpoints: vec![Endpoint::parse(&pair_uri)?],
        icon: None,
    });
    let mut state = AppState::with_peers(
        vec![
            (HostId::new("mac-studio")?, PeerStatus::Local),
            (
                HostId::new("linux-ml")?,
                PeerStatus::Connected {
                    transport: String::from("ts"),
                    rtt_ms: Some(4),
                },
            ),
        ],
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_demo_mode(true)
    .with_host_registry(reg);

    assert!(
        matches!(
            state.settings_target_for_peer(1),
            SettingsTarget::UnsupportedRemote { ref label, ref transport, .. }
                if label == "linux-ml" && transport == "demo"
        ),
        "demo peer must stay UnsupportedRemote(demo) even when hosts.json has pair:// linux-ml"
    );

    // Pressing `,` on demo `linux-ml` must NOT queue a background SettingsRequest or enter loading.
    state.handle_key(key(KeyCode::Char(',')));
    assert_eq!(state.input_mode, InputMode::Settings);
    assert!(state.settings.pending_op.is_none());
    assert!(state.take_settings_request().is_none());
    Ok(())
}

#[test]
fn tui_demo_multi_host_workers_preserve_ts_and_ssh_statuses()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{MultiHostManager, PeerSpec};
    use std::time::{Duration, Instant};

    let mac_status = PeerStatus::Local;
    let ml_status = PeerStatus::Connected {
        transport: String::from("ts"),
        rtt_ms: Some(4),
    };
    let win_status = PeerStatus::Connected {
        transport: String::from("ssh"),
        rtt_ms: Some(12),
    };
    let slots = vec![
        (HostId::new("mac-studio")?, mac_status.clone()),
        (HostId::new("linux-ml")?, ml_status.clone()),
        (HostId::new("win-gaming")?, win_status.clone()),
    ];
    let specs = vec![
        PeerSpec::DemoSimulated {
            label: HostId::new("mac-studio")?,
            seed: 7,
            scenario: SimScenario::AgentsMemory,
            preseed_count: 4,
            tick_ms: 100,
            status: mac_status,
        },
        PeerSpec::DemoSimulated {
            label: HostId::new("linux-ml")?,
            seed: 11,
            scenario: SimScenario::MlDataloader,
            preseed_count: 4,
            tick_ms: 100,
            status: ml_status,
        },
        PeerSpec::DemoSimulated {
            label: HostId::new("win-gaming")?,
            seed: 13,
            scenario: SimScenario::GamingStutter,
            preseed_count: 4,
            tick_ms: 100,
            status: win_status,
        },
    ];
    let mut state = AppState::with_peers(slots, 0, ThemePalette::from_kind(ThemeKind::Dark));
    let manager = MultiHostManager::start(specs);
    let mut saw_ml_tick = false;
    let mut saw_win_tick = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !(saw_ml_tick && saw_win_tick) && Instant::now() < deadline {
        for upd in manager.drain_updates() {
            if let PeerUpdate::Tick { host_idx: 1, .. } = &upd {
                saw_ml_tick = true;
            }
            if let PeerUpdate::Tick { host_idx: 2, .. } = &upd {
                saw_win_tick = true;
            }
            state.apply_peer_update(upd);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(manager);
    assert!(
        saw_ml_tick && saw_win_tick,
        "expected ticks from both demo peers"
    );
    let summaries = state.peer_summaries();
    assert_eq!(
        summaries.get(1).map(|p| &p.status),
        Some(&PeerStatus::Connected {
            transport: String::from("ts"),
            rtt_ms: Some(4),
        })
    );
    assert_eq!(
        summaries.get(2).map(|p| &p.status),
        Some(&PeerStatus::Connected {
            transport: String::from("ssh"),
            rtt_ms: Some(12),
        })
    );
    Ok(())
}

#[test]
fn tui_lens_manager_ignores_literal_legacy_registry_key_when_toggling_prefer()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_tui::lens_manager::{LensCommand, catalog_rows};
    use barod::client::LiveSessionConfig;

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let plan = session.build_initial_plan(&reg)?;

    // Legacy `hosts` has a literal `"registry:lab" => "Gaming"` entry while `peer_hosts` has no
    // preference for saved host `lab` (`PeerOrigin::Registry { key: "lab" }`).
    let mut cfg = LensBook::default().config().clone();
    cfg.hosts
        .insert(String::from("registry:lab"), String::from("Gaming"));
    let book = LensBook::try_from(cfg)?;

    let mut state = AppState::with_peers(
        plan.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan)
    .with_host_registry(reg)
    .with_lenses(book.clone());

    state.handle_key(key(KeyCode::Char('v')));
    state.handle_key(key(KeyCode::Char('m')));
    assert_eq!(state.input_mode, InputMode::LensManager);
    state.apply_lens_event(&LensEvent::Reloaded(Ok(book.clone())));

    let gaming_idx = catalog_rows(&book)
        .iter()
        .position(|r| r.name() == "Gaming")
        .ok_or("Gaming preset missing from catalog")?;
    for _ in 0..gaming_idx {
        state.handle_key(key(KeyCode::Char('j')));
    }
    state.handle_key(key(KeyCode::Char('p')));

    match state.take_lens_command() {
        Some(LensCommand::Save { edit, .. }) => {
            assert_eq!(
                *edit,
                barod::preferences::LensEdit::PreferPeer {
                    key: String::from("registry:lab"),
                    name: String::from("Gaming"),
                },
                "pressing `p` on Gaming for saved `lab` must set Gaming instead of clearing due to literal legacy hosts['registry:lab']"
            );
        }
        other => {
            return Err(format!("expected LensCommand::Save(PreferPeer), got {other:?}").into());
        }
    }
    Ok(())
}

#[test]
fn tui_simultaneous_external_reload_initializes_new_host_from_incoming_lenses()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};
    use std::time::Duration;

    let session = LiveSessionConfig::new(
        None,
        vec![String::from("alias-x=tcp://10.0.0.9:47621")],
        false,
        1_000,
    );
    let initial_reg = HostRegistry::default();
    let initial_plan = session.build_initial_plan(&initial_reg)?;
    let mut manager = MultiHostManager::start_plan_with_config(
        &initial_plan,
        ManagerConfig {
            handshake_timeout: Duration::from_millis(50),
            stream_read_timeout: Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );
    let mut state = AppState::with_peers(
        initial_plan.initial_slots.clone(),
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&initial_plan)
    .with_host_registry(initial_reg)
    .with_lenses(LensBook::default());

    let dev_idx = state
        .lenses
        .visible()
        .position(|v| v == "Development")
        .ok_or("Development missing")?;
    state.set_lens(dev_idx);
    assert_eq!(state.lenses.label(state.lens), "Development");

    // Same poll adds saved `lab` + saved `alias-x` to hosts.json AND sets `registry:lab -> Gaming`
    // + legacy `hosts["alias-x"] -> Server` in lenses.json.
    let mut next_reg = HostRegistry::default();
    next_reg.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    next_reg.upsert(HostEntry {
        label: HostId::new("alias-x")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    let mut next_cfg = LensBook::default().config().clone();
    next_cfg
        .peer_hosts
        .insert(String::from("registry:lab"), String::from("Gaming"));
    next_cfg
        .hosts
        .insert(String::from("alias-x"), String::from("Server"));
    let next_book = LensBook::try_from(next_cfg)?;

    state.apply_external_prefs_batch(
        Some(HostEvent::ExternalUpdated(Ok(next_reg))),
        Some(&LensEvent::ExternalUpdated(Ok(next_book))),
        Some((&mut manager, &session)),
    );
    drop(manager);

    // 1. Pre-existing `local` keeps its manual lens pick (`Development`).
    assert_eq!(state.lenses.label(state.lens), "Development");

    // 2. Surviving `--peer alias-x=...` stays `Default` (never inherits registry-owned `hosts["alias-x"]`).
    let alias_idx = state
        .peer_summaries()
        .iter()
        .position(|p| p.label.as_str() == "alias-x")
        .ok_or("missing alias-x slot")?;
    state.switch_host(alias_idx);
    assert_eq!(state.lenses.label(state.lens), "Default");

    // 3. Newly added saved `lab` opens directly in `Gaming` from the incoming `LensBook`.
    let lab_idx = state
        .peer_summaries()
        .iter()
        .position(|p| p.label.as_str() == "lab")
        .ok_or("missing lab slot")?;
    state.switch_host(lab_idx);
    assert_eq!(
        state.lenses.label(state.lens),
        "Gaming",
        "newly added saved `lab` must open in Gaming when added in the same poll as registry:lab -> Gaming"
    );
    Ok(())
}

#[test]
fn tui_surviving_peer_preference_changes_preserve_manual_picks_and_drop_revoked_legacy()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{LiveSessionConfig, ManagerConfig, MultiHostManager};
    use std::time::Duration;

    let session = LiveSessionConfig::new(
        None,
        vec![String::from("lab=tcp://10.0.0.9:47621")],
        false,
        1_000,
    );
    let mut initial_reg = HostRegistry::default();
    initial_reg.upsert(HostEntry {
        label: HostId::new("alpha")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let initial_plan = session.build_initial_plan(&initial_reg)?;
    let mut init_cfg = LensBook::default().config().clone();
    init_cfg
        .peer_hosts
        .insert(String::from("registry:alpha"), String::from("Gaming"));
    init_cfg
        .hosts
        .insert(String::from("lab"), String::from("Gaming"));
    let initial_book = LensBook::try_from(init_cfg)?;

    let mut manager = MultiHostManager::start_plan_with_config(
        &initial_plan,
        ManagerConfig {
            handshake_timeout: Duration::from_millis(50),
            stream_read_timeout: Duration::from_millis(50),
            ..ManagerConfig::default()
        },
    );
    let mut state = AppState::with_peers(
        initial_plan.initial_slots.clone(),
        0,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&initial_plan)
    .with_host_registry(initial_reg.clone())
    .with_lenses(initial_book.clone());

    let dev_idx = state
        .lenses
        .visible()
        .position(|v| v == "Development")
        .ok_or("Development missing")?;
    state.set_lens(dev_idx);
    // Verify initial starting lenses: local=Development (manual), alpha=Gaming (pref), lab=Gaming (legacy).
    let find_slot = |st: &AppState, name: &str| {
        st.peer_summaries()
            .iter()
            .position(|p| p.label.as_str() == name)
    };
    let alpha_idx = find_slot(&state, "alpha").ok_or("missing alpha")?;
    let lab_idx = find_slot(&state, "lab").ok_or("missing lab")?;
    state.switch_host(alpha_idx);
    assert_eq!(state.lenses.label(state.lens), "Gaming");
    state.switch_host(lab_idx);
    assert_eq!(state.lenses.label(state.lens), "Gaming");
    state.switch_host(alpha_idx);

    // 1. Combined reload: add saved `beta` + saved `lab` AND change `registry:alpha` from Gaming -> Server.
    let mut next_reg = initial_reg.clone();
    for (name, uri) in [
        ("beta", "tcp://10.0.0.2:47621"),
        ("lab", "tcp://10.0.0.3:47621"),
    ] {
        next_reg.upsert(HostEntry {
            label: HostId::new(name)?,
            endpoints: vec![Endpoint::parse(uri)?],
            icon: None,
        });
    }
    let mut next_cfg = initial_book.config().clone();
    next_cfg
        .peer_hosts
        .insert(String::from("registry:alpha"), String::from("Server"));
    let next_book = LensBook::try_from(next_cfg)?;

    state.apply_external_prefs_batch(
        Some(HostEvent::ExternalUpdated(Ok(next_reg.clone()))),
        Some(&LensEvent::ExternalUpdated(Ok(next_book))),
        Some((&mut manager, &session)),
    );
    drop(manager);

    // Surviving active `alpha` switches from Gaming -> Server; `local` keeps manual `Development`;
    // surviving `--peer lab=...` drops legacy `hosts["lab"] = "Gaming"` -> `Default`.
    assert_eq!(state.active_host_label(), Some("alpha"));
    assert_eq!(state.lenses.label(state.lens), "Server");
    state.switch_host(0);
    assert_eq!(state.lenses.label(state.lens), "Development");
    let lab_after = find_slot(&state, "lab").ok_or("missing lab after reload")?;
    state.switch_host(lab_after);
    assert_eq!(state.lenses.label(state.lens), "Default");

    // 2. Registry-only reload (no LensEvent) also drops `--peer lab=...`'s legacy preference.
    let mut reg_only_state = AppState::with_peers(
        initial_plan.initial_slots.clone(),
        lab_idx,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&initial_plan)
    .with_host_registry(initial_reg)
    .with_lenses(initial_book);
    assert_eq!(reg_only_state.lenses.label(reg_only_state.lens), "Gaming");
    reg_only_state.apply_host_event(HostEvent::ExternalUpdated(Ok(next_reg)));
    assert_eq!(reg_only_state.lenses.label(reg_only_state.lens), "Default");
    Ok(())
}

#[test]
fn tui_effective_visible_preference_unhide_and_hidden_legacy_revoke()
-> Result<(), Box<dyn std::error::Error>> {
    use barod::client::LiveSessionConfig;

    // (a) Unhiding a saved preferred `Gaming` lens moves a surviving peer from Default -> Gaming.
    let mut reg_lab = HostRegistry::default();
    reg_lab.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let session_a = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let plan_a = session_a.build_initial_plan(&reg_lab)?;
    let mut cfg_a = LensBook::default().config().clone();
    cfg_a
        .peer_hosts
        .insert(String::from("registry:lab"), String::from("Gaming"));
    if let Some(g) = cfg_a.profiles.iter_mut().find(|p| p.name == "Gaming") {
        g.hidden = true;
    }
    let hidden_book = LensBook::try_from(cfg_a.clone())?;
    if let Some(g) = cfg_a.profiles.iter_mut().find(|p| p.name == "Gaming") {
        g.hidden = false;
    }
    let unhidden_book = LensBook::try_from(cfg_a)?;
    let mut state_a = AppState::with_peers(
        plan_a.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_a)
    .with_host_registry(reg_lab.clone())
    .with_lenses(hidden_book);
    assert_eq!(state_a.lenses.label(state_a.lens), "Default");
    state_a.apply_lens_event(&LensEvent::ExternalUpdated(Ok(unhidden_book)));
    assert_eq!(state_a.lenses.label(state_a.lens), "Gaming");

    // (b) Revoking an already-hidden legacy preference preserves a surviving peer's manual `Compute`.
    let session_b = LiveSessionConfig::new(
        None,
        vec![String::from("lab=tcp://10.0.0.9:47621")],
        false,
        1_000,
    );
    let empty_reg = HostRegistry::default();
    let plan_b = session_b.build_initial_plan(&empty_reg)?;
    let mut cfg_b = LensBook::default().config().clone();
    cfg_b
        .hosts
        .insert(String::from("lab"), String::from("Gaming"));
    if let Some(g) = cfg_b.profiles.iter_mut().find(|p| p.name == "Gaming") {
        g.hidden = true;
    }
    let hidden_legacy_book = LensBook::try_from(cfg_b)?;
    let mut state_b = AppState::with_peers(
        plan_b.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan_b)
    .with_host_registry(empty_reg)
    .with_lenses(hidden_legacy_book);
    let compute_idx = state_b
        .lenses
        .visible()
        .position(|v| v == "Compute")
        .ok_or("Compute missing")?;
    state_b.set_lens(compute_idx);
    assert_eq!(state_b.lenses.label(state_b.lens), "Compute");
    state_b.apply_host_event(HostEvent::ExternalUpdated(Ok(reg_lab)));
    assert_eq!(
        state_b.lenses.label(state_b.lens),
        "Compute",
        "revoking an already-hidden legacy preference must preserve manual Compute selection"
    );
    Ok(())
}

#[test]
fn tui_background_peer_invalidates_cached_workloads_when_reordered_onto_same_index()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::types::ProcessSample;
    use barod::client::LiveSessionConfig;

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("alpha")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let plan = session.build_initial_plan(&reg)?;

    let mut snap = sample_snapshot()?;
    let mut proc_a = snap.processes.first().cloned().ok_or("seed proc")?;
    proc_a.pid = Pid::new(4101).ok_or("pid")?;
    proc_a.ppid = 1;
    proc_a.name = Arc::from("alpha_worker");
    proc_a.cmdline = Arc::from("alpha_worker --run");
    proc_a.cpu_pct = NonNegF32::new(42.0);
    proc_a.rss = Bytes(256 * 1024 * 1024);
    proc_a.cwd = None;
    proc_a.session_tag = None;
    let proc_b = ProcessSample {
        pid: Pid::new(4102).ok_or("pid")?,
        ppid: 1,
        name: Arc::from("beta_worker"),
        cmdline: Arc::from("beta_worker --run"),
        cpu_pct: NonNegF32::new(38.0),
        rss: Bytes(256 * 1024 * 1024),
        ..proc_a.clone()
    };
    snap.processes = vec![proc_a, proc_b];

    // Put `AlphaFilter` first (pos 1, visible idx 2) and `BetaFilter` second (pos 2, visible idx 3).
    let mut cfg_v1 = LensBook::default().config().clone();
    let mut alpha_prof = cfg_v1.profiles.first().cloned().ok_or("preset")?;
    alpha_prof.name = String::from("AlphaFilter");
    alpha_prof.filter = String::from("alpha_worker");
    alpha_prof.when = Trigger::Never;
    let mut beta_prof = alpha_prof.clone();
    beta_prof.name = String::from("BetaFilter");
    beta_prof.filter = String::from("beta_worker");
    cfg_v1.profiles.insert(0, beta_prof.clone());
    cfg_v1.profiles.insert(0, alpha_prof.clone());
    cfg_v1
        .peer_hosts
        .insert(String::from("registry:alpha"), String::from("AlphaFilter"));
    let book_v1 = LensBook::try_from(cfg_v1.clone())?;

    let mut state = AppState::with_peers(
        plan.initial_slots.clone(),
        1,
        ThemePalette::from_kind(ThemeKind::Dark),
    )
    .with_plan_metadata(&plan)
    .with_host_registry(reg)
    .with_lenses(book_v1);
    state.push_snapshot(snap);
    assert_eq!(state.lenses.label(state.lens), "AlphaFilter");
    let before_idx = state.lens;
    let before_screen = render_to_string(&state, 96, 22);
    assert!(before_screen.contains("alpha_worker") && !before_screen.contains("beta_worker"));

    // Move `alpha` to the background by switching to `local`.
    state.switch_host(0);

    // Reorder `BetaFilter` ahead of `AlphaFilter` AND switch `registry:alpha -> BetaFilter` so
    // `BetaFilter` lands on the exact same numeric visible index (`before_idx`).
    let mut cfg_v2 = cfg_v1;
    cfg_v2.profiles.swap(0, 1);
    cfg_v2
        .peer_hosts
        .insert(String::from("registry:alpha"), String::from("BetaFilter"));
    let book_v2 = LensBook::try_from(cfg_v2)?;
    assert_eq!(
        book_v2.visible().position(|n| n == "BetaFilter"),
        Some(before_idx)
    );

    state.apply_lens_event(&LensEvent::ExternalUpdated(Ok(book_v2)));
    // Switch back to `alpha` without pushing a new sample; workloads must show `beta_worker`.
    state.switch_host(1);
    assert_eq!(state.lenses.label(state.lens), "BetaFilter");
    let after_screen = render_to_string(&state, 96, 22);
    assert!(
        after_screen.contains("beta_worker") && !after_screen.contains("alpha_worker"),
        "background peer must invalidate cached workloads even when new lens shares the same index:\n{after_screen}"
    );
    Ok(())
}
