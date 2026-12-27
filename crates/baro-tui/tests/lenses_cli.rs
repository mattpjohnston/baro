use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};

use baro_core::history::HistoryStore;
use baro_core::lens::ExtraWorkloadColumn;
use baro_core::profiles::{Grouping, LensBook, Metric, SortBy, Trigger};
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
    fn run_raw(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
            .args(args)
            .output()
    }

    fn run(&self, args: &[&str]) -> io::Result<Output> {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push("lenses");
        full.extend_from_slice(args);
        self.run_raw(&full)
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

fn verify_auto_hysteresis_and_lost_sources(book: &LensBook) {
    let mut compute_snap = SimCollector::with_scenario(13, SimScenario::MlDataloader)
        .preseed_history(1)
        .remove(0);
    let mut lost_sources = compute_snap.clone();
    lost_sources.gpus.clear();
    lost_sources.frame = None;
    lost_sources.cpu.psi = None;
    lost_sources.memory.psi = None;
    lost_sources.storage.psi = None;
    for proc in &mut lost_sources.processes {
        proc.vram = baro_core::types::Bytes(0);
        proc.session_tag = None;
    }

    let mut history = HistoryStore::default_five_minutes();
    for step in 0..2_u64 {
        compute_snap.timestamp_ms = 1_000 + step * 1_000;
        history.push(compute_snap.clone());
    }
    assert_eq!(
        book.evaluate_live(1, &history).map(|v| v.label),
        Some(String::from("Auto (Default)"))
    );
    compute_snap.timestamp_ms = 3_000;
    history.push(compute_snap);
    assert_eq!(
        book.evaluate_live(1, &history).map(|v| v.label),
        Some(String::from("Auto (RenderFarm)"))
    );
    assert_eq!(book.evaluate(1, &lost_sources).label, "Auto (Default)");
    assert_eq!(
        book.evaluate(book.preferred("studio"), &lost_sources).label,
        "RenderFarm"
    );
    for step in 0..2_u64 {
        lost_sources.timestamp_ms = 4_000 + step * 1_000;
        history.push(lost_sources.clone());
    }
    assert_eq!(
        book.evaluate_live(1, &history).map(|v| v.label),
        Some(String::from("Auto (RenderFarm)"))
    );
    lost_sources.timestamp_ms = 6_000;
    history.push(lost_sources);
    assert_eq!(
        book.evaluate_live(1, &history).map(|v| v.label),
        Some(String::from("Auto (Default)"))
    );
}

#[test]
fn full_cli_lens_matrix_auto_transitions_lost_sources_and_history_explain() -> io::Result<()> {
    let cli = Client::new()?;
    cli.ok(&[
        "create",
        "Render",
        "--from",
        "Compute",
        "--metrics",
        "cpu,memory,gpu,storage,network,frame",
        "--ribbon",
        "false",
        "--column",
        "vram",
        "--group",
        "process",
        "--sort",
        "io",
        "--filter",
        "blender",
        "--memory-warning",
        "48",
        "--cpu-psi-warning",
        "22",
        "--when",
        "compute",
    ])?;
    cli.ok(&["move", "Render", "1"])?;
    cli.ok(&["prefer", "studio", "Render"])?;
    cli.ok(&["rename", "Render", "RenderFarm"])?;

    let book = cli.read()?;
    let rf = book
        .config()
        .profiles
        .first()
        .ok_or_else(|| io::Error::other("missing RenderFarm"))?;
    assert_eq!(rf.name, "RenderFarm");
    assert!(!rf.ribbon);
    assert_eq!(rf.column, ExtraWorkloadColumn::Vram);
    assert_eq!(rf.grouping, Grouping::Process);
    assert_eq!(rf.sort, SortBy::Io);
    assert_eq!(rf.filter, "blender");
    assert_eq!(rf.memory_warning, 48);
    assert_eq!(rf.cpu_psi_warning, 22);
    assert_eq!(rf.when, Trigger::Compute);
    assert_eq!(book.label(book.preferred("studio")), "RenderFarm");

    verify_auto_hysteresis_and_lost_sources(&book);

    let explain = cli.run_raw(&[
        "history",
        "--demo",
        "--demo-scenario",
        "ml",
        "--explain-auto",
        "--json",
    ])?;
    assert!(
        explain.status.success(),
        "history --explain-auto failed: {}",
        String::from_utf8_lossy(&explain.stderr)
    );
    assert!(
        String::from_utf8_lossy(&explain.stdout).contains("RenderFarm"),
        "expected RenderFarm in explain-auto output: {}",
        String::from_utf8_lossy(&explain.stdout)
    );

    cli.ok(&["hide", "RenderFarm"])?;
    assert_eq!(cli.read()?.preferred("studio"), 0);
    cli.ok(&["show", "RenderFarm"])?;
    assert_eq!(
        cli.read()?.label(cli.read()?.preferred("studio")),
        "RenderFarm"
    );
    cli.ok(&["delete", "RenderFarm"])?;
    assert_eq!(cli.read()?.preferred("studio"), 0);
    assert!(!cli.read()?.config().hosts.contains_key("studio"));
    Ok(())
}

#[test]
fn host_registry_cli_rejects_malformed_files_collisions_and_invalid_endpoints() -> io::Result<()> {
    let cli = Client::new()?;
    let hosts_path = cli.0.join("hosts.json");

    // Valid add + duplicate collision rejected without --replace + invalid endpoints rejected.
    assert!(
        cli.run_raw(&["hosts", "add", "alpha", "tcp://127.0.0.1:47621"])?
            .status
            .success()
    );
    let baseline = fs::read_to_string(&hosts_path)?;
    for invalid in [
        &["hosts", "add", "alpha", "tcp://127.0.0.1:47622"][..],
        &["hosts", "add", "beta", "http://127.0.0.1:47621"],
        &["hosts", "add", "beta", "tcp://127.0.0.1:0"],
        &["hosts", "add", "beta", "ssh://-oProxyCommand=evil"],
        &["hosts", "add", "   ", "tcp://127.0.0.1:47621"],
        &["hosts", "add", "bad\x1blabel", "tcp://127.0.0.1:47621"],
    ] {
        assert!(!cli.run_raw(invalid)?.status.success(), "{invalid:?}");
        assert_eq!(fs::read_to_string(&hosts_path)?, baseline);
    }

    // Malformed hosts.json (duplicate labels on disk or empty endpoints) is never overwritten.
    let dup_json = r#"{"hosts":[
        {"label":"alpha","endpoints":[{"Tcp":{"host":"127.0.0.1","port":47621}}],"icon":null},
        {"label":"alpha","endpoints":[{"Tcp":{"host":"127.0.0.1","port":47622}}],"icon":null}
    ]}"#;
    fs::write(&hosts_path, dup_json)?;
    assert!(
        !cli.run_raw(&["hosts", "add", "gamma", "tcp://127.0.0.1:47623"])?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&hosts_path)?, dup_json);

    let empty_eps = r#"{"hosts":[{"label":"alpha","endpoints":[],"icon":null}]}"#;
    fs::write(&hosts_path, empty_eps)?;
    assert!(!cli.run_raw(&["hosts", "list"])?.status.success());
    assert_eq!(fs::read_to_string(&hosts_path)?, empty_eps);

    // Malformed top-level registries (`{}`, misspelled `"host"`, or JSON arrays `[[]]` / `[]`) fail
    // and are never overwritten.
    for malformed in ["{}", r#"{"host":[]}"#, "[[]]", "[]"] {
        fs::write(&hosts_path, malformed)?;
        assert!(!cli.run_raw(&["hosts", "list"])?.status.success());
        assert!(
            !cli.run_raw(&["hosts", "add", "gamma", "tcp://127.0.0.1:47623"])?
                .status
                .success()
        );
        assert_eq!(fs::read_to_string(&hosts_path)?, malformed);
    }

    // Crafted wrong-type `direct_addrs` strings on disk must not echo raw private addresses in CLI stderr.
    for payload in [
        "192.0.2.10:badport",
        "192.0.2.10:badport must specify at least one endpoint",
        "192.0.2.10:badport icon cannot contain control characters",
    ] {
        let wrong_type = format!(
            r#"{{"hosts":[{{"label":"p","endpoints":[{{"Pair":{{"endpoint_id":"{}","direct_addrs":"{payload}"}}}}],"icon":null}}]}}"#,
            "a".repeat(64)
        );
        fs::write(&hosts_path, &wrong_type)?;
        let list_out = cli.run_raw(&["hosts", "list"])?;
        assert!(!list_out.status.success());
        let list_err = String::from_utf8_lossy(&list_out.stderr);
        assert!(
            !list_err.contains("192.0.2.10"),
            "leaked IP ({payload}): {list_err}"
        );
        assert!(
            !list_err.contains("badport"),
            "leaked raw val ({payload}): {list_err}"
        );
        assert_eq!(fs::read_to_string(&hosts_path)?, wrong_type);
    }

    // Restore valid registry BEFORE testing `hosts add` so the endpoint parser actually executes!
    fs::write(&hosts_path, &baseline)?;
    let bad_pair = format!("pair://{}?addr=10.99.88.77:badsecret", "a".repeat(64));
    let out = cli.run_raw(&["hosts", "add", "pairnode", &bad_pair])?;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid direct socket address"),
        "expected direct-address validation failure, got: {stderr}"
    );
    assert!(!stderr.contains("10.99.88.77"), "leaked addr: {stderr}");
    assert!(!stderr.contains("badsecret"), "leaked raw val: {stderr}");
    assert_eq!(fs::read_to_string(&hosts_path)?, baseline);
    Ok(())
}

