use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};

use baro_core::sim::{SimCollector, SimScenario};
use barod::server::{DaemonConfig, DaemonServer};

struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Sandbox {
    // REASON(2026-12-18): Exercise the built CLI with isolated storage and daemon endpoints.
    #[expect(clippy::disallowed_types)]
    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_baro"))
            .env("XDG_RUNTIME_DIR", &self.0)
            .env("BARO_HOSTS_PATH", self.0.join("hosts.json"))
            .env("BARO_LENSES_PATH", self.0.join("lenses.json"))
            .args(args)
            .output()
    }

    fn rejected(&self, args: &[&str]) -> io::Result<()> {
        let out = self.run(args)?;
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert_eq!(out.stdout, b"");
        assert!(String::from_utf8_lossy(&out.stderr).contains("Usage:"));
        Ok(())
    }
}

#[test]
fn selectors_cannot_redirect_local_commands() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("baro-target-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let cli = Sandbox(dir);
    let server = DaemonServer::spawn(
        SimCollector::with_scenario(9, SimScenario::GamingStutter),
        DaemonConfig::default(),
    )?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let tcp = addr.to_string();
    let endpoint = format!("tcp://{tcp}");
    assert!(
        cli.run(&["hosts", "add", "lab", &endpoint])?
            .status
            .success()
    );
    assert!(
        cli.run(&["lenses", "prefer", "lab", "Gaming"])?
            .status
            .success()
    );
    let hosts = fs::read(cli.0.join("hosts.json"))?;
    let lenses = fs::read(cli.0.join("lenses.json"))?;

    cli.rejected(&["-S", "missing", "server", "status", "--tcp", &tcp])?;
    cli.rejected(&["server", "status", "--socket", "other", "--tcp", &tcp])?;
    cli.rejected(&["--host", "lab", "hosts", "remove", "lab"])?;
    cli.rejected(&["--peer", "lab", "lenses", "delete", "Gaming"])?;
    assert_eq!(fs::read(cli.0.join("hosts.json"))?, hosts);
    assert_eq!(fs::read(cli.0.join("lenses.json"))?, lenses);

    #[cfg(unix)]
    let local = {
        let local = server.serve_unix(&cli.0.join("baro/barod.sock"))?;
        for action in ["status", "start", "stop"] {
            cli.rejected(&["-S", "lab", "server", action])?;
        }
        assert!(cli.run(&["server", "status"])?.status.success());
        local
    };

    assert!(
        cli.run(&["server", "status", "--tcp", &tcp])?
            .status
            .success()
    );
    let snapshot = cli.run(&["-S", "lab", "--once", "--json"])?;
    assert!(snapshot.status.success());
    let sample: baro_core::types::SystemSnapshot = serde_json::from_slice(&snapshot.stdout)?;
    assert_eq!(sample.host.id, server.host_id());
    server.shutdown();
    listener.join().expect("TCP listener");
    #[cfg(unix)]
    local.join().expect("local listener");
    Ok(())
}

#[test]
fn host_replacement_is_explicit_and_checks_identify_the_responding_daemon()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("baro-hosts-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let cli = Sandbox(dir);
    let server = DaemonServer::spawn(SimCollector::new(7), DaemonConfig::default())?;
    let (addr, listener) = server.serve_tcp("127.0.0.1:0")?;
    let endpoint = format!("tcp://{addr}");
    let unavailable = "unix:///private/probe-only.sock";
    let json = |args: &[&str], code| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let out = cli.run(args)?;
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let added = json(&["hosts", "add", "lab", unavailable, "--json"], 0)?;
    assert_eq!(
        added.pointer("/replaced").ok_or("missing JSON field")?,
        false
    );
    let registry = cli.0.join("hosts.json");
    let saved = fs::read(&registry)?;
    let collision = cli.run(&["hosts", "add", "lab", &endpoint])?;
    assert_eq!(collision.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&collision.stderr).contains("--replace"));
    assert_eq!(fs::read(&registry)?, saved);
    let replaced = json(
        &[
            "hosts",
            "add",
            "lab",
            unavailable,
            &endpoint,
            "--replace",
            "--json",
        ],
        0,
    )?;
    assert_eq!(
        replaced.pointer("/replaced").ok_or("missing JSON field")?,
        true
    );
    let list = json(&["hosts", "list", "--json"], 0)?;
    assert_eq!(
        list.pointer("/hosts/0/endpoints")
            .ok_or("missing JSON field")?,
        &serde_json::json!([unavailable, endpoint])
    );
    let check = json(&["hosts", "check", "lab", "--json"], 0)?;
    assert_eq!(
        check
            .pointer("/results/0/host_id")
            .ok_or("missing JSON field")?,
        server.host_id().as_str()
    );
    assert_eq!(
        check
            .pointer("/results/0/transport")
            .ok_or("missing JSON field")?,
        "tcp"
    );
    json(&["hosts", "add", "offline", unavailable, "--json"], 0)?;
    let mixed = json(&["hosts", "check", "--json"], 1)?;
    assert_eq!(mixed.pointer("/checked").ok_or("missing JSON field")?, 2);
    assert_eq!(mixed.pointer("/failed").ok_or("missing JSON field")?, 1);
    assert_eq!(
        mixed.pointer("/results/1/ok").ok_or("missing JSON field")?,
        false
    );
    assert!(!mixed.to_string().contains("probe-only"));
    assert_eq!(
        json(&["hosts", "remove", "lab", "--json"], 0)?
            .pointer("/removed")
            .ok_or("missing JSON field")?,
        true
    );
    server.shutdown();
    listener.join().expect("TCP listener");
    Ok(())
}
