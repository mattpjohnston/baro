use std::path::PathBuf;

use baro_collectors::NativeCollector;
use baro_core::protocol::MAX_BACKFILL_BATCH_BYTES;
use baro_core::sim::{SimCollector, SimScenario};
use barod::server::{DaemonConfig, DaemonServer};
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
#[command(name = "barod", about = "Always-on baro telemetry daemon")]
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
    #[arg(long, default_value_t = 1_000)]
    tick_ms: u64,

    /// Number of history frames buffered in memory.
    #[arg(long, default_value_t = 900)]
    history_frames: usize,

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
    let capacity = std::num::NonZeroUsize::new(cli.history_frames.max(1))
        .unwrap_or(std::num::NonZeroUsize::MIN);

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

    let server = if cli.demo {
        let mut sim = SimCollector::with_scenario(7, cli.demo_scenario.into());
        let preseed = sim.preseed_history(capacity.get().min(120));
        let config = DaemonConfig {
            tick_ms: cli.tick_ms.max(50),
            history_capacity: capacity,
            preseed,
            max_backfill_batch_bytes: MAX_BACKFILL_BATCH_BYTES,
        };
        DaemonServer::spawn(sim, config)?
    } else {
        let config = DaemonConfig {
            tick_ms: cli.tick_ms.max(50),
            history_capacity: capacity,
            preseed: Vec::new(),
            max_backfill_batch_bytes: MAX_BACKFILL_BATCH_BYTES,
        };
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
