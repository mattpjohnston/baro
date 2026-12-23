use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};

use baro_core::profiles::{LensBook, Metric, SortBy};
use baro_core::sim::{SimCollector, SimScenario};
use baro_core::types::{HealthState, Percent};

struct Client(PathBuf);

impl Client {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "baro-lens-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    // REASON(2026-12-18): This integration test exercises the real CLI with an isolated configuration.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .arg("lenses")
            .args(args)
            .output()
    }

    fn ok(&self, args: &[&str]) -> io::Result<String> {
        let out = self.run(args)?;
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).map_err(io::Error::other)
    }

    fn read(&self) -> io::Result<LensBook> {
        Ok(serde_json::from_str(&self.ok(&["list", "--json"])?)?)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn edits_survive_restart_and_hidden_profiles_never_win_auto() -> io::Result<()> {
    let cli = Client::new()?;
    let mut sim = SimCollector::with_scenario(9, SimScenario::GamingStutter);
    let snap = sim.preseed_history(1).remove(0);
    let book = cli.read()?;
    assert_eq!(book.evaluate(0, &snap).label, "Default");
    assert_eq!(book.evaluate(1, &snap).label, "Auto (Gaming)");
    cli.ok(&["create", "Fast", "--from", "Gaming"])?;
    cli.ok(&["move", "Fast", "1"])?;
    cli.ok(&["prefer", "local", "Fast"])?;
    assert_eq!(cli.read()?.evaluate(1, &snap).label, "Auto (Gaming)");
    cli.ok(&[
        "edit",
        "Fast",
        "--when",
        "frames",
        "--ribbon",
        "false",
        "--sort",
        "memory",
        "--metrics",
        "frame,memory",
    ])?;
    cli.ok(&["rename", "Fast", "Track day"])?;
    let book = cli.read()?;
    let view = book.evaluate(book.preferred("local"), &snap);
    assert_eq!(view.label, "Track day");
    assert_eq!(view.sort, SortBy::Memory);
    assert!(!view.ribbon && view.shows(Metric::Frame) && !view.shows(Metric::Gpu));
    assert_eq!(book.evaluate(1, &snap).label, "Auto (Track day)");
    cli.ok(&["hide", "Track day"])?;
    assert_eq!(cli.read()?.preferred("local"), 0);
    assert_eq!(cli.read()?.evaluate(1, &snap).label, "Auto (Gaming)");
    cli.ok(&["delete", "Gaming"])?;
    assert!(!cli.read()?.evaluate(1, &snap).shows(Metric::Frame));
    cli.ok(&["restore", "Gaming"])?;
    cli.ok(&["show", "Track day"])?;
    cli.ok(&["hide", "Auto"])?;
    let book = cli.read()?;
    assert_eq!(book.preferred("local"), 1);
    assert_eq!(book.evaluate(1, &snap).label, "Track day");
    cli.ok(&["delete", "Track day"])?;
    assert!(cli.read()?.config().hosts.is_empty());
    cli.ok(&["show", "Auto"])?;
    assert_eq!(cli.read()?.evaluate(1, &snap).label, "Auto (Gaming)");
    Ok(())
}

#[test]
fn per_process_filter_and_thresholds_apply_to_the_same_snapshot() -> io::Result<()> {
    let cli = Client::new()?;
    cli.ok(&[
        "create",
        "One",
        "--group",
        "process",
        "--filter",
        "uniqueproc",
        "--memory-warning",
        "41",
    ])?;
    cli.ok(&["prefer", "box", "One"])?;
    let book = cli.read()?;
    let mut snap = SimCollector::new(42).preseed_history(1).remove(0);
    snap.memory.pressure_pct = Percent::new(45.0);
    snap.processes.first_mut().expect("process").name = "UniqueProc".into();
    let view = book.evaluate(book.preferred("box"), &snap);
    let groups = view.groups(&snap);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups.first().expect("group").proc_count, 1);
    assert_eq!(view.subsystems.memory, HealthState::Pressured);
    assert_eq!(
        book.evaluate(0, &snap).subsystems.memory,
        HealthState::Healthy
    );
    Ok(())
}

#[test]
fn invalid_edits_and_malformed_files_are_never_overwritten() -> io::Result<()> {
    let cli = Client::new()?;
    cli.ok(&["hide", "Server"])?;
    let original = cli.ok(&["list", "--json"])?;
    for args in [
        &["delete", "Default"][..],
        &["hide", "Default"],
        &["create", "AUTO"],
        &["rename", "Gaming", "compute"],
        &["move", "Server", "0"],
        &["restore", "Server"],
        &["edit", "Server", "--metrics", "cpu,cpu"],
        &["edit", "Server", "--metrics", "missing"],
        &["edit", "Server", "--memory-warning", "82"],
        &["edit", "Server", "--cpu-psi-warning", "0"],
    ] {
        assert!(!cli.run(args)?.status.success(), "{args:?}");
        assert_eq!(cli.ok(&["list", "--json"])?, original);
    }
    let path = cli.0.join("lenses.json");
    fs::write(&path, "{broken").expect("write");
    assert!(!cli.run(&["create", "Test"])?.status.success());
    assert_eq!(fs::read_to_string(path).expect("read"), "{broken");
    Ok(())
}
