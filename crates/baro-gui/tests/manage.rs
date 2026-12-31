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
    assert!(assert_prefer_target_guard_rejects_stale_host_change_on_disk().is_ok());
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

fn assert_prefer_target_guard_rejects_stale_host_change_on_disk()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerOrigin};
    use barod::client::{default_hosts_registry_path, save_host_registry};

    let hosts_path = default_hosts_registry_path();
    let mut reg_v1 = HostRegistry::default();
    let saved_local = HostId::new("local")?;
    reg_v1.upsert(HostEntry {
        label: saved_local.clone(),
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    save_host_registry(&hosts_path, &reg_v1)?;

    let (lenses, hosts) = load_all();
    let mut ed = ManageEditor::default();
    ed.open_tab(ManageTab::Lenses);
    ed.apply_loaded(lenses, hosts);
    ed.set_prefer_host(
        Some(String::from("local-2")),
        Some(PeerOrigin::Registry {
            key: saved_local.clone(),
        }),
    );
    let compute_idx = ed
        .lens_rows()
        .iter()
        .position(|r| r.name == "Compute")
        .unwrap_or(0);
    ed.select(compute_idx);
    ed.prefer_for_host();
    assert!(ed.staged.is_some());

    // Another client adds literal `local-2` on disk BEFORE any 500ms poll refreshes `ed`.
    let mut reg_v2 = reg_v1.clone();
    reg_v2.upsert(HostEntry {
        label: HostId::new("local-2")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    save_host_registry(&hosts_path, &reg_v2)?;

    let job = ed
        .confirm()
        .ok_or("staged Prefer should yield SaveLens job")?;
    let outcome = run_job(job);
    assert!(
        matches!(
            &outcome,
            JobOutcome::Lens(Err(err))
                if err.kind() == std::io::ErrorKind::WouldBlock
                    && err.to_string().contains("Host target 'local-2' changed")
        ),
        "stale Prefer confirmation must be rejected with WouldBlock, got {outcome:?}"
    );
    ed.finish(outcome);
    assert!(
        ed.error
            .as_deref()
            .is_some_and(|msg| msg.contains("Host target 'local-2' changed")),
        "ManageEditor must surface stale target conflict, got {:?}",
        ed.error
    );
    let (disk_lenses, _) = load_all();
    assert!(disk_lenses.is_ok_and(|book| {
        !book.config().hosts.contains_key("local-2")
            && !book.config().peer_hosts.contains_key("registry:local")
    }));

    // After reloading latest hosts and reconfirming on updated `local-3`, saving succeeds under
    // stable key `peer_hosts["registry:local"]`.
    let (lenses, hosts) = load_all();
    ed.apply_loaded(lenses, hosts);
    ed.set_prefer_host(
        Some(String::from("local-3")),
        Some(PeerOrigin::Registry {
            key: saved_local.clone(),
        }),
    );
    ed.select(compute_idx);
    ed.prefer_for_host();
    confirm(&mut ed);
    let (disk_lenses, _) = load_all();
    assert_eq!(
        disk_lenses
            .ok()
            .and_then(|b| b.config().peer_hosts.get("registry:local").cloned())
            .as_deref(),
        Some("Compute")
    );
    assert_legacy_clear_and_adhoc_prefer_keys(
        &mut ed,
        &hosts_path,
        &reg_v1,
        saved_local,
        compute_idx,
    )?;
    let _ = std::fs::remove_file(&hosts_path);
    Ok(())
}

fn assert_legacy_clear_and_adhoc_prefer_keys(
    ed: &mut ManageEditor,
    hosts_path: &std::path::Path,
    reg_v1: &baro_core::hosts::HostRegistry,
    saved_local: HostId,
    compute_idx: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerOrigin};
    use barod::client::save_host_registry;

    // 2a. Static legacy ownership: clearing saved `lab` removes its legacy `hosts["lab"]` entry so
    //     `Default` sticks across restarts, while clearing saved `local` removes ONLY
    //     `peer_hosts["registry:local"]` and leaves unrelated collision alias `hosts["local-2"]` intact.
    let mut reg_with_lab = reg_v1.clone();
    let saved_lab = HostId::new("lab")?;
    reg_with_lab.upsert(HostEntry {
        label: saved_lab.clone(),
        endpoints: vec![Endpoint::parse("tcp://10.0.0.8:47621")?],
        icon: None,
    });
    save_host_registry(hosts_path, &reg_with_lab)?;
    barod::client::edit_lenses(|cfg| {
        cfg.peer_hosts
            .insert(String::from("registry:local"), String::from("Compute"));
        cfg.hosts
            .insert(String::from("lab"), String::from("Gaming"));
        cfg.hosts
            .insert(String::from("local-2"), String::from("Gaming"));
        Ok(())
    })?;
    let (lenses, hosts) = load_all();
    ed.apply_loaded(lenses, hosts);
    ed.set_prefer_host(
        Some(String::from("lab")),
        Some(PeerOrigin::Registry { key: saved_lab }),
    );
    ed.select(0); // Default
    ed.prefer_for_host();
    confirm(ed);
    let (cleared_lab, _) = load_all();
    let cleared_lab_book = cleared_lab?;
    assert!(
        !cleared_lab_book.config().hosts.contains_key("lab"),
        "clearing saved `lab` to Default must remove its static legacy hosts['lab'] fallback"
    );

    ed.set_prefer_host(
        Some(String::from("local-2")),
        Some(PeerOrigin::Registry { key: saved_local }),
    );
    ed.select(0); // Default
    ed.prefer_for_host();
    confirm(ed);
    let (cleared_lenses, _) = load_all();
    let cleared_book = cleared_lenses?;
    assert!(
        !cleared_book
            .config()
            .peer_hosts
            .contains_key("registry:local")
    );
    assert_eq!(
        cleared_book
            .config()
            .hosts
            .get("local-2")
            .map(String::as_str),
        Some("Gaming"),
        "clearing saved `local` must preserve collision-suffix legacy hosts['local-2']"
    );

    // 3. Ad-hoc CLI peer (`--peer tcp://lab:47621`) persists under privacy-preserving hashed key
    //    `peer_hosts["adhoc:<hex>"]` (zero plaintext IP/URI/label) and keeps its preference if
    //    saved `lab` is added later (shifting ad-hoc to `lab-2`).
    save_host_registry(hosts_path, &HostRegistry::default())?;
    let adhoc_ep = Endpoint::parse("tcp://lab:47621")?;
    let adhoc_origin = PeerOrigin::CliAdHoc {
        endpoints: vec![adhoc_ep],
    };
    let (lenses, hosts) = load_all();
    ed.apply_loaded(lenses, hosts);
    ed.set_prefer_host(Some(String::from("lab")), Some(adhoc_origin.clone()));
    ed.select(compute_idx);
    ed.prefer_for_host();
    confirm(ed);
    let lenses_path =
        std::env::var_os("BARO_LENSES_PATH").ok_or("BARO_LENSES_PATH set by sandboxed child")?;
    let raw_json = std::fs::read_to_string(lenses_path)?;
    assert!(!raw_json.contains("tcp://lab:47621"));
    assert!(!raw_json.contains("47621"));
    let (adhoc_lenses, _) = load_all();
    let adhoc_book = adhoc_lenses?;
    assert!(!adhoc_book.config().hosts.contains_key("lab"));
    let expected_key = adhoc_origin.preference_key();
    assert!(expected_key.starts_with("adhoc:"));
    assert_eq!(
        adhoc_book
            .config()
            .peer_hosts
            .get(&expected_key)
            .map(String::as_str),
        Some("Compute")
    );
    let empty_reg = HostRegistry::default();
    let saved_lab_origin = PeerOrigin::Registry {
        key: HostId::new("lab")?,
    };
    assert_eq!(
        adhoc_book.label(adhoc_book.preferred_for_origin(&saved_lab_origin, Some(&empty_reg))),
        "Default"
    );
    assert_eq!(
        adhoc_book.label(adhoc_book.preferred_for_origin(&adhoc_origin, Some(&empty_reg))),
        "Compute"
    );
    Ok(())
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
fn manage_editor_save_clears_only_matching_load_error() -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::HostRegistry;
    use baro_core::profiles::LensBook;

    let mut ed = ManageEditor::default();
    ed.open_tab(ManageTab::Lenses);
    ed.apply_loaded(
        Err(std::io::Error::other("bad lenses")),
        Err(std::io::Error::other("bad hosts")),
    );
    assert!(
        ed.error
            .as_deref()
            .is_some_and(|e| e.contains("bad lenses"))
    );

    // Lens save clears lenses_load_error while preserving unrelated hosts_load_error.
    ed.finish_lens(Ok(LensBook::default()));
    assert_eq!(ed.notice.as_deref(), Some("Saved lenses"));
    assert!(ed.error.as_deref().is_some_and(|e| e.contains("bad hosts")));

    // Host save clears hosts_load_error and leaves error empty.
    ed.finish_host(Ok(HostRegistry::default()));
    assert_eq!(ed.notice.as_deref(), Some("Saved hosts"));
    assert_eq!(ed.error, None);

    // Paired-host save clears hosts_load_error while preserving unrelated lenses_load_error.
    ed.apply_loaded(
        Err(std::io::Error::other("bad lenses 2")),
        Err(std::io::Error::other("bad hosts 2")),
    );
    ed.switch_tab(); // Hosts tab -> shows hosts_load_error first
    assert!(
        ed.error
            .as_deref()
            .is_some_and(|e| e.contains("bad hosts 2"))
    );
    let host_eid = EndpointIdHex::new("22".repeat(32))?;
    let sas = SasCode::parse("123456")?;
    ed.finish(JobOutcome::PairAccepted {
        outcome: Ok(Box::new(AcceptInviteOutcome {
            invite_id: String::from("inv-clear"),
            host_endpoint_id: host_eid.clone(),
            sas_code: sas.clone(),
            idempotent_retry: false,
            approved: Some(true),
            scope: None,
            reason: None,
            direct_addrs: Vec::new(),
            relay_url: None,
        })),
        hosts: Some(HostRegistry::default()),
        save_error: None,
    });
    assert!(
        ed.error
            .as_deref()
            .is_some_and(|e| e.contains("bad lenses 2"))
    );
    ed.finish_lens(Ok(LensBook::default()));
    assert_eq!(ed.error, None);

    // Paired-host save with only hosts_load_error active clears the error completely.
    ed.apply_loaded_parts(None, Some(Err(std::io::Error::other("bad hosts 3"))));
    assert!(
        ed.error
            .as_deref()
            .is_some_and(|e| e.contains("bad hosts 3"))
    );
    ed.finish(JobOutcome::PairAccepted {
        outcome: Ok(Box::new(AcceptInviteOutcome {
            invite_id: String::from("inv-clear-2"),
            host_endpoint_id: host_eid,
            sas_code: sas,
            idempotent_retry: false,
            approved: Some(true),
            scope: None,
            reason: None,
            direct_addrs: Vec::new(),
            relay_url: None,
        })),
        hosts: Some(HostRegistry::default()),
        save_error: None,
    });
    assert_eq!(ed.error, None);
    assert!(
        ed.notice
            .as_deref()
            .is_some_and(|n| n.contains("Paired with"))
    );
    Ok(())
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
        service: None,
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

#[test]
fn gui_live_external_reload_active_peer_removal_lens_fallback_and_conflicts() {
    run_child("gui_live_external_reload_child");
}

fn wait_for_peer_frames(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    peer_label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    for _ in 0..160 {
        let ready = vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                let _ = gui.poll_live_sources_now();
                gui.state
                    .peer_summaries()
                    .iter()
                    .any(|p| p.label.as_str() == peer_label && p.frame_count > 0)
            })
        });
        if ready {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Err(format!("timed out waiting for live frames from peer `{peer_label}`").into())
}

fn wait_for_fresh_slot_host_id(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    slot_idx: usize,
    expected_host_id: &HostId,
    min_frame_count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    for _ in 0..160 {
        let matched = vcx.update(|_, cx| {
            view.update(cx, |gui, _| {
                let _ = gui.poll_live_sources_now();
                let count_ok = gui
                    .state
                    .peer_summaries()
                    .get(slot_idx)
                    .is_some_and(|p| p.frame_count > min_frame_count);
                if !count_ok {
                    return false;
                }
                let prev = gui.state.active_host_index();
                gui.state.select_host(slot_idx);
                let host_ok = gui
                    .state
                    .active_view()
                    .snapshot
                    .is_some_and(|s| &s.host.id == expected_host_id);
                gui.state.select_host(prev);
                host_ok
            })
        });
        if matched {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Err(format!(
        "timed out waiting for fresh frames at slot {slot_idx} from host `{}`",
        expected_host_id.as_str()
    )
    .into())
}

fn verify_gui_deferred_lens_while_panel_open(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    base: &baro_core::profiles::LensBook,
) -> Result<baro_core::profiles::LensBook, Box<dyn std::error::Error>> {
    use barod::preferences::{LensEdit, save_lens};

    // 1. Reverted edit while panel is open (A -> B -> A) clears pending state so B never reappears.
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.state.apply_action(baro_gui::actions::GuiAction::Guide);
            assert!(gui.state.panel.is_some());
        });
    });
    let transient = save_lens(
        base,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("TransientOps"),
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(!gui.state.lenses.visible().any(|n| n == "TransientOps"));
        });
    });
    let reverted = save_lens(&transient, LensEdit::Delete(String::from("TransientOps")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            gui.state.dismiss_panel();
            let _ = gui.reload_external_preferences_now(cx);
            assert!(
                !gui.state.lenses.visible().any(|n| n == "TransientOps"),
                "reverted deferred lens must not reappear on panel close"
            );
        });
    });

    // 2. Active external lens change while panel is open applies cleanly once panel closes.
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.state.apply_action(baro_gui::actions::GuiAction::Guide);
            assert!(gui.state.panel.is_some());
        });
    });
    let with_deferred = save_lens(
        &reverted,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("DeferredOps"),
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(!gui.state.lenses.visible().any(|n| n == "DeferredOps"));
            gui.state.dismiss_panel();
            assert!(gui.reload_external_preferences_now(cx));
            assert!(gui.state.lenses.visible().any(|n| n == "DeferredOps"));
        });
    });
    Ok(with_deferred)
}

