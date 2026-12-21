use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};

use baro_core::sim::SimCollector;
use barod::server::{DaemonConfig, DaemonServer};
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Cli(PathBuf);

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Cli {
    fn new(tag: &str) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("bh-{}-{tag}", std::process::id()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    // REASON(2026-12-19): Exercise the built command with isolated local settings and socket.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_RUNTIME_DIR", &self.0)
            .env("XDG_CONFIG_HOME", &self.0)
            .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .env("NO_COLOR", "1")
            .args(args)
            .output()
    }

    fn success(&self, args: &[&str]) -> TestResult<String> {
        let out = self.run(args)?;
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{args:?}: {out:?}"
        );
        Ok(String::from_utf8(out.stdout)?)
    }

    fn json(&self, args: &[&str]) -> TestResult<Value> {
        Ok(serde_json::from_str(&self.success(args)?)?)
    }

    fn rejected(&self, args: &[&str], code: i32, reason: &str) -> TestResult {
        let out = self.run(args)?;
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        assert!(
            String::from_utf8(out.stderr)?.contains(reason),
            "{args:?} should explain {reason}"
        );
        Ok(())
    }
}

#[test]
fn demo_lists_actual_samples_and_exact_query_reproduces_peak() -> TestResult {
    let cli = Cli::new("demo")?;
    let listing = cli.json(&["history", "--demo", "--json"])?;
    assert_eq!(listing.get("source").expect("source"), "demo");
    assert_eq!(
        listing.get("host").and_then(Value::as_str),
        Some("linux-ml")
    );
    assert_eq!(
        listing.get("first_ms").and_then(Value::as_u64),
        Some(1_765_320_000_000)
    );
    assert_eq!(
        listing.get("last_ms").and_then(Value::as_u64),
        Some(1_765_320_119_000)
    );
    let samples = listing
        .get("samples")
        .and_then(Value::as_array)
        .expect("samples");
    assert_eq!(samples.len(), 120);
    for (i, sample) in samples.iter().enumerate() {
        assert_eq!(
            sample.get("timestamp_ms").and_then(Value::as_u64),
            Some(1_765_320_000_000 + i as u64 * 1000)
        );
    }
    let text = cli.success(&["history", "--demo"])?;
    assert!(text.contains("1765320000000 to 1765320119000 ms"));
    assert!(text.contains("1765320080000  Stalled"));

    let mut peak = cli.json(&["history", "--demo", "--peak", "--json"])?;
    assert_eq!(peak.get("source").expect("source"), "demo");
    assert_eq!(
        peak.get("before_ms").expect("before"),
        1_765_320_066_000_u64
    );
    assert_eq!(peak.get("after_ms").expect("after"), 1_765_320_080_000_u64);
    assert_eq!(
        peak.pointer("/workloads/0/id").expect("id"),
        "tree:1010:train_eval.py"
    );
    let period = peak
        .as_object_mut()
        .expect("object")
        .remove("baseline_period")
        .expect("period");
    assert_eq!(
        period.get("short_history").and_then(Value::as_bool),
        Some(false)
    );
    assert!(
        period
            .get("sample_count")
            .and_then(Value::as_u64)
            .is_some_and(|n| n >= 3)
    );
    let before = "1765320066000";
    let after = "1765320080000";
    let exact = cli.json(&[
        "history", "--demo", "--from", before, "--to", after, "--json",
    ])?;
    assert_eq!(peak, exact);
    assert_eq!(
        peak.get("before_health").and_then(Value::as_str),
        Some("Healthy")
    );
    assert_eq!(
        peak.get("after_health").and_then(Value::as_str),
        Some("Stalled")
    );
    assert_eq!(
        peak.pointer("/workloads/0/label").and_then(Value::as_str),
        Some("train_eval.py")
    );
    assert!(!peak.to_string().contains("cmdline"));
    let summary = cli.success(&["history", "--demo", "--peak"])?;
    assert!(summary.contains("Sample data"));
    assert!(summary.contains(&format!("{before} -> {after} ms")));
    assert!(summary.contains("Baseline period"));
    assert!(summary.contains("train_eval.py"));
    assert!(summary.contains("I/O +"));
    let gaming = cli.json(&[
        "history",
        "--demo",
        "--demo-scenario",
        "gaming",
        "--peak",
        "--json",
    ])?;
    assert_eq!(
        gaming.get("host").and_then(Value::as_str),
        Some("win-gaming")
    );
    Ok(())
}

