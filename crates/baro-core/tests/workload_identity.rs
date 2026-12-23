use std::sync::Arc;

use baro_core::types::{Bytes, NonNegF32, Pid, ProcessSample};
use baro_core::workloads::{WorkloadGroup, group_workloads};

fn process(
    pid: u32,
    parent: u32,
    name: &str,
    cwd: Option<&str>,
    tag: Option<&str>,
) -> ProcessSample {
    ProcessSample {
        pid: Pid::new(pid).unwrap_or(Pid::ONE),
        ppid: parent,
        name: Arc::from(name),
        cmdline: Arc::from(format!("{name} --private-token=redacted")),
        cwd: cwd.map(Arc::from),
        session_tag: tag.map(Arc::from),
        cpu_pct: NonNegF32::new(20.0),
        rss: Bytes(0),
        vram: Bytes(0),
        io_bytes_per_sec: 0,
    }
}

#[test]
fn readable_agent_context_uses_known_applications_and_observed_directory() {
    let mut samples = [
        process(
            11,
            1,
            "codex",
            Some("/home/matt/repos/baro/crates/baro-core"),
            Some("rex:block:opaque-id"),
        ),
        process(12, 11, "cargo", Some("/home/matt/repos/baro/target"), None),
        process(13, 1, "antigravity", Some("/home/matt/work/latis"), None),
        process(
            14,
            1,
            "antigravity",
            Some("/home/matt/repos/mattpjohnston"),
            None,
        ),
        process(
            15,
            1,
            "CLAUDE.EXE",
            Some(r"C:\Users\matt\repos\météo"),
            None,
        ),
    ];
    let groups = group_workloads(&samples);
    let agent = groups
        .iter()
        .find(|g| g.label == "codex")
        .expect("Codex group");
    assert_eq!(agent.display_name(), "Codex · Baro");
    assert_eq!(agent.directory, "/home/matt/repos/baro/crates/baro-core");
    assert_eq!(agent.id, "session:rex:block:opaque-id");
    assert!(agent.matches_query("codex · BARO"));
    assert!(agent.matches_query("cargo"));
    assert!(agent.matches_query("block:opaque-id"));
    assert!(!agent.matches_query("Private-token"));
    let names: Vec<String> = groups.iter().map(WorkloadGroup::display_name).collect();
    assert!(names.contains(&"Antigravity · Latis".into()));
    assert!(names.contains(&"Antigravity · Mattpjohnston".into()));
    assert!(names.contains(&"Claude Code · Météo".into()));

    samples[1].cpu_pct = NonNegF32::new(960.0);
    samples.reverse();
    let next = group_workloads(&samples);
    let next_agent = next.iter().find(|g| g.id == agent.id).expect("same agent");
    assert_eq!(next_agent.display_name(), "Codex · Baro");
    assert_eq!(next_agent.proc_count, 2);
}

#[test]
fn explicit_workload_names_are_trusted_and_unlabelled_processes_are_left_as_found() {
    let samples = [
        process(
            20,
            1,
            "qemu-system-x86",
            Some("/"),
            Some("baro:Windows verification"),
        ),
        process(21, 1, "qemu-system-x86", Some("/"), None),
        process(
            22,
            1,
            "unknown-app",
            Some("/var/lib/private/cache"),
            Some("rex:block:unknown"),
        ),
        process(23, 1, "custom-agent", None, Some("baro:Nightly\ncheck")),
        process(24, 1, "codex", Some("/home/projects"), None),
    ];
    let groups = group_workloads(&samples);
    let names: Vec<String> = groups.iter().map(WorkloadGroup::display_name).collect();
    assert!(names.contains(&"QEMU · Windows verification".into()));
    assert!(names.contains(&"QEMU".into()));
    assert!(names.contains(&"unknown-app".into()));
    assert!(names.contains(&"custom-agent · Nightly check".into()));
    assert!(names.contains(&"Codex".into()));
    let unknown = groups
        .iter()
        .find(|g| g.label == "unknown-app")
        .expect("unknown");
    assert_eq!(unknown.project_name(), None);
    assert_eq!(unknown.directory, "/var/lib/private/cache");
    assert_eq!(unknown.id, "session:rex:block:unknown");
}