fn verify_gui_lens_live_reload_and_fallback(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::preferences::{LensEdit, save_lens};

    // Set `alpha`'s preference to Compute first so we verify hiding a DIFFERENT active lens falls
    // back strictly to Default (0), never silently jumping to Compute.
    let initial = barod::client::load_lenses()?;
    let with_pref = save_lens(
        &initial,
        LensEdit::Prefer {
            host: String::from("alpha"),
            name: String::from("Compute"),
        },
    )?;
    let with_custom = save_lens(
        &with_pref,
        LensEdit::Create {
            from: String::from("Server"),
            name: String::from("LiveView"),
        },
    )?;

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
            assert!(gui.reload_external_preferences_now(cx));
            let live_idx = gui
                .state
                .lenses
                .visible()
                .position(|name| name == "LiveView")
                .ok_or("LiveView visible after live reload")?;
            gui.state.set_lens(live_idx);
            assert_eq!(gui.state.lenses.label(gui.state.lens), "LiveView");
            Ok(())
        })
    })?;

    // External hide of active `LiveView` + simultaneous host-preference change must STILL fall
    // back strictly to Default with explanatory notice (never jumping to the changed preference).
    let hidden_and_repreferred = save_lens(
        &with_custom,
        LensEdit::SetHidden {
            name: String::from("LiveView"),
            hidden: true,
        },
    )?;
    let hidden = save_lens(
        &hidden_and_repreferred,
        LensEdit::Prefer {
            host: String::from("alpha"),
            name: String::from("Development"),
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.lens, 0);
            assert_eq!(gui.state.lenses.label(gui.state.lens), "Default");
            assert!(
                gui.state
                    .lens_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("LiveView") && n.contains("Default")),
                "{:?}",
                gui.state.lens_notice
            );
        });
    });

    let with_deferred = verify_gui_deferred_lens_while_panel_open(view, vcx, &hidden)?;

    // Deleting an active lens also falls back cleanly to Default.
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| -> Result<(), Box<dyn std::error::Error>> {
            let server_idx = gui
                .state
                .lenses
                .visible()
                .position(|name| name == "Server")
                .ok_or("Server visible")?;
            gui.state.set_lens(server_idx);
            assert_eq!(gui.state.lens_notice, None);
            Ok(())
        })
    })?;
    let _deleted = save_lens(&with_deferred, LensEdit::Delete(String::from("Server")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.lens, 0);
            assert!(
                gui.state
                    .lens_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("Server") && n.contains("Default")),
                "{:?}",
                gui.state.lens_notice
            );
        });
    });
    Ok(())
}

fn verify_gui_active_lens_rename(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::preferences::LensEdit;

    vcx.update(|_, cx| {
        view.update(cx, |gui, _| -> Result<(), Box<dyn std::error::Error>> {
            let gaming_idx = gui
                .state
                .lenses
                .visible()
                .position(|name| name == "Gaming")
                .ok_or("Gaming visible")?;
            gui.state.set_lens(gaming_idx);
            let mut prof = gui
                .state
                .lenses
                .config()
                .profiles
                .iter()
                .find(|p| p.name == "Gaming")
                .ok_or("Gaming profile")?
                .clone();
            prof.name = String::from("FrameWatch");
            let renamed = barod::preferences::preview_lens(
                &gui.state.lenses,
                &LensEdit::Replace {
                    original: String::from("Gaming"),
                    profile: prof,
                },
            )?;
            gui.state
                .replace_lenses_with_rename(renamed, Some(("Gaming", "FrameWatch")));
            assert_eq!(gui.state.lenses.label(gui.state.lens), "FrameWatch");
            assert_eq!(gui.state.lens_notice, None);
            Ok(())
        })
    })
}

fn build_ordered_registry(
    entries: &[(&str, &str)],
) -> Result<baro_core::hosts::HostRegistry, Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    let mut hosts = Vec::with_capacity(entries.len());
    for (label, uri) in entries {
        hosts.push(HostEntry {
            label: HostId::new(*label)?,
            endpoints: vec![Endpoint::parse(uri)?],
            icon: None,
        });
    }
    Ok(HostRegistry {
        hosts,
        ..HostRegistry::default()
    })
}

fn verify_tray_ids_across_reorder(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    tray_registry: &mut baro_gui::tray::TrayMenuRegistry,
    pre_snap: &baro_gui::tray::TraySnapshot,
    post_snap: &baro_gui::tray::TraySnapshot,
) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    use baro_core::hosts::PeerOrigin;
    use baro_gui::tray::TrayEvent;

    let _ = tray_registry.build_menu(pre_snap);
    let alpha_origin = PeerOrigin::Registry {
        key: HostId::new("alpha")?,
    };
    let beta_origin = PeerOrigin::Registry {
        key: HostId::new("beta")?,
    };
    let alpha_tray_id = tray_registry
        .host_id_for(&alpha_origin)
        .ok_or("alpha tray id")?;
    let beta_tray_id = tray_registry
        .host_id_for(&beta_origin)
        .ok_or("beta tray id")?;
    assert!(alpha_tray_id < beta_tray_id);

    let _ = tray_registry.build_menu(post_snap);
    assert_eq!(
        tray_registry.host_id_for(&alpha_origin),
        Some(alpha_tray_id)
    );
    assert_eq!(tray_registry.host_id_for(&beta_origin), Some(beta_tray_id));
    let Some(TrayEvent::SelectHost(resolved_alpha_origin)) =
        tray_registry.resolve_event(alpha_tray_id)
    else {
        return Err("expected TrayEvent::SelectHost for stable alpha_tray_id".into());
    };
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.state.select_host(0);
            assert!(gui.state.select_host_by_origin(&resolved_alpha_origin));
            assert_eq!(gui.state.active_host_index(), 2);
            assert_eq!(gui.state.active_view().host_label, "alpha");
        });
    });
    Ok((alpha_tray_id, beta_tray_id))
}

