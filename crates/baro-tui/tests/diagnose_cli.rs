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
            "bdiag-cli-{name}-{}-{}",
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
