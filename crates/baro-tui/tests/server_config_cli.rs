use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(unix)]
use baro_core::sim::{SimCollector, SimScenario};
#[cfg(unix)]
use barod::server::{DaemonConfig, DaemonServer};
use serde_json::Value;

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "baro-srv-cfg-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("config"))?;
        Ok(Self { root })
    }

    fn config_path(&self) -> PathBuf {
        self.root.join("config/baro/daemon.json")
    }

    // REASON(2026-12-18): Black-box CLI integration test executes the built `baro` binary in an isolated sandbox.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("BARO_HOSTS_PATH", self.root.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.root.join("lenses.json"))
            .args(args)
            .output()
    }

    fn ok_json(&self, args: &[&str]) -> Result<Value, Box<dyn std::error::Error>> {
        let out = self.run(args)?;
        assert!(
            out.status.success(),
            "{args:?} failed ({:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{args:?} wrote unexpected stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn assert_usage_rejected(&self, args: &[&str]) -> io::Result<()> {
        let out = self.run(args)?;
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?} wrote stdout");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Usage:"),
            "{args:?} missing Usage in stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn json_u64(val: &Value, ptr: &str) -> Option<u64> {
    val.pointer(ptr).and_then(Value::as_u64)
}

fn json_bool(val: &Value, ptr: &str) -> Option<bool> {
    val.pointer(ptr).and_then(Value::as_bool)
}

fn json_str<'a>(val: &'a Value, ptr: &str) -> Option<&'a str> {
    val.pointer(ptr).and_then(Value::as_str)
}

#[test]
fn server_config_show_set_reset_offline_json_and_text() -> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("offline")?;

    let initial = sb.ok_json(&["server", "config", "show", "--json"])?;
    assert_eq!(json_str(&initial, "/target"), Some("local"));
    assert_eq!(json_u64(&initial, "/saved/tick_ms"), Some(1000));
    assert_eq!(json_u64(&initial, "/saved/history_frames"), Some(900));
    assert_eq!(
        json_u64(&initial, "/saved/estimated_retention_ms"),
        Some(900_000)
    );
    assert_eq!(json_bool(&initial, "/daemon_running"), Some(false));
    assert!(initial.pointer("/active").is_some_and(Value::is_null));
    assert_eq!(json_bool(&initial, "/restart_required"), Some(false));
    assert!(
        !sb.config_path().exists(),
        "show must not materialize daemon.json"
    );

    let after_tick = sb.ok_json(&["server", "config", "set", "--tick-ms", "500", "--json"])?;
    assert_eq!(json_u64(&after_tick, "/saved/tick_ms"), Some(500));
    assert_eq!(json_u64(&after_tick, "/saved/history_frames"), Some(900));
    assert_eq!(
        json_u64(&after_tick, "/saved/estimated_retention_ms"),
        Some(450_000)
    );
    assert_eq!(json_bool(&after_tick, "/daemon_running"), Some(false));
    assert_eq!(json_bool(&after_tick, "/restart_required"), Some(false));

    let after_frames = sb.ok_json(&[
        "server",
        "config",
        "set",
        "--history-frames",
        "300",
        "--json",
    ])?;
    assert_eq!(json_u64(&after_frames, "/saved/tick_ms"), Some(500));
    assert_eq!(json_u64(&after_frames, "/saved/history_frames"), Some(300));
    assert_eq!(
        json_u64(&after_frames, "/saved/estimated_retention_ms"),
        Some(150_000)
    );

    let text_out = sb.run(&["server", "config", "show"])?;
    assert!(text_out.status.success());
    let text = String::from_utf8(text_out.stdout)?;
    assert!(text.contains("Target: local daemon"), "{text}");
    assert!(text.contains("500 ms"), "{text}");
    assert!(text.contains("300 frames"), "{text}");
    assert!(text.contains("offline"), "{text}");

    let reset = sb.ok_json(&["server", "config", "reset", "--json"])?;
    assert_eq!(json_u64(&reset, "/saved/tick_ms"), Some(1000));
    assert_eq!(json_u64(&reset, "/saved/history_frames"), Some(900));
    assert_eq!(
        json_u64(&reset, "/saved/estimated_retention_ms"),
        Some(900_000)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn server_config_distinguishes_saved_from_active_and_preserves_invalid_state()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("live")?;
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(7, SimScenario::MlDataloader),
        DaemonConfig::default(),
    )?;
    let listener = server.serve_unix(&sb.root.join("baro/barod.sock"))?;

    let initial = sb.ok_json(&["server", "config", "show", "--json"])?;
    assert_eq!(json_bool(&initial, "/daemon_running"), Some(true));
    assert_eq!(json_u64(&initial, "/saved/tick_ms"), Some(1000));
    assert_eq!(json_u64(&initial, "/active/tick_ms"), Some(1000));
    assert_eq!(json_u64(&initial, "/active/history_frames"), Some(900));
    assert_eq!(json_bool(&initial, "/restart_required"), Some(false));

    let edited = sb.ok_json(&[
        "server",
        "config",
        "set",
        "--tick-ms",
        "500",
        "--history-frames",
        "60",
        "--json",
    ])?;
    assert_eq!(json_u64(&edited, "/saved/tick_ms"), Some(500));
    assert_eq!(json_u64(&edited, "/saved/history_frames"), Some(60));
    assert_eq!(
        json_u64(&edited, "/saved/estimated_retention_ms"),
        Some(30_000)
    );
    assert_eq!(json_u64(&edited, "/active/tick_ms"), Some(1000));
    assert_eq!(json_u64(&edited, "/active/history_frames"), Some(900));
    assert_eq!(json_bool(&edited, "/restart_required"), Some(true));

    let text_out = sb.run(&["server", "config", "show"])?;
    assert!(text_out.status.success());
    let text = String::from_utf8(text_out.stdout)?;
    assert!(text.contains("Saved:  500 ms"), "{text}");
    assert!(text.contains("Active: 1000 ms"), "{text}");
    assert!(text.contains("restart required"), "{text}");
    assert!(text.contains("discards buffered history"), "{text}");

    let saved_bytes = fs::read(sb.config_path())?;
    for bad in [
        &["server", "config", "set", "--tick-ms", "49"][..],
        &["server", "config", "set", "--history-frames", "0"],
        &[
            "server",
            "config",
            "set",
            "--tick-ms",
            "18446744073709551615",
            "--history-frames",
            "2",
        ],
    ] {
        let out = sb.run(bad)?;
        assert!(!out.status.success(), "{bad:?} unexpectedly succeeded");
        assert!(out.stdout.is_empty(), "{bad:?} wrote stdout");
        assert!(!out.stderr.is_empty(), "{bad:?} missing stderr");
        assert_eq!(fs::read(sb.config_path())?, saved_bytes);
    }

    // Malformed daemon.json must never be overwritten by show, set, reset, or restart.
    fs::write(sb.config_path(), "{broken")?;
    for cmd in [
        &["server", "config", "show"][..],
        &["server", "config", "set", "--tick-ms", "250"],
        &["server", "config", "reset"],
        &["server", "restart"],
    ] {
        let out = sb.run(cmd)?;
        assert!(!out.status.success(), "{cmd:?} unexpectedly succeeded");
        assert!(out.stdout.is_empty(), "{cmd:?} wrote stdout");
        assert_eq!(fs::read_to_string(sb.config_path())?, "{broken");
    }

    server.shutdown();
    listener.join().expect("unix listener join");
    Ok(())
}