fn verify_gui_host_add_and_reorder(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    tray_registry: &mut baro_gui::tray::TrayMenuRegistry,
    alpha_uri: &str,
    beta_uri: &str,
    alpha_host_id: &HostId,
    beta_host_id: &HostId,
) -> Result<(baro_core::hosts::HostRegistry, (u32, u32)), Box<dyn std::error::Error>> {
    use baro_gui::tray::build_tray_snapshot;
    use barod::client::{default_hosts_registry_path, load_host_registry, save_host_registry};
    use barod::preferences::{HostEdit, save_host};

    let hosts_path = default_hosts_registry_path();
    let cur = load_host_registry(&hosts_path)?;

    // 1. External client adds `beta`: appears live with transport `tcp` and streams real frames.
    let _with_beta = save_host(
        &cur,
        HostEdit::Save {
            original: None,
            label: String::from("beta"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            let peers = gui.state.peer_summaries();
            let labels: Vec<&str> = peers.iter().map(|p| p.label.as_str()).collect();
            assert_eq!(labels, vec!["local", "alpha", "beta"]);
            assert_eq!(peers.get(2).and_then(|p| p.primary_transport), Some("tcp"));
            assert_eq!(gui.state.active_host_index(), 1);
            assert_eq!(gui.state.active_view().host_label, "alpha");
        });
    });
    wait_for_peer_frames(view, vcx, "beta")?;

    // Open Command Palette highlighting `Switch to alpha` + capture TraySnapshot BEFORE reorder.
    let (pre_alpha_frames, pre_beta_frames, pre_reorder_tray_snapshot) = vcx.update(|_, cx| {
        view.update(
            cx,
            |gui,
             _|
             -> Result<
                (usize, usize, baro_gui::tray::TraySnapshot),
                Box<dyn std::error::Error>,
            > {
                let peers = gui.state.peer_summaries();
                let a_cnt = peers.get(1).map_or(0, |p| p.frame_count);
                let b_cnt = peers.get(2).map_or(0, |p| p.frame_count);
                let tray = build_tray_snapshot(&gui.state, false);
                gui.state.open_palette();
                let pos = gui
                    .state
                    .filtered_palette_commands()
                    .iter()
                    .position(|c| c.label == "Switch to alpha")
                    .ok_or("palette Switch to alpha")?;
                gui.state.palette_selected = pos;
                Ok((a_cnt, b_cnt, tray))
            },
        )
    })?;

    // 2. External client reorders `[beta, alpha]` on disk: active focus + open palette highlight
    //    both follow `alpha` to index 2, monotonic TrayMenuRegistry keeps IDs stable across reorder,
    //    and fresh live frames route to remapped slots!
    let reordered = build_ordered_registry(&[("beta", beta_uri), ("alpha", alpha_uri)])?;
    save_host_registry(&hosts_path, &reordered)?;
    let post_reorder_tray_snapshot = vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            let labels: Vec<String> = gui
                .state
                .peer_summaries()
                .into_iter()
                .map(|p| p.label.as_str().to_owned())
                .collect();
            assert_eq!(labels, vec!["local", "beta", "alpha"]);
            assert_eq!(gui.state.active_host_index(), 2);
            assert_eq!(gui.state.active_view().host_label, "alpha");
            let selected = gui
                .state
                .filtered_palette_commands()
                .get(gui.state.palette_selected)
                .map(|c| c.label.clone());
            assert_eq!(selected.as_deref(), Some("Switch to alpha"));
            gui.state.close_palette();
            build_tray_snapshot(&gui.state, false)
        })
    });
    let tray_ids = verify_tray_ids_across_reorder(
        view,
        vcx,
        tray_registry,
        &pre_reorder_tray_snapshot,
        &post_reorder_tray_snapshot,
    )?;
    verify_gui_unrelated_host_edits_preserve_scrub_and_hover(view, vcx, &reordered, beta_uri)?;
    wait_for_fresh_slot_host_id(view, vcx, 1, beta_host_id, pre_beta_frames)?;
    wait_for_fresh_slot_host_id(view, vcx, 2, alpha_host_id, pre_alpha_frames)?;
    Ok((reordered, tray_ids))
}

fn verify_gui_unrelated_host_edits_preserve_scrub_and_hover(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    reordered: &baro_core::hosts::HostRegistry,
    beta_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::preferences::{HostEdit, save_host};

    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.state.begin_scrubbing();
            gui.state.set_hover_frozen(true);
        });
    });
    let with_gamma = save_host(
        reordered,
        HostEdit::Save {
            original: None,
            label: String::from("gamma"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(gui.state.is_scrubbing());
            assert!(gui.state.stabilizer.is_hover_frozen());
        });
    });
    let _without_gamma = save_host(&with_gamma, HostEdit::Remove(String::from("gamma")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(gui.state.is_scrubbing());
            assert!(gui.state.stabilizer.is_hover_frozen());
            gui.state.end_scrubbing();
            gui.state.set_hover_frozen(false);
        });
    });
    Ok(())
}

fn verify_gui_tray_retires_removed_host_id(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    tray_registry: &mut baro_gui::tray::TrayMenuRegistry,
    after_alpha_removed: &baro_core::hosts::HostRegistry,
    alpha_tray_id: u32,
    beta_tray_id: u32,
    beta_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::PeerOrigin;
    use baro_gui::tray::{TrayEvent, build_tray_snapshot};
    use barod::preferences::{HostEdit, save_host};

    let snap_after_remove = vcx.update(|_, cx| build_tray_snapshot(&view.read(cx).state, false));
    let _ = tray_registry.build_menu(&snap_after_remove);
    assert_eq!(tray_registry.resolve_event(alpha_tray_id), None);

    // Add a new peer `delta` in the freed slot: it must get a fresh higher ID, and clicking the
    // retired `alpha_tray_id` must still return `None` rather than retargeting `delta`.
    let with_delta = save_host(
        after_alpha_removed,
        HostEdit::Save {
            original: None,
            label: String::from("delta"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    let snap_with_delta = vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            build_tray_snapshot(&gui.state, false)
        })
    });
    let _ = tray_registry.build_menu(&snap_with_delta);
    let delta_origin = PeerOrigin::Registry {
        key: HostId::new("delta")?,
    };
    let delta_tray_id = tray_registry
        .host_id_for(&delta_origin)
        .ok_or("delta tray id")?;
    assert!(delta_tray_id > beta_tray_id && delta_tray_id != alpha_tray_id);
    assert_eq!(tray_registry.resolve_event(alpha_tray_id), None);
    assert_eq!(
        tray_registry.resolve_event(delta_tray_id),
        Some(TrayEvent::SelectHost(delta_origin.clone()))
    );
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(gui.state.select_host_by_origin(&delta_origin));
            assert_eq!(gui.state.active_view().host_label, "delta");
        });
    });

    // Clean up `delta` so subsequent checks see `[local, beta]` with `local` active.
    let _ = save_host(&with_delta, HostEdit::Remove(String::from("delta")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.active_host_index(), 0);
        });
    });
    Ok(())
}

fn assert_reconnecting_cleared_and_unrelated_preserved(
    state: &mut baro_gui::state::GuiState,
    beta_host_id: &HostId,
) {
    assert_eq!(
        state
            .active_view()
            .snapshot
            .map(|s| s.host.id.clone())
            .as_ref(),
        Some(beta_host_id)
    );
    assert_eq!(
        state.host_notice, None,
        "stale reconnecting notice must clear once connected telemetry arrives"
    );
    let active_idx = state.active_host_index();
    let snap =
        baro_core::sim::SimCollector::with_scenario(31, baro_core::sim::SimScenario::AgentsMemory)
            .preseed_history(1)
            .remove(0);
    state.host_notice = Some(String::from("Invalid hosts.json: test preserve"));
    let _ = state.apply_peer_updates([barod::client::PeerUpdate::Tick {
        host_idx: active_idx,
        snapshot: Box::new(snap),
        status: baro_core::hosts::PeerStatus::Connected {
            rtt_ms: Some(3),
            transport: String::from("tcp"),
        },
    }]);
    assert_eq!(
        state.host_notice.as_deref(),
        Some("Invalid hosts.json: test preserve")
    );
    state.host_notice = None;
}

fn verify_gui_host_replace_and_active_removal(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    tray_registry: &mut baro_gui::tray::TrayMenuRegistry,
    reordered: &baro_core::hosts::HostRegistry,
    tray_ids: (u32, u32),
    beta_uri: &str,
    beta_host_id: &HostId,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::preferences::{HostEdit, save_host};

    let (alpha_tray_id, beta_tray_id) = tray_ids;

    // 3. External client replaces `alpha` endpoints with `beta`'s daemon:
    //    treated as a different machine (old history cleared, reconnects and reports beta's host_id).
    let replaced = save_host(
        reordered,
        HostEdit::Save {
            original: Some(String::from("alpha")),
            label: String::from("alpha"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.active_view().host_label, "alpha");
            assert_eq!(gui.state.history().len(), 0);
            assert!(
                gui.state
                    .host_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("alpha") && n.contains("endpoints changed")),
                "{:?}",
                gui.state.host_notice
            );
        });
    });
    wait_for_peer_frames(view, vcx, "alpha")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert_reconnecting_cleared_and_unrelated_preserved(&mut gui.state, beta_host_id);
        });
    });

    // 4. External client removes the currently active peer (`alpha`) while Command Palette
    //    highlights `Switch to alpha`: switches cleanly to `local` (index 0), invalidates the
    //    removed palette highlight (refusing to silently target `beta`), and preserves local history.
    let removed_alpha_origin = vcx.update(|_, cx| {
        view.update(
            cx,
            |gui, _| -> Result<baro_core::hosts::PeerOrigin, Box<dyn std::error::Error>> {
                let origin = gui
                    .state
                    .peer_summaries()
                    .get(2)
                    .ok_or("alpha summary")?
                    .origin
                    .clone();
                gui.state.open_palette();
                let pos = gui
                    .state
                    .filtered_palette_commands()
                    .iter()
                    .position(|c| c.label == "Switch to alpha")
                    .ok_or("palette Switch to alpha")?;
                gui.state.palette_selected = pos;
                Ok(origin)
            },
        )
    })?;
    let removed = save_host(&replaced, HostEdit::Remove(String::from("alpha")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            let labels: Vec<String> = gui
                .state
                .peer_summaries()
                .into_iter()
                .map(|p| p.label.as_str().to_owned())
                .collect();
            assert_eq!(labels, vec!["local", "beta"]);
            assert_eq!(gui.state.active_host_index(), 0);
            assert_eq!(gui.state.active_view().host_label, "local");
            assert!(!gui.state.history().is_empty());
            assert!(
                gui.state
                    .host_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("Switched to local") && n.contains("alpha")),
                "{:?}",
                gui.state.host_notice
            );
            // Removed palette highlight refuses silent retargeting; stale tray origin returns false.
            assert_eq!(gui.state.execute_selected_palette_command(), None);
            assert_eq!(gui.state.active_host_index(), 0);
            gui.state.close_palette();
            assert!(!gui.state.select_host_by_origin(&removed_alpha_origin));
            assert_eq!(gui.state.active_host_index(), 0);
        });
    });
    verify_gui_tray_retires_removed_host_id(
        view,
        vcx,
        tray_registry,
        &removed,
        alpha_tray_id,
        beta_tray_id,
        beta_uri,
    )?;
    Ok(())
}

