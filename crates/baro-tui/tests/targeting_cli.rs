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