#[test]
fn server_config_and_restart_reject_remote_selectors_and_missing_args()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("reject")?;

    sb.assert_usage_rejected(&["server", "config", "set"])?;
    sb.assert_usage_rejected(&["-S", "lab", "server", "config", "show"])?;
    sb.assert_usage_rejected(&[
        "--host",
        "lab",
        "server",
        "config",
        "set",
        "--tick-ms",
        "500",
    ])?;
    sb.assert_usage_rejected(&["--peer", "lab", "server", "config", "reset"])?;
    sb.assert_usage_rejected(&["-S", "lab", "server", "restart"])?;
    sb.assert_usage_rejected(&[
        "server",
        "config",
        "set",
        "--tick-ms",
        "500",
        "--tcp",
        "127.0.0.1:47621",
    ])?;
    sb.assert_usage_rejected(&["server", "restart", "--tcp", "127.0.0.1:47621"])?;
    sb.assert_usage_rejected(&["server", "restart", "--socket", "/tmp/other.sock"])?;
    sb.assert_usage_rejected(&[
        "server",
        "status",
        "--host",
        "lab",
        "--tcp",
        "127.0.0.1:47621",
    ])?;
    sb.assert_usage_rejected(&[
        "server",
        "status",
        "--host",
        "lab",
        "--socket",
        "/tmp/other.sock",
    ])?;
    assert!(!sb.config_path().exists());

    // Remote restart without --confirm-restart must fail with usage exit code 2.
    let missing_confirm = sb.run(&["server", "restart", "--host", "lab"])?;
    assert_eq!(missing_confirm.status.code(), Some(2));
    assert_eq!(missing_confirm.stdout, b"");
    assert!(
        String::from_utf8_lossy(&missing_confirm.stderr).contains("--confirm-restart"),
        "{}",
        String::from_utf8_lossy(&missing_confirm.stderr)
    );

    // Remote config targeting unauthenticated tcp:// or ssh:// or unknown label fails cleanly.
    let unknown_host = sb.run(&["server", "config", "show", "--host", "missing-lab"])?;
    assert_eq!(unknown_host.status.code(), Some(2));
    assert_eq!(unknown_host.stdout, b"");

    let local_host = sb.run(&["server", "config", "show", "--host", "local"])?;
    assert_eq!(local_host.status.code(), Some(2));
    assert_eq!(local_host.stdout, b"");

    for bad_uri in ["tcp://10.0.0.5:47621", "ssh://user@example.com"] {
        let out = sb.run(&["server", "config", "show", "--host", bad_uri])?;
        assert_eq!(out.status.code(), Some(1), "{bad_uri}: {out:?}");
        assert!(out.stdout.is_empty(), "{bad_uri} wrote stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unsupported transport"),
            "{bad_uri}: {stderr}"
        );
    }

    // Offline restart fails cleanly with empty stdout and actionable stderr.
    let offline_restart = sb.run(&["server", "restart", "--json"])?;
    assert!(!offline_restart.status.success());
    assert_eq!(offline_restart.stdout, b"");
    assert_ne!(offline_restart.stderr, b"");
    Ok(())
}

#[test]
fn autostart_reports_the_invalid_file_without_replacing_it()
-> Result<(), Box<dyn std::error::Error>> {
    let sb = Sandbox::new("bad-start")?;
    let path = sb.config_path();
    fs::create_dir_all(sb.root.join("config/baro"))?;
    fs::write(&path, "{broken")?;
    let output = sb.run(&["server", "start"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("daemon.json"));
    assert_eq!(fs::read_to_string(&path)?, "{broken");
    Ok(())
}