fn verify_gui_adhoc_origin_isolation() -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_gui::state::GuiState;
    use baro_gui::theme::{Density, GuiThemeMode};
    use barod::client::LiveSessionConfig;

    let mut reg = HostRegistry::default();
    reg.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let session = LiveSessionConfig::new(
        Some(String::from("lab")),
        vec![String::from("tcp://lab:47699")],
        false,
        1_000,
    );
    let init = session.build_initial_plan(&reg)?;
    let mut state = GuiState::with_peers(
        init.initial_slots.clone(),
        init.active_idx,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&init);
    let adhoc_frame = SimCollector::with_scenario(9, SimScenario::MlDataloader)
        .preseed_history(1)
        .remove(0);
    state.push_peer_snapshot(2, adhoc_frame);
    assert_eq!(state.active_host_index(), 1);
    let after = session.rebuild_plan_for_reload(&HostRegistry::default())?;
    state.reconcile_live_peers(&after);
    assert_eq!(state.active_host_index(), 0);
    assert_eq!(state.active_view().host_label, "local");
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.contains("Switched to local") && n.contains("lab"))
    );
    state.select_host(1);
    assert_eq!(state.history().len(), 1);

    // Explicit `-S tcp://lab:47699` keeps its `CliAdHoc` identity when a saved `lab` entry with
    // different endpoints is added later on reload (no fallback to local, saved `lab` untouched).
    let adhoc_session = LiveSessionConfig::new(
        Some(String::from("tcp://lab:47699")),
        Vec::new(),
        false,
        1_000,
    );
    let adhoc_init = adhoc_session.build_initial_plan(&HostRegistry::default())?;
    let mut adhoc_state = GuiState::with_peers(
        adhoc_init.initial_slots.clone(),
        adhoc_init.active_idx,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&adhoc_init);
    let adhoc_snap = SimCollector::with_scenario(11, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    adhoc_state.push_peer_snapshot(1, adhoc_snap);
    let adhoc_after = adhoc_session.rebuild_plan_for_reload(&reg)?;
    adhoc_state.reconcile_live_peers(&adhoc_after);
    assert_eq!(adhoc_state.active_host_index(), 2);
    assert_eq!(adhoc_state.active_view().host_label, "lab-2");
    assert_eq!(adhoc_state.history().len(), 1);
    assert_eq!(adhoc_state.host_notice, None);

    verify_gui_pinned_explicit_uri_and_demo_named_pref(&reg)?;
    Ok(())
}

fn verify_gui_pinned_explicit_uri_and_demo_named_pref(
    reg: &baro_core::hosts::HostRegistry,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_gui::state::GuiState;
    use baro_gui::theme::{Density, GuiThemeMode};
    use barod::client::LiveSessionConfig;

    // Launching `-S tcp://10.0.0.1:47621` when saved `lab` already uses `10.0.0.1:47621` keeps
    // the explicit `-S` target on its own `CliAdHoc` origin; editing `lab` to `10.0.0.2:47621`
    // must keep the active view pinned to `10.0.0.1` with history intact while `lab` tracks `10.0.0.2`.
    let pinned_session = LiveSessionConfig::new(
        Some(String::from("tcp://10.0.0.1:47621")),
        Vec::new(),
        false,
        1_000,
    );
    let pinned_init = pinned_session.build_initial_plan(reg)?;
    assert_eq!(pinned_init.active_idx, 2);
    let mut pinned_state = GuiState::with_peers(
        pinned_init.initial_slots.clone(),
        pinned_init.active_idx,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&pinned_init);
    let pinned_snap = SimCollector::with_scenario(13, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    pinned_state.push_peer_snapshot(2, pinned_snap);
    let mut reg_moved = HostRegistry::default();
    reg_moved.upsert(HostEntry {
        label: HostId::new("lab")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    let pinned_after = pinned_session.rebuild_plan_for_reload(&reg_moved)?;
    pinned_state.reconcile_live_peers(&pinned_after);
    assert_eq!(pinned_state.active_host_index(), 2);
    assert_eq!(pinned_state.active_view().host_label, "10.0.0.1");
    assert_eq!(pinned_state.history().len(), 1);
    assert_eq!(pinned_state.host_notice, None);

    // Literal `--peer tcp://10.0.0.1:47621` must also keep its `CliAdHoc` slot and history
    // when a saved registry host with identical endpoints is added.
    let peer_uri_session = LiveSessionConfig::new(
        None,
        vec![String::from("tcp://10.0.0.1:47621")],
        false,
        1_000,
    );
    let peer_uri_init = peer_uri_session.build_initial_plan(&HostRegistry::default())?;
    let mut peer_uri_state = GuiState::with_peers(
        peer_uri_init.initial_slots.clone(),
        1,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&peer_uri_init);
    let peer_snap = SimCollector::with_scenario(14, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    peer_uri_state.push_peer_snapshot(1, peer_snap);
    let peer_uri_after = peer_uri_session.rebuild_plan_for_reload(reg)?;
    peer_uri_state.reconcile_live_peers(&peer_uri_after);
    assert_eq!(peer_uri_state.active_host_index(), 2);
    assert_eq!(peer_uri_state.active_view().host_label, "10.0.0.1");
    assert_eq!(peer_uri_state.history().len(), 1);
    assert_eq!(peer_uri_state.host_notice, None);

    // Multi-host demo peers (`mbp-m4` has `PeerStatus::Local`) resolve their named origin key
    // (`peer_hosts["registry:mbp-m4"]` and legacy fallback `hosts["mbp-m4"]`), matching CLI & TUI
    // rather than collapsing onto `"local"`.
    let (demo_slots, _) = baro_gui::view::demo_multi_host_collectors();
    let mut demo_cfg = baro_core::profiles::LensConfig::default();
    demo_cfg
        .peer_hosts
        .insert(String::from("local"), String::from("Server"));
    demo_cfg
        .peer_hosts
        .insert(String::from("registry:mbp-m4"), String::from("Compute"));
    let demo_book = baro_core::profiles::LensBook::try_from(demo_cfg)?;
    let mut demo_state = GuiState::with_peers(
        demo_slots,
        0,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_lenses(demo_book.clone());
    assert_eq!(demo_state.active_view().host_label, "mbp-m4");
    assert_eq!(demo_state.lenses.label(demo_state.lens), "Compute");
    let mut demo_cfg_next = demo_book.config().clone();
    demo_cfg_next
        .peer_hosts
        .insert(String::from("registry:mbp-m4"), String::from("Development"));
    let demo_book_next = baro_core::profiles::LensBook::try_from(demo_cfg_next)?;
    demo_state.replace_lenses(demo_book_next);
    assert_eq!(demo_state.lenses.label(demo_state.lens), "Development");
    verify_gui_reconnecting_notice_clears_after_display_label_shift()?;
    Ok(())
}

fn verify_gui_reconnecting_notice_clears_after_display_label_shift()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry, PeerStatus};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_gui::state::GuiState;
    use baro_gui::theme::{Density, GuiThemeMode};
    use barod::client::{LiveSessionConfig, PeerUpdate};

    // Saved `local` renders as `local-2`. Replacing its endpoints shows a reconnecting notice;
    // adding a saved `local-2` shifts its rendered label to `local-3` while keeping the same
    // `PeerOrigin::Registry { key: "local" }`. Connected telemetry must still clear the notice.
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
    let mut state = GuiState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan_v1);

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

    let mut ed = stage_prefer_on_local_2(&state, &reg_v2);

    let mut reg_v3 = reg_v2;
    reg_v3.upsert(HostEntry {
        label: HostId::new("local-2")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.3:47621")?],
        icon: None,
    });
    let plan_v3 = session.rebuild_plan_for_reload(&reg_v3)?;
    state.reconcile_live_peers(&plan_v3);
    assert_eq!(state.active_view().host_label, "local-3");
    assert_eq!(
        state.host_notice.as_deref(),
        Some("Host 'local-3' endpoints changed; reconnecting"),
        "reconnecting notice text must refresh when rendered label shifts local-2 -> local-3"
    );
    verify_prefer_target_shift_and_removal(&state, &mut ed, &session, reg_v3)?;

    let snap = SimCollector::with_scenario(41, SimScenario::AgentsMemory)
        .preseed_history(1)
        .remove(0);
    let _ = state.apply_peer_updates([PeerUpdate::Tick {
        host_idx: state.active_host_index(),
        snapshot: Box::new(snap),
        status: PeerStatus::Connected {
            rtt_ms: Some(3),
            transport: String::from("tcp"),
        },
    }]);
    assert_eq!(
        state.host_notice, None,
        "reconnecting notice keyed by PeerOrigin must clear even after local-2 -> local-3 rename"
    );
    Ok(())
}

fn stage_prefer_on_local_2(
    state: &baro_gui::state::GuiState,
    reg_v2: &baro_core::hosts::HostRegistry,
) -> ManageEditor {
    let mut ed = ManageEditor::default();
    ed.open_tab(ManageTab::Lenses);
    ed.apply_loaded(
        Ok(baro_core::profiles::LensBook::default()),
        Ok(reg_v2.clone()),
    );
    let v2_targets: Vec<(String, Option<baro_core::hosts::PeerOrigin>)> = state
        .peer_summaries()
        .into_iter()
        .map(|p| (p.label.as_str().to_owned(), Some(p.origin)))
        .collect();
    ed.set_prefer_host(
        Some(String::from("local")),
        Some(baro_core::hosts::PeerOrigin::Local),
    );
    ed.cycle_prefer_host_targets(&v2_targets);
    assert_eq!(ed.prefer_host.as_deref(), Some("local-2"));
    ed.prefer_for_host();
    assert!(ed.staged.is_some());
    ed
}

fn verify_prefer_target_shift_and_removal(
    state: &baro_gui::state::GuiState,
    ed: &mut ManageEditor,
    session: &barod::client::LiveSessionConfig,
    reg_v3: baro_core::hosts::HostRegistry,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::HostRegistry;

    let v3_peers: Vec<(String, baro_core::hosts::PeerOrigin)> = state
        .peer_summaries()
        .into_iter()
        .map(|p| (p.label.as_str().to_owned(), p.origin))
        .collect();
    let v3_active = v3_peers
        .get(state.active_host_index())
        .map(|(label, origin)| (label.as_str(), origin));
    ed.apply_loaded_parts(None, Some(Ok(reg_v3)));
    ed.sync_prefer_host_targets(&v3_peers, v3_active);
    assert_eq!(
        ed.prefer_host.as_deref(),
        Some("local-3"),
        "Manage preference target must follow PeerOrigin local-2 -> local-3 instead of targeting new local-2"
    );
    assert!(
        ed.staged.is_none() && ed.confirm().is_none(),
        "staged Prefer for old local-2 must be invalidated when target label shifts to local-3"
    );
    assert!(
        ed.notice
            .as_deref()
            .is_some_and(|n| n.contains("Host target changed")),
        "expected reconfirm notice after target shift, got {:?}",
        ed.notice
    );

    // Removing the targeted peer altogether must restore BOTH active peer label AND origin
    // (and invalidate any staged Prefer) so clicking Set preferred works immediately without error.
    ed.prefer_for_host();
    assert!(ed.staged.is_some());
    let reg_v4 = HostRegistry::default();
    let plan_v4 = session.rebuild_plan_for_reload(&reg_v4)?;
    let mut removed = baro_gui::state::GuiState::with_peers(
        plan_v4.initial_slots.clone(),
        plan_v4.active_idx,
        baro_gui::theme::GuiThemeMode::Dark,
        baro_gui::theme::Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan_v4);
    removed.reconcile_live_peers(&plan_v4);
    let v4_peers: Vec<(String, baro_core::hosts::PeerOrigin)> = removed
        .peer_summaries()
        .into_iter()
        .map(|p| (p.label.as_str().to_owned(), p.origin))
        .collect();
    let v4_active = v4_peers
        .get(removed.active_host_index())
        .map(|(label, origin)| (label.as_str(), origin));
    ed.apply_loaded_parts(None, Some(Ok(reg_v4)));
    ed.sync_prefer_host_targets(&v4_peers, v4_active);
    assert!(ed.staged.is_none());
    assert_eq!(ed.prefer_host.as_deref(), Some("local"));
    assert_eq!(
        ed.prefer_host_origin(),
        Some(&baro_core::hosts::PeerOrigin::Local)
    );
    ed.prefer_for_host();
    assert!(
        ed.staged.is_some() && ed.error.is_none(),
        "Set preferred must succeed immediately after active-peer fallback, got error {:?}",
        ed.error
    );
    Ok(())
}

#[test]
fn gui_saved_local_preference_persists_across_disambiguation_and_restart()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    use baro_core::profiles::{LensBook, LensConfig};
    use baro_gui::state::GuiState;
    use baro_gui::theme::{Density, GuiThemeMode};
    use barod::client::LiveSessionConfig;

    let session = LiveSessionConfig::new(None, Vec::new(), false, 1_000);
    let mut reg_v1 = HostRegistry::default();
    reg_v1.upsert(HostEntry {
        label: HostId::new("local")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.1:47621")?],
        icon: None,
    });
    let plan_v1 = session.build_initial_plan(&reg_v1)?;

    // Preference persisted under stable origin key `peer_hosts["registry:local"]` for saved `local` (`local-2`).
    let mut cfg = LensConfig::default();
    cfg.peer_hosts
        .insert(String::from("registry:local"), String::from("Compute"));
    let book = LensBook::try_from(cfg)?;

    let mut state = GuiState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan_v1)
    .with_lenses(book.clone());
    assert_eq!(state.active_view().host_label, "local-2");
    assert_eq!(state.lenses.label(state.lens), "Compute");

    // Add literal `local-2` -> original saved `local` shifts to `local-3` and keeps `Compute`,
    // while new `local-2` stays `Default` on BOTH live reload and fresh restart.
    let mut reg_v2 = reg_v1.clone();
    reg_v2.upsert(HostEntry {
        label: HostId::new("local-2")?,
        endpoints: vec![Endpoint::parse("tcp://10.0.0.2:47621")?],
        icon: None,
    });
    let plan_v2 = session.rebuild_plan_for_reload(&reg_v2)?;
    state.reconcile_live_peers(&plan_v2);
    assert_eq!(state.active_view().host_label, "local-3");
    assert_eq!(state.lenses.label(state.lens), "Compute");
    state.select_host(2);
    assert_eq!(state.active_view().host_label, "local-2");
    assert_eq!(state.lenses.label(state.lens), "Default");

    let mut restarted = GuiState::with_peers(
        plan_v2.initial_slots.clone(),
        1,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan_v2)
    .with_lenses(book);
    assert_eq!(restarted.active_view().host_label, "local-3");
    assert_eq!(restarted.lenses.label(restarted.lens), "Compute");
    restarted.select_host(2);
    assert_eq!(restarted.active_view().host_label, "local-2");
    assert_eq!(restarted.lenses.label(restarted.lens), "Default");
    restarted.select_host(0);
    assert_eq!(restarted.active_view().host_label, "local");
    assert_eq!(restarted.lenses.label(restarted.lens), "Default");

    // Static legacy ownership: saved `local` (displayed as `local-2`) uses `peer_hosts["registry:local"]`
    // exclusively and must NOT inherit collision-suffix legacy `hosts["local-2"]`, leaving it intact
    // for any `--peer local-2=...` alias.
    let mut legacy_cfg = LensConfig::default();
    legacy_cfg
        .hosts
        .insert(String::from("local-2"), String::from("Gaming"));
    let legacy_book = LensBook::try_from(legacy_cfg)?;
    let legacy_state = GuiState::with_peers(
        plan_v1.initial_slots.clone(),
        1,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan_v1)
    .with_host_registry(reg_v1)
    .with_lenses(legacy_book);
    assert_eq!(legacy_state.active_view().host_label, "local-2");
    assert_eq!(legacy_state.lenses.label(legacy_state.lens), "Default");
    Ok(())
}

