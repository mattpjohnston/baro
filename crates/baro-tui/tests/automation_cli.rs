use std::fs;
use std::io::{self, Read as _};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use baro_core::sim::{SimCollector, SimScenario};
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
        let root = std::env::temp_dir().join(format!("ba44-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    // REASON(2026-12-28): Exercise the built command with isolated settings, socket and session env.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_RUNTIME_DIR", &self.0)
            .env("XDG_CONFIG_HOME", &self.0)
            .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .env("NO_COLOR", "1")
            .env_remove("BARO_WORKLOAD")
            .env_remove("TMUX_PANE")
            .env_remove("ZELLIJ_SESSION_NAME")
            .env_remove("ZELLIJ_PANE_ID")
            .env_remove("REX_BLOCK")
            .args(args)
            .output()
    }

    fn json(&self, args: &[&str]) -> TestResult<Value> {
        let out = self.run(args)?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    /// Runs a command expected to fail with `code`, returning its stdout JSON and stderr.
    fn failing_json(&self, args: &[&str], code: i32) -> TestResult<(Value, String)> {
        let out = self.run(args)?;
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        let stderr = String::from_utf8(out.stderr)?;
        assert!(stderr.starts_with("baro: "), "{args:?}: {stderr}");
        Ok((serde_json::from_slice(&out.stdout)?, stderr))
    }

    fn ndjson(&self, args: &[&str], code: i32) -> TestResult<Vec<Value>> {
        let out = self.run(args)?;
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?)
    }
}

fn s<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

#[test]
fn capabilities_describe_the_contract_in_json_and_text() -> TestResult {
    let cli = Cli::new("caps")?;
    let doc = cli.json(&["capabilities", "--json"])?;
    assert_eq!(s(&doc, "/schema"), Some("baro.capabilities.v1"));
    let schemas: Vec<&str> = doc
        .pointer("/schemas")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |a| {
            a.iter().filter_map(|x| s(x, "/name")).collect()
        });
    assert!(schemas.contains(&"baro.query.v1") && schemas.contains(&"baro.events.v1"));
    let out = cli.run(&["capabilities"])?;
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("Exit codes") && text.contains("never_broaden"));
    Ok(())
}

#[test]
fn demo_query_includes_standalone_workloads_in_every_scenario() -> TestResult {
    let cli = Cli::new("query")?;
    for (scenario, host, standalone) in [
        ("ml", "linux-ml", Some("tree:1010:train_eval.py")),
        ("agents", "mbp-m4", None),
        ("gaming", "win-gaming", Some("tree:18420:Cyberpunk2077.exe")),
    ] {
        let doc = cli.json(&["query", "--demo", "--demo-scenario", scenario, "--json"])?;
        assert_eq!(s(&doc, "/schema"), Some("baro.query.v1"));
        assert_eq!(s(&doc, "/status"), Some("ok"));
        assert_eq!(s(&doc, "/host"), Some(host));
        assert_eq!(s(&doc, "/source"), Some("demo"));
        assert_eq!(doc.pointer("/session"), Some(&Value::Null));
        let workloads = doc
            .pointer("/workloads")
            .and_then(Value::as_array)
            .expect("workloads");
        assert_ne!(workloads.len(), 0);
        if let Some(id) = standalone {
            let wl = workloads
                .iter()
                .find(|w| s(w, "/id") == Some(id))
                .expect("standalone workload listed");
            assert_eq!(s(wl, "/attribution/kind"), Some("unknown"));
            assert_eq!(s(wl, "/attribution/source"), Some("environment_unverified"));
            assert_eq!(wl.pointer("/session_tag"), Some(&Value::Null));
        }
    }
    let out = cli.run(&["query", "--demo", "--window", "10"])?;
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("Host linux-ml  11 samples"), "{text}");
    assert!(text.contains("Scope all workloads, standalone included"));
    assert!(text.contains("No session tag · env unverified"));
    Ok(())
}