#[test]
fn invalid_arguments_and_unavailable_samples_never_fall_back() -> TestResult {
    let cli = Cli::new("args")?;
    for args in [
        &["history", "--from", "1"][..],
        &["history", "--to", "2"],
        &["history", "--from", "2", "--to", "1"],
        &["history", "--from", "1", "--to", "1"],
        &["history", "--peak", "--from", "1", "--to", "2"],
        &["history", "--demo-scenario", "gaming"],
        &["history", "--demo", "--peer", "lab"],
        &["history", "--host", "lab", "--demo"],
        &["history", "--demo", "--host", "lab"],
        &["history", "--host", "lab", "--demo-scenario", "gaming"],
        &["-S", "lab", "history"],
    ] {
        cli.rejected(args, 2, "Usage:")?;
    }
    cli.rejected(
        &["history", "--from", "abc", "--to", "2"],
        2,
        "invalid value",
    )?;
    for (from, to, missing) in [
        ("0", "1765320080000", "0"),
        ("1765320077001", "1765320080000", "1765320077001"),
        ("1765320077000", "1765320120000", "1765320120000"),
    ] {
        cli.rejected(
            &["history", "--demo", "--json", "--from", from, "--to", to],
            1,
            &format!("No sample at {missing} ms"),
        )?;
        cli.rejected(
            &["history", "--demo", "--from", from, "--to", to],
            1,
            &format!("No sample at {missing} ms"),
        )?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn local_backfill_preserves_gaps_partial_samples_and_older_history() -> TestResult {
    let cli = Cli::new("live")?;
    cli.rejected(&["history", "--json"], 1, "local history")?;
    let mut sim = SimCollector::new(7);
    let mut preseed = sim.preseed_history(325);
    preseed.remove(1);
    preseed.first_mut().expect("first sample").processes.clear();
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 60_000,
            preseed,
            max_backfill_batch_bytes: 2048,
            ..DaemonConfig::default()
        },
    )?;
    let listener = server.serve_unix(&cli.0.join("baro/barod.sock"))?;
    let list = cli.json(&["history", "--json"])?;
    assert_eq!(list.get("sample_count").and_then(Value::as_u64), Some(324));
    assert_eq!(
        list.pointer("/samples/0/partial").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        list.pointer("/samples/1/timestamp_ms")
            .and_then(Value::as_u64),
        Some(1_765_320_002_000)
    );
    cli.rejected(
        &[
            "history",
            "--from",
            "1765320001000",
            "--to",
            "1765320002000",
        ],
        1,
        "No sample",
    )?;
    let exact = cli.json(&[
        "history",
        "--from",
        "1765320000000",
        "--to",
        "1765320002000",
        "--json",
    ])?;
    assert_eq!(exact.get("partial").and_then(Value::as_bool), Some(true));
    assert!(
        exact
            .get("workloads")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    assert!(
        cli.success(&[
            "history",
            "--from",
            "1765320000000",
            "--to",
            "1765320002000"
        ])?
        .contains("Partial")
    );
    assert!(
        cli.success(&["history", "--peak"])?
            .contains("train_eval.py")
    );
    server.shutdown();
    listener.join().expect("local listener");
    Ok(())
}

#[test]
fn host_registry_tcp_loopback_queries_remote_and_preserves_exact_pairs() -> TestResult {
    let cli = Cli::new("remote")?;
    let mut sim = SimCollector::new(7);
    let mut preseed = sim.preseed_history(120);
    preseed.remove(1);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 60_000,
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let uri = format!("tcp://{addr}");
    cli.success(&["hosts", "add", "lab", &uri])?;
    let hosts_path = cli.0.join("hosts.json");
    let hosts_before = fs::read_to_string(&hosts_path)?;

    let listed = cli.json(&["history", "--host", "lab", "--json"])?;
    assert_eq!(listed.get("host").and_then(Value::as_str), Some("linux-ml"));
    assert_eq!(
        listed.get("sample_count").and_then(Value::as_u64),
        Some(119)
    );
    assert_eq!(
        listed
            .pointer("/samples/1/timestamp_ms")
            .and_then(Value::as_u64),
        Some(1_765_320_002_000)
    );
    assert_eq!(cli.json(&["history", "--host", &uri, "--json"])?, listed);
    let text = cli.success(&["history", "--host", "lab"])?;
    assert!(text.contains("Host linux-ml"), "{text}");
    assert!(text.contains("119 samples"), "{text}");

    let mut peak = cli.json(&["history", "--host", "lab", "--peak", "--json"])?;
    peak.as_object_mut()
        .expect("object")
        .remove("baseline_period")
        .expect("period");
    let before = peak
        .get("before_ms")
        .and_then(Value::as_u64)
        .expect("before")
        .to_string();
    let after = peak
        .get("after_ms")
        .and_then(Value::as_u64)
        .expect("after")
        .to_string();
    let exact = cli.json(&[
        "history", "--host", "lab", "--from", &before, "--to", &after, "--json",
    ])?;
    assert_eq!(peak, exact);
    assert_eq!(
        peak.get("before_health").and_then(Value::as_str),
        Some("Healthy")
    );
    assert_eq!(
        peak.get("after_health").and_then(Value::as_str),
        Some("Stalled")
    );
    assert_eq!(
        peak.pointer("/workloads/0/label").and_then(Value::as_str),
        Some("train_eval.py")
    );
    cli.rejected(
        &[
            "history",
            "--host",
            "lab",
            "--from",
            "1765320001000",
            "--to",
            "1765320002000",
            "--json",
        ],
        1,
        "No sample at 1765320001000 ms",
    )?;
    assert_eq!(fs::read_to_string(&hosts_path)?, hosts_before);
    assert!(!cli.0.join("lenses.json").exists());

    server.shutdown();
    listener.join().expect("tcp listener");
    Ok(())
}

#[test]
fn host_queries_fail_closed_without_local_fallback() -> TestResult {
    let cli = Cli::new("remote-fail")?;
    #[cfg(unix)]
    let local = {
        let mut sim = SimCollector::new(9);
        let mut preseed = sim.preseed_history(2);
        for snap in &mut preseed {
            snap.host.id = baro_core::types::HostId::localhost();
        }
        let server = DaemonServer::spawn(
            sim,
            DaemonConfig {
                tick_ms: 60_000,
                preseed,
                ..DaemonConfig::default()
            },
        )?;
        let listener = server.serve_unix(&cli.0.join("baro/barod.sock"))?;
        (server, listener)
    };

    cli.rejected(&["history", "--host", "lab", "--json"], 1, "unknown host")?;

    let mut sim = SimCollector::new(7);
    let preseed = sim.preseed_history(2);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 60_000,
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    cli.success(&["hosts", "add", "lab", &format!("tcp://{addr}")])?;
    server.shutdown();
    listener.join().expect("tcp listener");
    cli.rejected(
        &["history", "--host", "lab", "--json"],
        1,
        "Cannot read history for host lab",
    )?;

    let hosts_path = cli.0.join("hosts.json");
    fs::write(&hosts_path, "{broken")?;
    cli.rejected(
        &["history", "--host", "lab", "--json"],
        1,
        "Repair this file",
    )?;
    cli.rejected(
        &["history", "--host", &format!("tcp://{addr}"), "--json"],
        1,
        "Repair this file",
    )?;
    assert_eq!(fs::read_to_string(&hosts_path)?, "{broken");

    #[cfg(unix)]
    {
        local.0.shutdown();
        local.1.join().expect("local listener");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_mixed_hosts_and_incomplete_peak_history() -> TestResult {
    let cli = Cli::new("peer")?;
    let mut frames = SimCollector::new(7).preseed_history(81);
    let peak = frames.pop().expect("peak");
    let healthy = frames.remove(0);
    let mut other = healthy.clone();
    other.host.id = baro_core::types::HostId::localhost();
    for (preseed, message) in [
        (vec![healthy.clone()], "No pressure spike"),
        (vec![peak.clone()], "No clear baseline"),
        (vec![other, healthy, peak], "different hosts"),
    ] {
        let server = DaemonServer::spawn(
            SimCollector::new(7),
            DaemonConfig {
                tick_ms: 60_000,
                preseed,
                ..DaemonConfig::default()
            },
        )?;
        let listener = server.serve_unix(&cli.0.join("baro/barod.sock"))?;
        cli.rejected(&["history", "--peak", "--json"], 1, message)?;
        server.shutdown();
        listener.join().expect("local listener");
    }
    Ok(())
}

#[test]
fn history_explains_auto_against_the_current_lens_book() -> TestResult {
    let cli = Cli::new("why")?;
    let args = ["history", "--demo", "--explain-auto", "--json"];
    let listed = cli.json(&args)?;
    let reason = listed
        .pointer("/samples/0/auto_reason")
        .and_then(Value::as_str)
        .ok_or("missing Auto reason")?;
    assert!(reason.starts_with("Compute"), "{reason}");
    cli.success(&["lenses", "hide", "Compute"])?;
    let next = cli.success(&["history", "--demo", "--explain-auto"])?;
    assert!(!next.contains("Compute ·"));
    assert!(next.contains("Default · No visible rule matched"));
    Ok(())
}

#[test]
fn snapshot_separates_capacity_score_and_observed_wait() -> TestResult {
    let cli = Cli::new("memory")?;
    let text = cli.success(&["--demo", "--once"])?;
    assert!(text.contains("Memory 66% used  22.0G available"), "{text}");
    assert!(text.contains("Pressure score 8/100"), "{text}");
    assert!(
        text.contains("Memory wait (10s) 0.0% some 0.0% full"),
        "{text}"
    );
    assert!(text.contains("CPU+GPU 284W"), "{text}");
    let json = cli.json(&["--demo", "--once", "--json"])?;
    assert_eq!(
        json.pointer("/memory/used_pct").and_then(Value::as_f64),
        Some(65.625)
    );
    assert_eq!(
        json.pointer("/memory/pressure_pct").and_then(Value::as_f64),
        Some(8.0)
    );
    Ok(())
}

#[test]
fn first_run_preserves_stdout_for_scripts_and_names_recovery_steps() -> TestResult {
    let cli = Cli::new("first-run")?;
    assert_eq!(
        cli.success(&["--version"])?.trim(),
        concat!("baro ", env!("CARGO_PKG_VERSION"))
    );
    assert!(cli.success(&["--help"])?.contains("baro --demo"));
    for args in [&[][..], &["--demo"], &["--demo-multi-host"]] {
        cli.rejected(args, 2, "--once")?;
    }
    cli.rejected(&["--json"], 2, "--once")?;
    cli.rejected(&["--demo", "-S", "lab", "--once"], 2, "--demo")?;
    let demo = cli.json(&["--demo", "--once", "--json"])?;
    assert_eq!(demo, cli.json(&["--demo-multi-host", "--once", "--json"])?);
    for host in ["mbp-m4", "win-gaming", "linux-ml"] {
        let selected = cli.json(&["--demo-multi-host", "--once", "--json", "-S", host])?;
        assert_eq!(
            selected.pointer("/host/id").and_then(Value::as_str),
            Some(host)
        );
    }
    let args = ["--demo-multi-host", "--once", "--json", "-S", "mac-studio"];
    assert_eq!(
        cli.json(&args)?.pointer("/host/id").and_then(Value::as_str),
        Some("mac-studio")
    );
    cli.rejected(
        &["--demo-multi-host", "--once", "--json", "-S", "missing"],
        1,
        "unknown demo host",
    )?;
    for (file, command) in [("hosts.json", "hosts"), ("lenses.json", "lenses")] {
        let path = cli.0.join(file);
        fs::write(&path, "{broken")?;
        cli.rejected(&[command, "list"], 1, "Repair this file")?;
        assert_eq!(fs::read_to_string(path)?, "{broken");
    }
    Ok(())
}