#[test]
fn gui_select_host_preserves_active_invalid_hosts_warning() -> Result<(), Box<dyn std::error::Error>>
{
    use baro_core::hosts::PeerStatus;
    use baro_gui::state::GuiState;
    use baro_gui::theme::{Density, GuiThemeMode};

    let mut state = GuiState::with_peers(
        vec![
            (HostId::new("local")?, PeerStatus::Local),
            (
                HostId::new("alpha")?,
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
    state.host_notice = Some(String::from(
        "Invalid hosts.json (keeping last valid hosts): invalid JSON syntax",
    ));
    state.select_host(1);
    assert_eq!(state.active_host_index(), 1);
    assert!(
        state
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("Invalid hosts.json")),
        "switching hosts must not clear active Invalid hosts.json warning: {:?}",
        state.host_notice
    );

    // Non-invalid host notices (like reconnecting) still clear on host switch.
    state.host_notice = Some(String::from("Host 'alpha' endpoints changed; reconnecting"));
    state.select_host(0);
    assert_eq!(state.host_notice, None);
    Ok(())
}

fn wait_manager_idle(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) {
    for _ in 0..8 {
        vcx.run_until_parked();
        let still_busy = vcx.update(|_, cx| {
            let gui = view.read(cx);
            gui.manager().busy || gui.is_refreshing_external_preferences()
        });
        if !still_busy {
            break;
        }
    }
}

fn verify_gui_host_draft_survives_probe_and_external_host_reload(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    beta_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_gui::manage::HostField;
    use barod::client::{default_hosts_registry_path, load_host_registry};
    use barod::preferences::{HostEdit, save_host};

    // Unsaved host draft open during a probe + external hosts.json edit:
    // deferred manager resync must preserve the unsaved draft while updating `manager.hosts`.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().edit_selected();
            gui.manager_mut().focus_host_field(HostField::Icon);
            gui.manager_mut().type_text("draft-icon");
            assert!(gui.probe_manager_now(cx));
            assert!(gui.manager().busy);
        });
    });
    let cur_hosts = load_host_registry(&default_hosts_registry_path())?;
    let with_temp = save_host(
        &cur_hosts,
        HostEdit::Save {
            original: None,
            label: String::from("probe-ext"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(!gui.manager().busy);
            assert_eq!(
                gui.manager().host_draft.as_ref().map(|d| d.icon.as_str()),
                Some("draft-icon")
            );
            assert!(gui.manager().hosts.get("probe-ext").is_some());
            gui.manager_mut().cancel();
            gui.manager_mut().close();
        });
    });
    let _ = save_host(&with_temp, HostEdit::Remove(String::from("probe-ext")))?;
    Ok(())
}