#[test]
fn unresolved_sessions_exit_3_with_reasons_and_never_broaden() -> TestResult {
    let cli = Cli::new("unresolved")?;
    let (doc, stderr) =
        cli.failing_json(&["query", "--demo", "--session", "baro:nope", "--json"], 3)?;
    assert_eq!(s(&doc, "/status"), Some("unresolved"));
    assert_eq!(s(&doc, "/session/reason"), Some("no_matching_session"));
    assert_eq!(
        doc.pointer("/workloads")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(
        doc.pointer("/samples")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );
    assert!(stderr.contains("nothing was widened"), "{stderr}");
    assert!(s(&doc, "/session/explanation").is_some_and(|e| e.contains("Nothing was widened")));

    let (doc, _) = cli.failing_json(&["query", "--demo", "--session", "self", "--json"], 3)?;
    assert_eq!(s(&doc, "/session/reason"), Some("caller_not_on_host"));

    let resolved = cli.json(&[
        "query",
        "--demo",
        "--demo-scenario",
        "agents",
        "--session",
        "agents/web",
        "--json",
    ])?;
    assert_eq!(s(&resolved, "/session/status"), Some("resolved"));
    assert_eq!(s(&resolved, "/session/kind"), Some("declared"));
    assert_eq!(s(&resolved, "/session/confidence"), Some("low"));
    let tags: Vec<&str> = resolved
        .pointer("/workloads")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |a| {
            a.iter().filter_map(|w| s(w, "/session_tag")).collect()
        });
    assert_eq!(tags, vec!["agents/web"]);
    Ok(())
}

#[test]
fn invalid_arguments_malformed_hosts_and_policy_refusals_emit_error_documents() -> TestResult {
    let cli = Cli::new("errors")?;
    let (doc, _) = cli.failing_json(
        &["query", "--demo", "--from", "5", "--to", "1", "--json"],
        2,
    )?;
    assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"));
    assert_eq!(s(&doc, "/code"), Some("invalid_time_range"));
    assert_eq!(doc.pointer("/exit_code").and_then(Value::as_u64), Some(2));

    let (doc, _) = cli.failing_json(&["query", "--demo", "--window", "0", "--json"], 2)?;
    assert_eq!(s(&doc, "/code"), Some("invalid_time_range"));

    // Syntax errors when --json (or `events`) is used still emit baro.error.v1 on stdout.
    let (doc, _) = cli.failing_json(&["query", "--demo", "--window", "oops", "--json"], 2)?;
    assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"));
    assert_eq!(s(&doc, "/command"), Some("query"));
    assert_eq!(s(&doc, "/code"), Some("invalid_arguments"));
    assert_eq!(doc.pointer("/exit_code").and_then(Value::as_u64), Some(2));

    let (doc, _) = cli.failing_json(&["events", "--demo", "--max-events", "oops", "--json"], 2)?;
    assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"));
    assert_eq!(s(&doc, "/command"), Some("events"));
    assert_eq!(s(&doc, "/code"), Some("invalid_arguments"));
    assert_eq!(doc.pointer("/exit_code").and_then(Value::as_u64), Some(2));

    let (doc, _) = cli.failing_json(&["capabilities", "--unknown-flag", "--json"], 2)?;
    assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"));
    assert_eq!(s(&doc, "/command"), Some("capabilities"));
    assert_eq!(s(&doc, "/code"), Some("invalid_arguments"));

    // `--help` still prints help and exits 0.
    let help = cli.run(&["query", "--help"])?;
    assert!(help.status.success());

    // Malformed credential-bearing hosts must never echo credentials in JSON or stderr.
    let (doc, stderr) =
        cli.failing_json(&["query", "--host", "ssh:user:dummy@host", "--json"], 2)?;
    assert_eq!(s(&doc, "/code"), Some("unknown_host"));
    let json_text = doc.to_string();
    assert!(!json_text.contains("dummy") && !json_text.contains("ssh:user"));
    assert!(!stderr.contains("dummy") && !stderr.contains("ssh:user"));

    let out = cli.run(&["events", "--host", "ssh:user:dummy@host"])?;
    assert_eq!(out.status.code(), Some(2));
    let out_str = String::from_utf8(out.stdout)?;
    let err_str = String::from_utf8(out.stderr)?;
    assert!(!out_str.contains("dummy") && !err_str.contains("dummy"));

    fs::write(
        cli.0.join("hosts.json"),
        r#"{"hosts":[{"label":"lab","endpoints":[{"Tcp":{"host":"192.0.2.1","port":7878}}],"icon":null}],"inactive_hosts":["lab"]}"#,
    )?;
    let (doc, stderr) = cli.failing_json(&["query", "--host", "lab", "--json"], 4)?;
    assert_eq!(s(&doc, "/code"), Some("host_inactive"));
    assert!(stderr.contains("inactive"));
    let lines = cli.ndjson(&["events", "--host", "lab"], 4)?;
    assert_eq!(
        lines.first().and_then(|l| s(l, "/code")),
        Some("host_inactive")
    );

    let (doc, _) = cli.failing_json(&["query", "--host", "ghost", "--json"], 2)?;
    assert_eq!(s(&doc, "/code"), Some("unknown_host"));

    // No daemon runs in this isolated runtime dir; there is no silent local fallback.
    let (doc, _) = cli.failing_json(&["query", "--json"], 1)?;
    assert_eq!(s(&doc, "/code"), Some("transport_unavailable"));
    Ok(())
}

