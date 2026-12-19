//! Lens and host management against real files, driven through the public editor workflow.
use std::path::PathBuf;

use baro_core::profiles::{SortBy, Trigger};
use baro_gui::manage::{LensField, ManageEditor, ManageJob, ManageTab, load_all, run_job};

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