fn verify_gui_host_probe_preserves_external_lens_reload(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    beta_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::load_lenses;
    use barod::preferences::{LensEdit, save_lens};

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            gui.open_manager_tab(ManageTab::Hosts, cx);
        });
    });
    vcx.run_until_parked();

    // Start a real async host probe on `beta` (`busy == true`), deliver an external lenses.json
    // edit while the probe is in flight, then let the probe finish: neither `gui.state.lenses`
    // nor `gui.manager().lenses` may lose the external lens edit.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.probe_manager_now(cx));
            assert!(gui.manager().busy);
        });
    });
    let current_lenses = load_lenses()?;
    let with_probe_lens = save_lens(
        &current_lenses,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("DuringProbe"),
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.manager().busy);
            assert!(gui.reload_external_preferences_now(cx));
            assert!(gui.state.lenses.visible().any(|n| n == "DuringProbe"));
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(!gui.manager().busy);
            assert!(
                gui.manager()
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("beta reachable")),
                "{:?}",
                gui.manager().notice
            );
            assert!(gui.state.lenses.visible().any(|n| n == "DuringProbe"));
            assert!(gui.manager().lenses.visible().any(|n| n == "DuringProbe"));
        });
    });

    verify_gui_host_draft_survives_probe_and_external_host_reload(view, vcx, beta_uri)?;
    let _ = save_lens(
        &with_probe_lens,
        LensEdit::Delete(String::from("DuringProbe")),
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_generation_ordered_async_reads(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::HostRegistry;
    use barod::client::load_lenses;
    use barod::preferences::{LensEdit, preview_lens, save_lens};

    vcx.update(|_, cx| view.update(cx, |gui, _| gui.manager_mut().close()));

    // Select active remote host `beta` (with live frames) and custom active lens `KeepLens`.
    let base = load_lenses()?;
    let with_keep = save_lens(
        &base,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("KeepLens"),
        },
    )?;
    let pre_beta_frames = vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<usize, Box<dyn std::error::Error>> {
            assert!(gui.reload_external_preferences_now(cx));
            let beta_idx = gui
                .state
                .peer_summaries()
                .iter()
                .position(|p| p.label.as_str() == "beta")
                .ok_or("beta peer")?;
            gui.state.select_host(beta_idx);
            let keep_idx = gui
                .state
                .lenses
                .visible()
                .position(|n| n == "KeepLens")
                .ok_or("KeepLens visible")?;
            gui.state.set_lens(keep_idx);
            gui.state.host_notice = None;
            gui.state.lens_notice = None;
            Ok(gui.state.history().len())
        })
    })?;
    assert!(pre_beta_frames > 0);

    // Simulate a background poll started at `stale_gen` observing snapshot B where BOTH
    // active lens `KeepLens` AND active remote host `beta` are missing (`StalePollB`).
    let stale_gen =
        vcx.update(|_, cx| view.update(cx, |gui, _| gui.begin_external_preferences_read()));
    let book_b = preview_lens(
        &base,
        &LensEdit::Create {
            from: String::from("Default"),
            name: String::from("StalePollB"),
        },
    )?;
    let empty_hosts_b = HostRegistry::default();
    let book_c = save_lens(
        &with_keep,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("FreshLoadC"),
        },
    )?;

    // Open Manage (`load_manager` starts at generation > `stale_gen`, reading C while `busy`).
    // Delivering stale poll B WHILE `load_manager` is `busy` must discard B BEFORE mutating
    // EITHER workspace OR editor: active host `beta` + its history AND `KeepLens` stay intact!
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.open_manager_tab(ManageTab::Lenses, cx);
            assert!(gui.manager().busy);
            assert!(!gui.apply_external_preferences_for_generation(
                stale_gen,
                Ok(book_b.clone()),
                Ok(empty_hosts_b.clone()),
            ));
            assert_eq!(gui.state.active_view().host_label, "beta");
            assert_eq!(gui.state.history().len(), pre_beta_frames);
            assert_eq!(gui.state.host_notice, None);
            assert_eq!(gui.state.lenses.label(gui.state.lens), "KeepLens");
            assert_eq!(gui.state.lens_notice, None);
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert_eq!(gui.state.active_view().host_label, "beta");
            assert_eq!(gui.state.history().len(), pre_beta_frames);
            assert_eq!(gui.state.lenses.label(gui.state.lens), "KeepLens");
            assert!(gui.state.lenses.visible().any(|n| n == "FreshLoadC"));
            assert!(!gui.state.lenses.visible().any(|n| n == "StalePollB"));
            assert!(gui.manager().lenses.visible().any(|n| n == "FreshLoadC"));
            assert!(!gui.apply_external_preferences_for_generation(
                stale_gen,
                Ok(book_b),
                Ok(empty_hosts_b),
            ));
            gui.state.select_host(0);
            gui.manager_mut().close();
        });
    });

    let without_c = save_lens(&book_c, LensEdit::Delete(String::from("FreshLoadC")))?;
    let _ = save_lens(&without_c, LensEdit::Delete(String::from("KeepLens")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_overlapping_poll_during_lens_rename(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{default_hosts_registry_path, load_host_registry, load_lenses};
    use barod::preferences::{LensEdit, preview_lens, save_lens};

    let base = load_lenses()?;
    let with_l1 = save_lens(
        &base,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("RenameL1"),
        },
    )?;
    let mut l2_profile = with_l1
        .config()
        .profiles
        .iter()
        .find(|p| p.name == "RenameL1")
        .ok_or("RenameL1 profile")?
        .clone();
    l2_profile.name = String::from("RenameL2");
    let expected_l2_book = preview_lens(
        &with_l1,
        &LensEdit::Replace {
            original: String::from("RenameL1"),
            profile: l2_profile,
        },
    )?;
    let hosts_snap = load_host_registry(&default_hosts_registry_path())?;

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
            assert!(gui.reload_external_preferences_now(cx));
            let l1_idx = gui
                .state
                .lenses
                .visible()
                .position(|n| n == "RenameL1")
                .ok_or("RenameL1 visible")?;
            gui.state.set_lens(l1_idx);
            assert_eq!(gui.state.lenses.label(gui.state.lens), "RenameL1");
            gui.open_manager_tab(ManageTab::Lenses, cx);
            Ok(())
        })
    })?;
    wait_manager_idle(view, vcx);

    // Start renaming active `RenameL1 -> RenameL2`, then deliver an overlapping poll carrying
    // `RenameL2` before `run_management`'s callback runs: active lens must follow `RenameL2`
    // rather than falling back to `Default`.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
            let row = gui
                .manager()
                .lens_rows()
                .iter()
                .position(|r| r.name == "RenameL1")
                .ok_or("RenameL1 row")?;
            gui.manager_mut().select(row);
            gui.manager_mut().edit_selected();
            gui.manager_mut().focus_lens_field(LensField::Name);
            gui.manager_mut().clear_field();
            gui.manager_mut().type_text("RenameL2");
            gui.manager_mut().submit_draft();
            gui.confirm_manager_now(cx);
            assert!(gui.manager().busy);
            let _ = gui.apply_external_preferences(Ok(expected_l2_book), Ok(hosts_snap));
            Ok(())
        })
    })?;
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert_eq!(gui.state.lenses.label(gui.state.lens), "RenameL2");
            assert_eq!(gui.state.lens_notice, None);
            gui.manager_mut().close();
        });
    });

    let latest = load_lenses()?;
    let _ = save_lens(&latest, LensEdit::Delete(String::from("RenameL2")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_repeated_polls_during_probe_deliver_deferred_updates(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    alpha_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{default_hosts_registry_path, load_host_registry, load_lenses};
    use barod::preferences::{HostEdit, LensEdit, save_host, save_lens};

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            gui.open_manager_tab(ManageTab::Hosts, cx);
        });
    });
    wait_manager_idle(view, vcx);

    // Start a real async probe on `beta` (`busy == true`, task queued on executor).
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
            let row = gui
                .manager()
                .hosts
                .list()
                .iter()
                .position(|h| h.label.as_str() == "beta")
                .ok_or("beta row")?;
            gui.manager_mut().select(row);
            assert!(gui.probe_manager_now(cx));
            assert!(gui.manager().busy);
            Ok(())
        })
    })?;

    // Poll A observes BOTH new host and new lens while probe is busy (deferring Manage updates);
    // Poll B then observes identical unchanged contents while probe is still busy (advancing
    // watcher generations). When the probe finishes, Manage must still receive Poll A's updates.
    let base_hosts = load_host_registry(&default_hosts_registry_path())?;
    let with_poll_a_host = save_host(
        &base_hosts,
        HostEdit::Save {
            original: None,
            label: String::from("during-probe-a"),
            endpoints: vec![alpha_uri.to_owned()],
            icon: None,
        },
    )?;
    let base_lenses = load_lenses()?;
    let with_poll_a_lens = save_lens(
        &base_lenses,
        LensEdit::Create {
            from: String::from("Default"),
            name: String::from("DuringProbeA"),
        },
    )?;

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.manager().busy);
            assert!(gui.reload_external_preferences_now(cx));
            assert!(!gui.reload_external_preferences_now(cx));
        });
    });

    wait_manager_idle(view, vcx);

    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(!gui.manager().busy);
            assert!(
                gui.manager().hosts.get("during-probe-a").is_some(),
                "unchanged Poll B dropped Poll A's deferred host update"
            );
            assert!(
                gui.manager()
                    .lenses
                    .visible()
                    .any(|name| name == "DuringProbeA"),
                "unchanged Poll B dropped Poll A's deferred lens update"
            );
            gui.manager_mut().close();
        });
    });

    let _ = save_host(
        &with_poll_a_host,
        HostEdit::Remove(String::from("during-probe-a")),
    )?;
    let _ = save_lens(
        &with_poll_a_lens,
        LensEdit::Delete(String::from("DuringProbeA")),
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_post_probe_read_invalidates_after_unchanged_poll(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    alpha_uri: &str,
    beta_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{default_hosts_registry_path, load_host_registry};
    use barod::preferences::{HostEdit, save_host};

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            gui.open_manager_tab(ManageTab::Hosts, cx);
        });
    });
    wait_manager_idle(view, vcx);

    // 1. Start probe against `beta` (currently pointing at `beta_uri`).
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
            let row = gui
                .manager()
                .hosts
                .list()
                .iter()
                .position(|h| h.label.as_str() == "beta")
                .ok_or("beta row")?;
            gui.manager_mut().select(row);
            assert!(gui.probe_manager_now(cx));
            assert!(gui.manager().busy);
            Ok(())
        })
    })?;

    // 2. Complete an unchanged poll while the probe is in flight (advances `applied_hosts_gen`).
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.manager().busy);
            assert!(!gui.reload_external_preferences_now(cx));
        });
    });

    // 3. Change `beta`'s endpoint externally to `alpha_uri` BEFORE the probe executes its
    //    post-probe read, with NO further poll before probe completion.
    let cur_hosts = load_host_registry(&default_hosts_registry_path())?;
    let updated_hosts = save_host(
        &cur_hosts,
        HostEdit::Save {
            original: Some(String::from("beta")),
            label: String::from("beta"),
            endpoints: vec![alpha_uri.to_owned()],
            icon: None,
        },
    )?;

    // 4. Let the probe finish: its post-probe read stamps its generation when that read executes
    //    (> intervening unchanged poll) and must invalidate the obsolete "reachable" result.
    wait_manager_idle(view, vcx);

    let expected_ep = baro_core::hosts::Endpoint::parse(alpha_uri)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(!gui.manager().busy);
            assert!(
                !gui.manager()
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("reachable")),
                "obsolete reachability leaked after intervening unchanged poll: {:?}",
                gui.manager().notice
            );
            assert_eq!(
                gui.manager()
                    .hosts
                    .get("beta")
                    .map(|h| h.endpoints.as_slice()),
                Some(std::slice::from_ref(&expected_ep))
            );
            gui.manager_mut().close();
        });
    });

    let _ = save_host(
        &updated_hosts,
        HostEdit::Save {
            original: Some(String::from("beta")),
            label: String::from("beta"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_valid_poll_then_malformed_poll_during_probe(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    alpha_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{default_hosts_registry_path, load_host_registry};
    use barod::preferences::{HostEdit, save_host};

    let hosts_path = default_hosts_registry_path();
    let valid_before = std::fs::read(&hosts_path)?;

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            gui.open_manager_tab(ManageTab::Hosts, cx);
        });
    });
    wait_manager_idle(view, vcx);

    // 1. Start probe against `beta` (`beta_uri`).
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| -> Result<(), Box<dyn std::error::Error>> {
            let row = gui
                .manager()
                .hosts
                .list()
                .iter()
                .position(|h| h.label.as_str() == "beta")
                .ok_or("beta row")?;
            gui.manager_mut().select(row);
            assert!(gui.probe_manager_now(cx));
            assert!(gui.manager().busy);
            Ok(())
        })
    })?;

    // 2. Valid Poll A changes `beta`'s endpoints to `alpha_uri` while probe is busy.
    let cur_hosts = load_host_registry(&hosts_path)?;
    let _ = save_host(
        &cur_hosts,
        HostEdit::Save {
            original: Some(String::from("beta")),
            label: String::from("beta"),
            endpoints: vec![alpha_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.manager().busy);
            assert!(gui.reload_external_preferences_now(cx));
        });
    });

    // 3. Malformed Poll B arrives while probe is still busy: must NOT discard Poll A's valid
    //    deferred snapshot.
    std::fs::write(&hosts_path, "{}")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.manager().busy);
            assert!(gui.reload_external_preferences_now(cx));
        });
    });

    // 4. Probe finishes: Manage must have Poll A's updated endpoints (`alpha_uri`), NO obsolete
    //    "reachable" notice, AND Poll B's load error.
    wait_manager_idle(view, vcx);
    let expected_ep = baro_core::hosts::Endpoint::parse(alpha_uri)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(!gui.manager().busy);
            assert_eq!(
                gui.manager()
                    .hosts
                    .get("beta")
                    .map(|h| h.endpoints.as_slice()),
                Some(std::slice::from_ref(&expected_ep)),
                "malformed Poll B clobbered valid Poll A's deferred host endpoints"
            );
            assert!(
                !gui.manager()
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("reachable")),
                "obsolete probe reachability survived valid Poll A + malformed Poll B: {:?}",
                gui.manager().notice
            );
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Could not load")),
                "expected Poll B load error: {:?}",
                gui.manager().error
            );
            gui.manager_mut().close();
        });
    });

    std::fs::write(&hosts_path, valid_before)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_obsolete_probe_invalidated_on_host_change(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    alpha_uri: &str,
    beta_uri: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{default_hosts_registry_path, load_host_registry};
    use barod::preferences::{HostEdit, save_host};

    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            gui.open_manager_tab(ManageTab::Hosts, cx);
        });
    });
    wait_manager_idle(view, vcx);

    // 1. Start probe against `beta` (currently `beta_uri`), change `beta`'s endpoints externally
    //    to `alpha_uri` BEFORE the probe finishes, and trigger the real `refresh_external_preferences`
    //    poll while `manager.busy` is true: polling must NOT be suppressed during read-only probes,
    //    and obsolete "reachable" status must not appear.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.probe_manager_now(cx));
            assert!(gui.manager().busy);
        });
    });
    let cur_hosts = load_host_registry(&default_hosts_registry_path())?;
    let updated_beta = save_host(
        &cur_hosts,
        HostEdit::Save {
            original: Some(String::from("beta")),
            label: String::from("beta"),
            endpoints: vec![alpha_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.manager().busy);
            gui.trigger_external_preferences_poll(cx);
            assert!(
                gui.is_refreshing_external_preferences(),
                "refresh_external_preferences must not be suppressed while a read-only probe is busy"
            );
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(
                !gui.manager()
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("reachable")),
                "obsolete in-flight probe result leaked: {:?}",
                gui.manager().notice
            );
        });
    });

    // 2. Complete a fresh probe against `beta` (`alpha_uri`) -> "beta reachable" appears -> then
    //    update `beta`'s endpoints back to `beta_uri` externally: obsolete notice must clear.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().select(0);
            assert!(gui.probe_manager_now(cx));
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(
                gui.manager()
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("beta reachable")),
                "{:?}",
                gui.manager().notice
            );
        });
    });
    let _restored_beta = save_host(
        &updated_beta,
        HostEdit::Save {
            original: Some(String::from("beta")),
            label: String::from("beta"),
            endpoints: vec![beta_uri.to_owned()],
            icon: None,
        },
    )?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(
                !gui.manager()
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("reachable")),
                "obsolete post-probe notice was not cleared: {:?}",
                gui.manager().notice
            );
            gui.manager_mut().close();
        });
    });
    Ok(())
}

