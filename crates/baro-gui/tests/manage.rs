//! Lens and host management against real files, driven through the public editor workflow.
use std::path::PathBuf;

use baro_core::pairing::{AccessScope, EndpointIdHex, PairingSession, PeerGrant, SasCode};
use baro_core::profiles::{SortBy, Trigger};
use baro_core::types::HostId;
use baro_gui::manage::{
    JobOutcome, LensField, ManageEditor, ManageJob, ManageTab, load_all, run_job,
};
use barod::pairing::{AcceptInviteOutcome, OpenPairingOutcome, PairAvailability, PairingStatus};

fn confirm(editor: &mut ManageEditor) {
    let job = editor.confirm();
    assert!(job.is_some(), "{}", editor.focus_label());
    if let Some(job) = job {
        editor.finish(run_job(job));
    }
}

fn sandbox(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("baro-gui-manage-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok();
    dir
}

/// Storage paths come from the environment, so each scenario runs in a child process.
// REASON(2026-12-19): env-only storage paths need a child test process; `set_var` is unsafe.
#[expect(clippy::disallowed_types)]
fn run_child(test: &str) {
    let dir = sandbox(test);
    let status = std::process::Command::new(std::env::current_exe().unwrap_or_default())
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env("BARO_LENSES_PATH", dir.join("lenses.json"))
        .env("BARO_HOSTS_PATH", dir.join("hosts.json"))
        .status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "child scenario {test} failed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lens_workflow_persists() {
    run_child("lens_workflow_child");
}

#[test]
fn host_workflow_persists() {
    run_child("host_workflow_child");
}

#[test]
#[ignore = "run by lens_workflow_persists with sandboxed storage"]
fn lens_workflow_child() {
    let (l, h) = load_all();
    let mut ed = ManageEditor::default();
    ed.open();
    ed.apply_loaded(l, h);
    let names = |ed: &ManageEditor| {
        ed.lens_rows()
            .into_iter()
            .map(|r| r.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&ed),
        [
            "Default",
            "Auto",
            "Development",
            "Compute",
            "Gaming",
            "Server"
        ]
    );

    ed.select(2);
    ed.new_lens();
    assert!(ed.focus_label().starts_with("New lens · Name"));
    while ed.backspace() {}
    ed.type_text("Builds");
    ed.focus_lens_field(LensField::MemoryWarning);
    while ed.backspace() {}
    ed.type_text("99");
    ed.submit_draft();
    assert!(
        ed.error.as_deref().is_some_and(|e| e.contains("1–81")),
        "{:?}",
        ed.error
    );
    assert!(ed.staged.is_none());
    while ed.backspace() {}
    ed.type_text("50");
    ed.focus_lens_field(LensField::Sort);
    ed.cycle_field(true);
    ed.focus_lens_field(LensField::Filter);
    ed.type_text("cargo");
    ed.submit_draft();
    assert_eq!(
        ed.staged.as_ref().map(|s| s.summary().to_owned()),
        Some("Create Builds".into())
    );
    ed.cancel();
    assert!(ed.confirm().is_none());
    assert!(ed.editing());
    ed.focus_lens_field(LensField::When);
    ed.cycle_field(true);
    let preview = ed.lens_preview();
    ed.submit_draft();
    let (disk, _) = load_all();
    assert!(disk.is_ok_and(|b| b.config().profiles.iter().all(|p| p.name != "Builds")));
    confirm(&mut ed);
    assert_eq!(ed.error, None);
    let (disk, _) = load_all();
    let book = disk.unwrap_or_default();
    assert_eq!(preview, Some(Ok(book.clone())));
    let saved = book
        .config()
        .profiles
        .iter()
        .find(|p| p.name == "Builds")
        .cloned();
    assert!(saved.as_ref().is_some_and(|p| p.memory_warning == 50
        && p.filter == "cargo"
        && p.sort == SortBy::Memory
        && p.when == Trigger::Frames));

    ed.select(6);
    ed.edit_selected();
    while ed.backspace() {}
    ed.type_text("Build farm");
    ed.submit_draft();
    confirm(&mut ed);
    assert!(names(&ed).contains(&"Build farm".to_owned()));
    for _ in 0..4 {
        let at = names(&ed)
            .iter()
            .position(|n| n == "Build farm")
            .unwrap_or(0);
        ed.select(at);
        ed.reorder(false);
        confirm(&mut ed);
    }
    assert_eq!(names(&ed).get(2).map(String::as_str), Some("Build farm"));
    ed.select(2);
    ed.toggle_hidden();
    confirm(&mut ed);
    assert!(ed.lens_rows().get(2).is_some_and(|r| r.hidden));

    delete_restore_and_prefer(&mut ed);
    conflicting_create(ed);
}

fn conflicting_create(mut editor: ManageEditor) {
    let mut other = editor.clone();
    editor.new_lens();
    editor.focus_lens_field(LensField::Filter);
    editor.type_text("pending");
    editor.submit_draft();

    other.select(1);
    other.toggle_hidden();
    confirm(&mut other);
    assert_eq!(other.error, None);
    confirm(&mut editor);
    assert!(editor.take_reload());
    assert!(!editor.take_reload());
    let (lenses, hosts) = load_all();
    assert_eq!(lenses.as_ref().ok(), Some(&other.lenses));
    editor.apply_loaded(lenses, hosts);
    assert!(
        editor
            .lens_draft
            .as_ref()
            .is_some_and(|d| d.profile.filter == "pending")
    );
    editor.submit_draft();
    editor.cancel();
    editor.cancel();
    assert!(!editor.editing());
    assert!(editor.confirm().is_none());
    assert_eq!(load_all().0.ok(), Some(other.lenses));
}

#[test]
#[ignore = "run by host_workflow_persists with sandboxed storage"]
fn host_workflow_child() {
    let (l, h) = load_all();
    let mut ed = ManageEditor::default();
    ed.open();
    ed.apply_loaded(l, h);
    ed.switch_tab();
    assert_eq!(ed.tab, ManageTab::Hosts);
    ed.add_host();
    ed.type_text("rig");
    ed.focus_next(true);
    ed.type_text("not an endpoint ::");
    ed.submit_draft();
    assert!(ed.error.is_some() && ed.staged.is_none());
    while ed.backspace() {}
    ed.type_text("tcp://10.0.0.5:7420");
    ed.submit_draft();
    assert!(ed.focus_label().starts_with("Confirm · Add host rig"));
    confirm(&mut ed);
    assert_eq!(ed.error, None);
    let (_, disk) = load_all();
    assert!(disk.is_ok_and(|r| r.get("rig").is_some()));

    ed.select(0);
    ed.edit_selected();
    while ed.backspace() {}
    ed.type_text("rig2");
    ed.submit_draft();
    confirm(&mut ed);
    let (_, disk) = load_all();
    assert!(disk.is_ok_and(|r| r.get("rig2").is_some() && r.get("rig").is_none()));

    let mut editing = ed.clone();
    editing.edit_selected();
    editing.type_text("-new");
    editing.submit_draft();
    let mut staged = editing.clone();
    let mut stale = ed.clone();
    ed.select(0);
    ed.remove_host();
    confirm(&mut ed);
    assert!(ed.hosts.get("rig2").is_none());
    stale.add_host();
    stale.type_text("other");
    stale.focus_next(true);
    stale.type_text("tcp://10.0.0.6:7420");
    stale.submit_draft();
    confirm(&mut stale);
    assert!(
        stale
            .error
            .as_deref()
            .is_some_and(|e| e.contains("another client"))
    );
    assert!(stale.take_reload());
    assert!(stale.host_draft.is_some(), "draft survives a conflict");
    let (lenses, hosts) = load_all();
    stale.apply_loaded(lenses, hosts);
    stale.submit_draft();
    confirm(&mut stale);
    assert!(stale.hosts.get("other").is_some());

    confirm(&mut editing);
    assert!(editing.probe().is_none());
    assert!(editing.take_reload());
    assert!(editing.probe().is_none());
    for editor in [&mut editing, &mut staged] {
        let (lenses, hosts) = load_all();
        editor.apply_loaded(lenses, hosts);
        assert!(editor.host_draft.is_some());
        assert!(editor.probe().is_none());
        editor.submit_draft();
        assert!(editor.confirm().is_none());
        editor.cancel();
        assert!(editor.probe().is_none());
        editor.remove_host();
        assert!(editor.confirm().is_none());
    }
    assert_eq!(load_all().1.ok().as_ref(), Some(&stale.hosts));
    stale.select(0);
    assert!(matches!(stale.probe(), Some(ManageJob::Probe { label, .. }) if label == "other"));
}

fn delete_restore_and_prefer(ed: &mut ManageEditor) {
    let names = |ed: &ManageEditor| {
        ed.lens_rows()
            .into_iter()
            .map(|r| r.name)
            .collect::<Vec<_>>()
    };
    let at = names(ed).iter().position(|n| n == "Gaming").unwrap_or(0);
    ed.select(at);
    ed.delete_or_restore(false);
    assert!(ed.focus_label().starts_with("Confirm · Delete Gaming"));
    ed.cancel();
    assert!(
        names(ed).contains(&"Gaming".to_owned()),
        "cancel must not delete"
    );
    ed.delete_or_restore(false);
    confirm(ed);
    let row = ed.lens_rows().into_iter().find(|r| r.name == "Gaming");
    assert!(row.is_some_and(|r| r.restorable));
    let at = names(ed).iter().position(|n| n == "Gaming").unwrap_or(0);
    ed.select(at);
    ed.delete_or_restore(true);
    confirm(ed);
    assert!(
        ed.lens_rows()
            .iter()
            .any(|r| r.name == "Gaming" && !r.restorable)
    );

    ed.cycle_prefer_host(&["workstation".to_owned()]);
    ed.select(names(ed).iter().position(|n| n == "Server").unwrap_or(0));
    ed.prefer_for_host();
    confirm(ed);
    let (disk, _) = load_all();
    assert_eq!(
        disk.ok()
            .and_then(|b| b.config().hosts.get("workstation").cloned())
            .as_deref(),
        Some("Server")
    );
    ed.select(0);
    ed.prefer_for_host();
    confirm(ed);
    let (disk, _) = load_all();
    assert!(disk.is_ok_and(|b| !b.config().hosts.contains_key("workstation")));
}

fn gui_live_pair_status(
    host_eid: EndpointIdHex,
    peer_eid: EndpointIdHex,
    sas: SasCode,
) -> PairingStatus {
    let grant = PeerGrant {
        peer_id: peer_eid.clone(),
        label: Some(String::from("mbp-gui")),
        scope: AccessScope::MonitoringReadOnly,
        created_at_unix: 1_700_000_000,
        expires_at_unix: Some(1_900_000_000),
        verified_host_id: HostId::new("mbp-m4").ok(),
        revoked: false,
    };
    let pending = PairingSession {
        invite_id: String::from("inv-77"),
        invite_token: None,
        scope: AccessScope::MonitoringReadOnly,
        peer_id: Some(peer_eid),
        peer_label: Some(String::from("viewer")),
        sas_code: Some(sas),
        expires_at_unix: 2_000_000_000,
        relay_url: Some(String::from("https://relay.example.com/")),
        qr_text: None,
        qr_error: None,
    };
    PairingStatus {
        availability: PairAvailability::Online,
        policy_enabled: true,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available: true,
        endpoint_online: true,
        endpoint_id: Some(host_eid),
        relay_url: Some(String::from("https://relay.example.com/")),
        direct_addrs: vec![String::from("127.0.0.1:4444")],
        grants: vec![grant],
        pending_sessions: vec![pending],
    }
}

fn disabled_pair_status(
    availability: PairAvailability,
    policy_enabled: bool,
    helper_available: bool,
) -> PairingStatus {
    PairingStatus {
        availability,
        policy_enabled,
        policy_path: String::from("/etc/baro/device-policy.jsonc"),
        policy_error: None,
        helper_available,
        endpoint_online: false,
        endpoint_id: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        grants: Vec::new(),
        pending_sessions: Vec::new(),
    }
}

#[test]
fn pair_editor_handles_not_supported_policy_disabled_and_open_accept() {
    let host_eid = EndpointIdHex::new("a".repeat(64)).expect("host eid");
    let peer_eid = EndpointIdHex::new("b".repeat(64)).expect("peer eid");
    let sas = SasCode::parse("482913").expect("sas");

    let mut ed = ManageEditor::default();
    ed.open();
    ed.switch_tab();
    assert_eq!(ed.tab, ManageTab::Hosts);
    assert_eq!(ed.open_pair_panel(), Some(ManageJob::PairStatus));
    assert!(ed.pair.open);
    assert_eq!(ed.focus_label(), "Hosts · Pair & access grants");

    for (avail, pol, hlp) in [
        (
            PairAvailability::NotSupported {
                reason: String::from("baro-net-pair not installed"),
            },
            true,
            false,
        ),
        (
            PairAvailability::PolicyDisabled {
                reason: String::from("remote_pairing_enabled is false"),
            },
            false,
            true,
        ),
    ] {
        ed.finish(JobOutcome::PairStatus(Ok(Box::new(disabled_pair_status(
            avail, pol, hlp,
        )))));
        assert!(!ed.pair.actions_allowed());
        assert_eq!(ed.open_pairing_window(), None);
        assert!(ed.error.is_some());
    }

    let live_status = gui_live_pair_status(host_eid.clone(), peer_eid, sas.clone());
    ed.finish(JobOutcome::PairStatus(Ok(Box::new(live_status.clone()))));
    assert!(ed.pair.actions_allowed());

    assert_eq!(
        ed.open_pairing_window(),
        Some(ManageJob::PairOpen {
            scope: AccessScope::MonitoringReadOnly,
            ttl_secs: 300,
        })
    );
    ed.finish(JobOutcome::PairOpened {
        outcome: Ok(Box::new(OpenPairingOutcome {
            session: PairingSession {
                invite_id: String::from("inv-78"),
                invite_token: Some(String::from("pair-invite/1:GUISECRET")),
                scope: AccessScope::MonitoringReadOnly,
                peer_id: None,
                peer_label: None,
                sas_code: None,
                expires_at_unix: 2_000_000_000,
                relay_url: None,
                qr_text: None,
                qr_error: None,
            },
            host_endpoint_id: host_eid.clone(),
            direct_addrs: vec![String::from("192.168.1.20:51234")],
        })),
        status: Ok(Box::new(live_status)),
    });
    assert!(ed.pair.opened.is_some());
}

#[test]
fn pair_editor_handles_accept_invite_and_preserves_sas_on_save_error() {
    let host_eid = EndpointIdHex::new("a".repeat(64)).expect("host eid");
    let peer_eid = EndpointIdHex::new("b".repeat(64)).expect("peer eid");
    let sas = SasCode::parse("482913").expect("sas");
    let live_status = gui_live_pair_status(host_eid.clone(), peer_eid, sas.clone());

    let mut ed = ManageEditor::default();
    ed.open();
    ed.switch_tab();
    let _ = ed.open_pair_panel();
    ed.finish(JobOutcome::PairStatus(Ok(Box::new(live_status))));

    ed.start_accept_invite();
    assert!(ed.editing());
    ed.type_text("invalid-invite");
    assert_eq!(ed.submit_accept_invite(), None);
    assert!(ed.error.is_some());
    ed.clear_field();
    ed.type_text("pair-invite/1:VALIDINVITE");
    ed.focus_next(true);
    ed.type_text("desktop-gui");
    ed.focus_next(true);
    ed.type_text("192.168.1.20:51234");
    ed.focus_next(true);
    ed.type_text("ws-paired");
    assert_eq!(
        ed.submit_accept_invite(),
        Some(ManageJob::PairAccept {
            invite: String::from("pair-invite/1:VALIDINVITE"),
            peer_label: Some(String::from("desktop-gui")),
            direct_addrs: vec![String::from("192.168.1.20:51234")],
            save_host: Some(String::from("ws-paired")),
        })
    );
    ed.finish(JobOutcome::PairAccepted {
        outcome: Ok(Box::new(AcceptInviteOutcome {
            invite_id: String::from("inv-join"),
            host_endpoint_id: host_eid,
            sas_code: sas,
            idempotent_retry: false,
            approved: None,
            scope: None,
            reason: None,
            direct_addrs: Vec::new(),
            relay_url: None,
        })),
        hosts: None,
        save_error: Some(String::from("disk full")),
    });
    assert!(ed.pair.accept_draft.is_none());
    assert!(ed.pair.last_accepted.is_some());
    assert!(ed.notice.as_deref().is_some_and(|n| n.contains("482 913")));
    assert!(ed.error.as_deref().is_some_and(|e| e.contains("disk full")));
}

#[test]
fn pair_editor_handles_sas_confirm_reject_revoke_and_esc() {
    let host_eid =
        EndpointIdHex::new("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .expect("host eid");
    let peer_eid =
        EndpointIdHex::new("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .expect("peer eid");
    let sas = SasCode::parse("482913").expect("sas");
    let live_status = gui_live_pair_status(host_eid, peer_eid.clone(), sas.clone());

    let mut ed = ManageEditor::default();
    ed.open();
    ed.switch_tab();
    let _ = ed.open_pair_panel();
    ed.finish(JobOutcome::PairStatus(Ok(Box::new(live_status.clone()))));

    // Row 0 is pending request -> keyboard confirm/reject selected.
    assert_eq!(
        ed.confirm_selected_pending_sas(),
        Some(ManageJob::PairConfirm {
            invite_id: String::from("inv-77"),
            peer_id: peer_eid.clone(),
            sas,
        })
    );
    ed.finish(JobOutcome::PairAction {
        summary: String::from("Confirmed"),
        status: Ok(Box::new(live_status.clone())),
    });

    assert_eq!(
        ed.reject_selected_pending(),
        Some(ManageJob::PairReject {
            invite_id: String::from("inv-77"),
        })
    );
    ed.finish(JobOutcome::PairAction {
        summary: String::from("Rejected"),
        status: Ok(Box::new(live_status)),
    });

    // Move selection down to row 1 (active grant) -> keyboard revoke selected!
    ed.move_pair_selection(true);
    ed.stage_revoke_selected_grant();
    assert!(ed.staged.is_some());
    ed.cancel();
    assert!(ed.staged.is_none());
    assert!(ed.pair.open);

    ed.stage_revoke_selected_grant();
    assert_eq!(
        ed.confirm(),
        Some(ManageJob::PairRevoke { peer_id: peer_eid })
    );
    ed.finish(JobOutcome::PairAction {
        summary: String::from("Revoked"),
        status: Err(String::new()),
    });

    ed.cancel();
    assert!(!ed.pair.open);
    assert!(ed.pair.opened.is_none());
    assert!(ed.open);
    ed.cancel();
    assert!(!ed.open);
}

#[test]
fn pair_editor_toggles_open_scope_defaulting_to_read_only() {
    let host_eid = EndpointIdHex::new("a".repeat(64)).expect("host eid");
    let peer_eid = EndpointIdHex::new("b".repeat(64)).expect("peer eid");
    let sas = SasCode::parse("482913").expect("sas");
    let live_status = gui_live_pair_status(host_eid, peer_eid, sas);

    let mut ed = ManageEditor::default();
    ed.open();
    ed.switch_tab();
    let _ = ed.open_pair_panel();
    ed.finish(JobOutcome::PairStatus(Ok(Box::new(live_status))));
    assert_eq!(ed.pair.open_scope, AccessScope::MonitoringReadOnly);

    ed.toggle_pair_open_scope();
    assert_eq!(ed.pair.open_scope, AccessScope::RemoteConfig);
    assert_eq!(
        ed.open_pairing_window(),
        Some(ManageJob::PairOpen {
            scope: AccessScope::RemoteConfig,
            ttl_secs: 300,
        })
    );
}

fn gui_remote_outcome(
    host_id: baro_core::types::HostId,
    scope: AccessScope,
    saved: Option<baro_core::settings::DaemonSettings>,
    active: baro_core::settings::DaemonSettings,
) -> baro_gui::settings::SettingsLoadOutcome {
    let editable = scope == AccessScope::RemoteConfig;
    baro_gui::settings::SettingsLoadOutcome {
        saved,
        active: Ok(active),
        remote: Some(baro_gui::settings::RemoteTargetInfo {
            host_id,
            access_scope: scope,
            instance_id: editable.then_some(11),
            can_edit: editable,
            can_restart: editable,
            read_only_reason: (!editable).then(|| String::from("read-only grant")),
        }),
        notice: None,
    }
}

#[test]
fn settings_editor_locks_remote_target_guards_generation_and_unknown_outcome() {
    use baro_core::settings::DaemonSettings;
    use baro_core::types::HostId;
    use baro_gui::settings::{
        RestartSuccess, SaveError, SettingsBusy, SettingsConfirm, SettingsEditor,
    };

    let mut ed = SettingsEditor::default();
    let initial = DaemonSettings::new(1000, 900).expect("defaults");
    let updated = DaemonSettings::new(500, 120).expect("updated");
    let host_id = HostId::new("lab-box").expect("host id");

    assert!(ed.open_for_target(
        true,
        false,
        String::from("lab"),
        Some(String::from("pair://abcdef..")),
        None,
    ));
    let remote_gen = ed.generation;

    // Stale reply from an earlier generation must be ignored.
    ed.apply_loaded_gen(
        remote_gen.wrapping_sub(1),
        Ok(gui_remote_outcome(
            host_id.clone(),
            AccessScope::RemoteConfig,
            Some(updated),
            updated,
        )),
    );
    assert_eq!(ed.saved, None);

    // Read-only remote inspection disables edits, start/stop, and restart.
    ed.apply_loaded_gen(
        remote_gen,
        Ok(gui_remote_outcome(
            host_id.clone(),
            AccessScope::MonitoringReadOnly,
            None,
            initial,
        )),
    );
    assert!(!ed.can_edit && !ed.type_text("5"));
    assert!(ed.begin_save().is_none() && ed.begin_start().is_none());
    assert!(!ed.request_stop() && !ed.request_restart());

    // Authorized remote inspection allows save and confirmed restart, still rejects start/stop.
    ed.apply_loaded_gen(
        remote_gen,
        Ok(gui_remote_outcome(
            host_id.clone(),
            AccessScope::RemoteConfig,
            Some(initial),
            initial,
        )),
    );
    assert!(ed.begin_start().is_none() && !ed.request_stop());
    ed.interval_draft = String::from("500");
    ed.history_draft = String::from("120");
    assert_eq!(ed.begin_save(), Some((initial, updated)));
    assert!(!ed.finish_save_gen(
        remote_gen,
        updated,
        Err(SaveError::UnknownOutcome(String::from("EOF")))
    ));
    assert!(ed.unknown_outcome && ed.begin_save().is_none() && !ed.request_restart());

    // Reload clears unknown outcome and allows explicit restart confirmation.
    ed.apply_loaded_gen(
        remote_gen,
        Ok(gui_remote_outcome(
            host_id,
            AccessScope::RemoteConfig,
            Some(updated),
            initial,
        )),
    );
    assert!(!ed.unknown_outcome && ed.request_restart());
    assert!(!ed.begin_reload());
    assert_eq!(ed.confirm, Some(SettingsConfirm::Restart));
    assert_eq!(ed.confirm_restart(), Some(updated));
    assert!(!ed.begin_reload());
    assert!(ed.finish_restart_gen(
        remote_gen,
        Err(SaveError::Failed(String::from("exec failed")))
    ));
    assert_eq!(ed.busy, SettingsBusy::Loading);
    ed.busy = SettingsBusy::Idle;
    assert!(!ed.finish_restart_gen(
        remote_gen,
        Ok(RestartSuccess {
            active: updated,
            saved: updated,
            instance_id: Some(99),
            previous_instance_id: Some(11),
            samples_resumed: Some(true),
        })
    ));
    assert_eq!(ed.active.as_ref(), Some(&Ok(updated)));
    assert_eq!(ed.instance_id, Some(99));
    assert!(ed.begin_reload());

    // Unsupported transport refuses editing and never triggers load.
    assert!(!ed.open_for_target(
        true,
        true,
        String::from("tcp-box"),
        Some(String::from("tcp://")),
        Some(String::from("unsupported transport")),
    ));
    assert!(!ed.type_text("1") && ed.begin_save().is_none() && !ed.request_restart());
}

#[test]
fn save_accepted_pair_host_keeps_friendly_label_out_of_host_id() {
    use baro_core::hosts::Endpoint;
    use barod::pairing::{PairHelperClient, PairHelperConfig};
    use barod::preferences::{build_paired_host_endpoint, save_accepted_pair_host_at};

    let dir = sandbox("friendly-pair-label");
    let hosts_path = dir.join("hosts.json");
    let mut cfg = PairHelperConfig::from_env();
    cfg.relay_url = None;
    let client = PairHelperClient::new(cfg);
    let outcome = AcceptInviteOutcome {
        invite_id: String::from("inv-gui"),
        host_endpoint_id: EndpointIdHex::new("c".repeat(64)).expect("eid"),
        sas_code: SasCode::parse("123456").expect("sas"),
        idempotent_retry: false,
        approved: Some(true),
        scope: Some(AccessScope::RemoteConfig),
        reason: None,
        direct_addrs: vec![String::from("192.168.1.44:51234")],
        relay_url: None,
    };
    let label = HostId::new("mac-peer").expect("label");
    let ep = build_paired_host_endpoint(&client, &outcome, &[]);
    let reg = save_accepted_pair_host_at(&hosts_path, &label, ep).expect("save");
    let entry = reg.get("mac-peer").expect("mac-peer");
    assert!(matches!(
        entry.endpoints.as_slice(),
        [Endpoint::Pair {
            host_id: None,
            relay_url: None,
            direct_addrs,
            ..
        }] if direct_addrs == &vec![String::from("192.168.1.44:51234")]
    ));
    let _ = std::fs::remove_dir_all(&dir);
}