#[test]
fn missing_option_values_credential_hosts_and_pair_policy_errors() -> TestResult {
    let cli = Cli::new("errors-r2")?;

    // Missing option values before --json must NOT consume --json.
    for args in [
        &["query", "--demo", "--window", "--json"][..],
        &["query", "--host", "--json"][..],
    ] {
        let (doc, _) = cli.failing_json(args, 2)?;
        assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"), "{args:?}");
        assert_eq!(s(&doc, "/command"), Some("query"), "{args:?}");
        assert_eq!(s(&doc, "/code"), Some("invalid_arguments"), "{args:?}");
        assert_eq!(doc.pointer("/exit_code").and_then(Value::as_u64), Some(2));
    }

    // Malformed, flag-like, or credential-bearing hosts must never echo untrusted values.
    for (args, expected_code) in [
        (
            &["query", "--host", "--ssh:user:dummy@host", "--json"][..],
            "invalid_arguments",
        ),
        (
            &["query", "--host", "token=dummy", "--json"][..],
            "unknown_host",
        ),
    ] {
        let (doc, stderr) = cli.failing_json(args, 2)?;
        assert_eq!(s(&doc, "/code"), Some(expected_code), "{args:?}");
        let json_text = doc.to_string();
        assert!(
            !json_text.contains("dummy")
                && !json_text.contains("ssh:user")
                && !json_text.contains("token="),
            "leaked host value in JSON for {args:?}: {json_text}"
        );
        assert!(
            !stderr.contains("dummy") && !stderr.contains("ssh:user") && !stderr.contains("token="),
            "leaked host value in stderr for {args:?}: {stderr}"
        );
    }

    // Invalid/non-regular device policy file (/dev/null) with pair:// must fail closed as
    // permission_denied (exit 4), never transport_unavailable (exit 1).
    #[cfg(unix)]
    {
        let pair_uri = "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        for args in [
            &["query", "--host", pair_uri, "--json"][..],
            &["events", "--host", pair_uri][..],
        ] {
            // REASON(2026-12-28): Exercise the built CLI with an isolated invalid policy path.
            #[expect(clippy::disallowed_types)]
            let out = Command::new(env!("CARGO_BIN_EXE_baro"))
                .env("XDG_RUNTIME_DIR", &cli.0)
                .env("XDG_CONFIG_HOME", &cli.0)
                .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
                .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
                .env("BARO_DEVICE_POLICY_PATH", "/dev/null")
                .env("NO_COLOR", "1")
                .args(args)
                .output()?;
            assert_eq!(out.status.code(), Some(4), "{args:?}: {out:?}");
            let doc: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"));
            assert_eq!(s(&doc, "/code"), Some("permission_denied"));
            assert_eq!(doc.pointer("/exit_code").and_then(Value::as_u64), Some(4));
        }
    }
    Ok(())
}