#[test]
fn cli_prefer_matches_shared_origin_keys_for_local_uppercase_and_saved_hosts()
-> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{HostRegistry, PeerOrigin};
    use baro_core::types::HostId;

    let cli = Client::new()?;
    let empty_reg = HostRegistry::default();

    // 1. `local` when absent from hosts.json maps to PeerOrigin::Local ("local" in peer_hosts),
    //    whereas uppercase `LOCAL` maps to PeerOrigin::Registry("LOCAL") ("registry:LOCAL").
    //    Neither writes prefixed keys into legacy `hosts`.
    cli.ok(&["prefer", "local", "Server"])?;
    cli.ok(&["prefer", "LOCAL", "Gaming"])?;
    let book = cli.read()?;
    assert_eq!(
        book.config().peer_hosts.get("local").map(String::as_str),
        Some("Server")
    );
    assert_eq!(
        book.config()
            .peer_hosts
            .get("registry:LOCAL")
            .map(String::as_str),
        Some("Gaming")
    );
    assert!(book.config().hosts.is_empty());
    let upper_origin = PeerOrigin::Registry {
        key: HostId::new("LOCAL")?,
    };
    assert_eq!(
        book.label(book.preferred_for_origin(&PeerOrigin::Local, Some(&empty_reg))),
        "Server"
    );
    assert_eq!(
        book.label(book.preferred_for_origin(&upper_origin, Some(&empty_reg))),
        "Gaming"
    );
    assert_eq!(book.label(book.preferred("LOCAL")), "Gaming");
    cli.ok(&["prefer", "LOCAL", "Default"])?;
    let after_clear_upper = cli.read()?;
    assert!(
        !after_clear_upper
            .config()
            .peer_hosts
            .contains_key("registry:LOCAL")
    );
    assert_eq!(
        after_clear_upper
            .label(after_clear_upper.preferred_for_origin(&upper_origin, Some(&empty_reg))),
        "Default"
    );
    assert_eq!(
        after_clear_upper
            .label(after_clear_upper.preferred_for_origin(&PeerOrigin::Local, Some(&empty_reg))),
        "Server"
    );

    assert_cli_prefer_saved_lab_and_saved_local(&cli)?;
    assert_cli_prefer_explicit_local_flag_and_demo_host(&cli)
}

