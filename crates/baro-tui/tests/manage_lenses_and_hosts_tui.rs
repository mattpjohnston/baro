mod common;

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use baro_core::collector::Collector as _;
use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerStatus};
use baro_core::lens::ExtraWorkloadColumn;
#[cfg(unix)]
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
        LensEdit::Prefer {
            host: String::from("local"),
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
    send(b"t", "tcp ")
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
        saved_lenses.config().hosts.get("local").map(String::as_str),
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
    print(screen())
    send(b"jjj", "▸   4 Compute")
    send(b"p", "Compute #2 [pref]")
    send(b"\x1b", "Manage lenses", shown=False)

    # 2. Open Host Manager, add a host, close, verify active host stayed mac-studio, then quit.
    send(b"h", "[m] Manage")
    send(b"m", "No saved hosts")
    print(screen())
    send(b"a", "Add host")
    send(b"gpu-rack\t\ttcp://10.20.30.40:47621\r", "Added host 'gpu-rack'.")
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
            .hosts
            .get("mac-studio")
            .map(String::as_str),
        Some("Compute")
    );
    let saved_hosts = barod::client::load_host_registry(&hosts_path)?;
    assert!(saved_hosts.get("gpu-rack").is_some());
    Ok(())
}