#[test]
fn events_stream_ndjson_with_cursor_replay_transitions_and_prompt_timeout() -> TestResult {
    let cli = Cli::new("events")?;
    let lines = cli.ndjson(&["events", "--demo", "--max-events", "3"], 0)?;
    assert_eq!(lines.len(), 3);
    assert_eq!(lines.first().and_then(|l| s(l, "/kind")), Some("hello"));
    assert_eq!(lines.get(1).and_then(|l| s(l, "/kind")), Some("snapshot"));
    let seqs: Vec<u64> = lines
        .iter()
        .filter_map(|l| l.pointer("/seq").and_then(Value::as_u64))
        .collect();
    assert_eq!(seqs, vec![1, 2, 3]);

    let lines = cli.ndjson(
        &[
            "events",
            "--demo",
            "--demo-scenario",
            "agents",
            "--cursor",
            "v1:1:mbp-m4",
            "--max-events",
            "3",
        ],
        0,
    )?;
    assert_eq!(
        s(lines.first().expect("hello"), "/data/replay_cursor"),
        Some("v1:1:mbp-m4")
    );
    assert_eq!(lines.get(1).and_then(|l| s(l, "/kind")), Some("gap"));
    assert_eq!(
        lines.get(1).and_then(|l| s(l, "/data/cause")),
        Some("cursor_expired")
    );

    let lines = cli.ndjson(&["events", "--demo", "--session", "nope"], 3)?;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        s(lines.first().expect("hello"), "/data/session/status"),
        Some("unresolved")
    );

    let lines = cli.ndjson(&["events", "--demo", "--cursor", "bogus"], 2)?;
    assert_eq!(
        lines.first().and_then(|l| s(l, "/code")),
        Some("invalid_cursor")
    );
    let lines = cli.ndjson(
        &[
            "events",
            "--demo",
            "--cursor",
            "v1:1:linux-ml",
            "--demo-scenario",
            "gaming",
        ],
        2,
    )?;
    assert_eq!(
        lines.first().and_then(|l| s(l, "/code")),
        Some("cursor_host_mismatch")
    );
    let lines = cli.ndjson(&["events", "--demo", "--max-buffer", "0"], 2)?;
    assert_eq!(
        lines.first().and_then(|l| s(l, "/code")),
        Some("invalid_arguments")
    );

    // 10ms timeout exits promptly without waiting out the 250ms demo interval.
    Ok(())
}

#[test]
fn events_timeout_cancels_promptly_and_ml_cursor_preserves_transition() -> TestResult {
    let cli = Cli::new("events-timing")?;
    let ml_resume = cli.ndjson(
        &[
            "events",
            "--demo",
            "--demo-scenario",
            "ml",
            "--cursor",
            "v1:1765320077000:linux-ml",
            "--max-events",
            "4",
        ],
        0,
    )?;
    assert!(
        ml_resume.iter().any(|l| {
            s(l, "/kind") == Some("pressure_change")
                && l.pointer("/timestamp_ms").and_then(Value::as_u64) == Some(1_765_320_078_000)
        }),
        "expected pressure_change at 1765320078000 in {ml_resume:?}"
    );

    // REASON(2026-12-29): Black-box CLI test verifying --timeout-ms cancels without hanging.
    #[expect(clippy::disallowed_types)]
    let mut child = Command::new(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_RUNTIME_DIR", &cli.0)
        .env("XDG_CONFIG_HOME", &cli.0)
        .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
        .env("NO_COLOR", "1")
        .args(["events", "--demo", "--timeout-ms", "120"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let status = wait_with_deadline(&mut child, Duration::from_secs(5))?
        .ok_or("events --timeout-ms 120 child hung")?;
    assert_eq!(status.code(), Some(0));
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut stdout)?;
    }
    let lines: Vec<Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(lines.first().and_then(|l| s(l, "/kind")), Some("hello"));
    Ok(())
}

#[test]
fn live_daemon_query_and_events_over_tcp() -> TestResult {
    let cli = Cli::new("live")?;
    let mut sim = SimCollector::with_scenario(7, SimScenario::GamingStutter);
    let preseed = sim.preseed_history(30);
    let server = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 100,
            history_capacity: NonZeroUsize::MIN.saturating_add(127),
            preseed,
            ..DaemonConfig::default()
        },
    )
    .map_err(|err| io::Error::other(err.to_string()))?;
    let (addr, _handle) = server.serve_tcp("127.0.0.1:0")?;
    let uri = format!("tcp://{addr}");
    let doc = cli.json(&["query", "--host", &uri, "--window", "5", "--json"])?;
    assert_eq!(s(&doc, "/source"), Some("remote_daemon"));
    assert_eq!(s(&doc, "/host"), Some("win-gaming"));
    let lines = cli.ndjson(
        &[
            "events",
            "--host",
            &uri,
            "--max-events",
            "4",
            "--timeout-ms",
            "10000",
        ],
        0,
    )?;
    assert_eq!(lines.len(), 4);
    assert_eq!(
        s(lines.first().expect("hello"), "/data/source"),
        Some("remote_daemon")
    );
    assert!(
        lines
            .iter()
            .skip(1)
            .any(|l| s(l, "/kind") == Some("snapshot"))
    );
    server.shutdown();
    Ok(())
}