fn assert_cli_prefer_saved_lab_and_saved_local(
    cli: &Client,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::PeerOrigin;
    use baro_core::types::HostId;

    // 2. Saved host `lab` writes `peer_hosts["registry:lab"]` and clears legacy `hosts["lab"]`
    //    without colliding with a literal legacy `hosts["registry:lab"]` entry.
    assert!(
        cli.run_raw(&["hosts", "add", "lab", "tcp://127.0.0.1:47621"])?
            .status
            .success()
    );
    let lenses_path = cli.0.join("lenses.json");
    let mut cfg = cli.read()?.config().clone();
    cfg.hosts
        .insert(String::from("lab"), String::from("Gaming"));
    cfg.hosts
        .insert(String::from("registry:lab"), String::from("Development"));
    fs::write(&lenses_path, serde_json::to_string_pretty(&cfg)?)?;

    let reg = barod::client::load_host_registry(&cli.0.join("hosts.json"))?;
    let lab_origin = PeerOrigin::Registry {
        key: HostId::new("lab")?,
    };
    let legacy_book = cli.read()?;
    assert_eq!(
        legacy_book.label(legacy_book.preferred_for_origin(&lab_origin, Some(&reg))),
        "Gaming"
    );
    cli.ok(&["prefer", "lab", "Compute"])?;
    let updated = cli.read()?;
    assert_eq!(
        updated
            .config()
            .peer_hosts
            .get("registry:lab")
            .map(String::as_str),
        Some("Compute")
    );
    assert!(
        !updated.config().hosts.contains_key("lab"),
        "CLI prefer update must migrate away legacy bare key"
    );
    assert_eq!(
        updated
            .config()
            .hosts
            .get("registry:lab")
            .map(String::as_str),
        Some("Development"),
        "structured peer_hosts update must never overwrite literal legacy `registry:lab` in hosts"
    );
    assert_eq!(
        updated.label(updated.preferred_for_origin(&lab_origin, Some(&reg))),
        "Compute"
    );
    assert_eq!(updated.label(updated.preferred("lab")), "Compute");

    cli.ok(&["prefer", "lab", "Default"])?;
    let cleared = cli.read()?;
    assert!(!cleared.config().peer_hosts.contains_key("registry:lab"));
    assert!(!cleared.config().hosts.contains_key("lab"));
    assert_eq!(
        cleared.label(cleared.preferred_for_origin(&lab_origin, Some(&reg))),
        "Default"
    );

    // Clearing directly from a legacy bare `lab` entry removes it cleanly so Default sticks.
    let mut cfg = cleared.config().clone();
    cfg.hosts
        .insert(String::from("lab"), String::from("Gaming"));
    fs::write(&lenses_path, serde_json::to_string_pretty(&cfg)?)?;
    cli.ok(&["prefer", "lab", "Default"])?;
    let cleared_legacy = cli.read()?;
    assert!(!cleared_legacy.config().hosts.contains_key("lab"));
    assert_eq!(
        cleared_legacy.label(cleared_legacy.preferred_for_origin(&lab_origin, Some(&reg))),
        "Default"
    );
    Ok(())
}

