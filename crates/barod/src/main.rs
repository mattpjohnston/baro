#![forbid(unsafe_code)]

use std::path::PathBuf;

use baro_collectors::NativeCollector;
use baro_core::settings::DaemonSettings;
use baro_core::sim::{SimCollector, SimScenario};
use barod::server::{DaemonConfig, DaemonServer};
use barod::settings;
use clap::{Parser, ValueEnum};

#[cfg(not(unix))]
use std::fs;
#[cfg(not(unix))]
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliScenario {
    #[default]
    Ml,
    Agents,
    Gaming,
}

impl From<CliScenario> for SimScenario {
    fn from(val: CliScenario) -> Self {
        match val {
            CliScenario::Ml => Self::MlDataloader,
            CliScenario::Agents => Self::AgentsMemory,
            CliScenario::Gaming => Self::GamingStutter,
        }
    }
}

#[derive(Debug, Parser)]
#[command(version, name = "barod", about = "Always-on baro telemetry daemon")]
struct Cli {
    /// Unix socket path (Unix platforms only).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Optional TCP bind address (e.g., 127.0.0.1:47621).
    #[arg(long)]
    tcp: Option<String>,

    /// Serve protocol frames directly on stdin/stdout (used over SSH).
    #[arg(long)]
    stdio: bool,

    /// Collection interval in milliseconds.
    #[arg(long)]
    tick_ms: Option<u64>,

    /// Number of history frames buffered in memory.
    #[arg(long)]
    history_frames: Option<usize>,

    /// Run with simulated telemetry instead of live OS counters.
    #[arg(long)]
    demo: bool,

    /// Simulation scenario when `--demo` is enabled.
    #[arg(long, value_enum, default_value_t = CliScenario::Ml)]
    demo_scenario: CliScenario,
}

#[cfg(not(unix))]
struct PidFileGuard(PathBuf);

#[cfg(not(unix))]
impl PidFileGuard {
    fn write(socket_path: &Path) -> Option<Self> {
        let pid_path = barod::server::pid_path_for_socket(socket_path);
        if let Some(parent) = pid_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&pid_path, format!("{}\n", std::process::id())).ok()?;
        Some(Self(pid_path))
    }
}

#[cfg(not(unix))]
impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    #[cfg(unix)]
    if cli.stdio && !cli.demo {
        let sock = cli
            .socket
            .clone()
            .unwrap_or_else(barod::server::default_socket_path);
        if let Ok(stream) = std::os::unix::net::UnixStream::connect(&sock) {
            return Ok(barod::server::proxy_stdio_to_unix_stream(stream)?);
        }
    }

    let saved = if cli.tick_ms.is_some() && cli.history_frames.is_some() {
        DaemonSettings::default()
    } else {
        settings::load(&settings::default_path())?
    };
    let effective = DaemonSettings::new(
        cli.tick_ms.unwrap_or(saved.tick_ms()),
        cli.history_frames.unwrap_or(saved.history_frames()),
    )?;
    let mut config = DaemonConfig {
        tick_ms: effective.tick_ms(),
        history_capacity: effective.capacity(),
        ..DaemonConfig::default()
    };
    let server = if cli.demo {
        let mut sim = SimCollector::with_scenario(7, cli.demo_scenario.into());
        config.preseed = sim.preseed_history(effective.history_frames().min(120));
        DaemonServer::spawn(sim, config)?
    } else {
        DaemonServer::spawn(NativeCollector::new(), config)?
    };

    if cli.stdio {
        server.serve_stdio()?;
        return Ok(());
    }

    let mut accept_handles = Vec::new();
    if let Some(tcp_addr) = &cli.tcp {
        let (_bound, handle) = server.serve_tcp(tcp_addr)?;
        accept_handles.push(handle);
    }

    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(barod::server::default_socket_path);

    #[cfg(unix)]
    if cli.tcp.is_none() || cli.socket.is_some() {
        accept_handles.push(server.serve_unix(&sock_path)?);
    }

    #[cfg(not(unix))]
    let _pid_guard = if cli.tcp.is_none() {
        let (_bound, handle) = server.serve_tcp(&barod::server::default_tcp_addr())?;
        accept_handles.push(handle);
        PidFileGuard::write(&sock_path)
    } else {
        None
    };

    for h in accept_handles {
        let _ = h.join();
    }
    Ok(())
}