#[test]
fn existing_snapshot_and_history_json_stay_unversioned() -> TestResult {
    let cli = Cli::new("compat")?;
    let once = cli.json(&["--once", "--json", "--demo"])?;
    assert!(once.pointer("/schema").is_none());
    assert!(once.pointer("/processes").is_some());
    let history = cli.json(&["history", "--demo", "--json"])?;
    assert!(history.pointer("/schema").is_none());
    assert_eq!(s(&history, "/source"), Some("demo"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn non_socket_pair_helper_refuses_without_failover() -> TestResult {
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    let cli = Cli::new("pair-nonsock")?;
    let pair_host = "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let fallback_listener = TcpListener::bind("127.0.0.1:0")?;
    let fallback_addr = fallback_listener.local_addr()?;
    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let fallback_hits_srv = Arc::clone(&fallback_hits);
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_srv);
    let srv = thread::spawn(move || {
        let _ = fallback_listener.set_nonblocking(true);
        while !stop_flag.load(Ordering::Acquire) {
            if fallback_listener.accept().is_ok() {
                let _ = fallback_hits_srv.fetch_add(1, Ordering::AcqRel);
            }
            thread::sleep(Duration::from_millis(5));
        }
    });

    let hosts_json = format!(
        r#"{{"hosts":[{{"label":"pair-lab","endpoints":[{{"Pair":{{"endpoint_id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","relay_url":null,"host_id":null,"direct_addrs":[]}}}},{{"Tcp":{{"host":"127.0.0.1","port":{}}}}}],"icon":null}}],"inactive_hosts":[]}}"#,
        fallback_addr.port()
    );
    fs::write(cli.0.join("hosts.json"), hosts_json)?;

    for args in [
        vec!["query", "--host", pair_host, "--json"],
        vec!["events", "--host", pair_host],
        vec!["query", "--host", "pair-lab", "--json"],
    ] {
        // REASON(2026-12-29): Black-box CLI regression for BARO_PAIR_HELPER_SOCK=/dev/null.
        #[expect(clippy::disallowed_types)]
        let out = Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_RUNTIME_DIR", &cli.0)
            .env("XDG_CONFIG_HOME", &cli.0)
            .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
            .env("BARO_PAIR_HELPER_SOCK", "/dev/null")
            .env("NO_COLOR", "1")
            .args(&args)
            .output()?;
        assert_eq!(out.status.code(), Some(4), "{args:?}: {out:?}");
        let stdout = String::from_utf8(out.stdout)?;
        let doc: Value = serde_json::from_str(stdout.trim())?;
        assert_eq!(s(&doc, "/schema"), Some("baro.error.v1"));
        assert_eq!(s(&doc, "/code"), Some("permission_denied"));
        assert!(
            !stdout.contains("/dev/null"),
            "leaked socket path: {stdout}"
        );
    }
    stop_srv.store(true, Ordering::Release);
    let _ = srv.join();
    assert_eq!(
        fallback_hits.load(Ordering::Acquire),
        0,
        "non-socket pair helper refusal must not fail over to fallback TCP endpoint"
    );
    Ok(())
}

fn wait_with_deadline(
    child: &mut std::process::Child,
    limit: Duration,
) -> io::Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn fill_pipe_nonblocking(pipe_w: &mut io::PipeWriter) -> io::Result<()> {
    use std::io::Write as _;
    let chunk = [b'x'; 4_096];
    for _ in 0..4_096 {
        let mut fds = [rustix::event::PollFd::new(
            &*pipe_w,
            rustix::event::PollFlags::OUT,
        )];
        let ready = rustix::event::poll(
            &mut fds,
            Some(&rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        )
        .map_err(|err| io::Error::from_raw_os_error(err.raw_os_error()))?;
        if ready == 0
            || !fds
                .first()
                .is_some_and(|fd| fd.revents().contains(rustix::event::PollFlags::OUT))
        {
            break;
        }
        pipe_w.write_all(&chunk)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn unresolved_tiny_timeout_and_mid_line_broken_pipe_exit_nonzero() -> TestResult {
    let cli = Cli::new("unresolved-and-midpipe")?;
    let tiny = cli.run(&[
        "events",
        "--demo",
        "--session",
        "missing",
        "--timeout-ms",
        "1",
    ])?;
    assert_eq!(
        tiny.status.code(),
        Some(3),
        "unresolved session with --timeout-ms 1 must exit 3: {tiny:?}"
    );

    // Mid-line BrokenPipe (reader closes while oversized line is partially written) must exit 1.
    let long_session = "a".repeat(100_000);
    let (mut mid_r, mid_w) = io::pipe()?;
    // REASON(2026-12-29): Black-box CLI test proving mid-line BrokenPipe exits non-zero (1).
    #[expect(clippy::disallowed_types)]
    let mut mid_child = Command::new(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_RUNTIME_DIR", &cli.0)
        .env("XDG_CONFIG_HOME", &cli.0)
        .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
        .env("NO_COLOR", "1")
        .args([
            "events",
            "--demo",
            "--session",
            &long_session,
            "--timeout-ms",
            "5000",
        ])
        .stdout(Stdio::from(mid_w))
        .stderr(Stdio::piped())
        .spawn()?;
    let mut first = [0_u8; 1];
    mid_r.read_exact(&mut first)?;
    assert_eq!(first[0], b'{', "expected NDJSON hello record start");
    drop(mid_r);
    let mid_status = wait_with_deadline(&mut mid_child, Duration::from_secs(5))?
        .ok_or("mid-line broken pipe child hung")?;
    assert_eq!(
        mid_status.code(),
        Some(1),
        "mid-line broken pipe must exit 1, never 0"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn full_stdout_pipe_exits_nonzero_on_truncation_and_honors_error_timeout() -> TestResult {
    struct PipeErrorCase<'a> {
        args: &'a [&'a str],
        extra_env: Option<(&'a str, &'a str)>,
        expected_code: i32,
    }

    let cli = Cli::new("pipe-timeout")?;
    let pair_host = "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    // Paused OS stdout pipe with an oversized line (>64 KiB) must NOT exit 0 on timeout.
    let long_session = "a".repeat(100_000);
    let (reader, writer) = io::pipe()?;
    // REASON(2026-12-29): Black-box CLI test with paused pipe proving truncated write exits non-zero.
    #[expect(clippy::disallowed_types)]
    let mut child = Command::new(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_RUNTIME_DIR", &cli.0)
        .env("XDG_CONFIG_HOME", &cli.0)
        .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
        .env("NO_COLOR", "1")
        .args([
            "events",
            "--demo",
            "--session",
            &long_session,
            "--timeout-ms",
            "300",
        ])
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .spawn()?;
    let status = wait_with_deadline(&mut child, Duration::from_secs(5))?
        .ok_or("paused pipe child hung past --timeout-ms 300")?;
    drop(reader);
    assert_eq!(
        status.code(),
        Some(1),
        "paused pipe with truncated NDJSON line must exit 1, not 0"
    );

    let cases = [
        PipeErrorCase {
            args: &["events", "--host", "unknown-box", "--timeout-ms", "150"],
            extra_env: None,
            expected_code: 2,
        },
        PipeErrorCase {
            args: &["events", "--host", pair_host, "--timeout-ms", "150"],
            extra_env: Some(("BARO_DEVICE_POLICY_PATH", "/dev/null")),
            expected_code: 4,
        },
        PipeErrorCase {
            args: &["events", "--bogus-flag", "--timeout-ms", "150"],
            extra_env: None,
            expected_code: 2,
        },
    ];
    for case in cases {
        let (pipe_r, mut pipe_w) = io::pipe()?;
        fill_pipe_nonblocking(&mut pipe_w)?;
        // REASON(2026-12-29): Black-box CLI test verifying error output honors --timeout-ms on a full pipe.
        #[expect(clippy::disallowed_types)]
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_baro"));
        cmd.env("XDG_RUNTIME_DIR", &cli.0)
            .env("XDG_CONFIG_HOME", &cli.0)
            .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
            .env("NO_COLOR", "1")
            .args(case.args)
            .stdout(Stdio::from(pipe_w))
            .stderr(Stdio::piped());
        if let Some((k, v)) = case.extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;
        let status = wait_with_deadline(&mut child, Duration::from_secs(5))?
            .ok_or("full pipe error child hung past --timeout-ms 150")?;
        drop(pipe_r);
        assert_eq!(status.code(), Some(case.expected_code), "{:?}", case.args);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn closed_reader_before_first_record_exits_cleanly_even_above_pipe_buf() -> TestResult {
    let cli = Cli::new("closed-before-first")?;

    // Resolved session with >512-byte hello record written to an already-closed pipe must be
    // classified as CleanClose (exit 0, empty stderr), never mid-record BrokenPipe (exit 1).
    let (r1, w1) = io::pipe()?;
    drop(r1);
    // REASON(2026-12-29): Black-box CLI test proving closed reader at line boundary exits cleanly.
    #[expect(clippy::disallowed_types)]
    let mut c1 = Command::new(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_RUNTIME_DIR", &cli.0)
        .env("XDG_CONFIG_HOME", &cli.0)
        .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
        .env("NO_COLOR", "1")
        .args([
            "events",
            "--demo",
            "--demo-scenario",
            "agents",
            "--session",
            "agents/web",
            "--max-events",
            "1",
        ])
        .stdout(Stdio::from(w1))
        .stderr(Stdio::piped())
        .spawn()?;
    let s1 = wait_with_deadline(&mut c1, Duration::from_secs(5))?
        .ok_or("closed-reader resolved events child hung")?;
    let mut err1 = String::new();
    if let Some(mut se) = c1.stderr.take() {
        se.read_to_string(&mut err1)?;
    }
    assert_eq!(s1.code(), Some(0), "stderr: {err1}");
    assert!(err1.is_empty(), "expected empty stderr, got: {err1}");

    // Unresolved session with closed reader before byte 0 exits 3 (never 1 / mid-record).
    let (r2, w2) = io::pipe()?;
    drop(r2);
    // REASON(2026-12-29): Black-box CLI test proving unresolved session on closed pipe exits 3.
    #[expect(clippy::disallowed_types)]
    let mut c2 = Command::new(env!("CARGO_BIN_EXE_baro"))
        .env("XDG_RUNTIME_DIR", &cli.0)
        .env("XDG_CONFIG_HOME", &cli.0)
        .env("BARO_HOSTS_PATH", cli.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", cli.0.join("lenses.json"))
        .env("NO_COLOR", "1")
        .args([
            "events",
            "--demo",
            "--session",
            "missing",
            "--max-events",
            "1",
        ])
        .stdout(Stdio::from(w2))
        .stderr(Stdio::piped())
        .spawn()?;
    let s2 = wait_with_deadline(&mut c2, Duration::from_secs(5))?
        .ok_or("closed-reader unresolved events child hung")?;
    let mut err2 = String::new();
    if let Some(mut se) = c2.stderr.take() {
        se.read_to_string(&mut err2)?;
    }
    assert_eq!(s2.code(), Some(3), "stderr: {err2}");
    assert!(
        !err2.contains("mid-record"),
        "unexpected mid-record error: {err2}"
    );
    Ok(())
}