fn assert_cli_prefer_explicit_local_flag_and_demo_host(
    cli: &Client,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::{HostRegistry, PeerOrigin};
    use baro_core::types::HostId;

    // 3. When hosts.json contains a literal saved `local`, `prefer local` targets `registry:local`
    //    while `prefer --local` explicitly addresses the physical local machine independently.
    assert!(
        cli.run_raw(&["hosts", "add", "local", "tcp://127.0.0.1:47622"])?
            .status
            .success()
    );
    cli.ok(&["prefer", "local", "Compute"])?;
    cli.ok(&["prefer", "--local", "Development"])?;
    let both = cli.read()?;
    assert_eq!(
        both.config().peer_hosts.get("local").map(String::as_str),
        Some("Development")
    );
    assert_eq!(
        both.config()
            .peer_hosts
            .get("registry:local")
            .map(String::as_str),
        Some("Compute")
    );
    cli.ok(&["prefer", "--local", "Default"])?;
    let cleared_local = cli.read()?;
    assert!(!cleared_local.config().peer_hosts.contains_key("local"));
    assert_eq!(
        cleared_local
            .config()
            .peer_hosts
            .get("registry:local")
            .map(String::as_str),
        Some("Compute")
    );
    cli.ok(&["prefer", "local", "Default"])?;
    let cleared_saved_local = cli.read()?;
    assert!(
        !cleared_saved_local
            .config()
            .peer_hosts
            .contains_key("registry:local")
    );
    assert_cli_prefer_saved_local_preserves_collision_alias_legacy_hosts(
        cli,
        &cleared_saved_local,
    )?;

    // Invalid combinations (`--local` + host, or missing lens name) fail closed.
    assert!(
        !cli.run(&["prefer", "--local", "lab", "Compute"])?
            .status
            .success()
    );
    assert!(!cli.run(&["prefer", "lab"])?.status.success());

    // 4. Multi-host demo target `mac-studio` writes `peer_hosts["registry:mac-studio"]`,
    //    matching GUI/TUI `--demo-multi-host -S mac-studio`.
    cli.ok(&["prefer", "mac-studio", "Compute"])?;
    let demo_book = cli.read()?;
    assert_eq!(
        demo_book
            .config()
            .peer_hosts
            .get("registry:mac-studio")
            .map(String::as_str),
        Some("Compute")
    );
    let mac_origin = PeerOrigin::Registry {
        key: HostId::new("mac-studio")?,
    };
    assert_eq!(
        demo_book
            .label(demo_book.preferred_for_origin(&mac_origin, Some(&HostRegistry::default()))),
        "Compute"
    );
    Ok(())
}

