//! Black-box `baro diagnose` tests: documented exit codes, validated JSON, redaction and the
//! inactive-host no-dial guarantee against isolated config dirs and a real in-process daemon.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use baro_core::diagnostics::{ConnectionState, DiagnosticsReport, DiagnosticsVerdict};
#[cfg(unix)]
use baro_core::sim::SimCollector;
#[cfg(unix)]
use barod::server::{DaemonConfig, DaemonServer};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn create(name: &str) -> io::Result<Self> {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "bd-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config/baro"))?;
        Ok(Self { root })
    }

    // REASON(2026-12-28): Black-box CLI test runs the built `baro` binary inside an isolated config root.
    #[expect(clippy::disallowed_types)]
    fn baro(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .args(args)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("HOME", &self.root)
            .env("BARO_HOSTS_PATH", self.root.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.root.join("lenses.json"))
            .env(
                "BARO_DEVICE_POLICY_PATH",
                self.root.join("device-policy.jsonc"),
            )
            .output()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn report(out: &Output) -> Result<DiagnosticsReport, Box<dyn std::error::Error>> {
    let report: DiagnosticsReport = serde_json::from_slice(&out.stdout)?;
    report.validate()?;
    Ok(report)
}

#[test]
fn demo_scenarios_exit_with_documented_codes() -> TestResult {
    let sb = Sandbox::create("demo")?;
    for (scenario, code) in [
        ("healthy", 0),
        ("degraded", 3),
        ("stale", 3),
        ("legacy", 3),
        ("disconnected", 1),
        ("denied", 1),
        ("revoked", 1),
    ] {
        let out = sb.baro(&["diagnose", "--demo", "--demo-scenario", scenario, "--json"])?;
        assert_eq!(out.status.code(), Some(code), "{scenario}: {out:?}");
        let parsed = report(&out)?;
        assert!(parsed.read_only);
    }
    let text = sb.baro(&["diagnose", "mbp-m4", "--demo"])?;
    assert_eq!(text.status.code(), Some(3));
    let stdout = String::from_utf8(text.stdout)?;
    assert!(stdout.contains("Missing permissions"), "{stdout}");
    assert!(stdout.contains("Grant sensor read access"), "{stdout}");
    assert!(String::from_utf8(text.stderr)?.contains("diagnostics degraded"));
    Ok(())
}

#[test]
fn usage_errors_exit_two() -> TestResult {
    let sb = Sandbox::create("usage")?;
    let zero = sb.baro(&["diagnose", "--max-logs", "0"])?;
    assert_eq!(zero.status.code(), Some(2));
    let unknown = sb.baro(&["diagnose", "nope"])?;
    assert_eq!(unknown.status.code(), Some(2), "{unknown:?}");
    let conflict = sb.baro(&["diagnose", "--socket", "/x", "--tcp", "127.0.0.1:1"])?;
    assert_eq!(conflict.status.code(), Some(2));
    let scenario_without_demo = sb.baro(&["diagnose", "--demo-scenario", "stale"])?;
    assert_eq!(scenario_without_demo.status.code(), Some(2));
    Ok(())
}

#[test]
fn unreachable_socket_exits_one_without_echoing_the_path() -> TestResult {
    let sb = Sandbox::create("down")?;
    let sock = sb.root.join("private-absent.sock");
    let out = sb.baro(&["diagnose", "--socket", &sock.to_string_lossy(), "--json"])?;
    assert_eq!(out.status.code(), Some(1));
    let parsed = report(&out)?;
    assert_eq!(parsed.verdict, DiagnosticsVerdict::Unreachable);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-absent"));
    Ok(())
}

#[test]
fn inactive_restored_hosts_are_not_dialed() -> TestResult {
    let sb = Sandbox::create("inactive")?;
    // Unroutable TEST-NET address: dialing would stall until the RPC timeout.
    fs::write(
        sb.root.join("hosts.json"),
        r#"{"hosts":[{"label":"lab","endpoints":[{"Tcp":{"host":"192.0.2.1","port":47621}}],"icon":null}],"inactive_hosts":["lab"]}"#,
    )?;
    let started = Instant::now();
    let out = sb.baro(&["diagnose", "lab", "--json"])?;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "inactive host was dialed"
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let parsed = report(&out)?;
    assert_eq!(parsed.client.connection, ConnectionState::InactiveHost);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("192.0.2.1"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn live_local_daemon_is_healthy_over_its_socket() -> TestResult {
    let sb = Sandbox::create("live")?;
    let mut sim = SimCollector::new(7);
    let preseed = sim.preseed_history(10);
    let srv = DaemonServer::spawn(
        sim,
        DaemonConfig {
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let sock = sb.root.join("d.sock");
    let _h = srv.serve_unix(&sock)?;
    let out = sb.baro(&["diagnose", "--socket", &sock.to_string_lossy(), "--json"])?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let parsed = report(&out)?;
    assert_eq!(parsed.verdict, DiagnosticsVerdict::Healthy);
    let daemon = parsed.daemon.ok_or("daemon facts")?;
    assert_eq!(daemon.instance_id, srv.instance_id());
    Ok(())
}

#[test]
fn json_usage_errors_are_structured_and_redact_private_uris() -> TestResult {
    let sb = Sandbox::create("json-usage")?;
    for args in [
        &["diagnose", "--max-logs", "0", "--json"][..],
        &["diagnose", "--max-logs", "bad", "--json"][..],
        &["diagnose", "--unknown-flag", "--json"][..],
        &["diagnose", "--demo", "--demo-scenario", "nope", "--json"][..],
        &["diagnose", "nope", "--json"][..],
        &["diagnose", "--tcp", "unix:///example/absent.sock", "--json"][..],
    ] {
        let out = sb.baro(args)?;
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        let val: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(
            val.get("schema").and_then(serde_json::Value::as_str),
            Some("baro.diagnostics.error.v1"),
            "{args:?}"
        );
        assert_eq!(
            val.get("exit_code").and_then(serde_json::Value::as_u64),
            Some(2),
            "{args:?}"
        );
        assert_eq!(
            val.get("read_only").and_then(serde_json::Value::as_bool),
            Some(true),
            "{args:?}"
        );
    }

    // Repro: --demo ssh://example.invalid --json never echoes the private URI on stdout or stderr.
    let uri_out = sb.baro(&["diagnose", "--demo", "ssh://example.invalid", "--json"])?;
    assert_eq!(uri_out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&uri_out.stdout);
    let stderr = String::from_utf8_lossy(&uri_out.stderr);
    assert!(
        !stdout.contains("example.invalid") && !stdout.contains("ssh://"),
        "{stdout}"
    );
    assert!(
        !stderr.contains("example.invalid") && !stderr.contains("ssh://"),
        "{stderr}"
    );
    let val: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(
        val.get("schema").and_then(serde_json::Value::as_str),
        Some("baro.diagnostics.error.v1")
    );

    // Repro: --demo --json --max-logs 1 honors the requested cap in both healthy and degraded modes.
    for args in [
        &["diagnose", "--demo", "--json", "--max-logs", "1"][..],
        &["diagnose", "mbp-m4", "--demo", "--json", "--max-logs", "1"][..],
    ] {
        let out = sb.baro(args)?;
        let parsed = report(&out)?;
        assert_eq!(parsed.logs.len(), 1, "{args:?}");
        assert!(parsed.logs_omitted >= 2, "{args:?}");
    }
    Ok(())
}

#[test]
fn inactive_saved_host_named_local_is_not_dialed_as_local_daemon() -> TestResult {
    let sb = Sandbox::create("inactive-local")?;
    fs::write(
        sb.root.join("hosts.json"),
        r#"{"hosts":[{"label":"Local","endpoints":[{"Tcp":{"host":"192.0.2.1","port":47621}}],"icon":null}],"inactive_hosts":["Local"]}"#,
    )?;
    let out = sb.baro(&["diagnose", "Local", "--json"])?;
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let parsed = report(&out)?;
    assert_eq!(parsed.client.connection, ConnectionState::InactiveHost);
    assert!(parsed.daemon.is_none());
    Ok(())
}

#[cfg(unix)]
type FakePairHelper = (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::thread::JoinHandle<()>,
);

#[cfg(unix)]
fn spawn_fake_pair_helper(
    helper_sock: &std::path::Path,
    status_resp: String,
) -> Result<FakePairHelper, Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    let listener = UnixListener::bind(helper_sock)?;
    listener.set_nonblocking(true)?;
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let methods_srv = Arc::clone(&methods);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let Ok(cloned) = stream.try_clone() else {
                continue;
            };
            let mut reader = BufReader::new(cloned);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok()
                && let Ok(req) = serde_json::from_str::<serde_json::Value>(&line)
            {
                let method = req
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Ok(mut guard) = methods_srv.lock() {
                    guard.push(method.clone());
                }
                let resp = if method == "status" {
                    status_resp.as_str()
                } else {
                    r#"{"ok":false,"status":500,"error":"unexpected mutating rpc"}"#
                };
                let _ = writeln!(stream, "{resp}");
                let _ = stream.flush();
            }
        }
    });
    Ok((stop, methods, handle))
}

#[cfg(unix)]
#[test]
fn readonly_pair_diagnostics_never_restarts_stale_pairing_helper() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let sb = Sandbox::create("pr")?;
    let state_dir = sb.root.join("pair-state");
    fs::create_dir_all(&state_dir)?;
    // Write 0600 files matching `save_helper_runtime` / `record_barod_tcp_target` with a stale
    // helper_runtime.json whose recorded target disagrees with barod_tcp_target.
    // On the ordinary dial path, PairHelperClient would send `helper.shutdown` and restart.
    let rt_path = state_dir.join("helper_runtime.json");
    let tcp_target_path = state_dir.join("barod_tcp_target");
    fs::write(
        &rt_path,
        r#"{"pid":999999,"target":"127.0.0.1:41111","admin_target":null,"relay_url":null}"#,
    )?;
    fs::write(&tcp_target_path, "127.0.0.1:42222\n")?;
    fs::set_permissions(&rt_path, fs::Permissions::from_mode(0o600))?;
    fs::set_permissions(&tcp_target_path, fs::Permissions::from_mode(0o600))?;

    let helper_sock = sb.root.join("h.sock");
    let (stop, methods, helper_thread) = spawn_fake_pair_helper(
        &helper_sock,
        String::from(
            r#"{"ok":true,"status":200,"result":{"endpoint_online":true,"endpoint_id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","policy_enabled":true,"relay_url":null,"direct_addrs":[],"grants":[],"pending_invites":[]}}"#,
        ),
    )?;

    // REASON(2026-12-29): Black-box CLI test runs the built `baro` binary with isolated pair helper env vars.
    #[expect(clippy::disallowed_types)]
    let out = Command::new(env!("CARGO_BIN_EXE_baro"))
        .args([
            "diagnose",
            "pair://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--json",
        ])
        .env("XDG_CONFIG_HOME", sb.root.join("config"))
        .env("XDG_RUNTIME_DIR", &sb.root)
        .env("HOME", &sb.root)
        .env("BARO_HOSTS_PATH", sb.root.join("hosts.json"))
        .env("BARO_LENSES_PATH", sb.root.join("lenses.json"))
        .env(
            "BARO_DEVICE_POLICY_PATH",
            sb.root.join("absent-policy.jsonc"),
        )
        .env("BARO_PAIR_HELPER_SOCK", &helper_sock)
        .env("BARO_PAIR_STATE_DIR", &state_dir)
        .output()?;

    stop.store(true, Ordering::Release);
    let _ = helper_thread.join();

    let seen = methods.lock().map_or_default(|g| g.clone());
    assert!(
        seen.iter().any(|m| m == "status"),
        "expected read-only status probe, saw {seen:?}"
    );
    assert!(
        !seen.iter().any(|m| m == "helper.shutdown" || m == "dial"),
        "diagnostics must NEVER shutdown/restart or dial stale helper; saw {seen:?}"
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let parsed = report(&out)?;
    assert!(parsed.read_only);
    assert!(
        parsed
            .capability_note
            .as_deref()
            .is_some_and(|n| n.contains("did not start or restart")),
        "expected read-only deferral note: {parsed:#?}"
    );
    Ok(())
}

#[test]
fn clap_error_never_leaks_bearer_value_and_root_host_diagnose_is_not_hijacked() -> TestResult {
    let sb = Sandbox::create("clap-redact-and-host")?;

    let leaked_probe = sb.baro(&[
        "diagnose",
        "--demo",
        "--demo-scenario",
        "bad Authorization: Bearer DEMO_VALUE",
        "--json",
    ])?;
    assert_eq!(leaked_probe.status.code(), Some(2), "{leaked_probe:?}");
    let stdout = String::from_utf8_lossy(&leaked_probe.stdout);
    let stderr = String::from_utf8_lossy(&leaked_probe.stderr);
    assert!(!stdout.contains("DEMO_VALUE"), "stdout leaked: {stdout}");
    assert!(!stderr.contains("DEMO_VALUE"), "stderr leaked: {stderr}");
    assert!(
        stderr.contains("--demo-scenario"),
        "expected exact flag name in stderr: {stderr}"
    );
    let val: serde_json::Value = serde_json::from_slice(&leaked_probe.stdout)?;
    assert_eq!(
        val.get("schema").and_then(serde_json::Value::as_str),
        Some("baro.diagnostics.error.v1")
    );
    assert_eq!(
        val.get("exit_code").and_then(serde_json::Value::as_u64),
        Some(2)
    );

    // Plain-text Clap errors (without `--json`) must also never echo raw values.
    let plain_probe = sb.baro(&[
        "diagnose",
        "--demo",
        "--demo-scenario",
        "bad Authorization: Bearer DEMO_VALUE",
    ])?;
    assert_eq!(plain_probe.status.code(), Some(2), "{plain_probe:?}");
    let plain_stdout = String::from_utf8_lossy(&plain_probe.stdout);
    let plain_stderr = String::from_utf8_lossy(&plain_probe.stderr);
    assert!(
        !plain_stdout.contains("DEMO_VALUE"),
        "plain stdout leaked: {plain_stdout}"
    );
    assert!(
        !plain_stderr.contains("DEMO_VALUE"),
        "plain stderr leaked: {plain_stderr}"
    );
    assert!(
        plain_stderr.contains("--demo-scenario"),
        "expected exact flag name in plain stderr: {plain_stderr}"
    );

    let root_host = sb.baro(&["--host", "diagnose", "--once", "--peer", "abc", "--json"])?;
    assert_eq!(root_host.status.code(), Some(2), "{root_host:?}");
    let root_stdout = String::from_utf8_lossy(&root_host.stdout);
    let root_stderr = String::from_utf8_lossy(&root_host.stderr);
    assert!(
        !root_stdout.contains("baro.diagnostics.error.v1"),
        "--host diagnose was hijacked as `baro diagnose`: {root_stdout}"
    );
    assert!(
        root_stderr.contains("cannot combine `--peer` with `--once`"),
        "expected root --peer/--once conflict error, got: {root_stderr}"
    );
    Ok(())
}

#[test]
fn dual_route_disabled_policy_denial_is_not_masked_and_adhoc_uris_redact_labels() -> TestResult {
    let sb = Sandbox::create("dual-policy-and-adhoc")?;
    let pair_eid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    fs::write(
        sb.root.join("device-policy.jsonc"),
        r#"{"remote_pairing_enabled": false}"#,
    )?;

    // 1. Two-route saved host (`pair://` + closed secondary `tcp://`): disabled pairing policy
    //    must fail closed as `authorization_denied` (`denied`), never masked to `unreachable`.
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let closed_port = closed_listener.local_addr()?.port();
    drop(closed_listener);
    fs::write(
        sb.root.join("hosts.json"),
        format!(
            r#"{{"hosts":[{{"label":"dual","endpoints":[{{"Pair":{{"endpoint_id":"{pair_eid}","relay_url":null,"host_id":null,"direct_addrs":[]}}}},{{"Tcp":{{"host":"127.0.0.1","port":{closed_port}}}}}],"icon":null}}]}}"#
        ),
    )?;
    let dual_out = sb.baro(&["diagnose", "dual", "--json"])?;
    assert_eq!(dual_out.status.code(), Some(1), "{dual_out:?}");
    let dual_report = report(&dual_out)?;
    assert_eq!(
        dual_report.client.connection,
        ConnectionState::AuthorizationDenied
    );
    assert_eq!(dual_report.verdict, DiagnosticsVerdict::Denied);

    // 2. Ad-hoc `pair://` URI never exposes the endpoint-ID prefix anywhere on stdout/stderr.
    let pair_out = sb.baro(&["diagnose", &format!("pair://{pair_eid}"), "--json"])?;
    assert_eq!(pair_out.status.code(), Some(1), "{pair_out:?}");
    let pair_report = report(&pair_out)?;
    assert_eq!(pair_report.client.target_label, "paired-host");
    let pair_stdout = String::from_utf8_lossy(&pair_out.stdout);
    let pair_stderr = String::from_utf8_lossy(&pair_out.stderr);
    assert!(
        !pair_stdout.contains("0123456789") && !pair_stderr.contains("0123456789"),
        "pair URI leaked endpoint ID prefix: stdout={pair_stdout} stderr={pair_stderr}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn offline_policy_disabled_helper_denial_is_not_masked_by_route_two() -> TestResult {
    let sb = Sandbox::create("hpd")?;
    let pair_eid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let state_dir = sb.root.join("pair-state");
    fs::create_dir_all(&state_dir)?;
    let policy_path = sb.root.join("device-policy.jsonc");
    fs::write(&policy_path, r#"{"remote_pairing_enabled": true}"#)?;

    let helper_sock = sb.root.join("h.sock");
    let (stop, methods, helper_thread) = spawn_fake_pair_helper(
        &helper_sock,
        format!(
            r#"{{"ok":true,"status":200,"result":{{"endpoint_online":false,"endpoint_id":"{pair_eid}","policy_enabled":false,"relay_url":null,"direct_addrs":[],"grants":[],"pending_invites":[]}}}}"#
        ),
    )?;

    // Route 2 is a healthy synthetic `barod` TCP peer. Helper policy denial on route 1 MUST
    // still fail closed as `authorization_denied` (`denied`) rather than falling through.
    let mut sim = SimCollector::new(7);
    let preseed = sim.preseed_history(5);
    let daemon = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 1_000,
            preseed,
            ..DaemonConfig::default()
        },
    )?;
    let (srv_addr, _srv_h) = daemon.serve_tcp("127.0.0.1:0")?;

    fs::write(
        sb.root.join("hosts.json"),
        format!(
            r#"{{"hosts":[{{"label":"dual-helper","endpoints":[{{"Pair":{{"endpoint_id":"{pair_eid}","relay_url":null,"host_id":null,"direct_addrs":[]}}}},{{"Tcp":{{"host":"{}","port":{}}}}}],"icon":null}}]}}"#,
            srv_addr.ip(),
            srv_addr.port(),
        ),
    )?;

    // REASON(2026-12-29): Black-box CLI test runs the built `baro` binary with isolated pair helper env vars.
    #[expect(clippy::disallowed_types)]
    let out = Command::new(env!("CARGO_BIN_EXE_baro"))
        .args(["diagnose", "dual-helper", "--json"])
        .env("XDG_CONFIG_HOME", sb.root.join("config"))
        .env("XDG_RUNTIME_DIR", &sb.root)
        .env("HOME", &sb.root)
        .env("BARO_HOSTS_PATH", sb.root.join("hosts.json"))
        .env("BARO_LENSES_PATH", sb.root.join("lenses.json"))
        .env("BARO_DEVICE_POLICY_PATH", &policy_path)
        .env("BARO_PAIR_HELPER_SOCK", &helper_sock)
        .env("BARO_PAIR_STATE_DIR", &state_dir)
        .output()?;

    stop.store(true, Ordering::Release);
    let _ = helper_thread.join();
    daemon.shutdown();

    let seen = methods.lock().map_or_default(|g| g.clone());
    assert_eq!(
        seen,
        vec![String::from("status")],
        "expected ONLY read-only status probe, saw {seen:?}"
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let parsed = report(&out)?;
    assert_eq!(parsed.verdict, DiagnosticsVerdict::Denied);
    assert_eq!(
        parsed.client.connection,
        ConnectionState::AuthorizationDenied
    );
    Ok(())
}

#[test]
fn invalid_device_policy_reports_authorization_denied() -> TestResult {
    let sb = Sandbox::create("inv-pol")?;
    let pair_eid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let bad_policy = sb.root.join("bad-device-policy.jsonc");
    fs::write(&bad_policy, "{not valid jsonc")?;

    #[cfg(unix)]
    let invalid_paths = [bad_policy, PathBuf::from("/dev/null")];
    #[cfg(not(unix))]
    let invalid_paths = [bad_policy];

    for policy_path in invalid_paths {
        // REASON(2026-12-29): Black-box CLI test runs the built `baro` binary with an invalid device policy.
        #[expect(clippy::disallowed_types)]
        let out = Command::new(env!("CARGO_BIN_EXE_baro"))
            .args(["diagnose", &format!("pair://{pair_eid}"), "--json"])
            .env("XDG_CONFIG_HOME", sb.root.join("config"))
            .env("XDG_RUNTIME_DIR", &sb.root)
            .env("HOME", &sb.root)
            .env("BARO_HOSTS_PATH", sb.root.join("hosts.json"))
            .env("BARO_LENSES_PATH", sb.root.join("lenses.json"))
            .env("BARO_DEVICE_POLICY_PATH", &policy_path)
            .output()?;

        assert_eq!(out.status.code(), Some(1), "{policy_path:?}: {out:?}");
        let parsed = report(&out)?;
        assert_eq!(parsed.verdict, DiagnosticsVerdict::Denied);
        assert_eq!(
            parsed.client.connection,
            ConnectionState::AuthorizationDenied
        );
    }
    Ok(())
}

#[cfg(not(unix))]
#[test]
fn local_diagnose_cli_uses_authenticated_loopback_when_remote_policy_disabled() -> TestResult {
    use baro_core::diagnostics::{DiagnosticsAccess, LogCategory};
    use baro_core::protocol::{ClientRequest, ServerMessage, read_frame_bounded, write_frame};
    use baro_core::sim::SimCollector;
    use barod::server::{DaemonConfig, DaemonServer, RemoteConfigRuntime, local_auth_path_for};

    let sb = Sandbox::create("local-auth")?;
    let policy_path = sb.root.join("device-policy.jsonc");
    fs::write(&policy_path, r#"{"remote_pairing_enabled": false}"#)?;
    let sock = sb.root.join("barod.sock");
    let auth_path = local_auth_path_for(&sock);

    let mut sim = SimCollector::new(7);
    let preseed = sim.preseed_history(10);
    let daemon = DaemonServer::spawn(
        sim,
        DaemonConfig {
            tick_ms: 1_000,
            preseed,
            remote_config: Some(RemoteConfigRuntime {
                settings_path: sb.root.join("daemon.json"),
                persistent: true,
                allow_restart: false,
                policy_path: Some(policy_path),
            }),
            ..DaemonConfig::default()
        },
    )?;
    let (tcp_addr, tcp_h) = daemon.serve_tcp("127.0.0.1:0")?;
    let (_auth_addr, auth_h) = daemon.serve_local_tcp_authenticated(&auth_path)?;

    // Record an access log entry via a refused unauthenticated TCP shutdown.
    let mut raw = std::net::TcpStream::connect(tcp_addr)?;
    write_frame(&mut raw, &ClientRequest::Shutdown)?;
    let _ = read_frame_bounded::<_, ServerMessage>(&mut raw, Duration::from_secs(2), None)?;
    drop(raw);

    let out = sb.baro(&["diagnose", "--socket", &sock.to_string_lossy(), "--json"])?;
    let stop_out = sb.baro(&["server", "stop", "--socket", &sock.to_string_lossy()])?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stop_out.status.code(), Some(0), "{stop_out:?}");
    assert!(
        !auth_path.exists(),
        "local auth file must be cleaned up on stop"
    );
    let _ = auth_h.join();
    let _ = tcp_h.join();
    drop(daemon);
    let parsed = report(&out)?;
    assert_eq!(parsed.verdict, DiagnosticsVerdict::Healthy);
    let daemon_facts = parsed.daemon.as_ref().ok_or("expected daemon facts")?;
    assert_eq!(daemon_facts.access, DiagnosticsAccess::Local);
    assert!(
        parsed
            .logs
            .iter()
            .any(|e| e.category == LogCategory::Access),
        "expected access log entries in local diagnose CLI output: {:?}",
        parsed.logs
    );
    Ok(())
}

#[cfg(windows)]
mod windows_handle_inheritance_tests {
    use super::*;
    use baro_core::diagnostics::DiagnosticsAccess;
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::thread;

    struct ServerStopGuard<'a> {
        sb: &'a Sandbox,
        active: bool,
    }

    impl Drop for ServerStopGuard<'_> {
        fn drop(&mut self) {
            if self.active {
                let _ = self.sb.baro_with_env(&["server", "stop"]);
            }
        }
    }

    impl Sandbox {
        // REASON(2026-12-29): Shared isolated env helper for Windows regression sub-checks.
        #[expect(clippy::disallowed_types)]
        fn apply_env(&self, cmd: &mut Command) {
            cmd.env("LOCALAPPDATA", self.root.join("localappdata"))
                .env("APPDATA", self.root.join("appdata"))
                .env("XDG_CONFIG_HOME", self.root.join("config"))
                .env("XDG_RUNTIME_DIR", &self.root)
                .env("HOME", &self.root)
                .env("BARO_HOSTS_PATH", self.root.join("hosts.json"))
                .env("BARO_LENSES_PATH", self.root.join("lenses.json"))
                .env("BARO_GUI_PREFS_PATH", self.root.join("gui-prefs"))
                .env(
                    "BARO_DEVICE_POLICY_PATH",
                    self.root.join("device-policy.jsonc"),
                );
        }

        // REASON(2026-12-29): Black-box Windows CLI test runs the built `baro.exe` binary inside an isolated config root.
        #[expect(clippy::disallowed_types)]
        fn baro_command(&self, args: &[&str]) -> Command {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_baro"));
            cmd.args(args);
            self.apply_env(&mut cmd);
            cmd
        }

        fn baro_with_env(&self, args: &[&str]) -> io::Result<Output> {
            self.baro_command(args).output()
        }
    }

    fn ps_single_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    fn assert_exclusive_file_released(
        path: &std::path::Path,
        expect_listening: bool,
    ) -> TestResult {
        // `share_mode(0)` fails with ERROR_SHARING_VIOLATION if detached `barod.exe` kept the handle open.
        let mut file = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .map_err(|err| {
                format!(
                    "{} still held open after baro exited: {err}",
                    path.display()
                )
            })?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        drop(file);
        if expect_listening {
            assert!(
                text.contains("barod listening"),
                "unexpected stdout in {}: {text:?}",
                path.display()
            );
        }
        fs::remove_file(path)?;
        Ok(())
    }

    fn assert_disk_file_redirection(sb: &Sandbox) -> TestResult {
        let out_path = sb.root.join("disk-start.out");
        let err_path = sb.root.join("disk-start.err");
        let out_file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(&out_path)?;
        let err_file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(&err_path)?;
        let status = sb
            .baro_command(&["server", "start"])
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .status()?;
        let mut guard = ServerStopGuard { sb, active: true };
        assert_eq!(status.code(), Some(0), "disk server start: {status:?}");

        let diag = sb.baro_with_env(&["diagnose", "--json"])?;
        assert!(
            matches!(diag.status.code(), Some(0 | 3)),
            "diagnose while running: {diag:?}"
        );
        let parsed = report(&diag)?;
        assert_eq!(
            parsed.daemon.as_ref().map(|d| d.access),
            Some(DiagnosticsAccess::Local)
        );

        // Must succeed while detached `barod.exe` is still running (no inherited disk handles).
        assert_exclusive_file_released(&out_path, true)?;
        assert_exclusive_file_released(&err_path, false)?;

        let stop = sb.baro_with_env(&["server", "stop"])?;
        assert_eq!(stop.status.code(), Some(0), "disk server stop: {stop:?}");
        guard.active = false;
        Ok(())
    }

    fn read_pipe_with_timeout<R: Read + Send + 'static>(reader: R, label: &str) -> TestResult {
        let (tx, rx) = mpsc::channel();
        let _handle = thread::spawn(move || {
            let mut r = reader;
            let mut buf = String::new();
            let res = r.read_to_string(&mut buf).map(|_| buf);
            let _ = tx.send(res);
        });
        let content = rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|err| format!("{label} did not reach EOF within 15s: {err}"))??;
        if label == "stdout" {
            assert!(
                content.contains("barod listening"),
                "unexpected piped stdout: {content:?}"
            );
        }
        Ok(())
    }

    fn assert_pipe_redirection(sb: &Sandbox) -> TestResult {
        let mut child = sb
            .baro_command(&["server", "start"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut guard = ServerStopGuard { sb, active: true };
        let stdout = child.stdout.take().ok_or("missing piped stdout")?;
        let stderr = child.stderr.take().ok_or("missing piped stderr")?;
        read_pipe_with_timeout(stdout, "stdout")?;
        read_pipe_with_timeout(stderr, "stderr")?;
        let status = child.wait()?;
        assert_eq!(status.code(), Some(0), "pipe server start: {status:?}");

        let stop = sb.baro_with_env(&["server", "stop"])?;
        assert_eq!(stop.status.code(), Some(0), "pipe server stop: {stop:?}");
        guard.active = false;
        Ok(())
    }

    fn assert_powershell_start_process_wait(sb: &Sandbox) -> TestResult {
        let out_path = sb.root.join("ps-start.out");
        let err_path = sb.root.join("ps-start.err");
        let script = format!(
            "$p = Start-Process -FilePath {} -ArgumentList 'server','start' -NoNewWindow -Wait -PassThru -RedirectStandardOutput {} -RedirectStandardError {}; exit $p.ExitCode",
            ps_single_quote(env!("CARGO_BIN_EXE_baro")),
            ps_single_quote(&out_path.to_string_lossy()),
            ps_single_quote(&err_path.to_string_lossy()),
        );
        // REASON(2026-12-29): Black-box regression test invokes PowerShell `Start-Process -Wait -RedirectStandardOutput`.
        #[expect(clippy::disallowed_types)]
        let mut ps_cmd = Command::new("powershell.exe");
        ps_cmd
            .args(["-NoProfile", "-Command", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        sb.apply_env(&mut ps_cmd);
        let mut child = ps_cmd.spawn()?;
        let mut guard = ServerStopGuard { sb, active: true };

        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("PowerShell Start-Process -Wait hung beyond 15s".into());
            }
            thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(status.code(), Some(0), "PowerShell start exited {status:?}");
        assert_exclusive_file_released(&out_path, true)?;
        assert_exclusive_file_released(&err_path, false)?;

        let stop = sb.baro_with_env(&["server", "stop"])?;
        assert_eq!(stop.status.code(), Some(0), "ps server stop: {stop:?}");
        guard.active = false;
        Ok(())
    }

    #[test]
    fn detached_barod_does_not_inherit_redirected_stdio_or_block_start_process_wait() -> TestResult
    {
        let sb = Sandbox::create("win-stdio")?;
        fs::create_dir_all(sb.root.join("localappdata"))?;
        fs::create_dir_all(sb.root.join("appdata"))?;
        fs::write(
            sb.root.join("device-policy.jsonc"),
            r#"{"remote_pairing_enabled": false}"#,
        )?;

        assert_disk_file_redirection(&sb)?;
        assert_pipe_redirection(&sb)?;
        assert_powershell_start_process_wait(&sb)?;
        Ok(())
    }
}