fn verify_gui_manage_load_error_clears_on_repair(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    lenses_path: &std::path::Path,
    hosts_path: &std::path::Path,
    valid_lenses: &[u8],
    valid_hosts: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    // Open Manage while BOTH files are malformed -> `Could not load` error appears.
    std::fs::write(lenses_path, "{broken")?;
    std::fs::write(hosts_path, "{}")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            gui.open_manager_tab(ManageTab::Lenses, cx);
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Could not load")),
                "{:?}",
                gui.manager().error
            );
        });
    });

    // Repair lenses.json first while hosts.json is still broken -> hosts load error remains visible.
    std::fs::write(lenses_path, valid_lenses)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Could not load")),
                "{:?}",
                gui.manager().error
            );
        });
    });

    // Repair hosts.json while Manage stays open -> Manage load error clears completely.
    std::fs::write(hosts_path, valid_hosts)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.manager().error, None);
        });
    });

    // A save/action error must NOT be overwritten by an unrelated corrupt file or cleared when
    // that unrelated file is repaired.
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.manager_mut()
                .finish_lens(Err(std::io::Error::other("simulated disk full")));
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("simulated disk full")),
                "{:?}",
                gui.manager().error
            );
        });
    });
    std::fs::write(hosts_path, "{}")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("simulated disk full")),
                "unrelated corrupt hosts.json overwrote save error: {:?}",
                gui.manager().error
            );
        });
    });
    std::fs::write(hosts_path, valid_hosts)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("simulated disk full")),
                "repairing unrelated hosts.json erased save error: {:?}",
                gui.manager().error
            );
            gui.manager_mut().close();
        });
    });

    verify_gui_save_clears_matching_load_error(
        view,
        vcx,
        lenses_path,
        hosts_path,
        valid_lenses,
        valid_hosts,
    )
}

fn verify_gui_save_clears_matching_load_error(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    lenses_path: &std::path::Path,
    hosts_path: &std::path::Path,
    valid_lenses: &[u8],
    valid_hosts: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    use barod::client::{default_hosts_registry_path, load_host_registry, load_lenses};
    use barod::preferences::{HostEdit, LensEdit, save_host, save_lens};

    // Corrupt lenses.json -> poll sets lenses_load_error -> restore identical valid lenses.json
    // WITHOUT polling -> saving a lens succeeds and must clear lenses_load_error and show notice.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.open_manager_tab(ManageTab::Lenses, cx);
        });
    });
    wait_manager_idle(view, vcx);
    std::fs::write(lenses_path, "{broken")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Could not load")),
                "{:?}",
                gui.manager().error
            );
        });
    });
    std::fs::write(lenses_path, valid_lenses)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().new_lens();
            gui.manager_mut().focus_lens_field(LensField::Name);
            gui.manager_mut().clear_field();
            gui.manager_mut().type_text("ClearLoadErr");
            gui.manager_mut().submit_draft();
            gui.confirm_manager_now(cx);
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert_eq!(gui.manager().error, None);
            assert_eq!(gui.manager().notice.as_deref(), Some("Saved lenses"));
            let _ = gui.reload_external_preferences_now(cx);
            assert_eq!(gui.manager().error, None);
        });
    });

    // Same for hosts.json while preserving an unrelated lenses_load_error if lenses is corrupt.
    std::fs::write(hosts_path, "{}")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.open_manager_tab(ManageTab::Hosts, cx);
            assert!(gui.reload_external_preferences_now(cx));
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Could not load")),
                "{:?}",
                gui.manager().error
            );
        });
    });
    std::fs::write(hosts_path, valid_hosts)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().add_host();
            gui.manager_mut()
                .focus_host_field(baro_gui::manage::HostField::Label);
            gui.manager_mut().type_text("clear-host-err");
            gui.manager_mut()
                .focus_host_field(baro_gui::manage::HostField::Endpoints);
            gui.manager_mut().type_text("tcp://10.0.0.88:47621");
            gui.manager_mut().submit_draft();
            gui.confirm_manager_now(cx);
        });
    });
    wait_manager_idle(view, vcx);
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert_eq!(gui.manager().error, None);
            assert_eq!(gui.manager().notice.as_deref(), Some("Saved hosts"));
            gui.manager_mut().close();
        });
    });

    let cur_lenses = load_lenses()?;
    let _ = save_lens(&cur_lenses, LensEdit::Delete(String::from("ClearLoadErr")))?;
    let cur_hosts = load_host_registry(&default_hosts_registry_path())?;
    let _ = save_host(&cur_hosts, HostEdit::Remove(String::from("clear-host-err")))?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let _ = gui.reload_external_preferences_now(cx);
        });
    });
    Ok(())
}

fn verify_gui_conflicts_and_palette(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_gui::actions::GuiAction;
    use barod::client::load_lenses;
    use barod::preferences::{LensEdit, save_lens};

    // Command Palette exposes both Manage lenses and Manage hosts entry points.
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let cmds = gui.state.palette_commands();
            assert!(cmds.iter().any(|c| c.action == GuiAction::OpenManageLenses));
            assert!(cmds.iter().any(|c| c.action == GuiAction::OpenManageHosts));
            gui.open_manager_tab(ManageTab::Lenses, cx);
        });
    });
    vcx.run_until_parked();

    // Open an unsaved draft editing `Gaming` while an external client edits `Gaming` on disk:
    // draft must be preserved and conflict surfaced cleanly.
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| -> Result<(), Box<dyn std::error::Error>> {
            let gaming_row = gui
                .manager()
                .lens_rows()
                .iter()
                .position(|r| r.name == "Gaming")
                .ok_or("Gaming row")?;
            gui.manager_mut().select(gaming_row);
            gui.manager_mut().edit_selected();
            gui.manager_mut().focus_lens_field(LensField::Filter);
            gui.manager_mut().type_text("unsaved-local");
            Ok(())
        })
    })?;
    let disk_lenses = load_lenses()?;
    let mut ext_gaming = disk_lenses
        .config()
        .profiles
        .iter()
        .find(|p| p.name == "Gaming")
        .ok_or("Gaming profile")?
        .clone();
    ext_gaming.filter = String::from("external-edit");
    let _ext_saved = save_lens(
        &disk_lenses,
        LensEdit::Replace {
            original: String::from("Gaming"),
            profile: ext_gaming,
        },
    )?;
    // Submit the stale draft through the real async Save pipeline (`submit_draft` +
    // `confirm_manager_now` -> `WouldBlock` -> `load_manager` -> `StaleDraft`): unsaved draft
    // and conflict error stay preserved AND `gui.state.lenses` MUST still adopt `"external-edit"`!
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().submit_draft();
            gui.confirm_manager_now(cx);
        });
    });
    for _ in 0..4 {
        vcx.run_until_parked();
        let still_busy = vcx.update(|_, cx| view.read(cx).manager().busy);
        if !still_busy {
            break;
        }
    }
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            assert_eq!(
                gui.manager()
                    .lens_draft
                    .as_ref()
                    .map(|d| d.profile.filter.as_str()),
                Some("unsaved-local")
            );
            assert!(
                gui.manager()
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("changed in another client")),
                "{:?}",
                gui.manager().error
            );
            let live_gaming_filter = gui
                .state
                .lenses
                .config()
                .profiles
                .iter()
                .find(|p| p.name == "Gaming")
                .map(|p| p.filter.as_str());
            assert_eq!(
                live_gaming_filter,
                Some("external-edit"),
                "save conflict StaleDraft error must not suppress valid external lens updates"
            );
            gui.manager_mut().cancel();
        });
    });
    Ok(())
}

fn verify_gui_redacted_host_parse_errors(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
    hosts_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    for payload in [
        "192.0.2.10:badport",
        "192.0.2.10:badport must specify at least one endpoint",
        "192.0.2.10:badport icon cannot contain control characters",
    ] {
        let wrong_type_hosts = format!(
            r#"{{"hosts":[{{"label":"p","endpoints":[{{"Pair":{{"endpoint_id":"{}","direct_addrs":"{payload}"}}}}],"icon":null}}]}}"#,
            "a".repeat(64)
        );
        std::fs::write(hosts_path, &wrong_type_hosts)?;
        vcx.update(|_, cx| {
            view.update(cx, |gui, cx| {
                let _ = gui.reload_external_preferences_now(cx);
                let notice = gui.state.host_notice.as_deref().unwrap_or("");
                assert!(notice.contains("Invalid hosts.json"), "{notice}");
                assert!(
                    !notice.contains("192.0.2.10"),
                    "leaked IP ({payload}): {notice}"
                );
                assert!(
                    !notice.contains("badport"),
                    "leaked raw val ({payload}): {notice}"
                );
            });
        });
    }

    let bad_pair_hosts = format!(
        r#"{{"hosts":[{{"label":"p","endpoints":[{{"Pair":{{"endpoint_id":"{}","direct_addrs":["10.99.88.77:badsecret"]}}}}],"icon":null}}]}}"#,
        "a".repeat(64)
    );
    std::fs::write(hosts_path, &bad_pair_hosts)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            assert!(gui.reload_external_preferences_now(cx));
            let notice = gui.state.host_notice.as_deref().unwrap_or("");
            assert!(notice.contains("Invalid hosts.json"), "{notice}");
            assert!(!notice.contains("10.99.88.77"), "leaked addr: {notice}");
            assert!(!notice.contains("badsecret"), "leaked val: {notice}");
        });
    });
    Ok(())
}