fn assert_cli_prefer_saved_local_preserves_collision_alias_legacy_hosts(
    cli: &Client,
    cleared_saved_local: &LensBook,
) -> Result<(), Box<dyn std::error::Error>> {
    use baro_core::hosts::PeerOrigin;
    use baro_core::types::HostId;

    // 3b. Static legacy ownership: saved `local` uses `peer_hosts["registry:local"]` exclusively
    //     and NEVER deletes `hosts["local-2"]` (which may belong to `--peer local-2=...`) or
    //     physical local's `hosts["local"]`.
    let lenses_path = cli.0.join("lenses.json");
    let hosts_path = cli.0.join("hosts.json");
    let reg_with_local = barod::client::load_host_registry(&hosts_path)?;
    let saved_local_origin = PeerOrigin::Registry {
        key: HostId::new("local")?,
    };
    let alias_local2_origin = PeerOrigin::CliAlias {
        label: HostId::new("local-2")?,
    };

    let mut cfg = cleared_saved_local.config().clone();
    cfg.peer_hosts
        .insert(String::from("registry:local"), String::from("Compute"));
    cfg.hosts
        .insert(String::from("local-2"), String::from("Gaming"));
    cfg.hosts
        .insert(String::from("local"), String::from("Development"));
    fs::write(&lenses_path, serde_json::to_string_pretty(&cfg)?)?;

    cli.ok(&["prefer", "local", "Default"])?;
    let after_clear = cli.read()?;
    assert!(
        !after_clear
            .config()
            .peer_hosts
            .contains_key("registry:local")
    );
    assert_eq!(
        after_clear
            .config()
            .hosts
            .get("local-2")
            .map(String::as_str),
        Some("Gaming"),
        "clearing saved `local` must NOT delete `--peer local-2=...`'s legacy hosts['local-2']"
    );
    assert_eq!(
        after_clear.config().hosts.get("local").map(String::as_str),
        Some("Development"),
        "clearing saved `local` must NOT delete physical local's legacy hosts['local']"
    );
    assert_eq!(
        after_clear
            .label(after_clear.preferred_for_origin(&saved_local_origin, Some(&reg_with_local))),
        "Default"
    );
    assert_eq!(
        after_clear
            .label(after_clear.preferred_for_origin(&alias_local2_origin, Some(&reg_with_local))),
        "Gaming"
    );
    assert_eq!(
        after_clear
            .label(after_clear.preferred_for_origin(&PeerOrigin::Local, Some(&reg_with_local))),
        "Development"
    );
    Ok(())
}
