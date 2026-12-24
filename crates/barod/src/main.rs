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

#[cfg(unix)]
struct PairTcpTargetGuard {
    client: barod::pairing::PairHelperClient,
    addr: std::net::SocketAddr,
    admin_socket: Option<PathBuf>,
    restarting: bool,
}

#[cfg(unix)]
impl Drop for PairTcpTargetGuard {
    fn drop(&mut self) {
        if self.restarting {
            return;
        }
        self.client.clear_barod_tcp_target(self.addr);
        if let Some(ref admin_sock) = self.admin_socket {
            self.client.clear_barod_admin_socket(admin_sock);
        }
    }
}

#[cfg(unix)]
fn bind_pair_loopback_target(
    server: &DaemonServer,
    pair_client: &barod::pairing::PairHelperClient,
) -> Option<(std::net::SocketAddr, std::thread::JoinHandle<()>)> {
    if let Some(preferred) = pair_client.preferred_barod_tcp_target() {
        let addr_str = preferred.to_string();
        for _ in 0..8 {
            if let Ok(bound) = server.serve_tcp(&addr_str) {
                return Some(bound);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    server.serve_tcp("127.0.0.1:0").ok()
}

#[cfg(unix)]
fn init_pair_loopback_bridge(
    server: &DaemonServer,
    existing_loopback: Option<std::net::SocketAddr>,
    admin_socket: Option<PathBuf>,
    accept_handles: &mut Vec<std::thread::JoinHandle<()>>,
) -> Option<PairTcpTargetGuard> {
    let pair_client = barod::pairing::PairHelperClient::from_env();
    let policy = pair_client.evaluate_policy();
    if !policy.effective.remote_pairing_enabled || pair_client.config().helper_bin.is_none() {
        return None;
    }
    let addr = if let Some(a) = existing_loopback {
        a
    } else {
        let (bound, handle) = bind_pair_loopback_target(server, &pair_client)?;
        accept_handles.push(handle);
        bound
    };
    let _ = pair_client.record_barod_tcp_target(addr);
    if let Some(ref sock) = admin_socket {
        let _ = pair_client.record_barod_admin_socket(sock);
    }
    let bg_client = pair_client.clone();
    let bg_admin = admin_socket.clone();
    let _ = std::thread::Builder::new()
        .name(String::from("barod-pair-init"))
        .spawn(move || {
            let _ = bg_client.reconcile_helper_for_targets(addr, bg_admin.as_deref());
        });
    Some(PairTcpTargetGuard {
        client: pair_client,
        addr,
        admin_socket,
        restarting: false,
    })
}

fn build_daemon_server(cli: &Cli) -> Result<DaemonServer, Box<dyn std::error::Error>> {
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
        remote_config: (!cli.stdio && !cli.demo).then(|| barod::server::RemoteConfigRuntime {
            settings_path: settings::default_path(),
            persistent: true,
            allow_restart: true,
            policy_path: None,
        }),
        ..DaemonConfig::default()
    };
    if cli.demo {
        let mut sim = SimCollector::with_scenario(7, cli.demo_scenario.into());
        config.preseed = sim.preseed_history(effective.history_frames().min(120));
        Ok(DaemonServer::spawn(sim, config)?)
    } else {
        Ok(DaemonServer::spawn(NativeCollector::new(), config)?)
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

    let server = build_daemon_server(&cli)?;

    if cli.stdio {
        server.serve_stdio()?;
        return Ok(());
    }

    let mut accept_handles = Vec::new();
    #[cfg(unix)]
    let default_sock = barod::server::default_socket_path();
    let sock_path = cli
        .socket
        .clone()
        .unwrap_or_else(barod::server::default_socket_path);

    // Bind the primary local Unix socket FIRST so duplicate/losing daemons fail immediately
    // with AddrInUse before touching any shared pairing target file or helper process.
    #[cfg(unix)]
    let mut owns_default_unix = false;
    #[cfg(unix)]
    let mut admin_sock_path: Option<PathBuf> = None;
    #[cfg(unix)]
    if cli.tcp.is_none() || cli.socket.is_some() {
        accept_handles.push(server.serve_unix(&sock_path)?);
        if !cli.demo {
            let admin_sock = barod::server::admin_socket_path_for(&sock_path);
            accept_handles.push(server.serve_admin_unix(&admin_sock)?);
            admin_sock_path = Some(admin_sock);
        }
        owns_default_unix = sock_path == default_sock;
    }

    #[cfg(unix)]
    let mut loopback_pair_addr: Option<std::net::SocketAddr> = None;

    if let Some(tcp_addr) = &cli.tcp {
        let (bound, handle) = server.serve_tcp(tcp_addr)?;
        #[cfg(unix)]
        if bound.ip().is_loopback() {
            loopback_pair_addr = Some(bound);
        }
        #[cfg(not(unix))]
        let _ = bound;
        accept_handles.push(handle);
    }

    #[cfg(unix)]
    let mut pair_target_guard = if !cli.demo && owns_default_unix {
        init_pair_loopback_bridge(
            &server,
            loopback_pair_addr,
            admin_sock_path,
            &mut accept_handles,
        )
    } else {
        None
    };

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

    #[cfg(unix)]
    if server.take_restart_requested() {
        if let Some(guard) = pair_target_guard.as_mut() {
            guard.restarting = true;
        }
        drop(server);
        if let Err(err) = exec_self_restart(&cli) {
            if let Some(guard) = pair_target_guard.as_mut() {
                guard.restarting = false;
            }
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn exec_self_restart(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    // REASON(2026-12-24): Authorized remote restart replaces the current barod process via exec strictly inside barod.
    #[allow(clippy::disallowed_types)]
    let mut cmd = std::process::Command::new(exe);
    if let Some(ref sock) = cli.socket {
        cmd.arg("--socket").arg(sock);
    }
    if let Some(ref tcp) = cli.tcp {
        cmd.arg("--tcp").arg(tcp);
    }
    if cli.demo {
        cmd.arg("--demo")
            .arg("--demo-scenario")
            .arg(match cli.demo_scenario {
                CliScenario::Ml => "ml",
                CliScenario::Agents => "agents",
                CliScenario::Gaming => "gaming",
            });
    }
    let err = std::os::unix::process::CommandExt::exec(&mut cmd);
    Err(err.into())
}