fn verify_gui_malformed_files_and_redacted_probe(
    view: &gpui::Entity<baro_gui::view::BaroGuiView>,
    vcx: &mut gpui::VisualTestContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::Endpoint;
    use barod::client::default_hosts_registry_path;

    // Malformed lenses.json and hosts.json (`{broken` and `{}` missing `hosts` key, plus bad pair
    // direct_addrs) preserve last valid data, never overwrite disk, never leak private addresses,
    // and opening Manage while malformed must NOT resurrect previously removed peers (`alpha`).
    let lenses_path = PathBuf::from(std::env::var_os("BARO_LENSES_PATH").ok_or("lenses env")?);
    let hosts_path = default_hosts_registry_path();
    let valid_lenses = std::fs::read(&lenses_path)?;
    let valid_hosts = std::fs::read(&hosts_path)?;

    // Close Manage first so we also prove opening Manage on a malformed hosts.json keeps `alpha` gone
    // and that corrupt lenses.json raises an `Invalid lenses.json` banner that clears on clean restore.
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            gui.manager_mut().close();
            gui.state.lens_notice = None;
        });
    });
    std::fs::write(&lenses_path, "{broken")?;
    std::fs::write(&hosts_path, "{}")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            let before_lenses = gui.state.lenses.clone();
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.lenses, before_lenses);
            assert!(
                gui.state
                    .lens_notice
                    .as_deref()
                    .is_some_and(|n| n.starts_with("Invalid lenses.json")),
                "{:?}",
                gui.state.lens_notice
            );
            assert_eq!(gui.state.host_count(), 2);
            gui.open_manager_tab(ManageTab::Hosts, cx);
        });
    });
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        view.update(cx, |gui, _| {
            let labels: Vec<String> = gui
                .state
                .peer_summaries()
                .into_iter()
                .map(|p| p.label.as_str().to_owned())
                .collect();
            assert_eq!(labels, vec!["local", "beta"]);
            assert!(gui.manager().error.is_some());
        });
    });
    assert_eq!(std::fs::read(&lenses_path)?, b"{broken");
    assert_eq!(std::fs::read(&hosts_path)?, b"{}");

    // Sequence-shaped `[[]]` and crafted wrong-type `direct_addrs` strings in hosts.json must
    // preserve peers and never echo raw private addresses into GUI error banners.
    std::fs::write(&hosts_path, "[[]]")?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            gui.manager_mut().close();
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.host_count(), 2);
        });
    });
    assert_eq!(std::fs::read(&hosts_path)?, b"[[]]");
    verify_gui_redacted_host_parse_errors(view, vcx, &hosts_path)?;

    // Restoring identical valid `lenses.json` and `hosts.json` must clear BOTH invalid notices.
    std::fs::write(&lenses_path, &valid_lenses)?;
    std::fs::write(&hosts_path, &valid_hosts)?;
    vcx.update(|_, cx| {
        view.update(cx, |gui, cx| {
            assert!(gui.reload_external_preferences_now(cx));
            assert_eq!(gui.state.lens_notice, None);
            assert_eq!(gui.state.host_notice, None);
        });
    });

    verify_gui_manage_load_error_clears_on_repair(
        view,
        vcx,
        &lenses_path,
        &hosts_path,
        &valid_lenses,
        &valid_hosts,
    )?;

    // Probe failures never leak private unix paths.
    let probe = run_job(ManageJob::Probe {
        label: String::from("secret-node"),
        endpoints: vec![Endpoint::parse(
            "unix:///private/secret-gui-probe/barod.sock",
        )?],
    });
    let JobOutcome::Probe {
        result: Err(err), ..
    } = probe
    else {
        return Err(format!("expected Probe Err, got {probe:?}").into());
    };
    assert!(!err.contains("secret-gui-probe"), "leaked path: {err}");
    assert!(err.contains("unix"), "missing transport in error: {err}");
    Ok(())
}

fn build_initial_live_gui_state(
    alpha_uri: &str,
) -> Result<
    (
        barod::client::LiveSessionConfig,
        baro_core::hosts::HostRegistry,
        baro_gui::state::GuiState,
        barod::client::LivePeerPlan,
    ),
    Box<dyn std::error::Error>,
> {
    use baro_core::hosts::{Endpoint, HostEntry, HostRegistry};
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_gui::state::GuiState;
    use baro_gui::theme::{Density, GuiThemeMode};
    use barod::client::{
        LiveSessionConfig, default_hosts_registry_path, load_lenses, save_host_registry,
    };

    let mut initial_hosts = HostRegistry::default();
    initial_hosts.upsert(HostEntry {
        label: HostId::new("alpha")?,
        endpoints: vec![Endpoint::parse(alpha_uri)?],
        icon: None,
    });
    save_host_registry(&default_hosts_registry_path(), &initial_hosts)?;
    let session = LiveSessionConfig::new(Some(String::from("alpha")), Vec::new(), false, 1_000);
    let plan = session.build_initial_plan(&initial_hosts)?;
    let mut state = GuiState::with_peers(
        plan.initial_slots.clone(),
        plan.active_idx,
        GuiThemeMode::Dark,
        Density::Comfortable,
        None,
    )
    .with_plan_endpoints(&plan)
    .with_lenses(load_lenses()?);

    // Verify target + transport shown BEFORE connecting.
    assert_eq!(state.active_view().host_label, "alpha");
    assert_eq!(state.active_peer_transport(), Some("tcp"));
    assert_eq!(
        state
            .peer_summaries()
            .get(1)
            .and_then(|p| p.primary_transport),
        Some("tcp")
    );
    // Seed a local frame so we confirm local history survives active-peer removal.
    let local_snap = SimCollector::with_scenario(7, SimScenario::MlDataloader)
        .preseed_history(1)
        .remove(0);
    state.push_peer_snapshot(0, local_snap);
    Ok((session, initial_hosts, state, plan))
}

#[test]
#[ignore = "run by gui_live_external_reload_active_peer_removal_lens_fallback_and_conflicts"]
fn gui_live_external_reload_child() -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::sim::{SimCollector, SimScenario};
    use baro_gui::view::{BaroGuiView, TelemetrySource};
    use barod::client::MultiHostManager;
    use barod::server::{DaemonConfig, DaemonServer};
    use gpui::{TestAppContext, VisualTestContext, px, size};

    let alpha_srv = DaemonServer::spawn(
        SimCollector::with_scenario(19, SimScenario::AgentsMemory),
        DaemonConfig {
            tick_ms: 100,
            ..DaemonConfig::default()
        },
    )?;
    let (alpha_addr, alpha_listener) = alpha_srv.serve_tcp("127.0.0.1:0")?;
    let alpha_host_id = alpha_srv.host_id().clone();
    let beta_srv = DaemonServer::spawn(
        SimCollector::with_scenario(29, SimScenario::MlDataloader),
        DaemonConfig {
            tick_ms: 100,
            ..DaemonConfig::default()
        },
    )?;
    let (beta_addr, beta_listener) = beta_srv.serve_tcp("127.0.0.1:0")?;
    let beta_host_id = beta_srv.host_id().clone();

    let alpha_uri = format!("tcp://{alpha_addr}");
    let beta_uri = format!("tcp://{beta_addr}");
    let (session, initial_hosts, state, plan) = build_initial_live_gui_state(&alpha_uri)?;

    let manager = MultiHostManager::start_plan(&plan);
    let source = TelemetrySource::LiveMulti(manager);

    let mut cx = TestAppContext::single();
    let window = cx.open_window(size(px(1120.0), px(700.0)), |window, cx| {
        let mut gui = BaroGuiView::new(state, source, window, cx);
        gui.set_live_session(session, initial_hosts);
        gui
    });
    let view = window.root(&mut cx)?;
    let mut vcx = VisualTestContext::from_window(window.into(), &cx);
    vcx.refresh()?;
    vcx.run_until_parked();

    wait_for_peer_frames(&view, &mut vcx, "alpha")?;
    verify_gui_lens_live_reload_and_fallback(&view, &mut vcx)?;
    verify_gui_active_lens_rename(&view, &mut vcx)?;
    let mut tray_registry = baro_gui::tray::TrayMenuRegistry::new();
    let (reordered, tray_ids) = verify_gui_host_add_and_reorder(
        &view,
        &mut vcx,
        &mut tray_registry,
        &alpha_uri,
        &beta_uri,
        &alpha_host_id,
        &beta_host_id,
    )?;
    verify_gui_host_replace_and_active_removal(
        &view,
        &mut vcx,
        &mut tray_registry,
        &reordered,
        tray_ids,
        &beta_uri,
        &beta_host_id,
    )?;
    verify_gui_adhoc_origin_isolation()?;
    verify_gui_host_probe_preserves_external_lens_reload(&view, &mut vcx, &beta_uri)?;
    verify_gui_generation_ordered_async_reads(&view, &mut vcx)?;
    verify_gui_overlapping_poll_during_lens_rename(&view, &mut vcx)?;
    verify_gui_obsolete_probe_invalidated_on_host_change(&view, &mut vcx, &alpha_uri, &beta_uri)?;
    verify_gui_repeated_polls_during_probe_deliver_deferred_updates(&view, &mut vcx, &alpha_uri)?;
    verify_gui_post_probe_read_invalidates_after_unchanged_poll(
        &view, &mut vcx, &alpha_uri, &beta_uri,
    )?;
    verify_gui_valid_poll_then_malformed_poll_during_probe(&view, &mut vcx, &alpha_uri)?;
    verify_gui_conflicts_and_palette(&view, &mut vcx)?;
    verify_gui_malformed_files_and_redacted_probe(&view, &mut vcx)?;

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    drop(view);
    drop(vcx);

    alpha_srv.shutdown();
    beta_srv.shutdown();
    alpha_listener
        .join()
        .map_err(|_| "alpha listener thread panicked")?;
    beta_listener
        .join()
        .map_err(|_| "beta listener thread panicked")?;
    Ok(())
}
